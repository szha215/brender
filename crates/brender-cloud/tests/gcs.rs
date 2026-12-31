use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use brender_cloud::gcs::{GcsBlobs, GcsEndpoints};
use brender_cloud::google_auth::{GoogleAuth, ServiceAccountKey};
use brender_cloud::oidc::encode_rsa_spki;
use brender_cloud::ports::{CloudBlobs, CloudError};
use brender_core::models::{StoredObject, UtcTime};
use brender_protocol::types::{BlobKey, Md5, ProjectId, Secret, Sha256};
use md5::{Digest as _, Md5 as Md5Hasher};
use serde_json::{Value, json};
use sha2::Sha256 as Sha256Hasher;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use url::Url;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Clone)]
struct StoredEntry {
    data: Vec<u8>,
    generation: u64,
    updated: String,
}

#[derive(Default)]
struct MockBucket {
    objects: BTreeMap<String, StoredEntry>,
    next_gen: u64,
    missing_bucket: bool,
}

type BucketState = Arc<Mutex<MockBucket>>;

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hex_decode(text: &str) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::with_capacity(text.len() / 2);
    let (chunks, _) = text.as_bytes().as_chunks::<2>();
    for &[hi, lo] in chunks {
        let h = u8::from_str_radix(std::str::from_utf8(&[hi]).map_err(|_| "utf8")?, 16)
            .map_err(|_| "hex")?;
        let l = u8::from_str_radix(std::str::from_utf8(&[lo]).map_err(|_| "utf8")?, 16)
            .map_err(|_| "hex")?;
        out.push((h << 4) | l);
    }
    Ok(out)
}

fn generate_sa_rsa() -> Result<(String, Vec<u8>), Box<dyn std::error::Error>> {
    let key = KeyPair::generate(KeySize::Rsa2048)?;
    let pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        STANDARD.encode(key.as_der()?.as_ref())
    );
    let der = key.public_key().as_ref();
    let (_, body, _) = read_tlv(der)?;
    let (_, n_raw, rest) = read_tlv(body)?;
    let (_, e_raw, _) = read_tlv(rest)?;
    let n = n_raw.strip_prefix(&[0x00]).unwrap_or(n_raw);
    let e = e_raw.strip_prefix(&[0x00]).unwrap_or(e_raw);
    let spki = encode_rsa_spki(n, e).ok_or("spki")?;
    Ok((pem, spki))
}

fn read_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8]), &'static str> {
    let &tag = input.first().ok_or("empty")?;
    let &lb = input.get(1).ok_or("len")?;
    let (len, off) = if lb < 0x80 {
        (usize::from(lb), 2)
    } else {
        let c = usize::from(lb & 0x7f);
        let mut v = 0usize;
        for &b in input.get(2..2 + c).ok_or("short")? {
            v = (v << 8) | usize::from(b);
        }
        (v, 2 + c)
    };
    let body = input.get(off..off + len).ok_or("body")?;
    Ok((tag, body, input.get(off + len..).unwrap_or(&[])))
}

async fn serve(app: Router) -> Result<String, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(format!("http://{addr}"))
}

fn object_meta_json(key: &str, entry: &StoredEntry) -> Value {
    let md5_b64 = STANDARD.encode(Md5Hasher::digest(&entry.data));
    json!({
        "name": key,
        "size": entry.data.len().to_string(),
        "md5Hash": md5_b64,
        "generation": entry.generation.to_string(),
        "updated": entry.updated,
    })
}

async fn handle_get_object(
    State(state): State<BucketState>,
    Path((bucket, key)): Path<(String, String)>,
    Query(q): Query<BTreeMap<String, String>>,
) -> (StatusCode, Bytes) {
    let guard = state.lock().await;
    if guard.missing_bucket {
        return (
            StatusCode::NOT_FOUND,
            Bytes::from("The specified bucket does not exist."),
        );
    }
    let Some(entry) = guard.objects.get(&key) else {
        return (
            StatusCode::NOT_FOUND,
            Bytes::from(format!("No such object: {bucket}/{key}")),
        );
    };
    if q.get("alt").map(String::as_str) == Some("media") {
        if let Some(gen_param) = q.get("generation")
            && gen_param != &entry.generation.to_string()
        {
            return (StatusCode::NOT_FOUND, Bytes::from("generation mismatch"));
        }
        return (StatusCode::OK, Bytes::from(entry.data.clone()));
    }
    let body = serde_json::to_vec(&object_meta_json(&key, entry)).unwrap_or_default();
    (StatusCode::OK, Bytes::from(body))
}

