use std::{
    cmp::Ordering,
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering},
    },
    time::Duration,
};

use aws_lc_rs::{
    rand::SystemRandom,
    rsa::{KeyPair, KeySize},
    signature::{KeyPair as _, RSA_PKCS1_SHA256},
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path as AxumPath, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use brender_cloud::{
    billing::{BigQueryBilling, DEPLOYMENT_LABEL, POOL_LABEL},
    firestore::{
        FirestoreState,
        codec::{FsDocument, decode_body, encode_row, field_i64, field_str},
        records::row_of,
    },
    gcs::{GcsBlobs, GcsEndpoints},
    google_auth::GoogleAuth,
    oidc::GoogleOidcVerifier,
    ports::{
        BoxFuture, Compute, ComputeLookup, LaunchOutcome, LaunchRequest, ListError, Listing,
        Machine, MachineFields, MachineState,
    },
};
use brender_core::{
    models::{ProviderTimes, Scene, SceneState, StoredObject, UtcTime},
    settings::Settings,
    tokens::{TokenKind, hash_secret, token_text},
};
use brender_protocol::{
    client::ActualReport,
    types::{SecretString, WorkerId},
};
use brender_server_local::{
    BlobStore, CloudParts, ComputeKey, ComputeRegistry, ServerError, Services, StateStore,
    build_router, is_cloud_mode, resolve_bind_addr, resolve_bind_addr_for,
};
use md5::{Digest as _, Md5};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::{net::TcpListener, sync::Mutex};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type GcsObjectMap = Arc<Mutex<BTreeMap<String, (Vec<u8>, String)>>>;

#[derive(Clone, Debug)]
pub(super) enum CommitFault {
    ConfirmSceneAndFailOnce { doc_suffix: String },
    AlwaysFailSceneCommit { doc_suffix: String },
    FailEndTickAlways,
}

#[derive(Clone, Default)]
pub(super) struct CloudMockState {
    pub(super) fs_docs: Arc<Mutex<BTreeMap<String, FsDocument>>>,
    next_tx: Arc<AtomicUsize>,
    pub(super) fs_begin_calls: Arc<AtomicUsize>,
    pub(super) fs_batch_get_calls: Arc<AtomicUsize>,
    pub(super) fs_query_calls: Arc<AtomicUsize>,
    pub(super) fs_commit_calls: Arc<AtomicUsize>,
    pub(super) fs_batch_get_fail_doc: Arc<Mutex<Option<String>>>,
    pub(super) gcs_objects: GcsObjectMap,
    pub(super) gcs_stat_barrier: Arc<Mutex<Option<Arc<tokio::sync::Barrier>>>>,
    pub(super) gcs_stat_fail_key: Arc<Mutex<Option<String>>>,
    next_gen: Arc<AtomicUsize>,
    pub(super) jwks_doc: Arc<Mutex<Value>>,
    jwks_fail: Arc<AtomicBool>,
    pub(super) bill_day: Arc<Mutex<String>>,
    pub(super) commit_fault: Arc<Mutex<Option<CommitFault>>>,
}

#[derive(Clone, Default)]
pub(super) struct MockCompute {
    pub(super) launched: Arc<Mutex<Vec<String>>>,
    pub(super) active: Arc<Mutex<Vec<Machine>>>,
    pub(super) shutting_down: Arc<Mutex<Vec<Machine>>>,
    pub(super) find_map: Arc<Mutex<BTreeMap<String, ComputeLookup>>>,
    pub(super) canceled: Arc<Mutex<Vec<String>>>,
    pub(super) list_barrier: Arc<Mutex<Option<Arc<tokio::sync::Barrier>>>>,
    pub(super) find_barrier: Arc<Mutex<Option<Arc<tokio::sync::Barrier>>>>,
    pub(super) list_error: Arc<Mutex<Option<ListError>>>,
}

impl Compute for MockCompute {
    fn forgets_after(&self) -> Option<Duration> {
        Some(Duration::from_mins(15))
    }

    fn launch<'a>(&'a self, request: &'a LaunchRequest) -> BoxFuture<'a, LaunchOutcome> {
        Box::pin(async move {
            let wid = request.worker_id.to_string();
            let exec_id = format!("i-{wid}");
            self.launched.lock().await.push(wid);
            LaunchOutcome::Accepted(exec_id)
        })
    }

    fn list_active(&self) -> BoxFuture<'_, Result<Listing, ListError>> {
        Box::pin(async move {
            let gate = self.list_barrier.lock().await.clone();
            if let Some(gate) = gate
                && tokio::time::timeout(Duration::from_secs(3), gate.wait())
                    .await
                    .is_err()
            {
                return Err(ListError::CouldNotLook(
                    "list_active barrier timeout".into(),
                ));
            }
            if let Some(err) = self.list_error.lock().await.clone() {
                return Err(err);
            }
            Ok(Listing {
                machines: self.active.lock().await.clone(),
                looked_at: UtcTime::now(),
                shutting_down: self.shutting_down.lock().await.clone(),
            })
        })
    }

    fn find<'a>(&'a self, worker_id: &'a WorkerId) -> BoxFuture<'a, ComputeLookup> {
        Box::pin(async move {
            let gate = self.find_barrier.lock().await.clone();
            if let Some(gate) = gate
                && tokio::time::timeout(Duration::from_secs(3), gate.wait())
                    .await
                    .is_err()
            {
                return ComputeLookup::CouldNotLook {
                    reason: "find barrier timeout".into(),
                    saw_a_machine: false,
                };
            }
            if let Some(found) = self.find_map.lock().await.get(worker_id.as_ref()).cloned() {
                return found;
            }
            ComputeLookup::NotThere {
                looked_at: UtcTime::now(),
            }
        })
    }

    fn cancel<'a>(&'a self, execution_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.canceled.lock().await.push(execution_id.to_owned());
        })
    }
}

