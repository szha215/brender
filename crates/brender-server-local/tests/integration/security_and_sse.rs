use std::{
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::unix::fs::PermissionsExt,
    time::Duration,
};

use axum::{
    extract::State,
    http::{HeaderMap, header::AUTHORIZATION},
    response::IntoResponse,
};
use brender_client::{BrenderApi, ClientError, SettleMode, WaitOutcome, read_private_key};
use brender_core::settings::Settings;
use brender_protocol::{
    client::{
        CommandRequest, JobRequest, KeyRequest, PauseRequest, PoolStatus, ProjectRequest, Scope,
        SessionRequest, SessionState, fleet::FleetEvent,
    },
    types::{Dimension, FrameNumber, OperationId, Positive, Samples, UtcTime},
    wire::{CommandKind, ImageFormat, RenderSettingsIn},
};
use brender_server_local::{
    ServerError, Services, resolve_bind_addr,
    routes::{health::fleet_events, session_worker::picture_dimensions},
    serve_with_shutdown_timeout,
};
use futures_util::TryStreamExt;
use http_body_util::BodyExt;
use reqwest::{Client, StatusCode};
use tokio::{io::AsyncWriteExt, net::TcpListener};
use tokio_util::sync::CancellationToken;

use super::support::{Bootstrapped, TestResult, TestServer, bootstrap_metal, spawn_host_loop};