async fn handle_delete_object(
    State(state): State<BucketState>,
    Path((bucket, key)): Path<(String, String)>,
    Query(q): Query<BTreeMap<String, String>>,
) -> (StatusCode, String) {
    let mut guard = state.lock().await;
    if guard.missing_bucket {
        return (
            StatusCode::NOT_FOUND,
            "The specified bucket does not exist.".into(),
        );
    }
    if let Some(expected_gen) = q.get("ifGenerationMatch")
        && let Some(existing) = guard.objects.get(&key)
        && existing.generation.to_string() != *expected_gen
    {
        return (
            StatusCode::PRECONDITION_FAILED,
            "generation mismatch".into(),
        );
    }
    if guard.objects.remove(&key).is_some() {
        (StatusCode::NO_CONTENT, String::new())
    } else {
        (
            StatusCode::NOT_FOUND,
            format!("No such object: {bucket}/{key}"),
        )
    }
}

async fn handle_upload_object(
    State(state): State<BucketState>,
    Query(q): Query<BTreeMap<String, String>>,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let name = q.get("name").cloned().unwrap_or_default();
    let if_gen_zero = q.get("ifGenerationMatch").map(String::as_str) == Some("0");
    let mut guard = state.lock().await;
    if if_gen_zero && guard.objects.contains_key(&name) {
        return (StatusCode::PRECONDITION_FAILED, Json(json!({})));
    }
    guard.next_gen += 1;
    let entry = StoredEntry {
        data: body.to_vec(),
        generation: guard.next_gen,
        updated: UtcTime::now().to_string(),
    };
    let meta = object_meta_json(&name, &entry);
    guard.objects.insert(name, entry);
    (StatusCode::OK, Json(meta))
}

async fn handle_list_objects(
    State(state): State<BucketState>,
    Query(q): Query<BTreeMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    let prefix = q.get("prefix").cloned().unwrap_or_default();
    let guard = state.lock().await;
    let matched: Vec<Value> = guard
        .objects
        .iter()
        .filter(|(k, _)| k.starts_with(&prefix))
        .map(|(k, v)| object_meta_json(k, v))
        .collect();
    if matched.len() > 2 && !q.contains_key("pageToken") {
        let first = matched.get(..2).unwrap_or(&[]).to_vec();
        return (
            StatusCode::OK,
            Json(json!({"items": first, "nextPageToken": "page2"})),
        );
    }
    let rest = if q.get("pageToken").map(String::as_str) == Some("page2") {
        matched.get(2..).unwrap_or(&[]).to_vec()
    } else {
        matched
    };
    (StatusCode::OK, Json(json!({"items": rest})))
}

async fn start_mock_gcs() -> Result<(String, BucketState), Box<dyn std::error::Error>> {
    let state: BucketState = Arc::new(Mutex::new(MockBucket::default()));
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/email",
            get(|| async { "meta-gcs@example.test" }),
        )
        .route(
            "/storage/v1/b/{bucket}/o/{*key}",
            get(handle_get_object).delete(handle_delete_object),
        )
        .route("/storage/v1/b/{bucket}/o", get(handle_list_objects))
        .route(
            "/upload/storage/v1/b/{bucket}/o",
            post(handle_upload_object),
        )
        .with_state(state.clone());
    let base = serve(app).await?;
    Ok((base, state))
}

