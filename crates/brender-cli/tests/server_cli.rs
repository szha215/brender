#![forbid(unsafe_code)]

use std::{
    fs,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn kill_and_output(&mut self) -> TestResult<std::process::Output> {
        let mut child = self.0.take().ok_or("child already exited")?;
        let _ = child.kill();
        Ok(child.wait_with_output()?)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn free_port() -> TestResult<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

async fn wait_health(port: u16) -> TestResult<Value> {
    for _ in 0..100 {
        if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
            let req = format!(
                "GET /v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await?;
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await?;
            let text = String::from_utf8_lossy(&buf);
            if let Some((_, body)) = text.split_once("\r\n\r\n")
                && let Ok(val) = serde_json::from_str::<Value>(body)
            {
                return Ok(val);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("server did not become healthy".into())
}

fn run_cli(url: &str, key_file: &Path, args: &[&str]) -> TestResult<Value> {
    let output = Command::new(env!("CARGO_BIN_EXE_brender"))
        .env_clear()
        .env("BRENDER_API_URL", url)
        .env("BRENDER_API_KEY_FILE", key_file)
        .args(args)
        .output()?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "args={args:?} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[tokio::test]
async fn server_and_admin_bootstrap_matches_phase_3_sequence() -> TestResult {
    let dir = tempfile::tempdir()?;
    let port = free_port()?;
    let url = format!("http://127.0.0.1:{port}");
    let settings = dir.path().join("settings.toml");
    write_settings(&settings, &url, dir.path())?;
    let _server = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_brender"))
            .env_clear()
            .args(["server", "--settings"])
            .arg(&settings)
            .arg("--new")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let health = wait_health(port).await?;
    assert_eq!(health.get("status").and_then(Value::as_str), Some("ok"));
    assert_eq!(health.get("ok").and_then(Value::as_bool), Some(true));
    let admin_key = dir.path().join("state.sqlite3.admin-key");
    assert_eq!(admin_key.metadata()?.permissions().mode() & 0o777, 0o600);
    let client_key = bootstrap_admin_cli(&url, &admin_key, dir.path())?;
    verify_admin_controls_and_client(&url, &admin_key, &client_key)?;
    Ok(())
}

fn write_settings(path: &Path, url: &str, dir: &Path) -> TestResult {
    let sqlite = dir.join("state.sqlite3");
    let blobs = dir.join("blobs");
    fs::write(
        path,
        format!(
            "public_url = \"{url}\"\nstate_backend = \"sqlite\"\nblob_backend = \"localfs\"\nsqlite_path = {}\nblob_folder = {}\n\n[[pools]]\npool_id = \"mac-1\"\nbackend = \"metal\"\nregion = \"local\"\ngpu = \"metal\"\ncpu = 8\nmemory_gib = 16\nmax_workers = 1\nenabled = true\n",
            serde_json::json!(sqlite.to_string_lossy()),
            serde_json::json!(blobs.to_string_lossy()),
        ),
    )?;
    Ok(())
}

fn bootstrap_admin_cli(url: &str, admin_key: &Path, dir: &Path) -> TestResult<std::path::PathBuf> {
    let images = run_cli(
        url,
        admin_key,
        &["admin", "images", "use", "--pool", "mac-1", "--json"],
    )?;
    assert_eq!(images.get("default_slot").and_then(Value::as_i64), Some(1));
    let host_key = dir.join("host.key");
    let host_key_str = host_key.to_string_lossy().into_owned();
    let host_meta = run_cli(
        url,
        admin_key,
        &[
            "admin",
            "keys",
            "create",
            "--host-pool",
            "mac-1",
            "--save-to",
            &host_key_str,
            "--json",
        ],
    )?;
    assert!(host_meta.get("key").is_none());
    assert_eq!(host_key.metadata()?.permissions().mode() & 0o777, 0o600);
    let project = run_cli(
        url,
        admin_key,
        &[
            "admin", "projects", "create", "demo", "--name", "Demo", "--json",
        ],
    )?;
    assert_eq!(
        project.get("project_id").and_then(Value::as_str),
        Some("demo")
    );
    let client_key = dir.join("client.key");
    let client_key_str = client_key.to_string_lossy().into_owned();
    let client_meta = run_cli(
        url,
        admin_key,
        &[
            "admin",
            "keys",
            "create",
            "--project",
            "demo",
            "--scopes",
            "render",
            "session",
            "--save-to",
            &client_key_str,
            "--json",
        ],
    )?;
    assert!(client_meta.get("key").is_none());
    assert_eq!(client_key.metadata()?.permissions().mode() & 0o777, 0o600);
    Ok(client_key)
}

fn verify_admin_controls_and_client(url: &str, admin_key: &Path, client_key: &Path) -> TestResult {
    let limits = run_cli(
        url,
        admin_key,
        &[
            "admin",
            "limits",
            "--daily",
            "50",
            "--monthly",
            "250",
            "--json",
        ],
    )?;
    assert_eq!(
        limits.get("daily_limit_nano_usd").and_then(Value::as_i64),
        Some(50_000_000_000)
    );
    let paused = run_cli(url, admin_key, &["admin", "pause", "--json"])?;
    assert_eq!(paused.get("paused").and_then(Value::as_bool), Some(true));
    let resumed = run_cli(url, admin_key, &["admin", "resume", "--json"])?;
    assert_eq!(resumed.get("paused").and_then(Value::as_bool), Some(false));
    let pools = run_cli(url, client_key, &["pools", "--json"])?;
    assert_eq!(
        pools.pointer("/pools/0/pool").and_then(Value::as_str),
        Some("mac-1")
    );
    let ps = run_cli(url, client_key, &["ps", "--json"])?;
    assert_eq!(
        ps.pointer("/hosts/0/pool").and_then(Value::as_str),
        Some("mac-1")
    );
    Ok(())
}

#[tokio::test]
async fn up_bootstraps_local_stack_with_private_keys_and_no_stdout_secrets() -> TestResult {
    let dir = tempfile::tempdir()?;
    let port = free_port()?;
    let port_str = port.to_string();
    let url = format!("http://127.0.0.1:{port}");
    let mut child = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_brender"))
            .env_clear()
            .args(["up", "--pool", "mac-1", "--port", &port_str, "--data-dir"])
            .arg(dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let health = wait_health(port).await?;
    assert_eq!(health.get("ok").and_then(Value::as_bool), Some(true));
    let client_key = dir.path().join("client.key");
    let host_key = dir.path().join("host.key");
    assert_eq!(client_key.metadata()?.permissions().mode() & 0o777, 0o600);
    assert_eq!(host_key.metadata()?.permissions().mode() & 0o777, 0o600);
    let pools = run_cli(&url, &client_key, &["pools", "--json"])?;
    assert_eq!(
        pools
            .pointer("/pools/0/image_ready")
            .and_then(Value::as_bool),
        Some(true)
    );
    let ps = run_cli(&url, &client_key, &["ps", "--json"])?;
    assert_eq!(
        ps.pointer("/hosts/0/host_id").and_then(Value::as_str),
        Some("mac-1")
    );
    let output = child.kill_and_output()?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("BRENDER_API_URL="));
    assert!(stdout.contains("brender init"));
    assert!(stdout.contains("brender host run --pool mac-1"));
    assert!(!stdout.contains("brender_"));
    Ok(())
}

#[tokio::test]
async fn up_second_run_is_idempotent_without_image_slot_churn_and_keeps_persisted_url() -> TestResult
{
    let dir = tempfile::tempdir()?;
    let port = free_port()?;
    let port_str = port.to_string();
    let persisted_url = "https://render.example.invalid";
    let mut first = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_brender"))
            .env_clear()
            .args([
                "up",
                "--pool",
                "mac-1",
                "--port",
                &port_str,
                "--public-url",
                persisted_url,
                "--data-dir",
            ])
            .arg(dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let _ = wait_health(port).await?;
    let _ = first.kill_and_output()?;
    let mut second = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_brender"))
            .env_clear()
            .args(["up", "--pool", "mac-1", "--port", &port_str, "--data-dir"])
            .arg(dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let _ = wait_health(port).await?;
    let admin_key = dir.path().join("state.sqlite3.admin-key");
    let local_url = format!("http://127.0.0.1:{port}");
    let status = run_cli(&local_url, &admin_key, &["admin", "status", "--json"])?;
    assert_eq!(
        status
            .pointer("/pools/0/default_slot")
            .and_then(Value::as_i64),
        Some(1)
    );
    assert!(
        status
            .pointer("/pools/0/previous_slot")
            .is_some_and(Value::is_null)
    );
    let output = second.kill_and_output()?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains(&format!("export BRENDER_API_URL={persisted_url}")));
    assert!(!stdout.contains("brender_"));
    Ok(())
}

#[tokio::test]
async fn server_accepts_bench_v2_settings_with_deployment_name() -> TestResult {
    let dir = tempfile::tempdir()?;
    let port = free_port()?;
    let url = format!("http://127.0.0.1:{port}");
    let settings = dir.path().join("settings.toml");
    fs::write(
        &settings,
        format!(
            "deployment_name = \"bench-local\"\npublic_url = \"{url}\"\nstate_backend = \"sqlite\"\nblob_backend = \"localfs\"\nsqlite_path = {}\nblob_folder = {}\n\n[[pools]]\npool_id = \"mac-1\"\nbackend = \"metal\"\nregion = \"local\"\ngpu = \"metal\"\ncpu = 8\nmemory_gib = 16\nmax_workers = 1\nenabled = true\n",
            serde_json::json!(dir.path().join("state.sqlite3").to_string_lossy()),
            serde_json::json!(dir.path().join("blobs").to_string_lossy()),
        ),
    )?;
    let _server = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_brender"))
            .env_clear()
            .args(["server", "--settings"])
            .arg(&settings)
            .arg("--new")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let health = wait_health(port).await?;
    assert_eq!(health.get("ok").and_then(Value::as_bool), Some(true));
    Ok(())
}
