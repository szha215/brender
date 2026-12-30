use std::fs;

use serde_json::{Value, json};
use tokio::process::Child;

use super::{HASH, Server, Test, cli, finish, key};

const JOB: &str = "job-aaaaaaaaaaaaaaaaaaaa";
const SESSION: &str = "ses-bbbbbbbbbbbbbbbbbbbb";

#[tokio::test]
async fn init_references_a_structured_key_file_without_echoing_it_on_retry() -> Test {
    let root = tempfile::tempdir()?;
    let source = tempfile::NamedTempFile::new_in(root.path())?;
    let dest = root.path().join("brender.toml");
    fs::write(source.path(), format!("studio-2_aaaaaaaaaaaa_{HASH}\r\n"))?;
    let mut init = cli();
    init.env_remove("BRENDER_API_KEY")
        .args(["init", "--key-file"])
        .arg(source.path())
        .arg("--output")
        .arg(&dest);
    for code in [0, 1] {
        let output = finish(init.spawn()?, code).await?;
        for stream in [&output.stdout, &output.stderr] {
            assert!(!std::str::from_utf8(stream)?.contains(HASH));
        }
        if code == 1 {
            assert!(std::str::from_utf8(&output.stderr)?.contains("destination exists"));
        }
    }
    let settings = fs::read_to_string(dest)?;
    assert!(settings.contains(&format!("api_key_file = {}", json!(source.path()))));
    assert!(!settings.contains(HASH));
    Ok(())
}

async fn unknown(child: Child, field: &str, flag: &str, id: &str) -> Test {
    let output = finish(child, 5).await?;
    let json: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(json.pointer("/error/code"), Some(&json!("outcome_unknown")));
    assert_eq!(json.pointer(&format!("/error/{field}")), Some(&json!(id)));
    let stderr = std::str::from_utf8(&output.stderr)?;
    assert!(stderr.contains(&format!("retry with {flag} {id}")));
    Ok(())
}

#[tokio::test]
async fn lost_creation_responses_recover_the_exact_key_sent_even_when_quiet() -> Test {
    let server = Server::new().await?;
    fs::write(server.root.path().join("scene.blend"), b"BLENDER")?;
    let supplied = "k".repeat(128);
    for (args, route) in [
        (vec!["submit", "scene.blend"], "POST /v1/jobs"),
        (
            vec![
                "session",
                "start",
                "scene.blend",
                "--no-wait",
                "--idempotency-key",
                &supplied,
            ],
            "POST /v1/sessions",
        ),
    ] {
        let child = server.start(&[&["--quiet", "--json"][..], &args].concat())?;
        server
            .reply("POST /v1/scenes", json!({"state":"ready","sha256":HASH}))
            .await?;
        let request = server.accept(route).await?;
        assert_eq!(request.json()?.get("scene_sha256"), Some(&json!(HASH)));
        let id = request.idempotency.clone().ok_or("missing key")?;
        if route.ends_with("sessions") {
            assert_eq!(id, supplied);
        }
        drop(request);
        unknown(child, "idempotency_key", "--idempotency-key", &id).await?;
    }
    let retry = server.start(&["retry", JOB, "--idempotency-key", "retry-1", "--compact"])?;
    let request = server.accept(&format!("POST /v1/jobs/{JOB}/retry")).await?;
    assert_eq!(request.idempotency.as_deref(), Some("retry-1"));
    drop(request);
    unknown(retry, "idempotency_key", "--idempotency-key", "retry-1").await
}

#[tokio::test]
async fn lost_command_responses_recover_the_exact_run_or_save_id() -> Test {
    let server = Server::new().await?;
    for args in [
        vec![
            "session",
            "run",
            SESSION,
            "--code",
            "print(1)",
            "--id",
            "run-42",
            "--compact",
        ],
        vec!["session", "save", SESSION, "--compact"],
    ] {
        let child = server.start(&args)?;
        let request = server
            .accept(&format!(
                "POST /v1/sessions/{SESSION}/commands?pictures=inline"
            ))
            .await?;
        let body = request.json()?;
        let id = body
            .get("command_id")
            .and_then(Value::as_str)
            .ok_or("missing ID")?;
        if args.contains(&"run") {
            assert_eq!(id, "run-42");
        }
        drop(request);
        unknown(child, "command_id", "--id", id).await?;
    }
    Ok(())
}

#[tokio::test]
async fn refusal_explains_limits_and_redacts_secrets_before_json_serialization() -> Test {
    let server = Server::new().await?;
    let child = server.start(&["retry", JOB, "--json"])?;
    let request = server.accept(&format!("POST /v1/jobs/{JOB}/retry")).await?;
    request.answer(409,json!({
        "code":"limit","message":format!("too \u{1b}[31mlong\u{202e} {} https://example.com/?signature=secret",key()),
        "possible_seconds":125, "needed_nano_usd":741, "work":2
    })).await?;
    let output = finish(child, 1).await?;
    let data: Value = serde_json::from_slice(&output.stdout)?;
    let stderr = std::str::from_utf8(&output.stderr)?;
    let detail = data
        .pointer("/error/detail")
        .and_then(Value::as_str)
        .ok_or("detail")?;
    assert!(stderr.contains(detail) && detail.contains("[limit] too long"));
    assert!(detail.contains("2 whole minutes") && detail.contains("741 nano-USD needed"));
    assert_eq!(data.pointer("/error/code"), Some(&json!("limit")));
    assert_eq!(
        data.pointer("/error/message"),
        Some(&json!("too long [redacted] [redacted]"))
    );
    assert_eq!(data.pointer("/error/possible_seconds"), Some(&json!(125)));
    assert_eq!(data.pointer("/error/needed_nano_usd"), Some(&json!(741)));
    assert!(!stderr.contains("retry with"));
    Ok(())
}