#[tokio::test]
async fn gcs_v4_signed_urls_match_canonical_request_and_verify_rsa_signature() -> TestResult {
    let (pem, spki) = generate_sa_rsa()?;
    let auth = GoogleAuth::from_service_account(ServiceAccountKey {
        client_email: "signer@example.test".into(),
        private_key_pem: Secret::new(pem),
        token_uri: "https://oauth2.googleapis.com/token".into(),
    })?;
    let blobs = GcsBlobs::from_bucket("demo-bucket", auth, &GcsEndpoints::default())?;
    let key = BlobKey::try_from("scenes/proj/deadbeef/file.blend")?;
    let md5 = Md5::try_from(hex_lower(&Md5Hasher::digest(b"hello world")).as_str())?;

    let put = blobs.sign_put(&key, 11, &md5, 900).await?;
    assert_eq!(
        put.headers().get("Cache-Control").map(String::as_str),
        Some("no-transform")
    );
    assert_eq!(
        put.headers()
            .get("x-goog-content-length-range")
            .map(String::as_str),
        Some("11,11")
    );
    assert_eq!(
        put.headers()
            .get("x-goog-if-generation-match")
            .map(String::as_str),
        Some("0")
    );
    assert!(put.headers().contains_key("Content-MD5"));
    verify_v4_url(put.url(), "PUT", put.headers(), &spki)?;

    let stored = StoredObject {
        key: key.to_string(),
        size: 11,
        md5: md5.to_string(),
        generation: "42".into(),
    };
    let get_url = blobs.sign_get(&stored, 300).await?;
    assert!(get_url.expose().contains("generation=42"));
    verify_v4_url(get_url.expose(), "GET", &BTreeMap::new(), &spki)?;
    Ok(())
}

fn verify_v4_url(
    raw_url: &str,
    method: &str,
    signed_headers: &BTreeMap<String, String>,
    spki: &[u8],
) -> TestResult {
    let parsed = Url::parse(raw_url)?;
    let raw_query = parsed.query().ok_or("missing query")?;
    let (canonical_query, sig_hex) = raw_query
        .rsplit_once("&X-Goog-Signature=")
        .ok_or("missing X-Goog-Signature")?;
    let qmap: BTreeMap<String, String> = parsed.query_pairs().into_owned().collect();
    let goog_date = qmap.get("X-Goog-Date").ok_or("missing date")?;
    let date_stamp = goog_date.get(..8).ok_or("short date")?;
    let mut norm = BTreeMap::from([("host".to_owned(), "storage.googleapis.com".to_owned())]);
    for (k, v) in signed_headers {
        norm.insert(k.to_ascii_lowercase(), v.clone());
    }
    let mut canon_hdrs = String::new();
    for (k, v) in &norm {
        canon_hdrs.push_str(k);
        canon_hdrs.push(':');
        canon_hdrs.push_str(v);
        canon_hdrs.push('\n');
    }
    let signed_names = norm.keys().cloned().collect::<Vec<_>>().join(";");
    assert_eq!(qmap.get("X-Goog-SignedHeaders"), Some(&signed_names));
    let canon_req = format!(
        "{method}\n{}\n{canonical_query}\n{canon_hdrs}\n{signed_names}\nUNSIGNED-PAYLOAD",
        parsed.path()
    );
    let req_hash = hex_lower(&Sha256Hasher::digest(canon_req.as_bytes()));
    let sts = format!(
        "GOOG4-RSA-SHA256\n{goog_date}\n{date_stamp}/auto/storage/goog4_request\n{req_hash}"
    );
    let sig_bytes = hex_decode(sig_hex)?;
    UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, spki).verify(sts.as_bytes(), &sig_bytes)?;
    Ok(())
}

