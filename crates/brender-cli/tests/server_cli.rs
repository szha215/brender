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
            if stream.write_all(req.as_bytes()).await.is_ok() {
                let mut buf = Vec::new();
                if stream.read_to_end(&mut buf).await.is_ok() {
                    let text = String::from_utf8_lossy(&buf);
                    if let Some((_, body)) = text.split_once("\r\n\r\n")
                        && let Ok(val) = serde_json::from_str::<Value>(body)
                    {
                        return Ok(val);
                    }
                }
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

#[tokio::test]
async fn server_boots_from_env_and_port_without_toml_and_local_refuses_non_loopback() -> TestResult
{
    let dir = tempfile::tempdir()?;
    let port = free_port()?;
    let sqlite = dir.path().join("env.sqlite3");
    let blobs = dir.path().join("env-blobs");
    let pools = r#"[{"pool_id":"mac-1","backend":"metal","region":"local","gpu":"metal","cpu":8,"memory_gib":16,"max_workers":1,"enabled":true}]"#;
    let _server = ChildGuard::new(
        Command::new(env!("CARGO_BIN_EXE_brender"))
            .env_clear()
            .env("PORT", port.to_string())
            .env("BRENDER_SERVER_PUBLIC_URL", "https://api.example.test")
            .env("BRENDER_SERVER_STATE_BACKEND", "sqlite")
            .env("BRENDER_SERVER_BLOB_BACKEND", "localfs")
            .env("BRENDER_SERVER_SQLITE_PATH", &sqlite)
            .env("BRENDER_SERVER_BLOB_FOLDER", &blobs)
            .env("BRENDER_SERVER_POOLS", pools)
            .args(["server", "--new"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let health = wait_health(port).await?;
    assert_eq!(health.get("status").and_then(Value::as_str), Some("ok"));
    assert!(
        !dir.path().join("env.sqlite3.admin-key").exists(),
        "cloud mode must not write plaintext .admin-key file"
    );

    let bad_port = free_port()?;
    let bad_dir = tempfile::tempdir()?;
    let settings = bad_dir.path().join("local.toml");
    write_settings(
        &settings,
        &format!("http://127.0.0.1:{bad_port}"),
        bad_dir.path(),
    )?;
    let rejected = Command::new(env!("CARGO_BIN_EXE_brender"))
        .env_clear()
        .args(["server", "--settings"])
        .arg(&settings)
        .args(["--new", "--listen", &format!("0.0.0.0:{bad_port}")])
        .output()?;
    assert_ne!(rejected.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("loopback"),
        "stderr={}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    Ok(())
}

fn run_cli_text(url: &str, key_file: &Path, args: &[&str]) -> TestResult<String> {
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
    Ok(String::from_utf8(output.stdout)?)
}

#[tokio::test]
async fn spend_cli_renders_table_by_pool_lines_actual_and_json() -> TestResult {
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
    let _ = wait_health(port).await?;
    let admin_key = dir.path().join("state.sqlite3.admin-key");
    assert_empty_spend_views(&url, &admin_key)
}

fn assert_empty_spend_views(url: &str, admin_key: &Path) -> TestResult {
    let range = ["spend", "--from", "2026-12-01", "--to", "2026-12-31"];
    let table = run_cli_text(url, admin_key, &range)?;
    assert!(table.contains("Spend 2026-12-01 to 2026-12-31"));
    assert!(table.contains("No worker was launched"));

    let mut by_pool_args = range.to_vec();
    by_pool_args.extend(["--by", "pool", "--json"]);
    let by_pool = run_cli(url, admin_key, &by_pool_args)?;
    assert_eq!(
        by_pool.get("group_by").and_then(Value::as_str),
        Some("pool")
    );

    let mut lines_args = range.to_vec();
    lines_args.push("--lines");
    assert!(run_cli_text(url, admin_key, &lines_args)?.contains("No ledger entries"));

    let mut actual_args = range.to_vec();
    actual_args.push("--actual");
    assert!(run_cli_text(url, admin_key, &actual_args)?.contains("There is no billing export"));

    actual_args.push("--compact");
    let actual_json = run_cli(url, admin_key, &actual_args)?;
    assert_eq!(
        actual_json.get("available").and_then(Value::as_bool),
        Some(false)
    );
    Ok(())
}

async fn start_spend_mock() -> TestResult<String> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                let req = String::from_utf8_lossy(buf.get(..n).unwrap_or(&[]));
                let first_line = req.lines().next().unwrap_or("");
                let body = mock_spend_body(first_line);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    Ok(format!("http://{addr}"))
}

fn mock_spend_body(first_line: &str) -> String {
    if first_line.contains("/v1/spend/actual") {
        return mock_actual_body();
    }
    if first_line.contains("/v1/spend/lines") {
        return serde_json::json!({
            "entries": [{
                "worker_id": "wrk-aaaaaaaaaaaaaaaaaaaa",
                "day": "2026-12-30",
                "pool_id": "l4",
                "money": "settled",
                "cost": {"gpu_nano_usd": 1_500_000_000_i64, "cpu_nano_usd": 0, "memory_nano_usd": 0}
            }],
            "corrections": [],
            "next_page": null
        })
        .to_string();
    }
    let group_by = if first_line.contains("group_by=pool") {
        "pool"
    } else {
        "day"
    };
    mock_summary_body(group_by)
}

fn mock_actual_body() -> String {
    serde_json::json!({
        "available": true,
        "time_zone": "America/Los_Angeles",
        "rows": [{
            "day": "2026-12-30",
            "pool": "l4",
            "part": "gpu",
            "item": null,
            "project_wide": false,
            "ledger_nano_usd": 1_500_000_000_i64,
            "bill": [{
                "currency": "USD",
                "per_usd": "1",
                "list_amount": "1.50",
                "credit_amount": "-0.25",
                "to_pay_amount": "1.25"
            }],
            "bill_nano_usd": 1_500_000_000_i64,
            "final": true,
            "gap": false
        }],
        "unconfirmed": [],
        "overdue": [],
        "not_read": ["g5"]
    })
    .to_string()
}

fn mock_summary_body(group_by: &str) -> String {
    let row = serde_json::json!({
        "group": if group_by == "pool" { "l4" } else { "2026-12-30" },
        "cost_nano_usd": 1_500_000_000_i64,
        "render_cost_nano_usd": 1_500_000_000_i64,
        "gpu_nano_usd": 1_500_000_000_i64,
        "cpu_nano_usd": 0,
        "memory_nano_usd": 0,
        "reserved_nano_usd": 0,
        "unconfirmed_nano_usd": 0,
        "workers": 1,
        "frames_done": 10,
        "frames_lost": 0,
        "starting_nano_usd": 0,
        "loading_nano_usd": 0,
        "idle_nano_usd": 0,
        "lost_work_nano_usd": 0,
        "rendering_nano_usd": 1_500_000_000_i64
    });
    serde_json::json!({
        "first_day": "2026-12-01",
        "last_day": "2026-12-31",
        "group_by": group_by,
        "rows": [row],
        "total": row,
        "today": null,
        "this_month": null,
        "limits_left": null
    })
    .to_string()
}

async fn run_cli_text_async(url: &str, key_file: &Path, args: &[&str]) -> TestResult<String> {
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_brender"))
        .env_clear()
        .env("BRENDER_API_URL", url)
        .env("BRENDER_API_KEY_FILE", key_file)
        .args(args)
        .output()
        .await?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "args={args:?} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[tokio::test]
async fn spend_cli_formats_nonempty_rows_by_pool_lines_and_actual_table() -> TestResult {
    let url = start_spend_mock().await?;
    let dir = tempfile::tempdir()?;
    let key_file = dir.path().join("key");
    fs::write(
        &key_file,
        format!("brender_abcdefgh2345_{}", "b".repeat(64)),
    )?;
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600))?;

    let table = run_cli_text_async(
        &url,
        &key_file,
        &[
            "spend",
            "--from",
            "2026-12-01",
            "--to",
            "2026-12-31",
            "--by",
            "pool",
        ],
    )
    .await?;
    assert!(table.contains("l4"));
    assert!(table.contains("1.50"));
    assert!(table.contains("0.1500"));

    let lines = run_cli_text_async(
        &url,
        &key_file,
        &[
            "spend",
            "--from",
            "2026-12-01",
            "--to",
            "2026-12-31",
            "--lines",
        ],
    )
    .await?;
    assert!(lines.contains("wrk-aaaaaaaaaaaaaaaaaaaa"));
    assert!(lines.contains("1.50"));

    let actual = run_cli_text_async(
        &url,
        &key_file,
        &[
            "spend",
            "--from",
            "2026-12-01",
            "--to",
            "2026-12-31",
            "--actual",
        ],
    )
    .await?;
    assert!(actual.contains("2026-12-30"));
    assert!(actual.contains("1.50 USD at 1"));
    assert!(actual.contains("pool g5 is not compared"));
    assert_signed_date_rejected(&url, &key_file).await
}

async fn assert_signed_date_rejected(url: &str, key_file: &Path) -> TestResult {
    let bad_date = tokio::process::Command::new(env!("CARGO_BIN_EXE_brender"))
        .env_clear()
        .env("BRENDER_API_URL", url)
        .env("BRENDER_API_KEY_FILE", key_file)
        .args(["spend", "--from", "2026-+1-01"])
        .output()
        .await?;
    assert_ne!(bad_date.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&bad_date.stderr).contains("YYYY-MM-DD"));
    Ok(())
}

#[tokio::test]
async fn spend_lines_pagination_rejects_repeated_cursor_without_looping() -> TestResult {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"entries":[],"corrections":[],"next_page":"stuck-cursor"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    let dir = tempfile::tempdir()?;
    let key_file = dir.path().join("key");
    fs::write(
        &key_file,
        format!("brender_abcdefgh2345_{}", "b".repeat(64)),
    )?;
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600))?;
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_brender"))
        .env_clear()
        .env("BRENDER_API_URL", format!("http://{addr}"))
        .env("BRENDER_API_KEY_FILE", &key_file)
        .args([
            "spend",
            "--from",
            "2026-12-01",
            "--to",
            "2026-12-31",
            "--lines",
        ])
        .output()
        .await?;
    assert_ne!(out.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid protocol message"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}