pub(super) async fn serve(app: Router) -> TestResult<String> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(format!("http://{addr}"))
}

pub(super) fn mock_cloud_router(state: CloudMockState) -> Router {
    let fs_root = format!("/v1/{}/demo-gcp/databases/demo-state/documents", "projects");
    let bq_route = format!("/bigquery/v2/{}/demo-gcp/queries", "projects");
    Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/email",
            get(|| async { "api@example.test" }),
        )
        .route(&format!("{fs_root}:beginTransaction"), post(fs_begin))
        .route(&format!("{fs_root}:batchGet"), post(fs_batch_get))
        .route(&format!("{fs_root}:commit"), post(fs_commit))
        .route(
            &format!("{fs_root}:rollback"),
            post(|| async { Json(json!({})) }),
        )
        .route(&format!("{fs_root}:runQuery"), post(fs_run_query))
        .route("/storage/v1/b/demo-bucket/o", get(gcs_list_objects))
        .route(
            "/storage/v1/b/demo-bucket/o/{*name}",
            get(gcs_get_object).delete(gcs_delete_object),
        )
        .route(
            "/upload/storage/v1/b/demo-bucket/o",
            post(gcs_upload_object),
        )
        .route("/certs", get(handle_jwks))
        .route(&bq_route, post(handle_bq_query))
        .with_state(state)
}

async fn fs_begin(State(st): State<CloudMockState>) -> Json<Value> {
    st.fs_begin_calls.fetch_add(1, AtomicOrdering::SeqCst);
    let n = st.next_tx.fetch_add(1, AtomicOrdering::SeqCst) + 1;
    Json(json!({"transaction": format!("tx-{n}")}))
}

async fn fs_batch_get(
    State(st): State<CloudMockState>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    st.fs_batch_get_calls.fetch_add(1, AtomicOrdering::SeqCst);
    let names: Vec<String> = body
        .get("documents")
        .and_then(Value::as_array)
        .map_or_default(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        });
    if let Some(ref fail_suffix) = *st.fs_batch_get_fail_doc.lock().await
        && names.iter().any(|n| n.ends_with(fail_suffix.as_str()))
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"status": "UNAVAILABLE"}})),
        );
    }
    let docs = st.fs_docs.lock().await;
    let entries = names
        .into_iter()
        .map(|name| match docs.get(&name) {
            Some(doc) => json!({"found": doc}),
            None => json!({"missing": name}),
        })
        .collect();
    (StatusCode::OK, Json(Value::Array(entries)))
}

fn apply_commit_fault(doc: FsDocument, fault: &mut Option<CommitFault>) -> (FsDocument, bool) {
    match fault.as_ref() {
        Some(CommitFault::ConfirmSceneAndFailOnce { doc_suffix })
            if doc.name.ends_with(doc_suffix.as_str()) =>
        {
            if let Ok(mut scene) = decode_body::<Scene>(&doc)
                && scene.state == SceneState::Uploading
            {
                scene.state = SceneState::Ready;
                scene.object = Some(StoredObject {
                    key: scene.upload_key.clone(),
                    size: scene.size,
                    md5: scene.md5.clone(),
                    generation: "1".into(),
                });
                if let Ok(row) = row_of(&scene.into())
                    && let Ok(fields) = encode_row(row)
                {
                    *fault = None;
                    return (
                        FsDocument {
                            name: doc.name,
                            fields,
                        },
                        true,
                    );
                }
            }
            (doc, false)
        }
        Some(CommitFault::AlwaysFailSceneCommit { doc_suffix })
            if doc.name.ends_with(doc_suffix.as_str()) =>
        {
            (doc, true)
        }
        Some(CommitFault::FailEndTickAlways)
            if doc.name.ends_with("TickTurn:only")
                && decode_body::<brender_core::models::TickTurn>(&doc)
                    .is_ok_and(|turn| turn.tick_id.is_none()) =>
        {
            (doc, true)
        }
        _ => (doc, false),
    }
}