#[tokio::test]
async fn gcs_crud_handles_404_bucket_vs_object_412_conflict_and_pagination() -> TestResult {
    let (base, state) = start_mock_gcs().await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let blobs = GcsBlobs::from_bucket(
        "demo-bucket",
        auth,
        &GcsEndpoints {
            api_base: format!("{base}/storage/v1"),
            upload_base: format!("{base}/upload/storage/v1"),
            sign_origin: base.clone(),
        },
    )?;

    let k1 = BlobKey::try_from("jobs/job-1/manifest.json")?;
    assert_eq!(blobs.stat(&k1).await?, None);

    let first = blobs.write(&k1, b"first-body").await?;
    assert_eq!(first.size, 10);
    assert_eq!(first.generation, "1");
    let conflict = blobs.write(&k1, b"second-body").await?;
    assert_eq!(conflict, first);
    assert_eq!(
        blobs.read(&first, Duration::from_secs(5)).await?,
        b"first-body"
    );

    let k2 = BlobKey::try_from("jobs/job-2/manifest.json")?;
    let k3 = BlobKey::try_from("jobs/job-3/manifest.json")?;
    let _ = blobs.write(&k2, b"b").await?;
    let _ = blobs.write(&k3, b"c").await?;
    assert!(matches!(
        blobs.list_keys("jobs").await,
        Err(CloudError::InvalidInput(_))
    ));
    let listed = blobs.list_keys("jobs/").await?;
    assert_eq!(listed.len(), 3);

    blobs.delete(&k1).await?;
    blobs.delete(&k1).await?;
    assert_eq!(blobs.stat(&k1).await?, None);

    state.lock().await.missing_bucket = true;
    assert!(matches!(
        blobs.stat(&k1).await,
        Err(CloudError::BlobsUnavailable(_))
    ));
    assert!(matches!(
        blobs.delete(&k1).await,
        Err(CloudError::BlobsUnavailable(_))
    ));
    Ok(())
}

async fn mock_gcs_blobs() -> Result<(GcsBlobs, BucketState), Box<dyn std::error::Error>> {
    let (base, state) = start_mock_gcs().await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let blobs = GcsBlobs::from_bucket(
        "demo-bucket",
        auth,
        &GcsEndpoints {
            api_base: format!("{base}/storage/v1"),
            upload_base: format!("{base}/upload/storage/v1"),
            sign_origin: base,
        },
    )?;
    Ok((blobs, state))
}

#[tokio::test]
async fn gcs_fastcdc_chunks_write_assemble_verify_and_prune() -> TestResult {
    let (blobs, state) = mock_gcs_blobs().await?;
    let proj = ProjectId::try_from("proj-one")?;
    let c1 = b"BLENDER-v300 chunk one payload".to_vec();
    let c2 = b"second chunk payload bytes!".to_vec();
    let h1 = Sha256::try_from(hex_lower(&Sha256Hasher::digest(&c1)).as_str())?;
    let h2 = Sha256::try_from(hex_lower(&Sha256Hasher::digest(&c2)).as_str())?;
    assert!(!blobs.has_chunk(&proj, &h1).await?);

    blobs.write_chunk(&proj, &h1, &c1, false).await?;
    let c2_zstd = zstd_native::compress(&c2, 3)?;
    blobs.write_chunk(&proj, &h2, &c2_zstd, true).await?;
    assert!(blobs.has_chunk(&proj, &h1).await?);
    assert!(blobs.has_chunk(&proj, &h2).await?);
    assert!(matches!(
        blobs.write_chunk(&proj, &h1, b"wrong bytes", false).await,
        Err(CloudError::ChunkMismatch(_))
    ));
    let bomb = zstd_native::compress(&vec![0u8; 1_048_577], 3)?;
    assert!(matches!(
        blobs.write_chunk(&proj, &h1, &bomb, true).await,
        Err(CloudError::ChunkTooLarge(_))
    ));

    let mut combined = c1;
    combined.extend_from_slice(&c2);
    verify_chunk_assembly(&blobs, &proj, &[h1.clone(), h2.clone()], &combined).await?;

    let old_key = format!("chunks/{proj}/{h1}");
    if let Some(entry) = state.lock().await.objects.get_mut(&old_key) {
        entry.updated = "2020-01-01T00:00:00Z".into();
    }
    assert_eq!(
        blobs.prune_expired_chunks(Duration::from_hours(1)).await?,
        1
    );
    assert!(!blobs.has_chunk(&proj, &h1).await?);
    assert!(blobs.has_chunk(&proj, &h2).await?);
    Ok(())
}

