use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use super::support::{Bootstrapped, TestResult, TestServer, bootstrap_metal};
use brender_client::{BrenderApi, ClientConfig, Overwrite};
use brender_protocol::{
    client::{
        JobRequest, KeyRequest, ProjectRequest, SceneChunkCommitRequest, SceneChunkPlanAnswer,
        SceneChunkPlanRequest, SceneChunkRef, SceneState, Scope,
    },
    host::HostPollRequest,
    types::{FrameNumber, OperationId, Positive, Sha256},
    wire::{ImageFormat, RenderSettingsIn},
};
use brender_server_local::routes::session_worker::picture_dimensions;
use reqwest::{
    Client, StatusCode,
    header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE, HeaderValue, RANGE, VARY},
};
use sha2::Digest;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

fn plain_http() -> TestResult<Client> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let tls = rustls::ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    Ok(Client::builder()
        .use_preconfigured_tls(tls)
        .no_proxy()
        .no_zstd()
        .no_gzip()
        .build()?)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn synthetic_blend(total_bytes: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(total_bytes);
    out.extend_from_slice(b"BLENDER-v503");
    let mut block_idx = 0u32;
    while out.len() < total_bytes {
        let tag = format!("MESH_BLOCK_{block_idx:04}_");
        out.extend_from_slice(tag.as_bytes());
        let pattern = [
            u8::try_from(block_idx % 251).unwrap_or(0),
            u8::try_from((block_idx * 7) % 251).unwrap_or(0),
            0,
            0,
        ];
        for _ in 0..256 {
            out.extend_from_slice(&pattern);
        }
        block_idx += 1;
    }
    out.truncate(total_bytes);
    out
}

struct CountingProxy {
    url: String,
    tx_bytes: Arc<AtomicU64>,
    rx_bytes: Arc<AtomicU64>,
    handle: tokio::task::JoinHandle<()>,
}

impl CountingProxy {
    async fn start(upstream_addr: String) -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let tx_bytes = Arc::new(AtomicU64::new(0));
        let rx_bytes = Arc::new(AtomicU64::new(0));
        let tx_clone = tx_bytes.clone();
        let rx_clone = rx_bytes.clone();
        let handle = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let target = upstream_addr.clone();
                let tx = tx_clone.clone();
                let rx = rx_clone.clone();
                tokio::spawn(async move {
                    if let Ok(server) = TcpStream::connect(target).await {
                        let _ = relay(client, server, tx, rx).await;
                    }
                });
            }
        });
        Ok(Self {
            url,
            tx_bytes,
            rx_bytes,
            handle,
        })
    }

    fn reset(&self) {
        self.tx_bytes.store(0, Ordering::SeqCst);
        self.rx_bytes.store(0, Ordering::SeqCst);
    }

    fn tx(&self) -> u64 {
        self.tx_bytes.load(Ordering::SeqCst)
    }

    fn stop(self) {
        self.handle.abort();
    }
}

async fn relay(
    client: TcpStream,
    server: TcpStream,
    tx: Arc<AtomicU64>,
    rx: Arc<AtomicU64>,
) -> std::io::Result<()> {
    let (mut cr, mut cw) = client.into_split();
    let (mut sr, mut sw) = server.into_split();
    let c2s = copy_counted(&mut cr, &mut sw, tx);
    let s2c = copy_counted(&mut sr, &mut cw, rx);
    let _ = tokio::join!(c2s, s2c);
    Ok(())
}

