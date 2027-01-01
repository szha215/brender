use std::{
    error::Error,
    fs,
    process::{Output, Stdio},
    time::Duration,
};

use brender_client::ClientConfig;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    time::timeout,
};

#[path = "cli/jobs.rs"]
mod jobs;
#[path = "cli/mcp.rs"]
mod mcp;
#[path = "cli/ps.rs"]
mod ps;
#[path = "cli/recovery.rs"]
mod recovery;
#[path = "cli/sessions.rs"]
mod sessions;

type Test<T = ()> = Result<T, Box<dyn Error>>;
const LIMIT: Duration = Duration::from_secs(10);
const HASH: &str = "bebad1fc32a15a67cace8405265fb1bfea76c2cf903efe05dcce3b0cf1a35591";
const TIME: &str = "2026-01-01T00:00:00Z";
const ABC: &str = "900150983cd24fb0d6963f7d28e17f72";

fn key() -> String {
    format!("brender_aaaaaaaaaaaa_{}", "1".repeat(64))
}

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_brender"));
    command
        .env_clear()
        .env("BRENDER_API_KEY", key())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn finish(child: Child, code: i32) -> Test<Output> {
    let output = timeout(LIMIT, child.wait_with_output()).await??;
    for stream in [&output.stdout, &output.stderr] {
        let text = std::str::from_utf8(stream)?;
        assert!(!text.contains(&key()));
        assert!(!text.contains("signature=secret"));
        assert!(!text.contains("panicked"));
        assert!(!text.contains(['\u{1b}', '\u{202e}']));
    }
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    Ok(output)
}

async fn result(child: Child, code: i32) -> Test<Value> {
    Ok(serde_json::from_slice(&finish(child, code).await?.stdout)?)
}

struct Server {
    root: TempDir,
    listener: TcpListener,
    url: String,
}

impl Server {
    async fn new() -> Test<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        Ok(Self {
            root: tempfile::tempdir()?,
            listener,
            url,
        })
    }

    fn start(&self, args: &[&str]) -> Test<Child> {
        Ok(cli()
            .current_dir(self.root.path())
            .env("BRENDER_API_URL", &self.url)
            .args(args)
            .spawn()?)
    }

    async fn accept(&self, route: &str) -> Test<Request> {
        let (stream, _) = timeout(LIMIT, self.listener.accept()).await??;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        assert_eq!(line.trim_end(), format!("{route} HTTP/1.1"));
        let mut length = 0;
        let mut authenticated = false;
        let mut idempotency = None;
        loop {
            line.clear();
            reader.read_line(&mut line).await?;
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').ok_or("invalid header")?;
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.trim().parse()?,
                "authorization" => {
                    assert_eq!(value.trim(), format!("Bearer {}", key()));
                    authenticated = true;
                }
                "idempotency-key" => idempotency = Some(value.trim().to_owned()),
                _ => {}
            }
        }
        assert_eq!(
            authenticated,
            route.contains(" /v1/") && route != "GET /v1/health"
        );
        assert_eq!(
            idempotency.as_ref().is_some_and(|k| !k.is_empty()),
            matches!(route, "POST /v1/jobs" | "POST /v1/sessions") || route.ends_with("/retry")
        );
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await?;
        Ok(Request {
            stream: reader.into_inner(),
            idempotency,
            body,
        })
    }

    async fn reply(&self, route: &str, value: Value) -> Test {
        self.accept(route).await?.answer(200, value).await
    }

    fn download(&self, path: &str) -> Value {
        json!({"url":format!("{}/{path}?signature=secret",self.url), "size":3,"md5":ABC})
    }
}

struct Request {
    idempotency: Option<String>,
    stream: TcpStream,
    body: Vec<u8>,
}

impl Request {
    fn json(&self) -> Test<Value> {
        Ok(serde_json::from_slice(&self.body)?)
    }

    async fn answer(self, status: u16, body: Value) -> Test {
        self.bytes(status, body.to_string().as_bytes()).await
    }