async fn verify_chunk_assembly(
    blobs: &GcsBlobs,
    proj: &ProjectId,
    hashes: &[Sha256],
    combined: &[u8],
) -> TestResult {
    let scene_sha = Sha256::try_from(hex_lower(&Sha256Hasher::digest(combined)).as_str())?;
    let scene_key = BlobKey::try_from(format!("scenes/{proj}/{scene_sha}/scene.blend"))?;
    let bad_sha = Sha256::try_from("0".repeat(64).as_str())?;
    let bad_key = BlobKey::try_from(format!("scenes/{proj}/{bad_sha}/scene.blend"))?;
    let len = u64::try_from(combined.len())?;
    assert!(matches!(
        blobs
            .assemble_chunks(proj, hashes, &bad_sha, len, &bad_key)
            .await,
        Err(CloudError::ChunkMismatch(_))
    ));
    assert_eq!(blobs.stat(&bad_key).await?, None);

    let stored = blobs
        .assemble_chunks(proj, hashes, &scene_sha, len, &scene_key)
        .await?;
    assert_eq!(stored.size, len);
    assert_eq!(blobs.read(&stored, Duration::from_secs(5)).await?, combined);

    let missing_hash = Sha256::try_from("f".repeat(64).as_str())?;
    assert!(matches!(
        blobs
            .assemble_chunks(proj, &[missing_hash], &scene_sha, 10, &scene_key)
            .await,
        Err(CloudError::ChunkMissing(_))
    ));
    Ok(())
}

#[tokio::test]
async fn gcs_metadata_mode_signs_v4_via_iam_and_rejects_remote_http() -> TestResult {
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/email",
            get(|| async { "meta-signer@example.test" }),
        )
        .route(
            "/v1/projects/-/serviceAccounts/{action}",
            post(|| async { Json(json!({"signedBlob": STANDARD.encode(b"\xde\xad\xbe\xef")})) }),
        );
    let base = serve(app).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let bad = GcsEndpoints {
        api_base: "http://storage.example.test/storage/v1".into(),
        upload_base: format!("{base}/upload/storage/v1"),
        sign_origin: base.clone(),
    };
    assert!(matches!(
        GcsBlobs::from_bucket("demo-bucket", auth.clone(), &bad),
        Err(CloudError::Config(_))
    ));

    let blobs = GcsBlobs::from_bucket(
        "demo-bucket",
        auth,
        &GcsEndpoints {
            api_base: format!("{base}/storage/v1"),
            upload_base: format!("{base}/upload/storage/v1"),
            sign_origin: "https://storage.googleapis.com".into(),
        },
    )?;
    let key = BlobKey::try_from("jobs/job-1/manifest.json")?;
    let md5 = Md5::try_from(hex_lower(&Md5Hasher::digest(b"abc")).as_str())?;
    let put = blobs.sign_put(&key, 3, &md5, 600).await?;
    assert!(put.url().ends_with("&X-Goog-Signature=deadbeef"));
    assert!(put.url().contains("meta-signer%40example.test"));
    Ok(())
}

#[tokio::test]
async fn gcs_412_conflict_verifies_digest_and_scopes_assembly() -> TestResult {
    let (blobs, state) = mock_gcs_blobs().await?;
    let proj = ProjectId::try_from("proj-one")?;
    let payload = b"legit chunk payload".to_vec();
    let sha = Sha256::try_from(hex_lower(&Sha256Hasher::digest(&payload)).as_str())?;
    let chunk_key = format!("chunks/{proj}/{sha}");

    seed_object(&state, &chunk_key, b"tampered-bytes!", 1).await;
    assert!(matches!(
        blobs.write_chunk(&proj, &sha, &payload, false).await,
        Err(CloudError::ChunkMismatch(_))
    ));
    seed_object(&state, &chunk_key, &payload, 2).await;
    blobs.write_chunk(&proj, &sha, &payload, false).await?;

    let wrong_target = BlobKey::try_from(format!("scenes/other-proj/{sha}/scene.blend"))?;
    let len = u64::try_from(payload.len())?;
    assert!(matches!(
        blobs
            .assemble_chunks(&proj, std::slice::from_ref(&sha), &sha, len, &wrong_target)
            .await,
        Err(CloudError::InvalidInput(_))
    ));
    let valid_target = BlobKey::try_from(format!("scenes/{proj}/{sha}/scene.blend"))?;
    assert!(matches!(
        blobs
            .assemble_chunks(&proj, std::slice::from_ref(&sha), &sha, 0, &valid_target)
            .await,
        Err(CloudError::InvalidInput(_))
    ));
    seed_object(&state, valid_target.as_ref(), b"corrupt-existing", 5).await;
    assert!(matches!(
        blobs
            .assemble_chunks(&proj, std::slice::from_ref(&sha), &sha, len, &valid_target)
            .await,
        Err(CloudError::ChunkMismatch(_))
    ));
    Ok(())
}

