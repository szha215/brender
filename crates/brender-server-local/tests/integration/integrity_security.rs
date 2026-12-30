use std::{fs, sync::Arc};

use super::support::{Bootstrapped, TestResult, TestServer, bootstrap_metal};
use brender_client::ClientError;
use brender_core::settings::Settings;
use brender_protocol::{
    client::{KeyRequest, ProjectRequest, SceneUploadRequest, Scope},
    host::HostPollRequest,
    types::{Md5, OperationId, Positive, Sha256},
};
use brender_server_local::{ServerError, Services, sqlite::SqliteState};
use md5::Digest as _;
use reqwest::{Client, StatusCode};
use rusqlite::Connection;
use serde_json::Value;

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

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_pragmas_new_guards_blob_security_rbac_and_project_isolation() -> TestResult {
    let server = TestServer::start().await?;
    let env = bootstrap_metal(&server).await?;
    let http = plain_http_client()?;
    check_sqlite_and_new_guards(&server)?;
    check_rbac_and_protocol(&server, &env, &http).await?;
    check_blob_security_and_isolation(&server, &env, &http).await?;
    server.shutdown().await;
    Ok(())
}

fn check_sqlite_and_new_guards(server: &TestServer) -> TestResult {
    let conn = Connection::open(&server.sqlite_path)?;
    let journal: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    assert_ne!(journal.to_lowercase(), "wal");
    let state_settings = Settings::from_toml(&format!(
        "public_url = \"{}\"\nstate_backend = \"sqlite\"\nblob_backend = \"localfs\"\nsqlite_path = {}\nblob_folder = {}\n\n[[pools]]\npool_id = \"mac-1\"\nbackend = \"metal\"\nregion = \"local\"\ngpu = \"metal\"\ncpu = 8\nmemory_gib = 16\nmax_workers = 1\nenabled = true\n",
        server.url,
        serde_json::json!(server.sqlite_path.to_string_lossy()),
        serde_json::json!(server.blobs_dir.to_string_lossy()),
    ))?;
    assert!(matches!(
        Services::open(state_settings.clone(), true),
        Err(ServerError::Config(msg)) if msg.contains("exists already")
    ));
    let conn_from_state =
        SqliteState::open(Arc::new(state_settings), server.sqlite_path.clone())?.connect(2000)?;
    let secure_delete: i64 = conn_from_state.query_row("PRAGMA secure_delete", [], |r| r.get(0))?;
    assert_eq!(secure_delete, 1);
    let non_empty_dir = tempfile::tempdir()?;
    fs::write(non_empty_dir.path().join("leftover"), b"x")?;
    let bad_new_settings = Settings::from_toml(&format!(
        "public_url = \"http://127.0.0.1:8680\"\nstate_backend = \"sqlite\"\nblob_backend = \"localfs\"\nsqlite_path = {}\nblob_folder = {}\n\n[[pools]]\npool_id = \"mac-1\"\nbackend = \"metal\"\nregion = \"local\"\ngpu = \"metal\"\ncpu = 8\nmemory_gib = 16\nmax_workers = 1\nenabled = true\n",
        serde_json::json!(non_empty_dir.path().join("fresh.sqlite3").to_string_lossy()),
        serde_json::json!(non_empty_dir.path().to_string_lossy()),
    ))?;
    assert!(matches!(
        Services::open(bad_new_settings, true),
        Err(ServerError::Config(msg)) if msg.contains("not empty")
    ));
    Ok(())
}

async fn check_rbac_and_protocol(
    server: &TestServer,
    env: &Bootstrapped,
    http: &Client,
) -> TestResult {
    check_view_key_rbac(server, env, http).await?;
    let host_api = server.api_with_key(&env.host_key)?;
    assert!(matches!(
        host_api.list_pools().await,
        Err(ClientError::Forbidden)
    ));
    let bad_proto = host_api
        .host_poll(
            &"mac-1".parse()?,
            &HostPollRequest {
                session_id: OperationId::random()?,
                previous_session_id: None,
                paused: false,
                blender_version: "5.3.1".parse()?,
                worker_protocol: Positive::try_from(99)?,
                running_execution_id: None,
            },
        )
        .await;
    assert!(matches!(
        bad_proto,
        Err(ClientError::Refused(answer)) if answer.code == "protocol_not_served"
    ));
    Ok(())
}