    async fn bytes(mut self, status: u16, body: &[u8]) -> Test {
        let header = format!(
            "HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        self.stream.write_all(header.as_bytes()).await?;
        self.stream.write_all(body).await?;
        Ok(())
    }
}

fn pools() -> Value {
    let pool = |name, region, gpu| {
        json!({
            "pool":name, "provider":"gcp", "region":region, "gpu":gpu, "backend":"test",
            "cpu":4, "memory_gib":16, "enabled":true, "image_ready":true, "allow_auto":true,
            "price_nano_usd_per_second":1000,"max_workers":1,"status":"ready"
        })
    };
    json!({"paused":false, "default_pool_order":["east","west"],
        "pools":[pool("west","us-west1","pro6000"),pool("east","us-east1","l4")]})
}

fn image() -> Value {
    json!({"slot":1,"digest":format!("sha256:{HASH}"),"worker_protocol":4,"blender_version":"5.3.1"})
}

#[tokio::test]
async fn version_flag_reports_brender_binary_name() -> Test {
    let version = finish(cli().env_clear().arg("--version").spawn()?, 0).await?;
    assert_eq!(
        std::str::from_utf8(&version.stdout)?,
        format!("brender {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(version.stderr, b"");
    Ok(())
}

#[tokio::test]
async fn help_needs_no_config_and_usage_errors_are_redacted() -> Test {
    let help = finish(cli().env_clear().arg("--help").spawn()?, 0).await?;
    let text = std::str::from_utf8(&help.stdout)?;
    assert!(text.contains("Usage: brender"));
    assert!(text.contains("submit") && text.contains("--compact"));
    assert_eq!(help.stderr, b"");
    let invalid = finish(cli().args(["status", &key()]).spawn()?, 3).await?;
    assert_eq!(invalid.stdout, b"");
    assert!(std::str::from_utf8(&invalid.stderr)?.contains("invalid JobId"));
    let missing = finish(cli().env_clear().spawn()?, 3).await?;
    assert_eq!(missing.stdout, b"");
    let stderr = std::str::from_utf8(&missing.stderr)?;
    assert!(stderr.contains("BRENDER_API_URL"));
    assert!(stderr.contains("BRENDER_API_KEY"));
    assert!(stderr.contains("BRENDER_API_KEY_FILE"));
    assert!(!stderr.contains("Set [redacted]"));
    Ok(())
}

#[tokio::test]
async fn pools_preserve_both_orders_and_compact_removes_nulls() -> Test {
    let server = Server::new().await?;
    for flag in ["--json", "--compact"] {
        let child = server.start(&["pools", flag])?;
        server.reply("GET /v1/pools", pools()).await?;
        let output = finish(child, 0).await?;
        let text = std::str::from_utf8(&output.stdout)?;
        assert_eq!(text.lines().count() == 1, flag == "--compact");
        let value: Value = serde_json::from_str(text)?;
        assert_eq!(value.get("pools"), pools().get("pools"));
        assert_eq!(
            value.get("default_pool_order"),
            pools().get("default_pool_order")
        );
        assert_eq!(value.get("limits_left").is_some(), flag == "--json");
        assert_eq!(output.stderr, b"");
    }
    Ok(())
}

#[tokio::test]
async fn doctor_skips_network_offline_and_distinguishes_service_and_auth_failures() -> Test {
    let server = Server::new().await?;
    let offline = result(server.start(&["doctor", "--offline", "--json"])?, 0).await?;
    assert_eq!(offline.pointer("/checks/1/status"), Some(&json!("skipped")));
    assert_eq!(offline.pointer("/checks/3/status"), Some(&json!("skipped")));
    for (status, code) in [(200, 0), (503, 2), (401, 3)] {
        let child = server.start(&["doctor", "--json"])?;
        let health = server.accept("GET /v1/health").await?;
        if status == 503 {
            health.answer(503, json!({"message":key()})).await?;
        } else {
            health
                .answer(200, json!({"version":"1","worker_protocols":[4]}))
                .await?;
            let body = if status == 200 {
                pools()
            } else {
                json!({"message":key()})
            };
            server
                .accept("GET /v1/pools")
                .await?
                .answer(status, body)
                .await?;
        }
        let report = result(child, code).await?;
        assert_eq!(report.get("ok"), Some(&json!(code == 0)));
        assert_eq!(report.pointer("/checks/0/status"), Some(&json!("valid")));
        let expected = match status {
            503 => "skipped",
            401 => "unauthorized",
            _ => "pools",
        };
        assert_eq!(report.pointer("/checks/3/status"), Some(&json!(expected)));
    }
    Ok(())
}

#[tokio::test]
async fn scene_commands_honor_url_override_and_hide_transfer_credentials() -> Test {
    let server = Server::new().await?;
    fs::write(server.root.path().join("scene.blend"), b"BLENDER")?;
    let upload = cli()
        .current_dir(server.root.path())
        .env("BRENDER_API_URL", "http://example.com")
        .args([
            "scene",
            "upload",
            "scene.blend",
            "--api-url",
            &server.url,
            "--quiet",
        ])
        .spawn()?;
    let announce = server.accept("POST /v1/scenes").await?;
    assert_eq!(announce.json()?.get("sha256"), Some(&json!(HASH)));
    announce
        .answer(200, json!({"sha256":HASH,"state":"ready"}))
        .await?;
    let output = finish(upload, 0).await?;
    assert_eq!(output.stderr, b"");
    assert!(std::str::from_utf8(&output.stdout)?.contains(HASH));
    let status = server.start(&["scene", "status", HASH, "--json"])?;
    server
        .reply(
            &format!("GET /v1/scenes/{HASH}"),
            json!({
                "sha256":HASH,"state":"ready","download":server.download("scene")
            }),
        )
        .await?;
    let data = result(status, 0).await?;
    assert_eq!(data.get("sha256"), Some(&json!(HASH)));
    assert!(data.get("download").is_none());
    Ok(())
}

#[tokio::test]
async fn init_dry_run_private_key_and_atomic_replacement() -> Test {
    let root = tempfile::tempdir()?;
    let path = root.path().join("config/brender.toml");
    let start = |extra: &[&str]| {
        cli()
            .arg("init")
            .arg("--output")
            .arg(&path)
            .args(extra)
            .spawn()
    };
    let dry = result(start(&["--dry-run", "--compact"])?, 0).await?;
    assert_eq!(
        dry.pointer("/mcp/mcpServers/brender"),
        Some(&json!({
            "command":env!("CARGO_BIN_EXE_brender"), "args":["mcp"], "env":{"BRENDER_CONFIG":path}
        }))
    );
    assert!(!root.path().join("config").exists());
    let output = finish(start(&[])?, 0).await?;
    assert!(std::str::from_utf8(&output.stdout)?.contains("mcpServers"));
    let config = ClientConfig::from_environment(|name| match name {
        "BRENDER_CONFIG" => Some(path.display().to_string()),
        "BRENDER_API_KEY" => Some(key()),
        _ => None,
    })?;
    assert_eq!(config.default_target.as_deref(), Some("auto"));
    let before = fs::read(&path)?;
    let dry = finish(start(&["--dry-run"])?, 1).await?;
    assert!(std::str::from_utf8(&dry.stderr)?.contains("destination exists"));
    let forced = finish(start(&["--dry-run", "--force"])?, 0).await?;
    assert!(std::str::from_utf8(&forced.stdout)?.contains("Would write"));
    let refusal = finish(start(&["--default-target", "west"])?, 1).await?;
    assert!(std::str::from_utf8(&refusal.stderr)?.contains("destination exists"));
    assert_eq!(fs::read(&path)?, before);
    let source = tempfile::NamedTempFile::new()?;
    fs::write(source.path(), key())?;
    finish(
        start(&[
            "--default-target",
            "east",
            "--force",
            "--key-file",
            source.path().to_str().ok_or("path")?,
        ])?,
        0,
    )
    .await?;
    let config = ClientConfig::from_environment(|name| {
        (name == "BRENDER_CONFIG").then(|| path.display().to_string())
    })?;
    assert_eq!(config.default_target.as_deref(), Some("east"));
    let contents = fs::read_to_string(&path)?;
    assert!(!contents.contains(&key()));
    assert!(contents.contains("api_key_file =") && contents.contains("default_target ="));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn init_rejects_public_key_files_and_never_replaces_a_symlink() -> Test {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = tempfile::tempdir()?;
    let dest = root.path().join("brender.toml");
    let private = root.path().join("input");
    fs::write(&private, key())?;
    fs::set_permissions(&private, fs::Permissions::from_mode(0o644))?;
    let mut init = cli();
    init.arg("init")
        .arg("--output")
        .arg(&dest)
        .arg("--key-file")
        .arg(&private)
        .arg("--force");
    let output = finish(init.spawn()?, 3).await?;
    assert!(std::str::from_utf8(&output.stderr)?.contains("0600"));
    assert!(!dest.exists());
    fs::set_permissions(&private, fs::Permissions::from_mode(0o600))?;
    let other = root.path().join("other");
    fs::write(&other, b"keep")?;
    symlink(&other, &dest)?;
    let output = finish(init.spawn()?, 3).await?;
    assert!(std::str::from_utf8(&output.stderr)?.contains("symlinks"));
    assert!(dest.is_symlink());
    assert_eq!(fs::read(other)?, b"keep");
    Ok(())
}

#[tokio::test]
async fn doctor_reports_actionable_config_and_target_errors_as_flat_checks() -> Test {
    let server = Server::new().await?;
    let bad = cli()
        .env_clear()
        .args(["doctor", "--offline", "--json"])
        .spawn()?;
    let config = result(bad, 3).await?;
    assert_eq!(
        config.pointer("/checks/0"),
        Some(&json!({
            "id":"config","status":"invalid_config","hint":"missing API URL"
        }))
    );
    fs::write(
        server.root.path().join("brender.toml"),
        "[targets]\ndraw = ['missing']\n",
    )?;
    let child = server.start(&["doctor", "--json", "--config", "brender.toml"])?;
    server
        .reply(
            "GET /v1/health",
            json!({"version":"1","worker_protocols":[4]}),
        )
        .await?;
    server.reply("GET /v1/pools", pools()).await?;
    let report = result(child, 3).await?;
    assert_eq!(report.pointer("/checks/3/configured"), Some(&json!(2)));
    assert_eq!(report.pointer("/checks/4/id"), Some(&json!("targets")));
    assert_eq!(
        report.pointer("/checks/4/status"),
        Some(&json!("invalid_targets"))
    );
    assert!(
        report
            .pointer("/checks/4/hint")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("missing") && s.contains("draw"))
    );
    Ok(())
}

#[tokio::test]
async fn empty_api_override_uses_legacy_url_in_init() -> Test {
    let dry = cli()
        .env("BRENDER_API_URL", "")
        .env("BRENDER_URL", "https://example.com:443/")
        .args(["init", "--output", "config.toml", "--dry-run", "--compact"])
        .spawn()?;
    assert_eq!(
        result(dry, 0).await?.get("api_url"),
        Some(&json!("https://example.com"))
    );
    Ok(())
}

#[tokio::test]
async fn help_groups_global_flags_and_only_advertises_supported_mcp_options() -> Test {
    for command in [
        vec!["submit", "--help"],
        vec!["session", "start", "--help"],
        vec!["mcp", "--help"],
    ] {
        let help = finish(cli().args(&command).spawn()?, 0).await?;
        let text = std::str::from_utf8(&help.stdout)?;
        let (local, global) = text
            .split_once("Global Options:")
            .ok_or("no global heading")?;
        assert!(global.contains("--config") && global.contains("--api-url"));
        let mcp = command.contains(&"mcp");
        for flag in ["--json", "--compact", "--quiet", "-q,"] {
            assert_eq!(text.contains(flag), !mcp);
            assert_eq!(global.contains(flag), !mcp);
        }
        if !mcp {
            assert!(local.contains("Packed .blend file or stored scene SHA-256"));
            assert!(
                local.contains("--on")
                    && local.contains("provider/GPU")
                    && local.contains("gcp/l4")
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn pools_print_remaining_budgets_without_rounding_away_small_balances() -> Test {
    let server = Server::new().await?;
    let child = server.start(&["pools"])?;
    let mut data = pools();
    data.as_object_mut().ok_or("pools")?.insert(
        "limits_left".into(),
        json!({
            "day":{"limit_nano_usd":1_000_000_000,"left_nano_usd":17_000_000,"next_at":TIME},
            "month":{"limit_nano_usd":10_000_000_000_i64,"left_nano_usd":1,"next_at":TIME}
        }),
    );
    server.reply("GET /v1/pools", data).await?;
    let output = finish(child, 0).await?;
    assert!(
        std::str::from_utf8(&output.stdout)?
            .contains("Budget left: $0.017/$1 day, $0.000000001/$10 month")
    );
    Ok(())
}

#[tokio::test]
async fn doctor_shows_every_usable_pool_for_a_filter_preset() -> Test {
    let server = Server::new().await?;
    fs::write(
        server.root.path().join("brender.toml"),
        "[targets]\ndraw = 'gcp/l4'\n",
    )?;
    let child = server.start(&["doctor", "--config", "brender.toml"])?;
    server
        .reply(
            "GET /v1/health",
            json!({"version":"1","worker_protocols":[4]}),
        )
        .await?;
    let mut data = pools();
    *data.pointer_mut("/pools/0/gpu").ok_or("gpu")? = json!("l4");
    let mut offline = data.pointer("/pools/0").ok_or("pool")?.clone();
    *offline.get_mut("status").ok_or("status")? = json!("offline");
    *offline.get_mut("pool").ok_or("pool")? = json!("south");
    data.get_mut("pools")
        .and_then(Value::as_array_mut)
        .ok_or("pools")?
        .push(offline);
    server.reply("GET /v1/pools", data).await?;
    let output = finish(child, 0).await?;
    assert!(std::str::from_utf8(&output.stdout)?.contains("draw -> gcp/l4 (west, east)"));
    Ok(())
}

#[tokio::test]
async fn empty_trust_store_is_checked_at_https_startup_or_first_https_transfer() -> Test {
    let server = Server::new().await?;
    let mut command = cli();
    command
        .env("SSL_CERT_FILE", server.root.path().join("missing.pem"))
        .env("BRENDER_API_URL", "https://example.invalid")
        .args(["doctor", "--offline"]);
    let out = finish(command.spawn()?, 3).await?;
    assert!(std::str::from_utf8(&out.stdout)?.contains("TLS trust roots"));
    let child = cli()
        .env("SSL_CERT_FILE", server.root.path().join("missing.pem"))
        .env("BRENDER_API_URL", &server.url)
        .current_dir(server.root.path())
        .args(["scene", "download", HASH, "--to", "out.blend"])
        .spawn()?;
    server
        .reply(
            &format!("GET /v1/scenes/{HASH}"),
            json!({"state":"ready","sha256":HASH,
        "download":{"url":"https://127.0.0.1:1/download","size":3,"md5":ABC}}),
        )
        .await?;
    let out = finish(child, 3).await?;
    assert!(std::str::from_utf8(&out.stderr)?.contains("TLS trust roots"));
    assert!(!server.root.path().join("out.blend").try_exists()?);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn loopback_http_does_not_read_the_system_certificate_file() -> Test {
    let server = Server::new().await?;
    let mut child = cli()
        .env("SSL_CERT_FILE", "/dev/stdin")
        .env("BRENDER_API_URL", &server.url)
        .stdin(Stdio::piped())
        .arg("pools")
        .spawn()?;
    let unread = child.stdin.take().ok_or("missing pipe")?;
    server.reply("GET /v1/pools", pools()).await?;
    let out = finish(child, 0).await?;
    drop(unread);
    assert!(std::str::from_utf8(&out.stdout)?.contains("Default order: east, west"));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn init_emits_absolute_current_exe_even_with_decoy_brender_on_path() -> Test {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let decoy = dir.path().join("brender");
    fs::write(&decoy, "#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&decoy, fs::Permissions::from_mode(0o755))?;
    let out_cfg = dir.path().join("brender.toml");
    let dry = result(
        cli()
            .env("PATH", dir.path())
            .arg("init")
            .arg("--output")
            .arg(&out_cfg)
            .args(["--dry-run", "--compact"])
            .spawn()?,
        0,
    )
    .await?;
    assert_eq!(
        dry.pointer("/mcp/mcpServers/brender/command"),
        Some(&json!(env!("CARGO_BIN_EXE_brender")))
    );
    Ok(())
}

#[tokio::test]
async fn doctor_reports_legacy_protocol_warnings_while_staying_healthy() -> Test {
    let server = Server::new().await?;
    let child = server.start(&["doctor", "--json"])?;
    server
        .reply(
            "GET /v1/health",
            json!({"version":"0.1.0","worker_protocols":[1,2,3]}),
        )
        .await?;
    server.reply("GET /v1/pools", pools()).await?;
    let report = result(child, 0).await?;
    assert_eq!(report.get("ok"), Some(&json!(true)));
    assert!(
        report
            .pointer("/warnings/0")
            .and_then(Value::as_str)
            .is_some_and(|w| w.contains("Worker protocol 4 absent"))
    );
    assert_eq!(
        report.pointer("/checks/1/hint"),
        report.pointer("/warnings/0")
    );
    Ok(())
}

#[cfg(unix)]
fn write_project_config(
    root: &std::path::Path,
    url: &str,
    studio_key: &str,
) -> Test<(std::path::PathBuf, std::path::PathBuf)> {
    use std::os::unix::fs::PermissionsExt;
    let cfg_dir = root.join("cfg");
    let ws = root.join("work/studio-a");
    fs::create_dir_all(&cfg_dir)?;
    fs::create_dir_all(&ws)?;
    for (name, val) in [("global.key", key().as_str()), ("studio.key", studio_key)] {
        let p = cfg_dir.join(name);
        fs::write(&p, val)?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600))?;
    }
    let cfg = cfg_dir.join("brender.toml");
    fs::write(
        &cfg,
        format!(
            "api_url = '{url}'\napi_key_file = 'global.key'\n\
            [[projects]]\ndir = '{}'\napi_key_file = 'studio.key'\n",
            ws.display()
        ),
    )?;
    fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600))?;
    Ok((cfg, ws))
}

#[cfg(unix)]
#[tokio::test]
async fn project_routing_scopes_client_commands_but_never_admin() -> Test {
    let server = Server::new().await?;
    let root = tempfile::tempdir()?;
    let studio_key = format!("render_aaaaaaaaaaaa_{}", "2".repeat(64));
    let (cfg, ws) = write_project_config(root.path(), &server.url, &studio_key)?;
    let run_in = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_brender"))
            .env_clear()
            .env("BRENDER_CONFIG", &cfg)
            .current_dir(&ws)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    };
    let doc = result(run_in(&["doctor", "--offline", "--json"])?, 0).await?;
    assert_eq!(
        doc.pointer("/checks/0/hint"),
        Some(&json!("project rule #1"))
    );
    assert_eq!(doc.get("warnings"), Some(&json!([])));

    let admin_child = run_in(&["admin", "status", "--json"])?;
    server
        .reply(
            "GET /v1/admin/status",
            json!({
                "paused":false,
                "stop_workers":false,
                "today":{"period":"2026-01-01","limit_nano_usd":0,"settled_nano_usd":0,"reserved_nano_usd":0},
                "this_month":{"period":"2026-01","limit_nano_usd":0,"settled_nano_usd":0,"reserved_nano_usd":0},
                "pools":[],"workers":[]
            }),
        )
        .await?;
    let admin = result(admin_child, 0).await?;
    assert_eq!(admin.get("paused"), Some(&json!(false)));
    Ok(())
}
