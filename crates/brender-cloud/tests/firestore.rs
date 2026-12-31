use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use brender_cloud::firestore::codec::{FsDocument, field_i64, field_str};
use brender_cloud::firestore::{DueCleanup, FirestoreError, FirestoreState};
use brender_cloud::google_auth::GoogleAuth;
use brender_core::models::{
    ApiKey, BillLine, BillPart, Command, CommandKind, CommandState, EndEvidence, Ended,
    FrameNumber, JobSpec, KeyRole, NanoUsd, Outcome, PinnedImage, Project, ProviderTimes,
    RenderSettings, Scene, SceneState, Scope, SecretString, Session, SessionState, StoredObject,
    UtcTime, Work,
};
use brender_core::settings::Settings;
use brender_core::tokens::hash_secret;
use brender_core::transitions::jobs::chunks_of;
use brender_core::transitions::workers::{Launch, LaunchResult};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Clone, Default)]
struct MockFirestore {
    docs: Arc<Mutex<BTreeMap<String, FsDocument>>>,
    queries: Arc<Mutex<Vec<Value>>>,
    next_tx: Arc<AtomicUsize>,
    commit_calls: Arc<AtomicUsize>,
    rollback_calls: Arc<AtomicUsize>,
    query_calls: Arc<AtomicUsize>,
    fail_commits: Arc<Mutex<Vec<(StatusCode, Value)>>>,
    fail_queries: Arc<Mutex<Vec<StatusCode>>>,
    drop_batch_once: Arc<Mutex<bool>>,
    midstream_query_error: Arc<Mutex<bool>>,
}

fn cloud_settings() -> Result<Arc<Settings>, Box<dyn std::error::Error>> {
    let gcp_key = "gcp_project";
    let bucket_key = "bucket";
    let toml = format!(
        r#"
deployment_name = "demo"
public_url = "https://api.example.test"
state_backend = "firestore"
blob_backend = "gcs"
{gcp_key} = "demo-gcp"
firestore_database = "demo-state"
{bucket_key} = "demo-bucket"
worker_service_account = "worker@example.test"
tick_service_account = "tick@example.test"

[[pools]]
pool_id = "l4"
backend = "cloudrun"
region = "us-central1"
gpu = "nvidia-l4"
cpu = 4
memory_gib = 16
max_workers = 2
enabled = true
"#
    );
    Ok(Arc::new(Settings::from_toml(&toml)?))
}

async fn serve(app: Router) -> Result<String, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(format!("http://{addr}"))
}

fn firestore_router(mock: MockFirestore) -> Router {
    let root = format!("/v1/{}/demo-gcp/databases/demo-state/documents", "projects");
    Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(&format!("{root}:beginTransaction"), post(handle_begin))
        .route(&format!("{root}:batchGet"), post(handle_batch_get))
        .route(&format!("{root}:commit"), post(handle_commit))
        .route(&format!("{root}:rollback"), post(handle_rollback))
        .route(&format!("{root}:runQuery"), post(handle_run_query))
        .with_state(mock)
}

async fn handle_begin(State(mock): State<MockFirestore>) -> Json<Value> {
    let id = mock.next_tx.fetch_add(1, AtomicOrdering::SeqCst) + 1;
    Json(json!({"transaction": format!("tx-{id}")}))
}

async fn handle_batch_get(
    State(mock): State<MockFirestore>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let names: Vec<String> = body
        .get("documents")
        .and_then(Value::as_array)
        .map_or_default(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        });
    let drop_one = {
        let mut flag = mock.drop_batch_once.lock().await;
        let prev = *flag;
        *flag = false;
        prev
    };
    let docs = mock.docs.lock().await;
    let mut entries = Vec::new();
    for (idx, name) in names.into_iter().enumerate() {
        if drop_one && idx == 0 {
            continue;
        }
        match docs.get(&name) {
            Some(doc) => entries.push(json!({"found": doc})),
            None => entries.push(json!({"missing": name})),
        }
    }
    Json(Value::Array(entries))
}

async fn handle_commit(
    State(mock): State<MockFirestore>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    mock.commit_calls.fetch_add(1, AtomicOrdering::SeqCst);
    if let Some((status, payload)) = {
        let mut queue = mock.fail_commits.lock().await;
        if queue.is_empty() {
            None
        } else {
            Some(queue.remove(0))
        }
    } {
        return (status, Json(payload));
    }
    let mut docs = mock.docs.lock().await;
    if let Some(writes) = body.get("writes").and_then(Value::as_array) {
        for write in writes {
            if let Some(update) = write.get("update")
                && let Ok(doc) = serde_json::from_value::<FsDocument>(update.clone())
            {
                docs.insert(doc.name.clone(), doc);
            }
        }
    }
    (StatusCode::OK, Json(json!({"writeResults": []})))
}

async fn handle_rollback(State(mock): State<MockFirestore>) -> Json<Value> {
    mock.rollback_calls.fetch_add(1, AtomicOrdering::SeqCst);
    Json(json!({}))
}