fn plain_http_client() -> TestResult<Client> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let tls = rustls::ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    Ok(Client::builder()
        .use_preconfigured_tls(tls)
        .no_proxy()
        .build()?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_project_sse_isolation_replay_and_revocation_wakes() -> TestResult {
    let server = TestServer::start().await?;
    let env = bootstrap_metal(&server).await?;
    let host_stop = CancellationToken::new();
    let host_task = spawn_host_loop(&server, &env.host_key, host_stop.clone())?;
    let proj_a = server.api_with_key(&env.project_key)?;
    wait_for_pool_ready(&proj_a).await?;
    let proj_b_key = create_project_key(&env.admin, "beta", "Beta").await?;
    let proj_b = server.api_with_key(&proj_b_key)?;
    let mut b_sse = proj_b.fleet_events(None).await?;
    let mut admin_sse = env.admin.fleet_events(None).await?;
    let initial_b = next_event(&mut b_sse, Duration::from_secs(5)).await?;
    assert!(matches!(initial_b.event, FleetEvent::Snapshot(ref s) if s.workers.is_empty()));
    let initial_admin = next_event(&mut admin_sse, Duration::from_secs(5)).await?;
    let replay_cursor = initial_admin.id.clone();
    let session_id = start_ready_session(&server, &proj_a).await?;
    assert_project_b_sees_no_leak(&proj_b, &mut b_sse, &mut admin_sse).await?;
    if let Some(last_id) = replay_cursor.as_deref() {
        assert_last_event_id_replay(&env.admin, last_id).await?;
    }
    assert_revocation_closes_sse_and_long_poll(&server, &env.admin, &session_id).await?;
    assert_revoked_key_drops_queued_replay_events(&server, &env.admin).await?;
    assert_cross_project_404(&server, &proj_a, &proj_b, &proj_b_key, &session_id).await?;
    host_stop.cancel();
    let _ = host_task.await;
    server.shutdown().await;
    Ok(())
}

async fn create_project_key(admin: &BrenderApi, id: &str, name: &str) -> TestResult<String> {
    let _ = admin
        .admin_create_project(&ProjectRequest {
            project_id: id.parse()?,
            name: name.into(),
        })
        .await?;
    Ok(admin
        .admin_create_key(&KeyRequest::Project {
            project_id: id.parse()?,
            scopes: vec![Scope::Render, Scope::Session],
        })
        .await?
        .key
        .expose()
        .clone())
}

async fn next_event(
    sse: &mut brender_client::FleetEventStream,
    limit: Duration,
) -> TestResult<brender_client::FleetEventEnvelope> {
    tokio::time::timeout(limit, sse.try_next())
        .await??
        .ok_or_else(|| "unexpected SSE close".into())
}

async fn start_ready_session(
    server: &TestServer,
    client: &BrenderApi,
) -> TestResult<brender_protocol::types::SessionId> {
    let scene_path = server.dir.path().join("iso.blend");
    fs::write(&scene_path, b"BLENDER-initial")?;
    let uploaded = client.upload_scene(&scene_path).await?;
    let started = client
        .start_session(
            &SessionRequest {
                pool: Some("mac-1".parse()?),
                provider: None,
                region: None,
                gpu: None,
                scene_sha256: uploaded.sha256,
                minutes: Some(Positive::try_from(10)?),
                allow_scripts: false,
                label: Some("iso-sess".parse()?),
            },
            "iso-session-key-1",
        )
        .await?;
    let WaitOutcome::Finished(ready) = client
        .wait_for_session(
            &started.session_id,
            SettleMode::UntilOpen,
            Duration::from_secs(30),
            |_| {},
        )
        .await?
    else {
        return Err("session did not become ready".into());
    };
    assert_eq!(ready.state, SessionState::Ready);
    Ok(started.session_id)
}

async fn assert_project_b_sees_no_leak(
    proj_b: &BrenderApi,
    b_sse: &mut brender_client::FleetEventStream,
    admin_sse: &mut brender_client::FleetEventStream,
) -> TestResult {
    let b_fleet = proj_b.fleet().await?;
    assert_eq!(b_fleet.workers.len(), 0);
    assert!(
        b_fleet
            .hosts
            .iter()
            .all(|h| i64::from(h.active_workers) == 0)
    );
    let mut saw_admin_activity = false;
    for _ in 0..16 {
        let Ok(Ok(Some(env))) =
            tokio::time::timeout(Duration::from_millis(250), admin_sse.try_next()).await
        else {
            break;
        };
        if matches!(
            env.event,
            FleetEvent::WorkerUpdated(_) | FleetEvent::HostUpdated(_)
        ) {
            saw_admin_activity = true;
        }
    }
    assert!(saw_admin_activity);
    while let Ok(Ok(Some(ev))) =
        tokio::time::timeout(Duration::from_millis(400), b_sse.try_next()).await
    {
        match ev.event {
            FleetEvent::HostUpdated(host) => assert_eq!(i64::from(host.active_workers), 0),
            FleetEvent::WorkerUpdated(_) => {
                return Err("project B received project A worker event".into());
            }
            FleetEvent::Snapshot(snap) => {
                assert_eq!(snap.workers.len(), 0);
                assert!(snap.hosts.iter().all(|h| i64::from(h.active_workers) == 0));
            }
            FleetEvent::Heartbeat { .. } => {}
        }
    }
    Ok(())
}

async fn assert_last_event_id_replay(admin: &BrenderApi, last_id: &str) -> TestResult {
    let mut replayed = admin.fleet_events(Some(last_id)).await?;
    let first = next_event(&mut replayed, Duration::from_secs(3)).await?;
    assert!(matches!(
        first.event,
        FleetEvent::HostUpdated(_) | FleetEvent::WorkerUpdated(_)
    ));
    Ok(())
}

async fn assert_revocation_closes_sse_and_long_poll(
    server: &TestServer,
    admin: &BrenderApi,
    session_id: &brender_protocol::types::SessionId,
) -> TestResult {
    let temp = admin
        .admin_create_key(&KeyRequest::Project {
            project_id: "demo".parse()?,
            scopes: vec![Scope::Render, Scope::Session],
        })
        .await?;
    let temp_api = server.api_with_key(temp.key.expose())?;
    let mut sse = temp_api.fleet_events(None).await?;
    let _ = next_event(&mut sse, Duration::from_secs(5)).await?;
    let snap = temp_api.session_status(session_id).await?;
    let poll_api = temp_api.clone();
    let sid = session_id.clone();
    let cursor = snap.cursor.clone();
    let poll_task = tokio::spawn(async move {
        poll_api
            .session_status_wait(&sid, Some(&cursor), Duration::from_secs(20))
            .await
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    let _ = admin.admin_revoke_key(&temp.key_id).await?;
    let close_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let left = close_deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Err("SSE stream stayed open after key revocation".into());
        }
        if tokio::time::timeout(left, sse.try_next()).await??.is_none() {
            break;
        }
    }
    let poll_result = tokio::time::timeout(Duration::from_secs(3), poll_task).await??;
    assert!(matches!(poll_result, Err(ClientError::Unauthorized)));
    assert!(matches!(
        temp_api.session_status(session_id).await,
        Err(ClientError::Unauthorized)
    ));
    Ok(())
}

async fn assert_revoked_key_drops_queued_replay_events(
    server: &TestServer,
    admin: &BrenderApi,
) -> TestResult {
    let replay_key = admin.admin_create_key(&KeyRequest::View).await?;
    let seq_before = server.services.fleet.current_seq();
    let _ = admin
        .admin_pause(&PauseRequest {
            stop_workers: false,
        })
        .await?;
    let _ = admin.admin_resume().await?;
    let _ = admin
        .admin_pause(&PauseRequest {
            stop_workers: false,
        })
        .await?;
    let _ = admin.admin_resume().await?;
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        format!("Bearer {}", replay_key.key.expose()).parse()?,
    );
    headers.insert("last-event-id", seq_before.to_string().parse()?);
    let sse = fleet_events(State(server.services.clone()), headers).await?;
    let mut body = sse.into_response().into_body();
    let first = body.frame().await.transpose()?;
    assert!(first.is_some());
    let _ = admin.admin_revoke_key(&replay_key.key_id).await?;
    let second = body.frame().await.transpose()?;
    assert!(second.is_none());
    Ok(())
}

