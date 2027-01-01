use std::{process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout},
    time::{sleep, timeout},
};

use super::{
    HASH, LIMIT, Request, Server, Test, cli, finish, key, pools,
    sessions::{SESSION, session},
};

async fn send(child: &mut Child, frame: Value) -> Test {
    let stdin = child.stdin.as_mut().ok_or("missing stdin")?;
    stdin.write_all(format!("{frame}\n").as_bytes()).await?;
    Ok(())
}

async fn receive(stdout: &mut BufReader<ChildStdout>, id: u64) -> Test<Value> {
    let mut line = String::new();
    timeout(LIMIT, stdout.read_line(&mut line)).await??;
    assert!(line.starts_with('{') && line.ends_with("}\n"));
    assert!(!line.contains(&key()));
    let frame: Value = serde_json::from_str(&line)?;
    assert_eq!(frame.get("jsonrpc"), Some(&json!("2.0")));
    assert_eq!(frame.get("id"), Some(&json!(id)));
    frame
        .get("result")
        .cloned()
        .ok_or_else(|| "missing result".into())
}

async fn initialize(server: &Server) -> Test<(Child, BufReader<ChildStdout>, String)> {
    let mut child = cli()
        .args(["mcp", "--api-url", &server.url])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("missing stdout")?);
    send(&mut child, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}
    }})).await?;
    let init = receive(&mut stdout, 1).await?;
    let instructions = init
        .get("instructions")
        .and_then(Value::as_str)
        .ok_or("missing instructions")?;
    assert!(instructions.contains("stop_session"));
    send(
        &mut child,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await?;
    Ok((child, stdout, instructions.to_owned()))
}

#[tokio::test]
async fn stdio_advertises_the_manifest_and_calls_the_authenticated_pool_api() -> Test {
    let server = Server::new().await?;
    let (mut child, mut stdout, instructions) = initialize(&server).await?;
    send(
        &mut child,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await?;
    let list = receive(&mut stdout, 2).await?;
    let tools = list
        .get("tools")
        .and_then(Value::as_array)
        .ok_or("missing tools")?;
    let names: Vec<_> = tools.iter().map(|t| t.get("name")).collect();
    let manifest: Value =
        serde_json::from_str(include_str!("../../../../contracts/v4/manifest.json"))?;
    assert_eq!(manifest.get("mcp_tool_names"), Some(&json!(names)));
    let count = instructions.chars().count() + serde_json::to_string(tools)?.chars().count();
    assert!(count <= 4_075, "{count} compact characters");
    send(
        &mut child,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"pool_info","arguments":{}}}),
    )
    .await?;
    server.reply("GET /v1/pools", pools()).await?;
    server
        .reply(
            "GET /v1/health",
            json!({"status":"ok","version":"0.1.1","worker_protocols":[4]}),
        )
        .await?;
    let result = receive(&mut stdout, 3).await?;
    assert_eq!(result.get("isError"), Some(&json!(false)));
    let text = result
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .ok_or("missing pool data")?;
    let info: Value = serde_json::from_str(text)?;
    assert_eq!(
        info.get("default_pool_order"),
        Some(&json!(["east", "west"]))
    );
    drop(child.stdin.take());
    assert_eq!(finish(child, 0).await?.stderr, b"");
    let mut extra = Vec::new();
    assert_eq!(stdout.read_to_end(&mut extra).await?, 0);
    Ok(())
}

#[tokio::test]
async fn output_flags_are_usage_errors_even_before_configuration() -> Test {
    for flag in ["--json", "--compact", "--quiet"] {
        let args = if flag == "--compact" {
            [flag, "mcp"]
        } else {
            ["mcp", flag]
        };
        let output = finish(cli().args(args).spawn()?, 3).await?;
        assert_eq!(output.stdout, b"");
        let error = std::str::from_utf8(&output.stderr)?;
        assert!(error.contains("mcp") && error.contains(flag));
    }
    Ok(())
}

#[tokio::test]
async fn bad_config_is_redacted_and_never_reaches_the_protocol_stream() -> Test {
    let secret = "private-synthetic-query-value";
    let child = cli()
        .env(
            "BRENDER_API_URL",
            format!("https://example.invalid/?signature={secret}&key={}", key()),
        )
        .arg("mcp")
        .spawn()?;
    let output = finish(child, 3).await?;
    assert_eq!(output.stdout, b"");
    let error = std::str::from_utf8(&output.stderr)?;
    assert!(error.contains("invalid client configuration"));
    assert!(!error.contains(secret));
    Ok(())
}