async fn fs_commit(
    State(st): State<CloudMockState>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    st.fs_commit_calls.fetch_add(1, AtomicOrdering::SeqCst);
    let mut docs = st.fs_docs.lock().await;
    let mut fault = st.commit_fault.lock().await;
    let mut should_fail = false;
    let mut staged = Vec::new();
    if let Some(writes) = body.get("writes").and_then(Value::as_array) {
        for write in writes {
            if let Some(update) = write.get("update")
                && let Ok(doc) = serde_json::from_value::<FsDocument>(update.clone())
            {
                let (next_doc, tripped) = apply_commit_fault(doc, &mut fault);
                should_fail |= tripped;
                staged.push(next_doc);
            }
        }
    }
    let skip_persist = should_fail && matches!(*fault, Some(CommitFault::FailEndTickAlways));
    if !skip_persist {
        for next_doc in staged {
            docs.insert(next_doc.name.clone(), next_doc);
        }
    }
    if should_fail {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"status": "UNAVAILABLE"}})),
        );
    }
    (StatusCode::OK, Json(json!({"writeResults": []})))
}

async fn fs_run_query(State(st): State<CloudMockState>, Json(body): Json<Value>) -> Json<Value> {
    st.fs_query_calls.fetch_add(1, AtomicOrdering::SeqCst);
    let Some(sq) = body.get("structuredQuery") else {
        return Json(json!([]));
    };
    let docs = st.fs_docs.lock().await;
    let mut matched: Vec<FsDocument> = docs
        .values()
        .filter(|doc| matches_filter(doc, sq.get("where")))
        .cloned()
        .collect();
    sort_fs_docs(&mut matched, sq.get("orderBy"));
    if let Some(limit) = sq.get("limit").and_then(Value::as_u64)
        && let Ok(lim) = usize::try_from(limit)
    {
        matched.truncate(lim);
    }
    if matched.is_empty() {
        return Json(json!([{"readTime": "2026-12-31T00:00:00Z"}]));
    }
    Json(Value::Array(
        matched
            .into_iter()
            .map(|doc| json!({"document": doc}))
            .collect(),
    ))
}