async fn submit_isolation_job(
    proj_a: &BrenderApi,
    scene_sha256: brender_protocol::types::Sha256,
) -> TestResult<brender_protocol::types::JobId> {
    let job = proj_a
        .submit_job(
            &JobRequest {
                pool: Some("mac-1".parse()?),
                provider: None,
                region: None,
                gpu: None,
                scene_sha256,
                frames: vec![FrameNumber::try_from(1)?],
                render: RenderSettingsIn {
                    width: Some(Dimension::try_from(16)?),
                    height: Some(Dimension::try_from(16)?),
                    samples: Some(Samples::try_from(4)?),
                    camera: None,
                    format: Some(ImageFormat::Png),
                },
                allow_scripts: false,
                frame_timeout_seconds: None,
                label: None,
            },
            "iso-job-key-1",
        )
        .await?;
    Ok(job.job_id)
}

async fn assert_cross_project_404(
    server: &TestServer,
    proj_a: &BrenderApi,
    proj_b: &BrenderApi,
    proj_b_key: &str,
    session_id: &brender_protocol::types::SessionId,
) -> TestResult {
    let scene_path = server.dir.path().join("iso.blend");
    let uploaded = proj_a.upload_scene(&scene_path).await?;
    let cmd = proj_a
        .submit_command(
            session_id,
            &CommandRequest {
                command_id: OperationId::random()?,
                generation: Positive::try_from(1)?,
                kind: CommandKind::Run,
                code: "print(1)".into(),
                preview: None,
                timeout_seconds: None,
            },
            None,
        )
        .await?;
    let job_id = submit_isolation_job(proj_a, uploaded.sha256).await?;
    let http = plain_http_client()?;
    let frames_resp = http
        .get(format!("{}/v1/jobs/{job_id}/frames", server.url))
        .bearer_auth(proj_b_key)
        .send()
        .await?;
    assert_eq!(frames_resp.status(), StatusCode::NOT_FOUND);
    assert!(matches!(
        proj_b.job_status(&job_id).await,
        Err(ClientError::NotFound)
    ));
    assert!(matches!(
        proj_b.session_status(session_id).await,
        Err(ClientError::NotFound)
    ));
    assert!(matches!(
        proj_b
            .list_commands(session_id, brender_protocol::types::Count::default())
            .await,
        Err(ClientError::NotFound)
    ));
    assert!(matches!(
        proj_b
            .read_command(
                session_id,
                &cmd.command_id,
                brender_client::PictureDelivery::Omit
            )
            .await,
        Err(ClientError::NotFound)
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permissions_bind_guards_bounded_shutdown_expired_urls_and_dimensions() -> TestResult {
    let server = TestServer::start().await?;
    let env = bootstrap_metal(&server).await?;
    let http = plain_http_client()?;
    check_private_permissions_and_blob_headers(&server, &env, &http).await?;
    check_new_false_and_bind_guards(&server)?;
    check_bounded_graceful_shutdown().await?;
    check_picture_dimension_parser();
    server.shutdown().await;
    Ok(())
}

async fn check_private_permissions_and_blob_headers(
    server: &TestServer,
    env: &Bootstrapped,
    http: &Client,
) -> TestResult {
    let client = server.api_with_key(&env.project_key)?;
    let scene_path = server.dir.path().join("perm.blend");
    fs::write(&scene_path, b"BLENDER-permissions-test")?;
    let uploaded = client.upload_scene(&scene_path).await?;
    assert_eq!(
        server.sqlite_path.metadata()?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        server.blobs_dir.metadata()?.permissions().mode() & 0o777,
        0o700
    );
    let data_dir = server.blobs_dir.join(".data");
    assert_eq!(data_dir.metadata()?.permissions().mode() & 0o777, 0o700);
    let mut found_blob = false;
    for entry in fs::read_dir(&data_dir)? {
        let entry = entry?;
        assert_eq!(entry.metadata()?.permissions().mode() & 0o777, 0o600);
        found_blob = true;
    }
    assert!(found_blob);
    let stored = server
        .services
        .state
        .read_scene("demo", uploaded.sha256.as_ref())?
        .and_then(|s| s.object)
        .ok_or("missing stored scene object")?;
    let valid_url = server
        .services
        .blobs
        .sign_get(&stored, 60, UtcTime::now())?;
    let resp = http.get(&valid_url).send().await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok()),
        Some("24")
    );
    let past = UtcTime::now()
        .checked_sub(Duration::from_secs(60))
        .map_err(|_| "time math")?;
    let expired = server.services.blobs.sign_get(&stored, 1, past)?;
    let expired_resp = http.get(&expired).send().await?;
    assert_eq!(expired_resp.status(), StatusCode::FORBIDDEN);
    Ok(())
}

fn check_new_false_and_bind_guards(server: &TestServer) -> TestResult {
    let missing_dir = tempfile::tempdir()?;
    let missing_db = Settings::from_toml(&format!(
        "public_url = \"http://127.0.0.1:8680\"\nstate_backend = \"sqlite\"\nblob_backend = \"localfs\"\nsqlite_path = {}\nblob_folder = {}\n\n[[pools]]\npool_id = \"mac-1\"\nbackend = \"metal\"\nregion = \"local\"\ngpu = \"metal\"\ncpu = 8\nmemory_gib = 16\nmax_workers = 1\nenabled = true\n",
        serde_json::json!(missing_dir.path().join("absent.sqlite3").to_string_lossy()),
        serde_json::json!(missing_dir.path().join("blobs").to_string_lossy()),
    ))?;
    assert!(matches!(
        Services::open(missing_db, false),
        Err(ServerError::Config(msg)) if msg.contains("add --new")
    ));
    let missing_data = Settings::from_toml(&format!(
        "public_url = \"http://127.0.0.1:8680\"\nstate_backend = \"sqlite\"\nblob_backend = \"localfs\"\nsqlite_path = {}\nblob_folder = {}\n\n[[pools]]\npool_id = \"mac-1\"\nbackend = \"metal\"\nregion = \"local\"\ngpu = \"metal\"\ncpu = 8\nmemory_gib = 16\nmax_workers = 1\nenabled = true\n",
        serde_json::json!(server.sqlite_path.to_string_lossy()),
        serde_json::json!(missing_dir.path().join("no-blobs").to_string_lossy()),
    ))?;
    assert!(matches!(
        Services::open(missing_data, false),
        Err(ServerError::Config(msg)) if msg.contains("disk missing")
    ));
    let https_settings = Settings::from_toml(
        "public_url = \"https://render.example.invalid\"\nstate_backend = \"sqlite\"\nblob_backend = \"localfs\"\nsqlite_path = \"/tmp/s.sqlite3\"\nblob_folder = \"/tmp/b\"\n\n[[pools]]\npool_id = \"mac-1\"\nbackend = \"metal\"\nregion = \"local\"\ngpu = \"metal\"\ncpu = 8\nmemory_gib = 16\nmax_workers = 1\nenabled = true\n",
    )?;
    assert!(matches!(
        resolve_bind_addr(&https_settings, Some("0.0.0.0:8680")),
        Err(ServerError::Config(msg)) if msg.contains("loopback")
    ));
    assert_eq!(
        resolve_bind_addr(&https_settings, Some("127.0.0.1:8681"))?,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8681)
    );
    Ok(())
}