#[tokio::test]
async fn eof_before_initialization_is_a_clean_exit() -> Test {
    let output = finish(Server::new().await?.start(&["mcp"])?, 0).await?;
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn interrupt_exits_even_with_stdin_open() -> Test {
    let server = Server::new().await?;
    let (mut child, _stdout, _) = initialize(&server).await?;
    let _stdin = child.stdin.take().ok_or("missing stdin")?;
    signal(&child, "-INT").await?;
    let output = finish(child, 130).await?;
    assert!(std::str::from_utf8(&output.stderr)?.contains("interrupted"));
    Ok(())
}

#[cfg(unix)]
async fn signal(child: &Child, signal: &str) -> Test {
    let pid = child.id().ok_or("missing child PID")?;
    let signal = tokio::process::Command::new("kill")
        .arg(signal)
        .arg(pid.to_string())
        .status()
        .await?;
    assert_eq!(signal.code(), Some(0));
    Ok(())
}

async fn waiting_start(server: &Server, child: &mut Child) -> Test<Request> {
    send(
        child,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"start_session","arguments":{"scene":HASH}}}),
    )
    .await?;
    server
        .accept("POST /v1/sessions")
        .await?
        .answer(201, session("waiting"))
        .await?;
    server
        .accept(&format!("GET /v1/sessions/{SESSION}?wait_seconds=25"))
        .await
}

async fn confirm_stop(server: &Server, mut child: Child, code: i32) -> Test {
    let route = format!("POST /v1/sessions/{SESSION}/stop");
    let stop = tokio::select! {
        request = server.accept(&route) => request?,
        exit = child.wait() => return Err(format!("exited before stop: {}", exit?).into()),
    };
    sleep(Duration::from_millis(100)).await;
    assert_eq!(child.try_wait()?, None);
    stop.answer(200, session("ended")).await?;
    finish(child, code).await?;
    Ok(())
}

#[tokio::test]
async fn eof_stops_an_unclaimed_start_before_the_session_opens() -> Test {
    let server = Server::new().await?;
    let (mut child, _stdout, _) = initialize(&server).await?;
    let mut poll = waiting_start(&server, &mut child).await?;
    sleep(Duration::from_millis(250)).await;
    drop(child.stdin.take());
    let ready = async {
        let mut byte = [0];
        tokio::select! {
            read = poll.stream.read(&mut byte) => assert_eq!(read?, 0),
            () = sleep(Duration::from_secs(1)) => poll.answer(200, session("ready")).await?,
        }
        Test::Ok(())
    };
    tokio::try_join!(ready, confirm_stop(&server, child, 0))?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_drains_the_unclaimed_start_stop_with_stdin_open() -> Test {
    let server = Server::new().await?;
    let (mut child, _stdout, _) = initialize(&server).await?;
    let _poll = waiting_start(&server, &mut child).await?;
    let _stdin = child.stdin.take().ok_or("missing stdin")?;
    signal(&child, "-TERM").await?;
    confirm_stop(&server, child, 143).await
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_pool_info_reports_startup_project_rule() -> Test {
    let server = Server::new().await?;
    let root = tempfile::tempdir()?;
    let (cfg, ws) = super::write_project_config(root.path(), &server.url, &key())?;
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_brender"))
        .env_clear()
        .env("BRENDER_CONFIG", &cfg)
        .current_dir(&ws)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("missing stdout")?);
    send(&mut child, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}
    }})).await?;
    let _ = receive(&mut stdout, 1).await?;
    send(
        &mut child,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await?;
    send(
        &mut child,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"pool_info","arguments":{}}}),
    )
    .await?;
    server.reply("GET /v1/pools", pools()).await?;
    server
        .reply(
            "GET /v1/health",
            json!({"version":"0.1.1","worker_protocols":[4]}),
        )
        .await?;
    let res = receive(&mut stdout, 2).await?;
    let text = res
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .ok_or("text")?;
    let info: Value = serde_json::from_str(text)?;
    assert_eq!(info.get("project_rule"), Some(&json!(1)));
    assert_eq!(info.get("worker_protocols"), Some(&json!([4])));
    assert!(info.get("compatibility_hint").is_none());
    drop(child.stdin.take());
    finish(child, 0).await?;
    Ok(())
}