async fn seed_object(state: &BucketState, key: &str, data: &[u8], generation: u64) {
    state.lock().await.objects.insert(
        key.to_owned(),
        StoredEntry {
            data: data.to_vec(),
            generation,
            updated: "2020-01-01T00:00:00Z".into(),
        },
    );
}

#[tokio::test]
async fn gcs_prune_skips_412_when_chunk_generation_changes_concurrently() -> TestResult {
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(
            "/storage/v1/b/{bucket}/o",
            get(|| async {
                let hash = "a".repeat(64);
                Json(json!({
                    "items": [{
                        "name": format!("chunks/proj-one/{hash}"),
                        "generation": "7",
                        "updated": "2020-01-01T00:00:00Z"
                    }]
                }))
            }),
        )
        .route(
            "/storage/v1/b/{bucket}/o/{*key}",
            axum::routing::delete(|Query(q): Query<BTreeMap<String, String>>| async move {
                assert_eq!(q.get("ifGenerationMatch").map(String::as_str), Some("7"));
                StatusCode::PRECONDITION_FAILED
            }),
        );
    let base = serve(app).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let blobs = GcsBlobs::from_bucket(
        "demo-bucket",
        auth,
        &GcsEndpoints {
            api_base: format!("{base}/storage/v1"),
            upload_base: format!("{base}/upload/storage/v1"),
            sign_origin: base,
        },
    )?;
    assert_eq!(
        blobs.prune_expired_chunks(Duration::from_hours(1)).await?,
        0
    );
    Ok(())
}

async fn start_corrupt_2xx_gcs(payload: Vec<u8>) -> Result<GcsBlobs, Box<dyn std::error::Error>> {
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(
            "/storage/v1/b/{bucket}/o/{*key}",
            get(move || async move { (StatusCode::OK, Bytes::from(payload.clone())) }),
        )
        .route(
            "/upload/storage/v1/b/{bucket}/o",
            post(
                |Query(q): Query<BTreeMap<String, String>>, body: Bytes| async move {
                    let name = q.get("name").cloned().unwrap_or_default();
                    let wrong_same_len = vec![b'X'; body.len()];
                    let bad_md5 = STANDARD.encode(Md5Hasher::digest(&wrong_same_len));
                    (
                        StatusCode::OK,
                        Json(json!({
                            "name": name,
                            "size": body.len().to_string(),
                            "md5Hash": bad_md5,
                            "generation": "1"
                        })),
                    )
                },
            ),
        );
    let base = serve(app).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    Ok(GcsBlobs::from_bucket(
        "demo-bucket",
        auth,
        &GcsEndpoints {
            api_base: format!("{base}/storage/v1"),
            upload_base: format!("{base}/upload/storage/v1"),
            sign_origin: base,
        },
    )?)
}

#[tokio::test]
async fn gcs_rejects_same_length_md5_mismatch_on_2xx_and_412_for_chunks_and_assembly() -> TestResult
{
    let payload = b"legit-same-len".to_vec();
    let blobs = start_corrupt_2xx_gcs(payload.clone()).await?;
    let proj = ProjectId::try_from("proj-one")?;
    let sha = Sha256::try_from(hex_lower(&Sha256Hasher::digest(&payload)).as_str())?;
    assert!(matches!(
        blobs.write_chunk(&proj, &sha, &payload, false).await,
        Err(CloudError::ChunkMismatch(_))
    ));
    let target = BlobKey::try_from(format!("scenes/{proj}/{sha}/scene.blend"))?;
    assert!(matches!(
        blobs
            .assemble_chunks(
                &proj,
                std::slice::from_ref(&sha),
                &sha,
                u64::try_from(payload.len())?,
                &target,
            )
            .await,
        Err(CloudError::ChunkMismatch(_))
    ));

    let (blobs2, state2) = mock_gcs_blobs().await?;
    let same_len_different = b"ZZZZZ-same-len".to_vec();
    assert_eq!(same_len_different.len(), payload.len());
    seed_object(
        &state2,
        &format!("chunks/{proj}/{sha}"),
        &same_len_different,
        1,
    )
    .await;
    assert!(matches!(
        blobs2.write_chunk(&proj, &sha, &payload, false).await,
        Err(CloudError::ChunkMismatch(_))
    ));
    Ok(())
}