async fn check_view_key_rbac(server: &TestServer, env: &Bootstrapped, http: &Client) -> TestResult {
    let viewer = server.api_with_key(&env.view_key)?;
    assert!(!viewer.fleet().await?.paused);
    let sse_resp = http
        .get(format!("{}/v1/fleet/events", server.url))
        .bearer_auth(&env.view_key)
        .send()
        .await?;
    assert_eq!(sse_resp.status(), StatusCode::OK);
    drop(sse_resp);
    assert!(matches!(
        viewer.list_pools().await,
        Err(ClientError::Forbidden)
    ));
    assert!(matches!(
        viewer.list_jobs(None, None).await,
        Err(ClientError::Forbidden)
    ));
    assert!(matches!(
        viewer.list_sessions(None, None).await,
        Err(ClientError::Forbidden)
    ));
    assert!(matches!(
        viewer.admin_status().await,
        Err(ClientError::Forbidden)
    ));
    let scene_bytes = b"BLENDER-isolation-scene";
    let sha: Sha256 = hex(&sha2::Sha256::digest(scene_bytes)).parse()?;
    let md5: Md5 = hex(&md5::Md5::digest(scene_bytes)).parse()?;
    let view_scene = http
        .post(format!("{}/v1/scenes", server.url))
        .bearer_auth(&env.view_key)
        .json(&SceneUploadRequest {
            sha256: sha,
            size: Positive::try_from(i64::try_from(scene_bytes.len())?)?,
            md5,
        })
        .send()
        .await?;
    assert_eq!(view_scene.status(), StatusCode::FORBIDDEN);
    Ok(())
}

async fn check_blob_security_and_isolation(
    server: &TestServer,
    env: &Bootstrapped,
    http: &Client,
) -> TestResult {
    let scene_bytes = b"BLENDER-isolation-scene";
    let sha: Sha256 = hex(&sha2::Sha256::digest(scene_bytes)).parse()?;
    let md5: Md5 = hex(&md5::Md5::digest(scene_bytes)).parse()?;
    let announced = http
        .post(format!("{}/v1/scenes", server.url))
        .bearer_auth(&env.project_key)
        .json(&SceneUploadRequest {
            sha256: sha.clone(),
            size: Positive::try_from(i64::try_from(scene_bytes.len())?)?,
            md5,
        })
        .send()
        .await?
        .json::<Value>()
        .await?;
    let upload_url = announced
        .pointer("/upload/url")
        .and_then(Value::as_str)
        .ok_or("missing signed upload url")?;
    let content_md5 = announced
        .pointer("/upload/headers/Content-MD5")
        .and_then(Value::as_str)
        .ok_or("missing Content-MD5")?;
    assert_signed_puts(http, upload_url, content_md5, scene_bytes).await?;
    let confirmed = http
        .post(format!("{}/v1/scenes/{sha}/confirm", server.url))
        .bearer_auth(&env.project_key)
        .send()
        .await?;
    assert_eq!(confirmed.status(), StatusCode::OK);
    check_project_isolation_and_missing_data(server, env, http, &sha).await
}

async fn check_project_isolation_and_missing_data(
    server: &TestServer,
    env: &Bootstrapped,
    http: &Client,
    sha: &Sha256,
) -> TestResult {
    let _ = env
        .admin
        .admin_create_project(&ProjectRequest {
            project_id: "other".parse()?,
            name: "Other".into(),
        })
        .await?;
    let proj_b_key = env
        .admin
        .admin_create_key(&KeyRequest::Project {
            project_id: "other".parse()?,
            scopes: vec![Scope::Render, Scope::Session],
        })
        .await?
        .key
        .expose()
        .clone();
    let proj_a = server.api_with_key(&env.project_key)?;
    let proj_b = server.api_with_key(&proj_b_key)?;
    assert!(matches!(
        proj_b.scene(sha).await,
        Err(ClientError::NotFound)
    ));
    let a_scene = proj_a.scene(sha).await?;
    let download_url = a_scene
        .download
        .as_ref()
        .ok_or("missing scene download")?
        .url
        .expose()
        .to_string();
    fs::remove_dir_all(server.blobs_dir.join(".data"))?;
    let missing_data_get = http.get(&download_url).send().await?;
    assert_eq!(missing_data_get.status(), StatusCode::SERVICE_UNAVAILABLE);
    Ok(())
}

async fn assert_signed_puts(
    http: &Client,
    upload_url: &str,
    content_md5: &str,
    scene_bytes: &[u8],
) -> TestResult {
    let bad_sig = http
        .put(format!("{upload_url}0"))
        .header("Content-MD5", content_md5)
        .body(scene_bytes.to_vec())
        .send()
        .await?;
    assert_eq!(bad_sig.status(), StatusCode::FORBIDDEN);
    let bad_md5_hdr = http
        .put(upload_url)
        .header("Content-MD5", "AAAAAAAAAAAAAAAAAAAAAA==")
        .body(scene_bytes.to_vec())
        .send()
        .await?;
    assert_eq!(bad_md5_hdr.status(), StatusCode::FORBIDDEN);
    let wrong_body = http
        .put(upload_url)
        .header("Content-MD5", content_md5)
        .body(b"wrong".to_vec())
        .send()
        .await?;
    assert_eq!(wrong_body.status(), StatusCode::BAD_REQUEST);
    let first_put = http
        .put(upload_url)
        .header("Content-MD5", content_md5)
        .body(scene_bytes.to_vec())
        .send()
        .await?;
    assert_eq!(first_put.status(), StatusCode::OK);
    let dup_put = http
        .put(upload_url)
        .header("Content-MD5", content_md5)
        .body(scene_bytes.to_vec())
        .send()
        .await?;
    assert_eq!(dup_put.status(), StatusCode::PRECONDITION_FAILED);
    Ok(())
}