async fn copy_counted(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    counter: Arc<AtomicU64>,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            let _ = writer.shutdown().await;
            return Ok(());
        }
        counter.fetch_add(n as u64, Ordering::SeqCst);
        if let Some(slice) = buf.get(..n) {
            writer.write_all(slice).await?;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fastcdc_chunked_upload_achieves_80pct_first_and_90pct_edit_reduction() -> TestResult {
    let server = TestServer::start().await?;
    let env = bootstrap_metal(&server).await?;
    let upstream = server.url.trim_start_matches("http://").to_owned();
    let proxy = CountingProxy::start(upstream).await?;
    let api = BrenderApi::new(ClientConfig::new(&proxy.url, &env.project_key)?)?;
    let dir = tempfile::tempdir()?;

    let raw_v1 = synthetic_blend(512 * 1024);
    let p1 = dir.path().join("v1.blend");
    fs::write(&p1, &raw_v1)?;
    proxy.reset();
    let ans1 = api.upload_scene(&p1).await?;
    let wire_v1 = proxy.tx();
    assert_eq!(ans1.state, SceneState::Ready);
    assert_eq!(ans1.sha256.as_ref(), hex(&sha2::Sha256::digest(&raw_v1)));
    assert!(wire_v1 * 5 < raw_v1.len() as u64, "wire={wire_v1}");
    let dl1 = dir.path().join("dl1.blend");
    api.download_scene(&ans1.sha256, &dl1, Overwrite::Refuse)
        .await?;
    assert_eq!(fs::read(&dl1)?, raw_v1);

    let mut raw_v2 = raw_v1;
    let edit_offset = 200 * 1024;
    if let Some(slice) = raw_v2.get_mut(edit_offset..edit_offset + 1024) {
        for (i, byte) in slice.iter_mut().enumerate() {
            *byte = u8::try_from((i * 13 + 7) % 251).unwrap_or(0);
        }
    }
    let p2 = dir.path().join("v2.blend");
    fs::write(&p2, &raw_v2)?;
    proxy.reset();
    let ans2 = api.upload_scene(&p2).await?;
    let wire_v2 = proxy.tx();
    assert_eq!(ans2.state, SceneState::Ready);
    assert_eq!(ans2.sha256.as_ref(), hex(&sha2::Sha256::digest(&raw_v2)));
    assert!(wire_v2 * 10 < raw_v2.len() as u64, "wire={wire_v2}");
    let dl2 = dir.path().join("dl2.blend");
    api.download_scene(&ans2.sha256, &dl2, Overwrite::Refuse)
        .await?;
    assert_eq!(fs::read(&dl2)?, raw_v2);

    proxy.stop();
    server.shutdown().await;
    Ok(())
}

async fn assert_chunk_rejections(
    server: &TestServer,
    env: &Bootstrapped,
    http: &Client,
    chunk_sha: &Sha256,
) -> TestResult {
    let bomb_raw = vec![0x42u8; 1_048_577];
    let bomb_sha: Sha256 = hex(&sha2::Sha256::digest(&bomb_raw)).parse()?;
    let bomb_zstd = zstd_native::compress(&bomb_raw, 3)?;
    assert!(bomb_zstd.len() < 10_000);
    let bomb_resp = http
        .put(format!("{}/v1/scenes/chunks/{bomb_sha}", server.url))
        .bearer_auth(&env.project_key)
        .header(CONTENT_ENCODING, "zstd")
        .body(bomb_zstd)
        .send()
        .await?;
    assert_eq!(bomb_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let corrupt_resp = http
        .put(format!("{}/v1/scenes/chunks/{chunk_sha}", server.url))
        .bearer_auth(&env.project_key)
        .header(CONTENT_ENCODING, "zstd")
        .body(b"corrupt-zstd".to_vec())
        .send()
        .await?;
    assert_eq!(corrupt_resp.status(), StatusCode::BAD_REQUEST);

    let wrong_sha: Sha256 = "f".repeat(64).parse()?;
    let mismatch_resp = http
        .put(format!("{}/v1/scenes/chunks/{wrong_sha}", server.url))
        .bearer_auth(&env.project_key)
        .body(b"not-matching-hash".to_vec())
        .send()
        .await?;
    assert_eq!(mismatch_resp.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

async fn create_tenant_key(env: &Bootstrapped, id: &str) -> TestResult<String> {
    let _ = env
        .admin
        .admin_create_project(&ProjectRequest {
            project_id: id.parse()?,
            name: id.to_owned(),
        })
        .await?;
    Ok(env
        .admin
        .admin_create_key(&KeyRequest::Project {
            project_id: id.parse()?,
            scopes: vec![Scope::Render, Scope::Session],
        })
        .await?
        .key
        .expose()
        .clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chunk_isolation_zip_bomb_and_digest_mismatch_are_enforced() -> TestResult {
    let server = TestServer::start().await?;
    let env = bootstrap_metal(&server).await?;
    let http = plain_http()?;
    let key_b = create_tenant_key(&env, "tenant-b").await?;

    let chunk_data = b"BLENDER-tenant-a-chunk-payload".repeat(2500);
    let chunk_sha: Sha256 = hex(&sha2::Sha256::digest(&chunk_data)).parse()?;
    let put_a = http
        .put(format!("{}/v1/scenes/chunks/{chunk_sha}", server.url))
        .bearer_auth(&env.project_key)
        .header(CONTENT_ENCODING, "zstd")
        .body(zstd_native::compress(&chunk_data, 3)?)
        .send()
        .await?;
    assert_eq!(put_a.status(), StatusCode::NO_CONTENT);

    let size = Positive::try_from(i64::try_from(chunk_data.len())?)?;
    let plan_req = SceneChunkPlanRequest {
        sha256: chunk_sha.clone(),
        size,
        chunks: vec![SceneChunkRef {
            sha256: chunk_sha.clone(),
            size,
        }],
    };
    let plan_b: SceneChunkPlanAnswer = http
        .post(format!("{}/v1/scenes/chunks/plan", server.url))
        .bearer_auth(&key_b)
        .json(&plan_req)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        (plan_b.status, plan_b.missing),
        (SceneState::Uploading, vec![chunk_sha.clone()])
    );
    let commit_req = SceneChunkCommitRequest {
        sha256: chunk_sha.clone(),
        size,
        chunks: vec![chunk_sha.clone()],
    };
    let commit_b = http
        .post(format!("{}/v1/scenes/chunks/commit", server.url))
        .bearer_auth(&key_b)
        .json(&commit_req)
        .send()
        .await?;
    assert_eq!(commit_b.status(), StatusCode::CONFLICT);
    assert_chunk_rejections(&server, &env, &http, &chunk_sha).await?;
    server.shutdown().await;
    Ok(())
}

async fn assert_incompressible_blobs(server: &TestServer, http: &Client) -> TestResult {
    for (key, payload, expected_ct) in [
        (
            "pictures/t/1.jpg",
            b"\xff\xd8\xff\xe0jpegdata".as_slice(),
            "image/jpeg",
        ),
        (
            "pictures/t/1.webp",
            b"RIFF\x10\x00\x00\x00WEBPVP8 ".as_slice(),
            "image/webp",
        ),
        (
            "pictures/t/1.png",
            b"\x89PNG\r\n\x1a\npngdata".as_slice(),
            "image/png",
        ),
        (
            "scenes/zstd.blend",
            b"\x28\xb5\x2f\xfdzstdblend".as_slice(),
            "application/octet-stream",
        ),
    ] {
        let stored = server.services.blobs.write(key, payload)?;
        let url = server.services.blobs.sign_get(
            &stored,
            server.services.settings.url_seconds,
            server.services.now(),
        )?;
        let resp = http
            .get(&url)
            .header(ACCEPT_ENCODING, "zstd")
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_ENCODING), None, "{key}");
        assert_eq!(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some(expected_ct),
            "{key}"
        );
        assert_eq!(resp.bytes().await?.as_ref(), payload);
    }
    Ok(())
}

async fn assert_large_json_zstd_and_batch_formats(
    server: &TestServer,
    env: &Bootstrapped,
    http: &Client,
    api: &BrenderApi,
    scene_sha: &Sha256,
) -> TestResult {
    for _ in 0..8 {
        let _ = env
            .admin
            .admin_create_key(&KeyRequest::Project {
                project_id: "demo".parse()?,
                scopes: vec![Scope::Render, Scope::Session],
            })
            .await?;
    }
    let admin_key = fs::read_to_string(&server.admin_key_path)?;
    let json_resp = http
        .get(format!("{}/v1/admin/keys", server.url))
        .bearer_auth(admin_key.trim())
        .header(ACCEPT_ENCODING, "zstd")
        .send()
        .await?;
    assert_eq!(json_resp.status(), StatusCode::OK);
    assert_eq!(
        json_resp
            .headers()
            .get(CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("zstd")
    );
    let compressed_json = json_resp.bytes().await?;
    let plain_json = zstd_native::decompress(&compressed_json)?;
    assert!(compressed_json.len() < plain_json.len());
    assert!(env.admin.admin_list_keys().await?.keys.len() >= 8);
    assert_batch_formats_accepted(server, env, api, scene_sha).await
}

async fn assert_batch_formats_accepted(
    server: &TestServer,
    env: &Bootstrapped,
    api: &BrenderApi,
    scene_sha: &Sha256,
) -> TestResult {
    let host_api = server.api_with_key(&env.host_key)?;
    let _ = host_api
        .host_poll(
            &"mac-1".parse()?,
            &HostPollRequest {
                session_id: OperationId::random()?,
                previous_session_id: None,
                paused: false,
                blender_version: "5.3.1".parse()?,
                worker_protocol: Positive::try_from(4)?,
                running_execution_id: None,
            },
        )
        .await?;
    for fmt in [ImageFormat::Webp, ImageFormat::Jpeg] {
        let job = api
            .submit_job(
                &JobRequest {
                    pool: None,
                    provider: None,
                    region: None,
                    gpu: None,
                    scene_sha256: scene_sha.clone(),
                    frames: vec![FrameNumber::try_from(1)?],
                    render: RenderSettingsIn {
                        format: Some(fmt),
                        ..Default::default()
                    },
                    allow_scripts: false,
                    frame_timeout_seconds: None,
                    label: None,
                },
                &format!("batch-fmt-{fmt}"),
            )
            .await?;
        assert_eq!(job.format, fmt);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wire_zstd_compresses_blend_and_large_json_and_skips_incompressible_blobs() -> TestResult {
    let server = TestServer::start().await?;
    let env = bootstrap_metal(&server).await?;
    let http = plain_http()?;
    let api = server.api_with_key(&env.project_key)?;
    let raw_blend = synthetic_blend(256 * 1024);
    let uploaded = api.upload_scene_bytes(&raw_blend).await?;
    let download_url = api
        .scene(&uploaded.sha256)
        .await?
        .download
        .as_ref()
        .ok_or("missing download")?
        .url
        .expose()
        .to_string();

    let zstd_resp = http
        .get(&download_url)
        .header(ACCEPT_ENCODING, "zstd")
        .send()
        .await?;
    assert_eq!(zstd_resp.status(), StatusCode::OK);
    assert_eq!(
        zstd_resp
            .headers()
            .get(CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("zstd")
    );
    assert_eq!(
        zstd_resp.headers().get(VARY).and_then(|v| v.to_str().ok()),
        Some("Accept-Encoding")
    );
    let wire_bytes = zstd_resp.bytes().await?;
    assert!(wire_bytes.len() * 10 < raw_blend.len() * 3);
    assert_eq!(zstd_native::decompress(&wire_bytes)?, raw_blend);

    assert_incompressible_blobs(&server, &http).await?;
    assert_large_json_zstd_and_batch_formats(&server, &env, &http, &api, &uploaded.sha256).await?;
    server.shutdown().await;
    Ok(())
}

#[test]
fn server_webp_dimensions_parses_vp8_vp8l_vp8x_and_rejects_malformed() {
    let mut vp8 = b"RIFF\x16\x00\x00\x00WEBPVP8 \x0a\x00\x00\x00".to_vec();
    vp8.extend_from_slice(&[0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]);
    assert_eq!(
        picture_dimensions(ImageFormat::Webp, &vp8),
        Some((320, 240))
    );

    let mut vp8l = b"RIFF\x11\x00\x00\x00WEBPVP8L\x05\x00\x00\x00".to_vec();
    let bits: u32 = (640 - 1) | ((480 - 1) << 14);
    vp8l.push(0x2f);
    vp8l.extend_from_slice(&bits.to_le_bytes());
    assert_eq!(
        picture_dimensions(ImageFormat::Webp, &vp8l),
        Some((640, 480))
    );

    let mut extended = b"RIFF\x16\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00".to_vec();
    extended.extend_from_slice(&[0x10, 0, 0, 0, 0x7f, 0x07, 0x00, 0x37, 0x04, 0x00]);
    assert_eq!(
        picture_dimensions(ImageFormat::Webp, &extended),
        Some((1920, 1080))
    );

    assert_eq!(picture_dimensions(ImageFormat::Webp, b"RIFFshort"), None);
    let truncated = vp8.get(..vp8.len() - 1).unwrap_or(&[]);
    assert_eq!(picture_dimensions(ImageFormat::Webp, truncated), None);
    let zero_vp8x =
        b"RIFF\x16\x00\x00\x00WEBPVP8X\x00\x00\x00\x00\x10\x00\x00\x00\x7f\x07\x00\x37\x04\x00";
    assert_eq!(picture_dimensions(ImageFormat::Webp, zero_vp8x), None);
    let short_vp8x =
        b"RIFF\x16\x00\x00\x00WEBPVP8X\x09\x00\x00\x00\x10\x00\x00\x00\x7f\x07\x00\x37\x04\x00";
    assert_eq!(picture_dimensions(ImageFormat::Webp, short_vp8x), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chunk_routes_enforce_rbac_revocation_strict_headers_and_ready_size_match() -> TestResult {
    let server = TestServer::start().await?;
    let env = bootstrap_metal(&server).await?;
    let http = plain_http()?;
    let admin_key = fs::read_to_string(&server.admin_key_path)?
        .trim()
        .to_owned();
    let revoked_info = env
        .admin
        .admin_create_key(&KeyRequest::Project {
            project_id: "demo".parse()?,
            scopes: vec![Scope::Render, Scope::Session],
        })
        .await?;
    let revoked_key = revoked_info.key.expose().clone();
    let _ = env.admin.admin_revoke_key(&revoked_info.key_id).await?;

    let chunk = b"BLENDER-auth-and-header-test-chunk".repeat(100);
    let sha: Sha256 = hex(&sha2::Sha256::digest(&chunk)).parse()?;
    let size = Positive::try_from(i64::try_from(chunk.len())?)?;
    for (token, expected) in [
        (admin_key.as_str(), StatusCode::FORBIDDEN),
        (env.view_key.as_str(), StatusCode::FORBIDDEN),
        (env.host_key.as_str(), StatusCode::FORBIDDEN),
        (revoked_key.as_str(), StatusCode::UNAUTHORIZED),
    ] {
        assert_chunk_rbac_entry(&server, &http, token, expected, &sha, size).await?;
    }
    assert_strict_chunk_headers(&server, &env, &http, &chunk, &sha).await?;
    assert_ready_scene_size_mismatch(&server, &env, &http, &chunk, &sha, size).await?;
    server.shutdown().await;
    Ok(())
}

async fn assert_chunk_rbac_entry(
    server: &TestServer,
    http: &Client,
    token: &str,
    expected: StatusCode,
    sha: &Sha256,
    size: Positive,
) -> TestResult {
    let plan = http
        .post(format!("{}/v1/scenes/chunks/plan", server.url))
        .bearer_auth(token)
        .json(&SceneChunkPlanRequest {
            sha256: sha.clone(),
            size,
            chunks: vec![SceneChunkRef {
                sha256: sha.clone(),
                size,
            }],
        })
        .send()
        .await?;
    assert_eq!(plan.status(), expected);
    let put = http
        .put(format!("{}/v1/scenes/chunks/{sha}", server.url))
        .bearer_auth(token)
        .body(b"x".to_vec())
        .send()
        .await?;
    assert_eq!(put.status(), expected);
    let commit = http
        .post(format!("{}/v1/scenes/chunks/commit", server.url))
        .bearer_auth(token)
        .json(&SceneChunkCommitRequest {
            sha256: sha.clone(),
            size,
            chunks: vec![sha.clone()],
        })
        .send()
        .await?;
    assert_eq!(commit.status(), expected);
    Ok(())
}

async fn assert_strict_chunk_headers(
    server: &TestServer,
    env: &Bootstrapped,
    http: &Client,
    chunk: &[u8],
    sha: &Sha256,
) -> TestResult {
    let dup_hdr = http
        .put(format!("{}/v1/scenes/chunks/{sha}", server.url))
        .bearer_auth(&env.project_key)
        .header(CONTENT_ENCODING, "zstd")
        .header(CONTENT_ENCODING, "zstd")
        .body(zstd_native::compress(chunk, 3)?)
        .send()
        .await?;
    assert_eq!(dup_hdr.status(), StatusCode::BAD_REQUEST);

    let non_utf8 = HeaderValue::from_bytes(b"\xff\xfe")?;
    let bad_utf8 = http
        .put(format!("{}/v1/scenes/chunks/{sha}", server.url))
        .bearer_auth(&env.project_key)
        .header(CONTENT_ENCODING, non_utf8)
        .body(chunk.to_vec())
        .send()
        .await?;
    assert_eq!(bad_utf8.status(), StatusCode::BAD_REQUEST);

    let conflicting_plan = http
        .post(format!("{}/v1/scenes/chunks/plan", server.url))
        .bearer_auth(&env.project_key)
        .json(&serde_json::json!({
            "sha256": sha, "size": 300,
            "chunks": [{"sha256": sha, "size": 100}, {"sha256": sha, "size": 200}]
        }))
        .send()
        .await?;
    assert_eq!(conflicting_plan.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

async fn assert_ready_scene_size_mismatch(
    server: &TestServer,
    env: &Bootstrapped,
    http: &Client,
    chunk: &[u8],
    sha: &Sha256,
    size: Positive,
) -> TestResult {
    let api = server.api_with_key(&env.project_key)?;
    let _ = api.upload_scene_bytes(chunk).await?;
    let wrong_size = Positive::try_from(i64::from(size) + 1)?;
    let plan_mismatch = http
        .post(format!("{}/v1/scenes/chunks/plan", server.url))
        .bearer_auth(&env.project_key)
        .json(&SceneChunkPlanRequest {
            sha256: sha.clone(),
            size: wrong_size,
            chunks: vec![SceneChunkRef {
                sha256: sha.clone(),
                size: wrong_size,
            }],
        })
        .send()
        .await?;
    assert_eq!(plan_mismatch.status(), StatusCode::CONFLICT);

    let commit_mismatch = http
        .post(format!("{}/v1/scenes/chunks/commit", server.url))
        .bearer_auth(&env.project_key)
        .json(&SceneChunkCommitRequest {
            sha256: sha.clone(),
            size: wrong_size,
            chunks: vec![sha.clone()],
        })
        .send()
        .await?;
    assert_eq!(commit_mismatch.status(), StatusCode::CONFLICT);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q0_head_range_skip_zstd_json_sets_vary_and_gc_prunes_expired_chunks() -> TestResult {
    let server = TestServer::start().await?;
    let env = bootstrap_metal(&server).await?;
    let http = plain_http()?;
    let raw_blend = synthetic_blend(128 * 1024);
    let api = server.api_with_key(&env.project_key)?;
    let uploaded = api.upload_scene_bytes(&raw_blend).await?;
    let url = api
        .scene(&uploaded.sha256)
        .await?
        .download
        .as_ref()
        .ok_or("missing download")?
        .url
        .expose()
        .to_string();

    let q0 = http
        .get(&url)
        .header(ACCEPT_ENCODING, "zstd;q=0")
        .send()
        .await?;
    assert_eq!(q0.headers().get(CONTENT_ENCODING), None);
    assert_eq!(q0.bytes().await?.as_ref(), raw_blend.as_slice());

    let head = http
        .head(&url)
        .header(ACCEPT_ENCODING, "zstd")
        .send()
        .await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers().get(CONTENT_ENCODING), None);

    let ranged = http
        .get(&url)
        .header(ACCEPT_ENCODING, "zstd")
        .header(RANGE, "bytes=0-15")
        .send()
        .await?;
    assert_eq!(ranged.headers().get(CONTENT_ENCODING), None);

    let identity_json = http
        .get(format!("{}/v1/health", server.url))
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await?;
    assert_eq!(identity_json.headers().get(CONTENT_ENCODING), None);
    assert_eq!(
        identity_json
            .headers()
            .get(VARY)
            .and_then(|v| v.to_str().ok()),
        Some("Accept-Encoding")
    );

    assert_chunk_retention_gc(&server)?;
    server.shutdown().await;
    Ok(())
}

fn assert_chunk_retention_gc(server: &TestServer) -> TestResult {
    let old_sha = "a".repeat(64);
    let fresh_sha = "b".repeat(64);
    server
        .services
        .blobs
        .write_chunk("gc-old", &old_sha, b"old")?;
    server
        .services
        .blobs
        .write_chunk("gc-fresh", &fresh_sha, b"new")?;
    let old_path = server
        .blobs_dir
        .join("chunks")
        .join("gc-old")
        .join(&old_sha);
    fs::File::options()
        .write(true)
        .open(&old_path)?
        .set_modified(SystemTime::now() - Duration::from_secs(7200))?;
    let removed = server
        .services
        .blobs
        .prune_expired_chunks(Duration::from_secs(3600))?;
    assert_eq!(removed, 1);
    assert!(!old_path.exists());
    assert!(!server.blobs_dir.join("chunks").join("gc-old").exists());
    assert!(server.services.blobs.has_chunk("gc-fresh", &fresh_sha)?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chunk_gc_ignores_symlinked_root_and_plan_refreshes_chunk_mtime() -> TestResult {
    let server = TestServer::start().await?;
    let env = bootstrap_metal(&server).await?;
    let http = plain_http()?;

    let payload = b"BLENDER-refresh-mtime-before-gc-commit".repeat(64);
    let sha: Sha256 = hex(&sha2::Sha256::digest(&payload)).parse()?;
    let size = Positive::try_from(i64::try_from(payload.len())?)?;
    let put = http
        .put(format!("{}/v1/scenes/chunks/{sha}", server.url))
        .bearer_auth(&env.project_key)
        .body(payload)
        .send()
        .await?;
    assert_eq!(put.status(), StatusCode::NO_CONTENT);

    let demo_dir = server.blobs_dir.join("chunks").join("demo");
    let chunk_path = demo_dir.join(sha.as_ref());
    let non_hash_path = demo_dir.join("not-a-sha256.tmp");
    fs::write(&non_hash_path, b"keep")?;
    let old_time = SystemTime::now() - Duration::from_secs(7200);
    for p in [&chunk_path, &non_hash_path] {
        fs::File::options()
            .write(true)
            .open(p)?
            .set_modified(old_time)?;
    }
    assert_plan_refreshes_and_commits(
        &server,
        &env,
        &http,
        &sha,
        size,
        &chunk_path,
        &non_hash_path,
    )
    .await?;
    assert_symlink_chunks_root_refused().await?;
    server.shutdown().await;
    Ok(())
}

async fn assert_plan_refreshes_and_commits(
    server: &TestServer,
    env: &Bootstrapped,
    http: &Client,
    sha: &Sha256,
    size: Positive,
    chunk_path: &std::path::Path,
    non_hash_path: &std::path::Path,
) -> TestResult {
    let plan: SceneChunkPlanAnswer = http
        .post(format!("{}/v1/scenes/chunks/plan", server.url))
        .bearer_auth(&env.project_key)
        .json(&SceneChunkPlanRequest {
            sha256: sha.clone(),
            size,
            chunks: vec![SceneChunkRef {
                sha256: sha.clone(),
                size,
            }],
        })
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(plan.status, SceneState::Uploading);
    assert_eq!(plan.missing, Vec::<Sha256>::new());

    let removed = server
        .services
        .blobs
        .prune_expired_chunks(Duration::from_secs(3600))?;
    assert_eq!(removed, 0);
    assert!(chunk_path.exists());
    assert!(non_hash_path.exists());

    let commit = http
        .post(format!("{}/v1/scenes/chunks/commit", server.url))
        .bearer_auth(&env.project_key)
        .json(&SceneChunkCommitRequest {
            sha256: sha.clone(),
            size,
            chunks: vec![sha.clone()],
        })
        .send()
        .await?;
    assert_eq!(commit.status(), StatusCode::OK);
    let answer: brender_protocol::client::SceneAnswer = commit.json().await?;
    assert_eq!(answer.state, SceneState::Ready);
    Ok(())
}

async fn assert_symlink_chunks_root_refused() -> TestResult {
    #[cfg(unix)]
    {
        let server = TestServer::start().await?;
        let outside = tempfile::tempdir()?;
        let outside_proj = outside.path().join("victim");
        fs::create_dir_all(&outside_proj)?;
        let victim_sha = "c".repeat(64);
        let victim_file = outside_proj.join(&victim_sha);
        fs::write(&victim_file, b"outside-data")?;
        fs::File::options()
            .write(true)
            .open(&victim_file)?
            .set_modified(SystemTime::now() - Duration::from_secs(7200))?;
        std::os::unix::fs::symlink(outside.path(), server.blobs_dir.join("chunks"))?;
        let removed = server
            .services
            .blobs
            .prune_expired_chunks(Duration::from_secs(60))?;
        assert_eq!(removed, 0);
        assert!(victim_file.exists());
        server.shutdown().await;
    }
    Ok(())
}