type ChunkStore = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

async fn handle_barrier_chunk_get(
    name: String,
    store: ChunkStore,
    gate: Arc<Mutex<Option<Arc<tokio::sync::Barrier>>>>,
    fail_key: Arc<Mutex<Option<String>>>,
) -> (StatusCode, Bytes) {
    if fail_key.lock().await.as_deref() == Some(name.as_str()) {
        return (
            StatusCode::NOT_FOUND,
            Bytes::from(format!("No such object: demo-bucket/{name}")),
        );
    }
    let barrier = gate.lock().await.clone();
    if let Some(barrier) = barrier
        && tokio::time::timeout(Duration::from_secs(3), barrier.wait())
            .await
            .is_err()
    {
        return (StatusCode::GATEWAY_TIMEOUT, Bytes::from_static(b"seq"));
    }
    match store.lock().await.get(&name).cloned() {
        Some(data) => (StatusCode::OK, Bytes::from(data)),
        None => (
            StatusCode::NOT_FOUND,
            Bytes::from(format!("No such object: demo-bucket/{name}")),
        ),
    }
}

async fn start_concurrent_chunk_gcs(
    store: ChunkStore,
    gate: Arc<Mutex<Option<Arc<tokio::sync::Barrier>>>>,
    fail_key: Arc<Mutex<Option<String>>>,
) -> Result<GcsBlobs, Box<dyn std::error::Error>> {
    let store_get = Arc::clone(&store);
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(
            "/storage/v1/b/demo-bucket/o/{*name}",
            get(move |Path(name): Path<String>| {
                handle_barrier_chunk_get(
                    name,
                    Arc::clone(&store_get),
                    Arc::clone(&gate),
                    Arc::clone(&fail_key),
                )
            }),
        )
        .route(
            "/upload/storage/v1/b/demo-bucket/o",
            post(
                move |Query(q): Query<BTreeMap<String, String>>, body: Bytes| {
                    let store = Arc::clone(&store);
                    async move {
                        let name = q.get("name").cloned().unwrap_or_default();
                        let md5_b64 = STANDARD.encode(Md5Hasher::digest(&body));
                        let size = body.len().to_string();
                        store.lock().await.insert(name.clone(), body.to_vec());
                        (
                            StatusCode::OK,
                            Json(json!({
                                "name": name, "size": size, "md5Hash": md5_b64, "generation": "1"
                            })),
                        )
                    }
                },
            ),
        );
    let base = serve(app).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    Ok(GcsBlobs::from_bucket(
        "demo-bucket",
        auth,
        &GcsEndpoints {
            api_base: format!("{base}/storage/v1"),
            upload_base: format!("{base}/upload/storage/v1"),
            sign_origin: base,
        },
    )?)
}