async fn handle_run_query(
    State(mock): State<MockFirestore>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    mock.query_calls.fetch_add(1, AtomicOrdering::SeqCst);
    if let Some(status) = {
        let mut queue = mock.fail_queries.lock().await;
        if queue.is_empty() {
            None
        } else {
            Some(queue.remove(0))
        }
    } {
        return (status, Json(json!({"error": {"status": "UNAVAILABLE"}})));
    }
    let Some(sq) = body.get("structuredQuery") else {
        return (StatusCode::BAD_REQUEST, Json(json!({})));
    };
    mock.queries.lock().await.push(sq.clone());
    let docs = mock.docs.lock().await;
    let mut matched: Vec<FsDocument> = docs
        .values()
        .filter(|doc| doc_matches_filter(doc, sq.get("where")))
        .cloned()
        .collect();
    sort_docs(&mut matched, sq.get("orderBy"));
    apply_start_after(&mut matched, sq.get("orderBy"), sq.get("startAt"));
    if let Some(limit) = sq.get("limit").and_then(Value::as_u64)
        && let Ok(lim) = usize::try_from(limit)
    {
        matched.truncate(lim);
    }
    if *mock.midstream_query_error.lock().await {
        let mut rows: Vec<Value> = matched
            .into_iter()
            .map(|doc| json!({"document": doc}))
            .collect();
        rows.push(json!({"error": {"status": "UNAVAILABLE", "message": "stream reset"}}));
        return (StatusCode::OK, Json(Value::Array(rows)));
    }
    if matched.is_empty() {
        return (
            StatusCode::OK,
            Json(json!([{"readTime": "2026-12-31T00:00:00Z"}])),
        );
    }
    let rows = matched
        .into_iter()
        .map(|doc| json!({"document": doc}))
        .collect();
    (StatusCode::OK, Json(Value::Array(rows)))
}

fn doc_matches_filter(doc: &FsDocument, filter: Option<&Value>) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    if let Some(comp) = filter.get("compositeFilter") {
        let Some(sub) = comp.get("filters").and_then(Value::as_array) else {
            return true;
        };
        return sub.iter().all(|f| doc_matches_filter(doc, Some(f)));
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
        let rhs_ref = rhs
            .get("referenceValue")
            .and_then(Value::as_str)
            .unwrap_or("");
        return cmp_str(&doc.name, rhs_ref, op);
    }
    let Some(lhs) = doc.fields.get(field) else {
        return false;
    };
    cmp_fs_value(lhs, rhs, op)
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