async fn check_bounded_graceful_shutdown() -> TestResult {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let settings = Settings::from_toml(&format!(
        "public_url = \"http://{addr}\"\nstate_backend = \"sqlite\"\nblob_backend = \"localfs\"\nsqlite_path = {}\nblob_folder = {}\n\n[[pools]]\npool_id = \"mac-1\"\nbackend = \"metal\"\nregion = \"local\"\ngpu = \"metal\"\ncpu = 8\nmemory_gib = 16\nmax_workers = 1\nenabled = true\n",
        serde_json::json!(dir.path().join("s.sqlite3").to_string_lossy()),
        serde_json::json!(dir.path().join("b").to_string_lossy()),
    ))?;
    let (services, admin_key_path) = Services::open(settings, true)?;
    let admin_key = read_private_key(&admin_key_path.ok_or("missing admin key")?)?;
    let stop = CancellationToken::new();
    let stop_srv = stop.clone();
    let srv = tokio::spawn(async move {
        serve_with_shutdown_timeout(services, listener, stop_srv, Duration::from_millis(200)).await
    });
    let mut stalled = tokio::net::TcpStream::connect(addr).await?;
    let req = format!(
        "POST /v1/admin/projects HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: 4096\r\n\r\n{{\"project_id\":\"stalled",
        admin_key.expose()
    );
    stalled.write_all(req.as_bytes()).await?;
    tokio::time::sleep(Duration::from_millis(80)).await;
    stop.cancel();
    let finished = tokio::time::timeout(Duration::from_secs(2), srv).await??;
    assert!(finished.is_ok());
    drop(stalled);
    Ok(())
}