fn matches_filter(doc: &FsDocument, filter: Option<&Value>) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    if let Some(comp) = filter.get("compositeFilter")
        && let Some(sub) = comp.get("filters").and_then(Value::as_array)
    {
        return sub.iter().all(|f| matches_filter(doc, Some(f)));
    }
    let Some(ff) = filter.get("fieldFilter") else {
        return true;
    };
    let field = ff
        .get("field")
        .and_then(|f| f.get("fieldPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let op = ff.get("op").and_then(Value::as_str).unwrap_or("");
    let Some(rhs) = ff.get("value") else {
        return false;
    };
    if field == "__name__" {
        let target = rhs
            .get("referenceValue")
            .and_then(Value::as_str)
            .unwrap_or("");
        return cmp_str(&doc.name, target, op);
    }
    let Some(lhs) = doc.fields.get(field) else {
        return false;
    };
    if let (Some(a), Some(b)) = (
        lhs.get("stringValue").and_then(Value::as_str),
        rhs.get("stringValue").and_then(Value::as_str),
    ) {
        return cmp_str(a, b, op);
    }
    if let (Some(a), Some(b)) = (
        lhs.get("booleanValue").and_then(Value::as_bool),
        rhs.get("booleanValue").and_then(Value::as_bool),
    ) {
        return op == "EQUAL" && a == b;
    }
    let to_i = |v: &Value| {
        v.get("integerValue").and_then(|n| {
            n.as_i64()
                .or_else(|| n.as_str().and_then(|s| s.parse().ok()))
        })
    };
    if let (Some(a), Some(b)) = (to_i(lhs), to_i(rhs)) {
        return match op {
            "EQUAL" => a == b,
            "GREATER_THAN" => a > b,
            "GREATER_THAN_OR_EQUAL" => a >= b,
            "LESS_THAN" => a < b,
            "LESS_THAN_OR_EQUAL" => a <= b,
            _ => false,
        };
    }
    false
}

fn cmp_str(lhs: &str, rhs: &str, op: &str) -> bool {
    match op {
        "EQUAL" => lhs == rhs,
        "GREATER_THAN" => lhs > rhs,
        "GREATER_THAN_OR_EQUAL" => lhs >= rhs,
        "LESS_THAN" => lhs < rhs,
        "LESS_THAN_OR_EQUAL" => lhs <= rhs,
        _ => false,
    }
}

fn sort_fs_docs(docs: &mut [FsDocument], order_by: Option<&Value>) {
    let Some(specs) = order_by.and_then(Value::as_array) else {
        docs.sort_by(|a, b| a.name.cmp(&b.name));
        return;
    };
    docs.sort_by(|a, b| {
        for spec in specs {
            let field = spec
                .get("field")
                .and_then(|f| f.get("fieldPath"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let desc = spec.get("direction").and_then(Value::as_str) == Some("DESCENDING");
            let ord = match (field_i64(a, field), field_i64(b, field)) {
                (Some(ai), Some(bi)) => ai.cmp(&bi),
                _ => field_str(a, field)
                    .unwrap_or("")
                    .cmp(field_str(b, field).unwrap_or("")),
            };
            if ord != Ordering::Equal {
                return if desc { ord.reverse() } else { ord };
            }
        }
        a.name.cmp(&b.name)
    });
}

async fn gcs_list_objects(
    State(st): State<CloudMockState>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Json<Value> {
    let prefix = q.get("prefix").map_or("", String::as_str);
    let objs = st.gcs_objects.lock().await;
    let items: Vec<Value> = objs
        .iter()
        .filter(|(k, _)| k.starts_with(prefix))
        .map(|(k, (_, gen_val))| {
            json!({
                "name": k,
                "generation": gen_val,
                "updated": UtcTime::now().to_string(),
            })
        })
        .collect();
    Json(json!({"items": items}))
}

async fn gcs_get_object(
    State(st): State<CloudMockState>,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> (StatusCode, Bytes) {
    if q.get("alt").map(String::as_str) != Some("media") {
        if st.gcs_stat_fail_key.lock().await.as_deref() == Some(name.as_str()) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Bytes::from_static(b"err"),
            );
        }
        let gate = st.gcs_stat_barrier.lock().await.clone();
        if let Some(gate) = gate
            && tokio::time::timeout(Duration::from_secs(3), gate.wait())
                .await
                .is_err()
        {
            return (StatusCode::GATEWAY_TIMEOUT, Bytes::from_static(b"seq"));
        }
    }
    let objs = st.gcs_objects.lock().await;
    let Some((data, gen_val)) = objs.get(&name) else {
        let msg = format!("No such object: demo-bucket/{name}");
        return (StatusCode::NOT_FOUND, Bytes::from(msg));
    };
    if q.get("alt").map(String::as_str) == Some("media") {
        return (StatusCode::OK, Bytes::from(data.clone()));
    }
    let md5_b64 = STANDARD.encode(Md5::digest(data));
    let meta = json!({
        "name": name,
        "size": data.len().to_string(),
        "md5Hash": md5_b64,
        "generation": gen_val,
    });
    (
        StatusCode::OK,
        Bytes::from(serde_json::to_vec(&meta).unwrap_or_default()),
    )
}

async fn gcs_upload_object(
    State(st): State<CloudMockState>,
    Query(q): Query<BTreeMap<String, String>>,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let name = q.get("name").cloned().unwrap_or_default();
    let gen_val = (st.next_gen.fetch_add(1, AtomicOrdering::SeqCst) + 1).to_string();
    let md5_b64 = STANDARD.encode(Md5::digest(&body));
    let size = body.len().to_string();
    let mut objs = st.gcs_objects.lock().await;
    if q.get("ifGenerationMatch").map(String::as_str) == Some("0") && objs.contains_key(&name) {
        return (StatusCode::PRECONDITION_FAILED, Json(json!({})));
    }
    objs.insert(name.clone(), (body.to_vec(), gen_val.clone()));
    (
        StatusCode::OK,
        Json(json!({
            "name": name,
            "size": size,
            "md5Hash": md5_b64,
            "generation": gen_val,
        })),
    )
}

async fn gcs_delete_object(
    State(st): State<CloudMockState>,
    AxumPath(name): AxumPath<String>,
) -> StatusCode {
    if st.gcs_objects.lock().await.remove(&name).is_some() {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

async fn handle_jwks(State(st): State<CloudMockState>) -> (StatusCode, Json<Value>) {
    if st.jwks_fail.load(AtomicOrdering::SeqCst) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
    }
    (StatusCode::OK, Json(st.jwks_doc.lock().await.clone()))
}

async fn handle_bq_query(State(st): State<CloudMockState>) -> Json<Value> {
    let day = st.bill_day.lock().await.clone();
    let usage = format!("{day}T18:00:00Z");
    let export = format!("{day}T20:00:00Z");
    Json(json!({
        "jobComplete": true,
        "schema": {
            "fields": [
                {"name": "service", "type": "RECORD", "fields": [{"name": "description", "type": "STRING"}]},
                {"name": "sku", "type": "RECORD", "fields": [{"name": "description", "type": "STRING"}]},
                {"name": "usage_start_time", "type": "TIMESTAMP"},
                {"name": "export_time", "type": "TIMESTAMP"},
                {"name": "currency", "type": "STRING"},
                {"name": "currency_conversion_rate", "type": "FLOAT"},
                {"name": "cost", "type": "FLOAT"},
                {"name": "cost_at_list", "type": "FLOAT"},
                {"name": "cost_type", "type": "STRING"},
                {"name": "resource", "type": "RECORD", "fields": [{"name": "name", "type": "STRING"}]},
                {"name": "labels", "type": "RECORD", "mode": "REPEATED", "fields": [{"name": "key", "type": "STRING"}, {"name": "value", "type": "STRING"}]},
                {"name": "credits", "type": "RECORD", "mode": "REPEATED", "fields": [{"name": "amount", "type": "FLOAT"}]}
            ]
        },
        "rows": [{
            "f": [
                {"v": {"f": [{"v": "Cloud Run"}]}},
                {"v": {"f": [{"v": "NVIDIA L4 GPU time"}]}},
                {"v": usage},
                {"v": export},
                {"v": "USD"},
                {"v": "1"},
                {"v": "1.25"},
                {"v": "1.50"},
                {"v": "regular"},
                {"v": null},
                {"v": [
                    {"v": {"f": [{"v": DEPLOYMENT_LABEL}, {"v": "demo"}]}},
                    {"v": {"f": [{"v": POOL_LABEL}, {"v": "l4"}]}}
                ]},
                {"v": [{"v": {"f": [{"v": "-0.25"}]}}]}
            ]
        }]
    }))
}

pub(super) fn rsa_jwks_and_key() -> TestResult<(KeyPair, Value)> {
    let key = KeyPair::generate(KeySize::Rsa2048)?;
    let (n, e) = extract_rsa_components(key.public_key().as_ref())?;
    let jwks = json!({
        "keys": [{
            "kty": "RSA",
            "kid": "k1",
            "use": "sig",
            "alg": "RS256",
            "n": URL_SAFE_NO_PAD.encode(n),
            "e": URL_SAFE_NO_PAD.encode(e),
        }]
    });
    Ok((key, jwks))
}

fn extract_rsa_components(der: &[u8]) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    let (_, seq, _) = read_tlv(der)?;
    let (_, n, rest) = read_tlv(seq)?;
    let (_, e, _) = read_tlv(rest)?;
    Ok((
        n.strip_prefix(&[0]).unwrap_or(n).to_vec(),
        e.strip_prefix(&[0]).unwrap_or(e).to_vec(),
    ))
}

fn read_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8]), &'static str> {
    let &tag = input.first().ok_or("empty")?;
    let &lb = input.get(1).ok_or("len")?;
    let (len, off) = if lb < 0x80 {
        (usize::from(lb), 2)
    } else {
        let count = usize::from(lb & 0x7f);
        let mut val = 0usize;
        for &b in input.get(2..2 + count).ok_or("slice")? {
            val = (val << 8) | usize::from(b);
        }
        (val, 2 + count)
    };
    Ok((
        tag,
        input.get(off..off + len).ok_or("body")?,
        input.get(off + len..).unwrap_or(&[]),
    ))
}