#[tokio::test]
async fn gcs_assemble_chunks_fetches_concurrently_preserves_order_and_fails_closed() -> TestResult {
    let proj = ProjectId::try_from("proj-par")?;
    let mut chunks = Vec::new();
    let mut shas = Vec::new();
    let mut full = Vec::new();
    for idx in 0..8u8 {
        let data = vec![b'A' + idx; 256];
        let sha = Sha256::try_from(hex_lower(&Sha256Hasher::digest(&data)).as_str())?;
        full.extend_from_slice(&data);
        chunks.push((format!("chunks/{proj}/{sha}"), data));
        shas.push(sha);
    }
    let expected_sha = Sha256::try_from(hex_lower(&Sha256Hasher::digest(&full)).as_str())?;
    let expected_len = u64::try_from(full.len())?;
    let store: ChunkStore = Arc::new(Mutex::new(chunks.into_iter().collect()));
    let gate = Arc::new(Mutex::new(Some(Arc::new(tokio::sync::Barrier::new(8)))));
    let fail_key = Arc::new(Mutex::new(None));
    let blobs =
        start_concurrent_chunk_gcs(Arc::clone(&store), Arc::clone(&gate), Arc::clone(&fail_key))
            .await?;
    let target = BlobKey::try_from(format!("scenes/{proj}/{expected_sha}/assembled.blend"))?;
    let stored = blobs
        .assemble_chunks(&proj, &shas, &expected_sha, expected_len, &target)
        .await?;
    assert_eq!(stored.size, expected_len);
    assert_eq!(
        store.lock().await.get(target.as_ref()).map(Vec::as_slice),
        Some(full.as_slice())
    );
    *gate.lock().await = None;
    let missing_sha = shas.get(3).ok_or("missing chunk 3")?.clone();
    *fail_key.lock().await = Some(format!("chunks/{proj}/{missing_sha}"));
    let target2 = BlobKey::try_from(format!("scenes/{proj}/{expected_sha}/failed.blend"))?;
    let err = blobs
        .assemble_chunks(&proj, &shas, &expected_sha, expected_len, &target2)
        .await;
    assert!(matches!(err, Err(CloudError::ChunkMissing(id)) if id == missing_sha.as_ref()));
    assert!(!store.lock().await.contains_key(target2.as_ref()));
    Ok(())
}

#[tokio::test]
async fn gcs_list_objects_enforces_request_timeout_on_stalled_response() -> TestResult {
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(
            "/storage/v1/b/demo-bucket/o",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Json(json!({"items": []}))
            }),
        );
    let base = serve(app).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let blobs = GcsBlobs::from_bucket(
        "demo-bucket",
        auth,
        &GcsEndpoints {
            api_base: format!("{base}/storage/v1"),
            upload_base: format!("{base}/upload/storage/v1"),
            sign_origin: base,
        },
    )?
    .with_request_timeout(Duration::from_millis(120));
    let started = std::time::Instant::now();
    let res = blobs.list_keys("chunks/").await;
    assert!(matches!(
        res,
        Err(CloudError::BlobsUnavailable(msg)) if msg.contains("Timeout")
    ));
    assert!(started.elapsed() < Duration::from_secs(2));
    Ok(())
}

#[tokio::test]
async fn gcs_assemble_chunks_fails_fast_on_chunk_1_error_while_chunk_0_stalls() -> TestResult {
    let proj = ProjectId::try_from("proj-fast")?;
    let d0 = vec![b'0'; 64];
    let d1 = vec![b'1'; 64];
    let s0 = Sha256::try_from(hex_lower(&Sha256Hasher::digest(&d0)).as_str())?;
    let s1 = Sha256::try_from(hex_lower(&Sha256Hasher::digest(&d1)).as_str())?;
    let mut full = d0;
    full.extend_from_slice(&d1);
    let expected_sha = Sha256::try_from(hex_lower(&Sha256Hasher::digest(&full)).as_str())?;
    let stall_key = format!("chunks/{proj}/{s0}");
    let fail_key = format!("chunks/{proj}/{s1}");
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(
            "/storage/v1/b/demo-bucket/o/{*name}",
            get(move |Path(name): Path<String>| {
                let stall_key = stall_key.clone();
                let fail_key = fail_key.clone();
                async move {
                    if name == stall_key {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        return (StatusCode::OK, Bytes::new());
                    }
                    if name == fail_key {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Bytes::from_static(b"500"),
                        );
                    }
                    (StatusCode::NOT_FOUND, Bytes::new())
                }
            }),
        );
    let base = serve(app).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let blobs = GcsBlobs::from_bucket(
        "demo-bucket",
        auth,
        &GcsEndpoints {
            api_base: format!("{base}/storage/v1"),
            upload_base: format!("{base}/upload/storage/v1"),
            sign_origin: base,
        },
    )?;
    let target = BlobKey::try_from(format!("scenes/{proj}/{expected_sha}/fast.blend"))?;
    let started = std::time::Instant::now();
    let res = blobs
        .assemble_chunks(&proj, &[s0, s1], &expected_sha, 128, &target)
        .await;
    assert!(matches!(
        res,
        Err(CloudError::BlobsUnavailable(msg)) if msg.contains("HTTP 500")
    ));
    assert!(started.elapsed() < Duration::from_secs(2));
    Ok(())
}