fn check_picture_dimension_parser() {
    let mut valid_jpeg = vec![0xff, 0xd8, 0xff, 0xc0, 0x00, 0x0b, 0x08];
    valid_jpeg.extend_from_slice(&12u16.to_be_bytes());
    valid_jpeg.extend_from_slice(&16u16.to_be_bytes());
    valid_jpeg.extend_from_slice(&[
        0x01, 0x01, 0x11, 0x00, 0xff, 0xda, 0x00, 0x06, 0, 0, 0, 0, 0xff, 0xd9,
    ]);
    assert_eq!(
        picture_dimensions(ImageFormat::Jpeg, &valid_jpeg),
        Some((16, 12))
    );
    let mut zero_w = valid_jpeg.clone();
    if let Some(w_slice) = zero_w.get_mut(9..11) {
        w_slice.copy_from_slice(&0u16.to_be_bytes());
    }
    assert_eq!(picture_dimensions(ImageFormat::Jpeg, &zero_w), None);
    let mut zero_h = valid_jpeg;
    if let Some(h_slice) = zero_h.get_mut(7..9) {
        h_slice.copy_from_slice(&0u16.to_be_bytes());
    }
    assert_eq!(picture_dimensions(ImageFormat::Jpeg, &zero_h), None);
    let mut valid_png = Vec::new();
    valid_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    valid_png.extend_from_slice(&13u32.to_be_bytes());
    valid_png.extend_from_slice(b"IHDR");
    valid_png.extend_from_slice(&16u32.to_be_bytes());
    valid_png.extend_from_slice(&20u32.to_be_bytes());
    assert_eq!(
        picture_dimensions(ImageFormat::Png, &valid_png),
        Some((16, 20))
    );
    if let Some(w_slice) = valid_png.get_mut(16..20) {
        w_slice.copy_from_slice(&0u32.to_be_bytes());
    }
    assert_eq!(picture_dimensions(ImageFormat::Png, &valid_png), None);
}

async fn wait_for_pool_ready(client: &BrenderApi) -> TestResult {
    for _ in 0..100 {
        let pools = client.list_pools().await?;
        if pools
            .pools
            .iter()
            .any(|p| p.pool.as_ref() == "mac-1" && p.status == PoolStatus::Ready)
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("mac-1 pool did not become ready".into())
}