pub(super) fn sign_oidc_jwt(key: &KeyPair, email: &str, aud: &str) -> TestResult<String> {
    let now = UtcTime::now().as_second();
    let header = json!({"alg": "RS256", "typ": "JWT", "kid": "k1"});
    let claims = json!({
        "iss": "https://accounts.google.com",
        "aud": aud,
        "iat": now - 10,
        "exp": now + 600,
        "email": email,
        "email_verified": true,
    });
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?),
    );
    let mut sig = vec![0u8; key.public_modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        input.as_bytes(),
        &mut sig,
    )?;
    Ok(format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

pub(super) fn cloud_env_settings(
    admin_key_id: &str,
    admin_secret: &str,
) -> TestResult<Arc<Settings>> {
    let env = BTreeMap::from([
        ("BRENDER_SERVER_DEPLOYMENT_NAME", "demo".to_owned()),
        (
            "BRENDER_SERVER_PUBLIC_URL",
            "https://api.example.test".to_owned(),
        ),
        ("BRENDER_SERVER_STATE_BACKEND", "firestore".to_owned()),
        ("BRENDER_SERVER_BLOB_BACKEND", "gcs".to_owned()),
        ("BRENDER_SERVER_GCP_PROJECT", "demo-gcp".to_owned()),
        ("BRENDER_SERVER_FIRESTORE_DATABASE", "demo-state".to_owned()),
        ("BRENDER_SERVER_BUCKET", "demo-bucket".to_owned()),
        (
            "BRENDER_SERVER_WORKER_SERVICE_ACCOUNT",
            "worker@example.test".to_owned(),
        ),
        (
            "BRENDER_SERVER_TICK_SERVICE_ACCOUNT",
            "tick@example.test".to_owned(),
        ),
        ("BRENDER_SERVER_FIRST_ADMIN_KEY_ID", admin_key_id.to_owned()),
        (
            "BRENDER_SERVER_FIRST_ADMIN_KEY_HASH",
            hash_secret(admin_secret),
        ),
        ("BRENDER_SERVER_BILLING_EXPORT_PROJECT", "demo-gcp".to_owned()),
        ("BRENDER_SERVER_BILLING_EXPORT_DATASET", "billing".to_owned()),
        ("BRENDER_SERVER_BILLING_EXPORT_TABLE", "view".to_owned()),
        (
            "BRENDER_SERVER_AWS_ROLE_ARN",
            "arn:aws:iam::123456789012:role/demo-api".to_owned(),
        ),
        (
            "BRENDER_SERVER_AWS_SUBNETS",
            r#"{"us-east-1":["subnet-aaaa1111"]}"#.to_owned(),
        ),
        (
            "BRENDER_SERVER_AWS_SECURITY_GROUP",
            r#"{"us-east-1":"sg-cccc3333"}"#.to_owned(),
        ),
        ("BRENDER_SERVER_AWS_VCPUS", r#"{"us-east-1":8}"#.to_owned()),
        (
            "BRENDER_SERVER_POOLS",
            r#"[
                {"pool_id":"l4","backend":"cloudrun","region":"us-central1","gpu":"nvidia-l4","cpu":4,"memory_gib":16,"max_workers":2,"enabled":true},
                {"pool_id":"g5","backend":"ec2","region":"us-east-1","gpu":"nvidia-a10g","cpu":4,"memory_gib":16,"max_workers":2,"enabled":true,"machine_type":"g5.xlarge","usd_per_hour":"1.0614"}
            ]"#
            .to_owned(),
        ),
    ]);
    Ok(Arc::new(Settings::from_env_map(&env)?))
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

async fn setup_cloud_app(
    settings: Arc<Settings>,
    mock_base: &str,
    ec2_mock: Arc<MockCompute>,
) -> TestResult<(String, Services)> {
    let auth = GoogleAuth::metadata_with_endpoints(mock_base, mock_base)?;
    let fs = FirestoreState::with_api_base(
        Arc::clone(&settings),
        auth.clone(),
        &format!("{mock_base}/v1"),
    )?;
    let gcs = GcsBlobs::with_endpoints(
        &settings,
        auth.clone(),
        &GcsEndpoints {
            api_base: format!("{mock_base}/storage/v1"),
            upload_base: format!("{mock_base}/upload/storage/v1"),
            sign_origin: mock_base.to_owned(),
        },
    )?;
    let bq = BigQueryBilling::with_api_base(&settings, auth, &format!("{mock_base}/bigquery/v2"))?;
    let oidc = GoogleOidcVerifier::with_certs_url(&format!("{mock_base}/certs"))?;
    let mut compute = ComputeRegistry::default();
    compute.insert(
        ComputeKey::CloudRun("us-central1".into()),
        Arc::new(MockCompute::default()),
    );
    compute.insert(ComputeKey::Ec2("us-east-1".into()), ec2_mock);
    let state = StateStore::Firestore(Arc::new(fs));
    state.ensure_deployment_async(UtcTime::now()).await?;
    let services = Services::from_parts(CloudParts {
        settings,
        state,
        blobs: BlobStore::Gcs(Arc::new(gcs)),
        compute,
        billing: Some(Arc::new(bq)),
        identity: Some(Arc::new(oidc)),
        run_local_ticker: false,
    });
    let app_url = serve(build_router(services.clone())).await?;
    Ok((app_url, services))
}

pub(super) fn test_http_client() -> TestResult<reqwest::Client> {
    let tls = rustls::ClientConfig::builder_with_provider(
        rustls::crypto::aws_lc_rs::default_provider().into(),
    )
    .with_safe_default_protocol_versions()?
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    Ok(reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .no_proxy()
        .build()?)
}

#[tokio::test]
async fn cloud_server_e2e_tick_oidc_ec2_vcpus_gcs_chunks_and_actual_bill() -> TestResult {
    let (rsa, jwks) = rsa_jwks_and_key()?;
    let today = jiff::tz::TimeZoneDatabase::bundled()
        .get("America/Los_Angeles")?
        .to_datetime(UtcTime::now())
        .date()
        .to_string();
    let mock_state = CloudMockState {
        jwks_doc: Arc::new(Mutex::new(jwks)),
        bill_day: Arc::new(Mutex::new(today.clone())),
        ..Default::default()
    };
    let mock_base = serve(mock_cloud_router(mock_state.clone())).await?;
    let admin_id = "abcdefgh2345";
    let admin_secret = "a".repeat(64);
    let admin_token = token_text(
        TokenKind::ApiKey,
        admin_id,
        &SecretString::new(admin_secret.clone()),
    );
    let settings = cloud_env_settings(admin_id, &admin_secret)?;
    let ec2_mock = Arc::new(MockCompute::default());
    let (app_url, services) = setup_cloud_app(settings, &mock_base, Arc::clone(&ec2_mock)).await?;
    let client = test_http_client()?;

    let proj_token =
        bootstrap_project_and_gcs_scene(&client, &app_url, admin_token.expose()).await?;
    verify_tick_oidc_and_ec2_launch(&client, &app_url, &rsa, &ec2_mock, &services).await?;
    verify_bill_and_actual_report(
        &client,
        &app_url,
        &rsa,
        admin_token.expose(),
        &proj_token,
        &today,
    )
    .await?;
    verify_oidc_unavailable_503(&client, &mock_state, &services, &rsa).await
}

async fn bootstrap_project_and_gcs_scene(
    client: &reqwest::Client,
    app_url: &str,
    admin_tok: &str,
) -> TestResult<String> {
    let status = client
        .get(format!("{app_url}/v1/admin/status"))
        .bearer_auth(admin_tok)
        .send()
        .await?;
    assert_eq!(status.status(), StatusCode::OK);
    let blob_404 = client.get(format!("{app_url}/blobs/test")).send().await?;
    assert_eq!(blob_404.status(), StatusCode::NOT_FOUND);

    let proj = client
        .post(format!("{app_url}/v1/admin/projects"))
        .bearer_auth(admin_tok)
        .json(&json!({"project_id": "demo", "name": "Demo"}))
        .send()
        .await?;
    assert_eq!(proj.status(), StatusCode::OK);
    let key_resp: Value = client
        .post(format!("{app_url}/v1/admin/keys"))
        .bearer_auth(admin_tok)
        .json(&json!({"project_id": "demo", "scopes": ["render", "session"]}))
        .send()
        .await?
        .json()
        .await?;
    let proj_tok = key_resp
        .get("key")
        .and_then(Value::as_str)
        .ok_or("missing key")?
        .to_owned();
    let digest = format!("sha256:{}", "a".repeat(64));
    for pool in ["l4", "g5"] {
        pin_pool_image(client, app_url, admin_tok, pool, &digest).await?;
    }
    let scene_bytes = b"BLENDER-v405-cloud-gcs-chunked-scene";
    let sha = hex_sha256(scene_bytes);
    upload_chunked_scene_and_submit(client, app_url, &proj_tok, scene_bytes, &sha).await?;
    Ok(proj_tok)
}

async fn pin_pool_image(
    client: &reqwest::Client,
    app_url: &str,
    admin_tok: &str,
    pool: &str,
    digest: &str,
) -> TestResult {
    let deploy_id = format!("dep-{pool}");
    let r1 = client
        .post(format!("{app_url}/v1/admin/pools/{pool}/images"))
        .bearer_auth(admin_tok)
        .json(&json!({"deploy_id": deploy_id, "digest": digest, "worker_protocol": 4, "blender_version": "5.3.1"}))
        .send()
        .await?;
    assert_eq!(r1.status(), StatusCode::OK);
    let r2 = client
        .post(format!("{app_url}/v1/admin/pools/{pool}/images/1/ready"))
        .bearer_auth(admin_tok)
        .json(&json!({"deploy_id": deploy_id}))
        .send()
        .await?;
    assert_eq!(r2.status(), StatusCode::OK);
    let r3 = client
        .post(format!("{app_url}/v1/admin/pools/{pool}/images/1/default"))
        .bearer_auth(admin_tok)
        .json(&json!({"deploy_id": deploy_id}))
        .send()
        .await?;
    assert_eq!(r3.status(), StatusCode::OK);
    Ok(())
}

async fn upload_chunked_scene_and_submit(
    client: &reqwest::Client,
    app_url: &str,
    proj_tok: &str,
    scene_bytes: &[u8],
    sha: &str,
) -> TestResult {
    let plan: Value = client
        .post(format!("{app_url}/v1/scenes/chunks/plan"))
        .bearer_auth(proj_tok)
        .json(&json!({"sha256": sha, "size": scene_bytes.len(), "chunks": [{"sha256": sha, "size": scene_bytes.len()}]}))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        plan.get("missing").and_then(Value::as_array).map(Vec::len),
        Some(1)
    );
    let up = client
        .put(format!("{app_url}/v1/scenes/chunks/{sha}"))
        .bearer_auth(proj_tok)
        .body(scene_bytes.to_vec())
        .send()
        .await?;
    assert_eq!(up.status(), StatusCode::NO_CONTENT);
    let commit: Value = client
        .post(format!("{app_url}/v1/scenes/chunks/commit"))
        .bearer_auth(proj_tok)
        .json(&json!({"sha256": sha, "size": scene_bytes.len(), "chunks": [sha]}))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(commit.get("state").and_then(Value::as_str), Some("ready"));
    let job = client
        .post(format!("{app_url}/v1/jobs"))
        .bearer_auth(proj_tok)
        .header("Idempotency-Key", "cloud-job-1")
        .json(&json!({"scene_sha256": sha, "frames": [1], "pool": "g5"}))
        .send()
        .await?;
    assert_eq!(job.status(), StatusCode::CREATED);
    Ok(())
}

async fn verify_tick_oidc_and_ec2_launch(
    client: &reqwest::Client,
    app_url: &str,
    rsa: &KeyPair,
    ec2_mock: &Arc<MockCompute>,
    services: &Services,
) -> TestResult {
    let no_auth = client
        .post(format!("{app_url}/internal/tick"))
        .send()
        .await?;
    assert_eq!(no_auth.status(), StatusCode::UNAUTHORIZED);
    let bad_jwt = client
        .post(format!("{app_url}/internal/tick"))
        .bearer_auth("not.a.jwt")
        .send()
        .await?;
    assert_eq!(bad_jwt.status(), StatusCode::UNAUTHORIZED);
    let wrong_email = sign_oidc_jwt(rsa, "other@example.test", "https://api.example.test")?;
    let forbidden = client
        .post(format!("{app_url}/internal/tick"))
        .bearer_auth(&wrong_email)
        .send()
        .await?;
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    let tick_jwt = sign_oidc_jwt(rsa, "tick@example.test", "https://api.example.test")?;
    let ok_tick = client
        .post(format!("{app_url}/internal/tick"))
        .bearer_auth(&tick_jwt)
        .send()
        .await?;
    assert_eq!(ok_tick.status(), StatusCode::OK);
    assert_eq!(ec2_mock.launched.lock().await.len(), 1);

    let now = UtcTime::now();
    let shutting_down_machine = Machine::new(MachineFields {
        execution_id: "i-stopping-1".into(),
        worker_id: None,
        pool_id: "g5".into(),
        state: MachineState::Ended,
        created_at: now,
        started_at: Some(now),
        ended_at: Some(now),
        provider_times: ProviderTimes::new(),
    })?;
    ec2_mock
        .shutting_down
        .lock()
        .await
        .push(shutting_down_machine);
    let tick2 = client
        .post(format!("{app_url}/internal/tick"))
        .bearer_auth(&tick_jwt)
        .send()
        .await?;
    assert_eq!(tick2.status(), StatusCode::OK);
    let pools = services.blocking(|svc| svc.state.read_pools()).await?;
    let g5 = pools
        .iter()
        .find(|p| p.pool_id == "g5")
        .ok_or("missing g5 pool")?;
    assert_eq!(g5.shutting_down_vcpus, 4);
    Ok(())
}

async fn verify_bill_and_actual_report(
    client: &reqwest::Client,
    app_url: &str,
    rsa: &KeyPair,
    admin_tok: &str,
    proj_tok: &str,
    today: &str,
) -> TestResult {
    let no_auth = client
        .post(format!("{app_url}/internal/bill"))
        .send()
        .await?;
    assert_eq!(no_auth.status(), StatusCode::UNAUTHORIZED);
    let tick_jwt = sign_oidc_jwt(rsa, "tick@example.test", "https://api.example.test")?;
    let bill_resp = client
        .post(format!("{app_url}/internal/bill"))
        .bearer_auth(&tick_jwt)
        .send()
        .await?;
    assert_eq!(bill_resp.status(), StatusCode::NO_CONTENT);

    let proj_forbidden = client
        .get(format!(
            "{app_url}/v1/spend/actual?first_day={today}&last_day={today}"
        ))
        .bearer_auth(proj_tok)
        .send()
        .await?;
    assert_eq!(proj_forbidden.status(), StatusCode::FORBIDDEN);

    let actual: ActualReport = client
        .get(format!(
            "{app_url}/v1/spend/actual?first_day={today}&last_day={today}"
        ))
        .bearer_auth(admin_tok)
        .send()
        .await?
        .json()
        .await?;
    assert!(actual.available);
    assert_eq!(actual.not_read, vec!["g5".to_owned()]);
    assert_eq!(actual.rows.len(), 1);
    assert_eq!(
        actual.rows.first().and_then(|r| r.bill_nano_usd),
        Some(1_500_000_000)
    );
    Ok(())
}

async fn verify_oidc_unavailable_503(
    client: &reqwest::Client,
    mock_state: &CloudMockState,
    services: &Services,
    rsa: &KeyPair,
) -> TestResult {
    mock_state.jwks_fail.store(true, AtomicOrdering::SeqCst);
    let uncached_base = serve(mock_cloud_router(mock_state.clone())).await?;
    let failing_oidc = GoogleOidcVerifier::with_certs_url(&format!("{uncached_base}/certs"))?;
    let mut svc2 = services.clone();
    svc2.identity = Some(Arc::new(failing_oidc));
    let app2 = serve(build_router(svc2)).await?;
    let tick_jwt = sign_oidc_jwt(rsa, "tick@example.test", "https://api.example.test")?;
    let resp = client
        .post(format!("{app2}/internal/tick"))
        .bearer_auth(&tick_jwt)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    Ok(())
}

#[test]
fn cloud_bind_addr_contract_and_local_loopback_guard() -> TestResult {
    let cloud = cloud_env_settings("abcdefgh2345", "sec")?;
    assert!(is_cloud_mode(&cloud, None));
    assert_eq!(
        resolve_bind_addr_for(&cloud, None, None)?,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8080)
    );
    assert_eq!(
        resolve_bind_addr_for(&cloud, None, Some("9090"))?,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9090)
    );

    let local_http = Settings::from_toml(
        "public_url = \"http://127.0.0.1:8680\"\nstate_backend = \"sqlite\"\nblob_backend = \"localfs\"\nsqlite_path = \"/tmp/s.db\"\nblob_folder = \"/tmp/b\"\n\n[[pools]]\npool_id = \"mac-1\"\nbackend = \"metal\"\nregion = \"local\"\ngpu = \"metal\"\ncpu = 8\nmemory_gib = 16\nmax_workers = 1\nenabled = true\n",
    )?;
    assert!(!is_cloud_mode(&local_http, Some("9090")));
    assert_eq!(
        resolve_bind_addr_for(&local_http, None, Some("9090"))?,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8680)
    );
    assert!(matches!(
        resolve_bind_addr(&local_http, Some("0.0.0.0:8680")),
        Err(ServerError::Config(msg)) if msg.contains("loopback")
    ));
    assert!(matches!(
        resolve_bind_addr_for(&local_http, Some("0.0.0.0:8680"), Some("9090")),
        Err(ServerError::Config(msg)) if msg.contains("loopback")
    ));
    Ok(())
}