fn cmp_fs_value(lhs: &Value, rhs: &Value, op: &str) -> bool {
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
    let to_int = |v: &Value| {
        v.get("integerValue").and_then(|n| {
            n.as_i64()
                .or_else(|| n.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
    };
    if let (Some(a), Some(b)) = (to_int(lhs), to_int(rhs)) {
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

fn sort_docs(docs: &mut [FsDocument], order_by: Option<&Value>) {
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
            let ord = cmp_doc_field(a, b, field);
            if ord != Ordering::Equal {
                return if desc { ord.reverse() } else { ord };
            }
        }
        a.name.cmp(&b.name)
    });
}

fn cmp_doc_field(a: &FsDocument, b: &FsDocument, field: &str) -> Ordering {
    if let (Some(ai), Some(bi)) = (field_i64(a, field), field_i64(b, field)) {
        return ai.cmp(&bi);
    }
    field_str(a, field)
        .unwrap_or("")
        .cmp(field_str(b, field).unwrap_or(""))
}

fn apply_start_after(
    docs: &mut Vec<FsDocument>,
    order_by: Option<&Value>,
    start_at: Option<&Value>,
) {
    let (Some(specs), Some(cursor)) = (order_by.and_then(Value::as_array), start_at) else {
        return;
    };
    let Some(values) = cursor.get("values").and_then(Value::as_array) else {
        return;
    };
    docs.retain(|doc| {
        for (spec, cur_val) in specs.iter().zip(values.iter()) {
            let field = spec
                .get("field")
                .and_then(|f| f.get("fieldPath"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let desc = spec.get("direction").and_then(Value::as_str) == Some("DESCENDING");
            let Some(doc_val) = doc.fields.get(field) else {
                return false;
            };
            let ord = compare_raw_fs(doc_val, cur_val);
            if ord != Ordering::Equal {
                return if desc {
                    ord == Ordering::Less
                } else {
                    ord == Ordering::Greater
                };
            }
        }
        false
    });
}

fn compare_raw_fs(a: &Value, b: &Value) -> Ordering {
    let to_int = |v: &Value| {
        v.get("integerValue").and_then(|n| {
            n.as_i64()
                .or_else(|| n.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
    };
    if let (Some(ai), Some(bi)) = (to_int(a), to_int(b)) {
        return ai.cmp(&bi);
    }
    a.get("stringValue")
        .and_then(Value::as_str)
        .unwrap_or("")
        .cmp(b.get("stringValue").and_then(Value::as_str).unwrap_or(""))
}

fn at(sec: i64) -> UtcTime {
    UtcTime::from_second(sec).unwrap_or_default()
}

fn sample_image() -> PinnedImage {
    PinnedImage {
        slot: 1,
        digest: format!("sha256:{}", "a".repeat(64)),
        worker_protocol: 4,
        blender_version: "5.3.1".into(),
    }
}

async fn setup_store(mock: MockFirestore) -> Result<FirestoreState, Box<dyn std::error::Error>> {
    let base = serve(firestore_router(mock)).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let state = FirestoreState::with_api_base(cloud_settings()?, auth, &format!("{base}/v1"))?
        .with_retry_timing(
            Duration::from_secs(3),
            Duration::from_millis(5),
            Duration::from_millis(20),
        );
    Ok(state)
}

#[test]
fn firestore_rejects_missing_project_default_db_and_plain_http() -> TestResult {
    let auth = GoogleAuth::metadata()?;
    let mut bad_proj = (*cloud_settings()?).clone();
    bad_proj.gcp_project = None;
    assert!(matches!(
        FirestoreState::new(Arc::new(bad_proj), auth.clone()),
        Err(FirestoreError::Config(_))
    ));
    let mut bad_db = (*cloud_settings()?).clone();
    bad_db.firestore_database = Some("(default)".into());
    assert!(matches!(
        FirestoreState::new(Arc::new(bad_db), auth.clone()),
        Err(FirestoreError::Config(_))
    ));
    assert!(matches!(
        FirestoreState::with_api_base(cloud_settings()?, auth, "http://firestore.example.test/v1"),
        Err(FirestoreError::Config(_))
    ));
    Ok(())
}

#[tokio::test]
async fn firestore_never_retries_ambiguous_controls_commit_but_retries_aborted_and_idempotent()
-> TestResult {
    let mock = MockFirestore::default();
    let state = setup_store(mock.clone()).await?;
    state.ensure_deployment(at(100)).await?;
    assert_aborted_retries_idempotent(&mock, &state).await?;
    assert_controls_no_retry_on_ambiguous_commit(&mock, &state).await?;
    assert_batch_drop_and_one_try(&mock, &state).await
}

async fn assert_aborted_retries_idempotent(
    mock: &MockFirestore,
    state: &FirestoreState,
) -> TestResult {
    mock.commit_calls.store(0, AtomicOrdering::SeqCst);
    mock.rollback_calls.store(0, AtomicOrdering::SeqCst);
    mock.fail_commits.lock().await.push((
        StatusCode::CONFLICT,
        json!({"error": {"status": "ABORTED"}}),
    ));
    let created = state
        .create_project(Project {
            project_id: "proj-a".into(),
            name: "Project A".into(),
            created_at: at(101),
            pool_order: Vec::new(),
        })
        .await?;
    assert!(matches!(created, Outcome::Done { .. }));
    assert_eq!(mock.commit_calls.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(mock.rollback_calls.load(AtomicOrdering::SeqCst), 1);
    Ok(())
}

async fn assert_controls_no_retry_on_ambiguous_commit(
    mock: &MockFirestore,
    state: &FirestoreState,
) -> TestResult {
    mock.commit_calls.store(0, AtomicOrdering::SeqCst);
    mock.fail_commits.lock().await.push((
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error": {"status": "UNAVAILABLE"}}),
    ));
    assert!(matches!(
        state.set_paused(true, true).await,
        Err(FirestoreError::Unavailable(msg)) if msg.contains("nobody knows")
    ));
    assert_eq!(mock.commit_calls.load(AtomicOrdering::SeqCst), 1);

    mock.commit_calls.store(0, AtomicOrdering::SeqCst);
    mock.fail_commits.lock().await.push((
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error": {"status": "UNAVAILABLE"}}),
    ));
    assert!(matches!(
        state
            .set_limits(NanoUsd::try_from(1_000_000_000)?, NanoUsd::try_from(5_000_000_000)?)
            .await,
        Err(FirestoreError::Unavailable(msg)) if msg.contains("nobody knows")
    ));
    assert_eq!(mock.commit_calls.load(AtomicOrdering::SeqCst), 1);

    mock.commit_calls.store(0, AtomicOrdering::SeqCst);
    mock.fail_commits.lock().await.push((
        StatusCode::CONFLICT,
        json!({"error": {"status": "ABORTED"}}),
    ));
    let paused = state.set_paused(true, false).await?;
    assert!(matches!(paused, Outcome::Done { value, .. } if value.paused));
    assert_eq!(mock.commit_calls.load(AtomicOrdering::SeqCst), 2);
    Ok(())
}

async fn assert_batch_drop_and_one_try(mock: &MockFirestore, state: &FirestoreState) -> TestResult {
    *mock.drop_batch_once.lock().await = true;
    let proj = state.read_project("proj-a").await?;
    assert_eq!(proj.map(|p| p.project_id), Some("proj-a".into()));

    mock.query_calls.store(0, AtomicOrdering::SeqCst);
    mock.fail_queries
        .lock()
        .await
        .push(StatusCode::SERVICE_UNAVAILABLE);
    assert!(matches!(
        state.list_commands("ses-1", 0, 10, true).await,
        Err(FirestoreError::Unavailable(_))
    ));
    assert_eq!(mock.query_calls.load(AtomicOrdering::SeqCst), 1);
    Ok(())
}

async fn seed_scene(
    state: &FirestoreState,
    project_id: &str,
    sha: &str,
    md5: &str,
    sec: i64,
) -> TestResult {
    let key = format!("scenes/{project_id}/{sha}/u.blend");
    let scene = Scene {
        project_id: project_id.into(),
        sha256: sha.into(),
        size: 128,
        md5: md5.into(),
        state: SceneState::Uploading,
        upload_key: key.clone(),
        object: None,
        created_at: at(sec),
        open_uses: 0,
        cleanup_at: None,
    };
    let _ = state.start_scene_upload(scene, at(sec)).await?;
    let _ = state
        .confirm_scene(
            project_id,
            sha,
            StoredObject {
                key,
                size: 128,
                md5: md5.into(),
                generation: "1".into(),
            },
            at(sec + 1),
        )
        .await?;
    Ok(())
}

async fn seed_workflow(state: &FirestoreState) -> TestResult {
    state.ensure_deployment(at(1000)).await?;
    let _ = state
        .hold_image_slot("l4", "dep-1", sample_image(), at(1001))
        .await?;
    let _ = state
        .image_is_in_slot("l4", "dep-1", &sample_image(), at(1002))
        .await?;
    let _ = state.make_image_default("l4", "dep-1", 1).await?;
    for id in ["proj-a", "proj-b"] {
        let _ = state
            .create_project(Project {
                project_id: id.into(),
                name: id.into(),
                created_at: at(1003),
                pool_order: Vec::new(),
            })
            .await?;
        let _ = state
            .create_key(ApiKey::new(
                format!("key-{id}"),
                KeyRole::Project {
                    project_id: id.into(),
                    scopes: vec![Scope::Render, Scope::Session],
                },
                hash_secret("sec"),
                at(1004),
            ))
            .await?;
    }
    let sha = "c".repeat(64);
    seed_scene(state, "proj-a", &sha, &"d".repeat(32), 1005).await?;
    seed_jobs(state, &sha).await?;
    seed_settled_worker(state).await?;
    seed_session_and_bill(state, &sha).await
}

async fn seed_jobs(state: &FirestoreState, sha: &str) -> TestResult {
    for (idx, job_id) in ["job-1", "job-2", "job-3"].into_iter().enumerate() {
        let spec = JobSpec {
            job_id: job_id.into(),
            project_id: "proj-a".into(),
            key_id: "key-proj-a".into(),
            label: None,
            request_hash: format!("{:064x}", idx + 1),
            scene_sha256: sha.into(),
            frames: vec![FrameNumber::try_from(1)?],
            chunk_frames: 10,
            render: RenderSettings::default(),
            allow_scripts: false,
            frame_timeout_seconds: 600,
            pool_id: "l4".into(),
            pool_reason: String::new(),
            image: sample_image(),
            api_url: "https://api.example.test".into(),
            test: false,
            retry_of: None,
            created_at: at(1010 + i64::try_from(idx)?),
        };
        let _ = state.create_job(spec.clone(), false).await?;
        let chunks = chunks_of(&spec)?;
        let _ = state.add_chunks(job_id, &chunks).await?;
        let _ = state.queue_job(job_id).await?;
    }
    Ok(())
}

async fn seed_settled_worker(state: &FirestoreState) -> TestResult {
    let _ = state.begin_tick("tick-1", at(1020)).await?;
    let _ = state
        .reserve_worker(
            Launch {
                tick_id: "tick-1",
                worker_id: "wrk-aaaaaaaaaaaaaaaaaaaa",
                start_token_hash: SecretString::new(hash_secret("tok")),
                minimum_seconds: 300,
                work: Work::Job("job-1".into()),
            },
            &BTreeMap::new(),
            at(1021),
        )
        .await?;
    let _ = state
        .record_launch(
            "wrk-aaaaaaaaaaaaaaaaaaaa",
            LaunchResult::Accepted("exec-1".into()),
            at(1022),
        )
        .await?;
    let reg = state
        .register_worker(
            "wrk-aaaaaaaaaaaaaaaaaaaa",
            brender_core::transitions::workers::Registration {
                start_token_hash: &hash_secret("tok"),
                worker_token_hash: SecretString::new(hash_secret("wrk-sec")),
                uptime_ms: brender_core::models::Milliseconds::default(),
            },
            at(1025),
        )
        .await?;
    assert!(matches!(reg, Outcome::Done { .. }));
    let ended = state
        .end_worker(
            "wrk-aaaaaaaaaaaaaaaaaaaa",
            &brender_core::transitions::workers::End {
                reason: brender_core::models::EndReason::NoWork,
                report: brender_core::models::WorkerReport::default(),
                machine_ended: true,
            },
            at(1080),
        )
        .await?;
    assert!(matches!(ended, Outcome::Done { .. }));
    let settled = state
        .settle_worker(
            "wrk-aaaaaaaaaaaaaaaaaaaa",
            &EndEvidence::Ended(Ended {
                started_at: at(1022),
                ended_at: at(1082),
                provider_times: ProviderTimes::new(),
            }),
            at(1083),
        )
        .await?;
    assert!(matches!(settled, Outcome::Done { .. }));
    Ok(())
}

fn sample_session(sha: &str) -> Session {
    Session {
        session_id: "ses-1".into(),
        project_id: "proj-a".into(),
        key_id: "key-proj-a".into(),
        label: None,
        request_hash: "e".repeat(64),
        scene_sha256: sha.into(),
        allow_scripts: false,
        minutes: 30,
        pool_id: "l4".into(),
        pool_reason: String::new(),
        image: sample_image(),
        api_url: "https://api.example.test".into(),
        state: SessionState::Waiting,
        created_at: at(1030),
        worker_id: None,
        limit_at: None,
        generation: 1,
        last_sequence: 0,
        last_started: 0,
        idle_since: None,
        pending: Vec::new(),
        running: None,
        last_save: None,
        stop_asked: false,
        end_reason: None,
        message: String::new(),
        failure: None,
        possible_minutes: None,
        ended_at: None,
        cleanup_at: None,
    }
}

async fn seed_session_and_bill(state: &FirestoreState, sha: &str) -> TestResult {
    assert!(matches!(
        state.create_session(sample_session(sha), false).await?,
        Outcome::Done { .. }
    ));
    assert!(matches!(
        state.stop_session("ses-1", at(1040)).await?,
        Outcome::Done { .. }
    ));
    seed_scene(state, "proj-b", &"f".repeat(64), &"1".repeat(32), 1007).await?;
    let _ = state
        .replace_bill_day(
            "1970-01-01".into(),
            vec![BillLine {
                day: "1970-01-01".into(),
                item: "Cloud Run GPU".into(),
                part: BillPart::Gpu,
                pool_id: Some("l4".into()),
                project_wide: false,
                currency: "USD".into(),
                per_usd: Some("1".into()),
                list_amount: "1.25".into(),
                cost_amount: "1.25".into(),
                credit_amount: "0".into(),
                rows: 2,
                read_at: Some(at(2000)),
            }],
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn firestore_operations_pagination_snapshot_bill_and_index_parity() -> TestResult {
    let mock = MockFirestore::default();
    let state = setup_store(mock.clone()).await?;
    seed_workflow(&state).await?;

    let projects = state.list_projects().await?;
    assert_eq!(projects.len(), 2);
    assert_eq!(state.list_keys(None).await?.len(), 2);
    assert_eq!(state.list_keys(Some("proj-a")).await?.len(), 1);

    let p1 = state.list_jobs(None, None, 2).await?;
    assert_eq!(p1.items.len(), 2);
    assert_eq!(p1.items.first().map(|j| j.job_id.as_str()), Some("job-3"));
    let p2 = state.list_jobs(None, p1.next_page.as_deref(), 2).await?;
    assert_eq!(p2.items.len(), 1);
    assert_eq!(p2.items.first().map(|j| j.job_id.as_str()), Some("job-1"));
    assert!(p2.next_page.is_none());
    let _ = state.list_jobs(Some("proj-a"), None, 5).await?;
    let _ = state.list_sessions(None, None, 5).await?;
    let _ = state.list_sessions(Some("proj-a"), None, 5).await?;
    let _ = state.list_commands("ses-1", 0, 10, false).await?;

    let (entries, corrs) = state.read_costs("job-1").await?;
    assert_eq!(entries.len(), 1);
    assert_eq!(corrs.len(), 0);

    let led_all = state
        .list_ledger("1970-01-01", "1970-01-02", None, None, 10)
        .await?;
    assert_eq!(led_all.items.len(), 1);
    let _ = state
        .list_ledger("1970-01-01", "1970-01-02", Some("proj-a"), None, 10)
        .await?;
    let _ = state
        .list_corrections("1970-01-01", "1970-01-02", None, None, 10)
        .await?;
    let _ = state
        .list_corrections("1970-01-01", "1970-01-02", Some("proj-a"), None, 10)
        .await?;

    let bill = state.list_bill_lines("1970-01-01", "1970-01-02").await?;
    assert_eq!(bill.len(), 1);
    assert_eq!(bill.first().map(|l| l.list_amount.as_str()), Some("1.25"));

    let due = state.list_due_cleanups(at(1008 + 86_400 * 95), 10).await?;
    assert!(matches!(due.first(), Some(DueCleanup::Scene(s)) if s.project_id == "proj-b"));

    let snap = state.scheduler_snapshot(at(1090)).await?;
    assert_eq!(snap.jobs.len(), 3);
    assert_eq!(snap.specs.len(), 0);
    assert_eq!(snap.sessions.len(), 0);
    assert_eq!(snap.workers.len(), 0);

    assert!(matches!(
        state.list_jobs(None, Some("INVALID-CURSOR"), 5).await,
        Err(FirestoreError::BadPage)
    ));

    let recorded = mock.queries.lock().await.clone();
    verify_index_parity(&recorded)
}

fn verify_index_parity(queries: &[Value]) -> TestResult {
    let index_json = include_str!("../../../deploy/gcp/firestore_indexes.json");
    let index_doc: Value = serde_json::from_str(index_json)?;
    let declared: Vec<Vec<(String, String)>> = index_doc
        .get("indexes")
        .and_then(Value::as_array)
        .ok_or("missing indexes array")?
        .iter()
        .map(|entry| {
            entry.as_array().map_or_default(|fields| {
                fields
                    .iter()
                    .filter_map(|f| {
                        Some((
                            f.get("field")?.as_str()?.to_owned(),
                            f.get("order")?.as_str()?.to_owned(),
                        ))
                    })
                    .collect()
            })
        })
        .collect();
    let mut used = vec![false; declared.len()];
    for query in queries {
        let sig = query_composite_signature(query);
        assert!(
            !sig.iter().any(|(field, _)| field == "body"),
            "query touched unindexed body field: {query}"
        );
        if sig.len() <= 1 {
            continue;
        }
        let pos = declared
            .iter()
            .position(|idx| index_covers(idx, &sig))
            .ok_or_else(|| {
                format!("composite query {sig:?} missing from firestore_indexes.json")
            })?;
        if let Some(slot) = used.get_mut(pos) {
            *slot = true;
        }
    }
    assert!(
        used.iter().all(|hit| *hit),
        "unused composite index in firestore_indexes.json: {used:?}"
    );
    Ok(())
}

fn query_composite_signature(query: &Value) -> Vec<(String, String)> {
    let mut eq_fields = Vec::new();
    let mut range_fields = Vec::new();
    collect_filter_fields(query.get("where"), &mut eq_fields, &mut range_fields);
    let mut orders: Vec<(String, String)> = query
        .get("orderBy")
        .and_then(Value::as_array)
        .map_or_default(|arr| {
            arr.iter()
                .filter_map(|o| {
                    Some((
                        o.get("field")?.get("fieldPath")?.as_str()?.to_owned(),
                        o.get("direction")?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        });
    let mut sig: Vec<(String, String)> = eq_fields
        .into_iter()
        .map(|f| (f, "ASCENDING".to_owned()))
        .collect();
    for (field, dir) in orders.drain(..) {
        if !sig.iter().any(|(f, _)| f == &field) {
            sig.push((field, dir));
        }
    }
    let range_dir = sig
        .last()
        .map_or("ASCENDING", |(_, dir)| dir.as_str())
        .to_owned();
    for field in range_fields {
        if field != "__name__" && !sig.iter().any(|(f, _)| f == &field) {
            sig.push((field, range_dir.clone()));
        }
    }
    sig
}

fn collect_filter_fields(
    filter: Option<&Value>,
    eq_fields: &mut Vec<String>,
    range_fields: &mut Vec<String>,
) {
    let Some(filter) = filter else {
        return;
    };
    if let Some(comp) = filter.get("compositeFilter")
        && let Some(sub) = comp.get("filters").and_then(Value::as_array)
    {
        for child in sub {
            collect_filter_fields(Some(child), eq_fields, range_fields);
        }
        return;
    }
    if let Some(ff) = filter.get("fieldFilter")
        && let (Some(field), Some(op)) = (
            ff.get("field")
                .and_then(|f| f.get("fieldPath"))
                .and_then(Value::as_str),
            ff.get("op").and_then(Value::as_str),
        )
    {
        if op == "EQUAL" {
            if !eq_fields.iter().any(|f| f == field) {
                eq_fields.push(field.to_owned());
            }
        } else if !range_fields.iter().any(|f| f == field) {
            range_fields.push(field.to_owned());
        }
    }
}

fn index_covers(declared: &[(String, String)], sig: &[(String, String)]) -> bool {
    declared.len() >= sig.len() && declared.get(..sig.len()) == Some(sig)
}

#[test]
fn command_record_meta_uses_expected_doc_id_format() {
    let cmd = Command {
        session_id: "ses-9".into(),
        command_id: "cmd-1".into(),
        request_hash: "a".repeat(64),
        sequence: 1,
        generation: 1,
        kind: CommandKind::Run,
        code: "print(1)".into(),
        preview: None,
        timeout_seconds: 60,
        state: CommandState::Pending,
        submitted_at: at(10),
        started_at: None,
        ended_at: None,
        result: None,
        texts_deleted: false,
    };
    assert_eq!(
        brender_cloud::firestore::records::doc_id(
            "Command",
            &format!("{}/{}", cmd.session_id, cmd.command_id)
        ),
        "Command:ses-9:cmd-1"
    );
}

#[tokio::test]
async fn firestore_bare_409_never_retries_controls_and_midstream_and_codec_fail_closed()
-> TestResult {
    let mock = MockFirestore::default();
    let base = serve(firestore_router(mock.clone())).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let state = FirestoreState::with_api_base(cloud_settings()?, auth, &format!("{base}/v1"))?
        .with_retry_timing(
            Duration::from_millis(40),
            Duration::from_millis(5),
            Duration::from_millis(10),
        );
    state.ensure_deployment(at(100)).await?;

    mock.commit_calls.store(0, AtomicOrdering::SeqCst);
    mock.fail_commits
        .lock()
        .await
        .push((StatusCode::CONFLICT, json!({})));
    assert!(matches!(
        state.set_paused(true, true).await,
        Err(FirestoreError::Unavailable(msg)) if msg.contains("nobody knows")
    ));
    assert_eq!(mock.commit_calls.load(AtomicOrdering::SeqCst), 1);

    mock.commit_calls.store(0, AtomicOrdering::SeqCst);
    mock.fail_commits.lock().await.push((
        StatusCode::CONFLICT,
        json!({"error": {"status": "ALREADY_EXISTS"}}),
    ));
    assert!(matches!(
        state
            .set_limits(NanoUsd::try_from(1_000_000_000)?, NanoUsd::try_from(5_000_000_000)?)
            .await,
        Err(FirestoreError::Unavailable(msg)) if msg.contains("nobody knows")
    ));
    assert_eq!(mock.commit_calls.load(AtomicOrdering::SeqCst), 1);

    *mock.midstream_query_error.lock().await = true;
    assert!(matches!(
        state.list_projects().await,
        Err(FirestoreError::Unavailable(_))
    ));
    *mock.midstream_query_error.lock().await = false;

    for bad in [
        json!({"mapValue": {"fields": [1, 2]}}),
        json!({"mapValue": {"bogus": {}}}),
        json!({"arrayValue": {"values": "not-an-array"}}),
        json!({"arrayValue": {"extra": []}}),
        json!({"stringValue": "a", "integerValue": "1"}),
        json!({"nullValue": "not-null"}),
    ] {
        assert!(matches!(
            brender_cloud::firestore::codec::from_fs_value(&bad),
            Err(FirestoreError::Unavailable(_))
        ));
    }
    Ok(())
}

fn two_ec2_pools_settings() -> Result<Arc<Settings>, Box<dyn std::error::Error>> {
    let gcp_key = "gcp_project";
    let bucket_key = "bucket";
    let toml = format!(
        r#"
deployment_name = "demo"
public_url = "https://api.example.test"
state_backend = "firestore"
blob_backend = "gcs"
{gcp_key} = "demo-gcp"
firestore_database = "demo-state"
{bucket_key} = "demo-bucket"
worker_service_account = "worker@example.test"
tick_service_account = "tick@example.test"
aws_role_arn = "arn:aws:iam::123456789012:role/brender"
[aws_subnets]
us-east-1 = ["subnet-1"]
[aws_security_group]
us-east-1 = "sg-1"
[aws_vcpus]
us-east-1 = 8
[[pools]]
pool_id = "g5-a"
backend = "ec2"
region = "us-east-1"
gpu = "nvidia-a10g"
cpu = 4
memory_gib = 16
machine_type = "g5.xlarge"
usd_per_hour = "1.00"
max_workers = 4
enabled = true
[[pools]]
pool_id = "g5-b"
backend = "ec2"
region = "us-east-1"
gpu = "nvidia-a10g"
cpu = 4
memory_gib = 16
machine_type = "g5.xlarge"
usd_per_hour = "1.00"
max_workers = 4
enabled = true
"#
    );
    Ok(Arc::new(Settings::from_toml(&toml)?))
}

#[tokio::test]
async fn firestore_multi_pool_ec2_vcpu_reservation_and_ended_owner_snapshot() -> TestResult {
    let mock = MockFirestore::default();
    let base = serve(firestore_router(mock)).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let settings = two_ec2_pools_settings()?;
    let state = FirestoreState::with_api_base(Arc::clone(&settings), auth, &format!("{base}/v1"))?;
    state.ensure_deployment(at(1000)).await?;
    for pool in ["g5-a", "g5-b"] {
        let _ = state
            .hold_image_slot(pool, "d", sample_image(), at(1001))
            .await?;
        let _ = state
            .image_is_in_slot(pool, "d", &sample_image(), at(1002))
            .await?;
        let _ = state.make_image_default(pool, "d", 1).await?;
    }
    let _ = state
        .create_project(Project {
            project_id: "proj-a".into(),
            name: "A".into(),
            created_at: at(1003),
            pool_order: Vec::new(),
        })
        .await?;
    let sha = "c".repeat(64);
    seed_scene(&state, "proj-a", &sha, &"d".repeat(32), 1004).await?;
    seed_ec2_job(&state, "job-a", "g5-a", &sha, 1005).await?;
    seed_ec2_job(&state, "job-b", "g5-b", &sha, 1006).await?;
    let _ = state.begin_tick("tick-ec2", at(1010)).await?;

    assert_regional_vcpu_cap(&state).await?;
    assert_ended_owner_snapshot(&state, &settings).await
}

async fn assert_regional_vcpu_cap(state: &FirestoreState) -> TestResult {
    for (wid, job_id, sec) in [
        ("wrk-aaaaaaaaaaaaaaaaaaaa", "job-a", 1011),
        ("wrk-bbbbbbbbbbbbbbbbbbbb", "job-b", 1012),
    ] {
        let reserved = state
            .reserve_worker(
                Launch {
                    tick_id: "tick-ec2",
                    worker_id: wid,
                    start_token_hash: SecretString::new(hash_secret(wid)),
                    minimum_seconds: 300,
                    work: Work::Job(job_id.into()),
                },
                &BTreeMap::new(),
                at(sec),
            )
            .await?;
        assert!(matches!(reserved, Outcome::Done { .. }));
    }
    let third = state
        .reserve_worker(
            Launch {
                tick_id: "tick-ec2",
                worker_id: "wrk-cccccccccccccccccccc",
                start_token_hash: SecretString::new(hash_secret("s3")),
                minimum_seconds: 300,
                work: Work::Job("job-a".into()),
            },
            &BTreeMap::new(),
            at(1013),
        )
        .await?;
    assert!(matches!(
        third,
        Outcome::Refused(detail) if detail.reason == brender_core::models::Refusal::PoolFull
    ));
    Ok(())
}

async fn assert_ended_owner_snapshot(state: &FirestoreState, settings: &Settings) -> TestResult {
    let _ = state
        .record_launch("wrk-aaaaaaaaaaaaaaaaaaaa", LaunchResult::Unclear, at(1014))
        .await?;
    let _ = state.cancel_job("job-a").await?;
    let _ = state
        .finish_job(
            "job-a",
            StoredObject {
                key: "jobs/job-a/manifest.json".into(),
                size: 2,
                md5: "d".repeat(32),
                generation: "1".into(),
            },
            at(1016),
        )
        .await?;
    let _ = state
        .record_launch(
            "wrk-aaaaaaaaaaaaaaaaaaaa",
            LaunchResult::Accepted("i-late-a".into()),
            at(1017),
        )
        .await?;
    let snap = state.scheduler_snapshot(at(1020)).await?;
    assert!(snap.jobs.iter().any(|j| j.job_id == "job-a"));
    let plan = brender_core::scheduler::plan_tick(settings, &snap, at(1020))?;
    assert!(
        plan.actions
            .contains(&brender_core::scheduler::Action::Stop(
                "wrk-aaaaaaaaaaaaaaaaaaaa".into()
            ))
    );
    Ok(())
}

async fn seed_ec2_job(
    state: &FirestoreState,
    job_id: &str,
    pool_id: &str,
    sha: &str,
    created_sec: i64,
) -> TestResult {
    let spec = JobSpec {
        job_id: job_id.into(),
        project_id: "proj-a".into(),
        key_id: "key-a".into(),
        label: None,
        request_hash: format!("{created_sec:064x}"),
        scene_sha256: sha.into(),
        frames: vec![FrameNumber::try_from(1)?],
        chunk_frames: 10,
        render: RenderSettings::default(),
        allow_scripts: false,
        frame_timeout_seconds: 600,
        pool_id: pool_id.into(),
        pool_reason: String::new(),
        image: sample_image(),
        api_url: "https://api.example.test".into(),
        test: false,
        retry_of: None,
        created_at: at(created_sec),
    };
    let _ = state.create_job(spec.clone(), false).await?;
    let chunks = chunks_of(&spec)?;
    let _ = state.add_chunks(job_id, &chunks).await?;
    let _ = state.queue_job(job_id).await?;
    Ok(())
}

#[tokio::test]
async fn firestore_snapshot_consolidates_rtts_and_pools_view_uses_single_batch_get() -> TestResult {
    let mock = MockFirestore::default();
    let state = setup_store(mock.clone()).await?;
    state.ensure_deployment(at(1000)).await?;
    let _ = state
        .create_project(Project {
            project_id: "proj-view".into(),
            name: "View".into(),
            created_at: at(1001),
            pool_order: vec!["l4".into()],
        })
        .await?;

    let commits_before = mock.commit_calls.load(AtomicOrdering::SeqCst);
    let queries_before = mock.query_calls.load(AtomicOrdering::SeqCst);
    let snap = state.scheduler_snapshot(at(1010)).await?;
    assert_eq!(snap.pools.len(), 1);
    assert_eq!(
        mock.commit_calls.load(AtomicOrdering::SeqCst),
        commits_before
    );
    assert_eq!(
        mock.query_calls.load(AtomicOrdering::SeqCst),
        queries_before + 1
    );

    let queries_before_view = mock.query_calls.load(AtomicOrdering::SeqCst);
    let view = state.read_pools_view(at(1010), Some("proj-view")).await?;
    assert_eq!(view.pools.len(), 1);
    assert_eq!(
        view.project.as_ref().map(|p| p.pool_order.as_slice()),
        Some(["l4".to_owned()].as_slice())
    );
    assert_eq!(
        mock.query_calls.load(AtomicOrdering::SeqCst),
        queries_before_view
    );
    assert_eq!(
        mock.commit_calls.load(AtomicOrdering::SeqCst),
        commits_before
    );
    Ok(())
}

#[test]
fn firestore_direct_codec_rejects_malformed_wrappers() {
    for bad in [
        json!({"nullValue": "not-null"}),
        json!({"integerValue": "not-a-number"}),
        json!({"doubleValue": "NaN"}),
        json!({"arrayValue": {"values": [], "extra": 1}}),
        json!({"mapValue": {"fields": {}, "extra": 1}}),
        json!({"stringValue": "a", "booleanValue": true}),
        json!({"geoPointValue": {"latitude": 0.0}}),
    ] {
        let doc = FsDocument {
            name: "bad".into(),
            fields: BTreeMap::from([("body".into(), bad)]),
        };
        assert!(matches!(
            brender_cloud::firestore::codec::decode_body::<serde_json::Value>(&doc),
            Err(FirestoreError::Unavailable(_))
        ));
    }
}

#[test]
fn firestore_codec_rejects_trailing_positional_elements_and_redacts_errors() {
    #[derive(serde::Deserialize, Debug)]
    struct Sample {
        count: i64,
    }
    let ok_doc = FsDocument {
        name: "ok".into(),
        fields: BTreeMap::from([(
            "body".into(),
            json!({"mapValue": {"fields": {"count": {"integerValue": "7"}}}}),
        )]),
    };
    let ok_res = brender_cloud::firestore::codec::decode_body::<Sample>(&ok_doc);
    assert!(matches!(ok_res, Ok(Sample { count: 7 })));

    let trailing = FsDocument {
        name: "trailing".into(),
        fields: BTreeMap::from([(
            "body".into(),
            json!({
                "arrayValue": {
                    "values": [
                        {"integerValue": "7"},
                        {"stringValue": "ok"},
                        {"stringValue": "secret_trailing_value"}
                    ]
                }
            }),
        )]),
    };
    let tuple_res = brender_cloud::firestore::codec::decode_body::<(i64, String)>(&trailing);
    assert!(matches!(
        tuple_res,
        Err(FirestoreError::Unavailable(ref msg))
            if msg == "corrupt record body" && !msg.contains("secret_trailing_value")
    ));

    let bad_field = FsDocument {
        name: "bad_field".into(),
        fields: BTreeMap::from([(
            "body".into(),
            json!({
                "mapValue": {
                    "fields": {
                        "count": {"stringValue": "brw_secret_token_should_not_leak"}
                    }
                }
            }),
        )]),
    };
    let struct_res = brender_cloud::firestore::codec::decode_body::<Sample>(&bad_field);
    assert!(matches!(
        struct_res,
        Err(FirestoreError::Unavailable(ref msg))
            if msg == "corrupt record body" && !msg.contains("brw_secret_token_should_not_leak")
    ));
}
