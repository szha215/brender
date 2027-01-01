use std::{fs, time::Duration};
use tokio::io::AsyncWriteExt;

use serde_json::{Value, json};

use super::{HASH, Rpc, SESSION, TIME, Test, key};

fn pools() -> Value {
    let pool = |id: &str, provider: &str, region: &str, gpu: &str| {
        json!({
            "pool":id,"provider":provider,"region":region,"gpu":gpu,"backend":"test",
            "cpu":8,"memory_gib":16,"enabled":true,"image_ready":true,
            "price_nano_usd_per_second":500_000,"max_workers":1,"status":"ready"
        })
    };
    json!({"paused":false,"default_pool_order":["mac-1"],"pools":[
        pool("mac-1","local","local","metal"),
        pool("l4-east","gcp","us-east4","nvidia-l4"),
        pool("l4-west","aws","us-west-2","l4")],
        "api_key":key(),"url":"https://example.invalid/signed-secret",
        "headers":{"token":"header-secret"}})
}

pub(super) fn session(state: &str) -> Value {
    let workspace = "demo";
    json!({"session_id":SESSION,"state":state,"project_id":workspace,
        "pool":"mac-1","scene_sha256":HASH,"generation":1,"minutes":30,
        "image":{"slot":1,"digest":format!("sha256:{HASH}"),"worker_protocol":4,"blender_version":"5.3.1"},
        "created_at":TIME,"cursor":"a","cost":{"settled_nano_usd":125_000_000,"reserved_nano_usd":1_000_000_000}})
}

#[tokio::test]
async fn pool_info_is_compact_and_discards_sensitive_fields() -> Test {
    let mut rpc = Rpc::configured(Some("draw".into())).await?;
    rpc.call("pool_info", json!({})).await?;
    rpc.accept("GET /v1/pools").await?.json(pools()).await?;
    rpc.accept("GET /v1/health")
        .await?
        .json(json!({"status":"ok","version":"0.1.1","worker_protocols":[4]}))
        .await?;
    let (text, _) = rpc.success().await?;
    let value: Value = serde_json::from_str(&text)?;
    assert_eq!(value.to_string(), text);
    assert_eq!(value.get("worker_protocols"), Some(&json!([4])));
    assert_eq!(value.get("project_rule"), Some(&Value::Null));
    assert!(value.get("compatibility_hint").is_none());
    assert_eq!(value.pointer("/targets/api_key"), Some(&json!(["gcp/l4"])));
    assert_eq!(
        value.pointer("/targets/[redacted]"),
        Some(&json!(["[redacted]", "[redacted]"]))
    );
    assert_eq!(value.get("default_target"), Some(&json!("draw")));
    assert_eq!(
        value.pointer("/targets/draw"),
        Some(&json!(["mac-1", "gcp/l4"]))
    );
    assert_eq!(value.pointer("/pools/1/usd_per_hour"), Some(&json!(1.8)));
    assert_eq!(value.pointer("/pools/1/status"), Some(&json!("ready")));
    assert_eq!(
        value.pointer("/default_pool_order/0"),
        Some(&json!("mac-1"))
    );
    assert!(value.pointer("/pools/0/backend").is_none());
    rpc.close().await
}

#[tokio::test]
async fn slow_upload_does_not_consume_the_session_open_wait() -> Test {
    let mut rpc = Rpc::open().await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("scene.blend");
    fs::write(&path, b"BLENDER test")?;
    rpc.call(
        "start_session",
        json!({"scene_path":path,"target":"draw","idempotency_key":"open-1",
        "wait_seconds":45,"allow_scripts":true,"label":"shot 3"}),
    )
    .await?;
    rpc.accept("GET /v1/pools").await?.json(pools()).await?;
    let upload = rpc.accept("POST /v1/scenes").await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&upload.body)?,
        json!({"size":12,"sha256":HASH,"md5":"847eabb4ac7c1e2957de172c6b599281"})
    );
    upload
        .json(json!({"sha256":HASH,"state":"uploading","upload":{
        "url":format!("{}/put?signed-secret",rpc.url),"headers":{"x-signed":"header-secret"}}}))
        .await?;
    let put = rpc.accept("PUT /put?signed-secret").await?;
    assert_eq!(put.body, b"BLENDER test");
    assert!(
        put.headers
            .get("x-signed")
            .is_some_and(|v| v == "header-secret")
    );
    super::deadlines::exceed_short_rpc_window().await;
    put.bytes(200, b"").await?;
    rpc.accept(&format!("POST /v1/scenes/{HASH}/confirm"))
        .await?
        .json(json!({"sha256":HASH,"state":"ready"}))
        .await?;
    let start = rpc.accept("POST /v1/sessions").await?;
    assert_eq!(
        start.headers.get("idempotency-key").map(String::as_str),
        Some("open-1")
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&start.body)?,
        json!({"scene_sha256":HASH,"allow_scripts":true,"minutes":30,"label":"shot 3","pool":"mac-1"})
    );
    start.json(session("starting")).await?;
    rpc.accept(&format!("GET /v1/sessions/{SESSION}?wait_seconds=25"))
        .await?
        .json(session("ready"))
        .await?;
    let (text, _) = rpc.success().await?;
    assert!(text.starts_with(&format!(
        "session_id: {SESSION}\nready, pool mac-1, generation 1"
    )));
    rpc.close().await
}

#[tokio::test]
async fn ambiguous_target_lists_candidates_without_starting_then_accepts_exact_selectors() -> Test {
    let mut rpc = Rpc::open().await?;
    rpc.call("start_session", json!({"scene":HASH,"target":"l4"}))
        .await?;
    rpc.accept("GET /v1/pools").await?.json(pools()).await?;
    assert_eq!(
        rpc.failure().await?,
        "ambiguous target 'l4', matching pools l4-east, l4-west"
    );
    for (target, expected) in [("mac-1", "mac-1"), ("gcp/us-east4/l4", "l4-east")] {
        rpc.call("start_session", json!({"scene":HASH,"target":target}))
            .await?;
        rpc.accept("GET /v1/pools").await?.json(pools()).await?;
        let sent = rpc.accept("POST /v1/sessions").await?;
        let body: Value = serde_json::from_slice(&sent.body)?;
        assert_eq!(body.get("pool"), Some(&json!(expected)));
        assert!(body.get("gpu").is_none());
        sent.json(session("ready")).await?;
        assert!(rpc.success().await?.0.contains(SESSION));
    }
    rpc.call(
        "start_session",
        json!({"scene":HASH,"provider":"gcp","region":"us-east4","gpu":"l4"}),
    )
    .await?;
    let sent = rpc.accept("POST /v1/sessions").await?;
    let body: Value = serde_json::from_slice(&sent.body)?;
    assert_eq!(body.get("gpu"), Some(&json!("nvidia-l4")));
    assert_eq!(body.get("region"), Some(&json!("us-east4")));
    assert_eq!(body.get("provider"), Some(&json!("gcp")));
    assert!(body.get("pool").is_none());
    sent.json(session("ready")).await?;
    assert!(rpc.success().await?.0.contains(SESSION));
    rpc.close().await
}

#[tokio::test]
async fn invalid_arguments_are_tool_errors_before_any_http_request() -> Test {
    let mut rpc = Rpc::open().await?;
    for (name, args, expected) in [
        ("pool_info", json!({"api_key":key()}), "Invalid"),
        (
            "start_session",
            json!({"scene":HASH,"pool":"mac-1","target":"draw"}),
            "explicit placement",
        ),
        (
            "start_session",
            json!({"scene":HASH,"wait_seconds":"30"}),
            "wait_seconds",
        ),
        (
            "start_session",
            json!({"scene":"private.txt"}),
            ".blend file",
        ),
        (
            "start_session",
            json!({"scene":HASH,"idempotency_key":" "}),
            "idempotency_key",
        ),
        (
            "execute_blender_code",
            json!({"session_id":SESSION,"frame":1,"frames":[2]}),
            "frame or frames",
        ),
        (
            "execute_blender_code",
            json!({"session_id":SESSION,"picture":false,"frames":[]}),
            "picture=true",
        ),
        (
            "execute_blender_code",
            json!({"session_id":SESSION,"frames":vec![1;21]}),
            "1 to 20 frames",
        ),
        (
            "save_session",
            json!({"session_id":SESSION,"download_to":"relative.blend"}),
            "absolute",
        ),
        ("stop_session", json!({"session_id":key()}), "Invalid"),
        ("session_status", json!({"command_id":"run"}), "session_id"),
    ] {
        rpc.call(name, args).await?;
        assert!(rpc.failure().await?.contains(expected));
    }
    rpc.close().await
}

#[tokio::test]
async fn refusal_auth_and_service_failures_are_redacted_and_recoverable() -> Test {
    let mut rpc = Rpc::open().await?;
    let secret = json!({"code":"old_generation","message":format!("Refresh generation {} https://example.invalid/signed-secret",key()),
        "signed_headers":{"x":"header-secret"}}).to_string();
    for (tool, route, status, code) in [
        (
            "save_session",
            format!("POST /v1/sessions/{SESSION}/commands?wait_seconds=10&pictures=inline"),
            409,
            "[old_generation] Refresh generation",
        ),
        (
            "stop_session",
            format!("POST /v1/sessions/{SESSION}/stop"),
            401,
            "[unauthorized]",
        ),
    ] {
        rpc.call(tool, json!({"session_id":SESSION})).await?;
        rpc.accept(&route)
            .await?
            .bytes(status, secret.as_bytes())
            .await?;
        assert!(rpc.failure().await?.starts_with(code));
    }
    rpc.call("session_status", json!({"session_id":SESSION}))
        .await?;
    let route = format!("GET /v1/sessions/{SESSION}?wait_seconds=25");
    rpc.accept(&route)
        .await?
        .bytes(503, secret.as_bytes())
        .await?;
    let retry = rpc.accept(&route).await?;
    super::deadlines::expire_wait().await;
    assert!(rpc.failure().await?.starts_with("[unavailable]"));
    drop(retry);
    rpc.call("session_status", json!({})).await?;
    rpc.accept("GET /v1/sessions")
        .await?
        .json(json!({"sessions":[]}))
        .await?;
    assert_eq!(rpc.success().await?.0, "no open session");
    rpc.close().await
}

#[tokio::test]
async fn status_reports_the_last_save_and_stop_flags_unsaved_changes() -> Test {
    let mut rpc = Rpc::open().await?;
    let history = format!("GET /v1/sessions/{SESSION}/commands?after_sequence=0&limit=20");
    for (tool, method, state) in [
        (
            "session_status",
            format!("GET /v1/sessions/{SESSION}?wait_seconds=25"),
            "ready",
        ),
        (
            "stop_session",
            format!("POST /v1/sessions/{SESSION}/stop"),
            "ended",
        ),
    ] {
        rpc.call(tool, json!({"session_id":SESSION})).await?;
        let mut answer = session(state);
        answer.as_object_mut().ok_or("session")?.insert(
            "last_save".into(),
            json!({"scene_sha256":HASH,"last_sequence":1,"saved_at":TIME,"save_id":"checkpoint"}),
        );
        rpc.accept(&method).await?.json(answer).await?;
        rpc.accept(&history).await?.json(json!({"commands":[
            {"command_id":"keep","sequence":1,"generation":1,"kind":"save","state":"done","submitted_at":TIME},
            {"command_id":"paint","sequence":2,"generation":1,"kind":"run","state":"done","submitted_at":TIME,"started_at":TIME}
        ]})).await?;
        let text = if state == "ended" {
            rpc.accept(&format!("GET /v1/sessions/{SESSION}/commands/keep")).await?.json(json!({
                "command_id":"keep","sequence":1,"generation":1,"kind":"save","state":"done",
                "submitted_at":TIME,"cursor":"c","output":"packing warning https://example.invalid/signed-secret"
            })).await?;
            rpc.failure().await?
        } else {
            rpc.success().await?.0
        };
        assert!(text.contains("paint"));
        if state == "ready" {
            assert!(text.contains("keep"));
            let data: Value = serde_json::from_str(text.lines().last().ok_or("no status")?)?;
            assert_eq!(data.get("commands_since_save"), Some(&json!(1)));
            assert_eq!(data.get("worker_protocol"), Some(&json!(4)));
            assert_eq!(data.get("cost_usd"), Some(&json!(0.125)));
            assert_eq!(data.get("last_save"), Some(&json!(HASH)));
            assert_eq!(data.get("idle_seconds"), Some(&Value::Null));
            assert_eq!(data.get("remaining_seconds"), Some(&Value::Null));
        } else {
            assert!(text.contains("LOST:"));
            assert!(
                text.contains("\nNOT everything is in this save:\n  | packing warning [redacted]")
            );
            assert!(text.contains("\nCommands ran after the last confirmed save."));
        }
    }
    rpc.close().await
}

#[tokio::test]
async fn stop_waits_for_the_last_save_and_reports_the_kept_hash() -> Test {
    let mut rpc = Rpc::open().await?;
    rpc.call("stop_session", json!({"session_id":SESSION}))
        .await?;
    rpc.accept(&format!("POST /v1/sessions/{SESSION}/stop"))
        .await?
        .json(session("busy"))
        .await?;
    let mut ended = session("ended");
    ended.as_object_mut().ok_or("session")?.insert(
        "last_save".into(),
        json!({"scene_sha256":HASH,"last_sequence":3,"saved_at":TIME}),
    );
    rpc.accept(&format!(
        "GET /v1/sessions/{SESSION}?cursor=a&wait_seconds=25"
    ))
    .await?
    .json(ended)
    .await?;
    rpc.accept(&format!(
        "GET /v1/sessions/{SESSION}/commands?after_sequence=3&limit=20"
    ))
    .await?
    .json(json!({"commands":[]}))
    .await?;
    let (text, _) = rpc.success().await?;
    assert!(text.contains("ended") && text.contains(HASH));
    assert!(text.contains("No unsaved commands"));
    rpc.close().await
}

#[tokio::test]
async fn cancelling_a_new_start_while_polling_stops_the_unclaimed_machine() -> Test {
    let mut rpc = Rpc::open().await?;
    rpc.call("start_session", json!({"scene":HASH})).await?;
    let post = rpc.accept("POST /v1/sessions").await?;
    assert!(post.headers.contains_key("idempotency-key"));
    post.json(session("starting")).await?;
    let poll = rpc
        .accept(&format!("GET /v1/sessions/{SESSION}?wait_seconds=25"))
        .await?;
    rpc.cancel().await?;
    rpc.accept(&format!("POST /v1/sessions/{SESSION}/stop"))
        .await?
        .json(session("ended"))
        .await?;
    drop(poll);
    rpc.close().await
}

#[tokio::test]
async fn cancelled_preparation_aborts_the_inflight_read_or_upload_before_launch() -> Test {
    let mut rpc = Rpc::open().await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("large.blend");
    fs::write(&path, b"BLENDER test")?;
    for phase in ["pools", "upload"] {
        let mut args = json!({"scene_path":path});
        let request = if phase == "pools" {
            args.as_object_mut()
                .ok_or("args")?
                .insert("target".into(), json!("draw"));
            rpc.call("start_session", args).await?;
            rpc.accept("GET /v1/pools").await?
        } else {
            rpc.call("start_session", args).await?;
            rpc.accept("POST /v1/scenes")
                .await?
                .json(json!({"sha256":HASH,"state":"uploading",
                "upload":{"url":format!("{}/put",rpc.url),"headers":{}}}))
                .await?;
            rpc.accept("PUT /put").await?
        };
        rpc.cancel().await?;
        request.expect_disconnect().await?;
    }
    rpc.call("pool_info", json!({})).await?;
    rpc.accept("GET /v1/pools").await?.json(pools()).await?;
    rpc.accept("GET /v1/health")
        .await?
        .json(json!({"status":"ok","version":"0.1.1","worker_protocols":[4]}))
        .await?;
    assert!(rpc.success().await?.0.contains("mac-1"));
    rpc.close().await
}

#[tokio::test]
async fn cancelling_a_caller_key_never_stops_an_existing_session() -> Test {
    let mut rpc = Rpc::open().await?;
    rpc.call(
        "start_session",
        json!({"scene":HASH,"idempotency_key":"existing"}),
    )
    .await?;
    let start = rpc.accept("POST /v1/sessions").await?;
    assert_eq!(
        start.headers.get("idempotency-key").map(String::as_str),
        Some("existing")
    );
    start.json(session("starting")).await?;
    let poll = rpc
        .accept(&format!("GET /v1/sessions/{SESSION}?wait_seconds=25"))
        .await?;
    rpc.cancel().await?;
    poll.expect_disconnect().await?;
    rpc.call("session_status", json!({})).await?;
    rpc.accept("GET /v1/sessions")
        .await?
        .json(json!({"sessions":[session("ready")]}))
        .await?;
    assert!(rpc.success().await?.0.contains(SESSION));
    rpc.close().await
}

#[tokio::test]
async fn uncertain_stop_warns_about_billing_and_refusal_keeps_safe_advice() -> Test {
    let mut rpc = Rpc::open().await?;
    rpc.call("stop_session", json!({"session_id":SESSION}))
        .await?;
    rpc.accept(&format!("POST /v1/sessions/{SESSION}/stop"))
        .await?
        .json(json!({}))
        .await?;
    let text = rpc.failure().await?;
    assert!(
        text.contains("billing") && text.contains("retry stop_session") && text.contains(SESSION)
    );
    rpc.call("start_session", json!({"scene":HASH})).await?;
    let refusal = json!({"code":"limit","message":format!("Only a shorter session fits {}",key()),"possible_seconds":420});
    rpc.accept("POST /v1/sessions")
        .await?
        .bytes(409, refusal.to_string().as_bytes())
        .await?;
    let message = rpc.failure().await?;
    assert!(
        message.starts_with("[limit] Only a shorter session fits")
            && message.contains("start_session(minutes=7)")
    );
    rpc.close().await
}

#[tokio::test]
async fn offline_preset_entry_falls_through_and_unknown_targets_are_redacted() -> Test {
    let mut rpc = Rpc::open().await?;
    let mut inventory = pools();
    *inventory.pointer_mut("/pools/0/status").ok_or("status")? = json!("offline");
    rpc.call("start_session", json!({"scene":HASH,"target":"draw"}))
        .await?;
    rpc.accept("GET /v1/pools").await?.json(inventory).await?;
    let start = rpc.accept("POST /v1/sessions").await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&start.body)?.get("pool"),
        Some(&json!("l4-east"))
    );
    let mut ready = session("ready");
    *ready.get_mut("pool").ok_or("pool")? = json!("l4-east");
    start.json(ready).await?;
    let (text, _) = rpc.success().await?;
    assert!(text.contains(SESSION) && text.contains("pool l4-east"));
    assert!(text.lines().any(|line| line == "skipped mac-1 (offline)"));
    let summary: Value = serde_json::from_str(text.lines().last().ok_or("no status json")?)?;
    assert_eq!(summary.get("pool"), Some(&json!("l4-east")));
    assert_eq!(summary.get("worker_protocol"), Some(&json!(4)));
    assert_eq!(summary.get("commands_since_save"), Some(&Value::Null));
    rpc.call("start_session", json!({"scene":HASH,"target":key()}))
        .await?;
    rpc.accept("GET /v1/pools").await?.json(pools()).await?;
    assert!(rpc.failure().await?.contains("[redacted]"));
    rpc.close().await
}

#[tokio::test]
async fn lost_session_preserves_the_machine_warning_and_failed_save() -> Test {
    let mut rpc = Rpc::open().await?;
    let mut lost = session("lost");
    lost.as_object_mut().ok_or("session")?.insert(
        "message".into(),
        json!("final save interrupted\nhttps://example.invalid/signed-secret"),
    );
    rpc.call("stop_session", json!({"session_id":SESSION}))
        .await?;
    rpc.accept(&format!("POST /v1/sessions/{SESSION}/stop"))
        .await?
        .json(lost)
        .await?;
    rpc.accept(&format!("GET /v1/sessions/{SESSION}/commands?after_sequence=0&limit=20")).await?.json(json!({"commands":[
        {"command_id":"latest","sequence":1,"generation":1,"kind":"save","state":"failed","submitted_at":TIME}
    ]})).await?;
    let message = rpc.failure().await?;
    assert!(message.contains("\nfinal save reported:\n  | final save interrupted\n  | [redacted]"));
    assert!(
        message.contains("\nSession lost.") && message.contains("\nSave latest has status failed.")
    );
    assert!(!message.contains("No unsaved commands"));
    rpc.close().await
}

#[tokio::test]
async fn eof_waits_for_the_unclaimed_session_stop_response() -> Test {
    let (mut rpc, stop) = stopping_after_eof().await?;
    super::deadlines::advance(Duration::from_secs(6)).await;
    tokio::select! {
        result = &mut rpc.server => return Err(format!("server exited before stop reply: {result:?}").into()),
        () = tokio::time::sleep(Duration::from_millis(50)) => {}
    }
    stop.json(session("ended")).await?;
    rpc.close().await
}

#[tokio::test]
async fn stalled_stop_does_not_extend_the_shutdown_deadline() -> Test {
    let (rpc, _stop) = stopping_after_eof().await?;
    super::deadlines::advance(Duration::from_secs(11)).await;
    let result = tokio::time::timeout(Duration::from_secs(1), rpc.server).await??;
    assert!(matches!(result, Err(super::McpError::ShutdownTimeout)));
    Ok(())
}

async fn stopping_after_eof() -> Test<(Rpc, super::Exchange)> {
    let mut rpc = Rpc::open().await?;
    rpc.call("start_session", json!({"scene":HASH})).await?;
    rpc.accept("POST /v1/sessions")
        .await?
        .json(session("starting"))
        .await?;
    let _poll = rpc
        .accept(&format!("GET /v1/sessions/{SESSION}?wait_seconds=25"))
        .await?;
    rpc.pipe.get_mut().shutdown().await?;
    let stop = rpc
        .accept(&format!("POST /v1/sessions/{SESSION}/stop"))
        .await?;
    Ok((rpc, stop))
}

#[tokio::test]
async fn eof_during_creation_stops_only_the_auto_keyed_session() -> Test {
    for key in [None, Some("existing")] {
        let mut rpc = Rpc::open().await?;
        rpc.call("start_session", json!({"scene":HASH,"idempotency_key":key}))
            .await?;
        let start = rpc.accept("POST /v1/sessions").await?;
        rpc.pipe.get_mut().shutdown().await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        start.json(session("ready")).await?;
        if key.is_none() {
            let route = format!("POST /v1/sessions/{SESSION}/stop");
            let stop = tokio::select! {
                request = rpc.accept(&route) => request?,
                () = tokio::time::sleep(Duration::from_secs(2)) => return Err("no stop after EOF".into()),
            };
            stop.json(session("ended")).await?;
        }
        tokio::select! {
            result = &mut rpc.server => result??,
            request = rpc.listener.accept() => return Err(format!("unexpected request after EOF from {}",request?.1).into()),
            () = tokio::time::sleep(super::LIMIT) => return Err("server did not shut down".into()),
        }
    }
    Ok(())
}

#[tokio::test]
async fn start_session_accepts_built_in_blank_scene() -> Test {
    const BLANK_HASH: &str = "6a91bef812c88d317829322b43a3a14ae047167760d07682bc1e8c00093f605e";
    let mut rpc = Rpc::open().await?;
    rpc.call("start_session", json!({"scene":"blank"})).await?;
    let plan = rpc.accept("POST /v1/scenes/chunks/plan").await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&plan.body)?.get("sha256"),
        Some(&json!(BLANK_HASH))
    );
    plan.json(json!({"status":"ready","sha256":BLANK_HASH,"missing":[]}))
        .await?;
    let start = rpc.accept("POST /v1/sessions").await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&start.body)?.get("scene_sha256"),
        Some(&json!(BLANK_HASH))
    );
    start.json(session("ready")).await?;
    assert!(rpc.success().await?.0.contains(SESSION));
    rpc.close().await
}

#[tokio::test]
async fn session_status_computes_idle_and_remaining_seconds() -> Test {
    let mut rpc = Rpc::open().await?;
    let now = brender_protocol::types::UtcTime::now();
    let idle_since = now - Duration::from_secs(90);
    let idle_ends_at = now + Duration::from_secs(120);
    let limit_at = now + Duration::from_secs(600);
    let mut answer = session("ready");
    let obj = answer.as_object_mut().ok_or("session")?;
    obj.insert("idle_since".into(), json!(idle_since));
    obj.insert("idle_ends_at".into(), json!(idle_ends_at));
    obj.insert("limit_at".into(), json!(limit_at));

    rpc.call("session_status", json!({"session_id":SESSION}))
        .await?;
    rpc.accept(&format!("GET /v1/sessions/{SESSION}?wait_seconds=25"))
        .await?
        .json(answer)
        .await?;
    rpc.accept(&format!(
        "GET /v1/sessions/{SESSION}/commands?after_sequence=0&limit=20"
    ))
    .await?
    .json(json!({"commands":[]}))
    .await?;
    let (text, _) = rpc.success().await?;
    let data: Value = serde_json::from_str(text.lines().last().ok_or("no status")?)?;
    let idle_s = data
        .get("idle_seconds")
        .and_then(Value::as_i64)
        .ok_or("missing idle_seconds")?;
    let rem_s = data
        .get("remaining_seconds")
        .and_then(Value::as_i64)
        .ok_or("missing remaining_seconds")?;
    assert!((85..=105).contains(&idle_s), "idle_seconds={idle_s}");
    assert!((105..=125).contains(&rem_s), "remaining_seconds={rem_s}");
    rpc.close().await
}

#[tokio::test]
async fn session_status_clamps_expired_and_future_timers_and_handles_single_deadlines() -> Test {
    let mut rpc = Rpc::open().await?;
    let now = brender_protocol::types::UtcTime::now();
    let cases = [
        (
            Some(now + Duration::from_secs(60)),
            Some(now - Duration::from_secs(30)),
            Some(now - Duration::from_secs(10)),
            Some(0_i64),
            Some(0_i64),
        ),
        (None, None, Some(now + Duration::from_secs(200)), None, None),
        (None, Some(now + Duration::from_secs(150)), None, None, None),
    ];
    for (idx, (idle_since, idle_ends_at, limit_at, expected_idle, expected_rem)) in
        cases.into_iter().enumerate()
    {
        let mut answer = session("ready");
        let obj = answer.as_object_mut().ok_or("session")?;
        if let Some(t) = idle_since {
            obj.insert("idle_since".into(), json!(t));
        }
        if let Some(t) = idle_ends_at {
            obj.insert("idle_ends_at".into(), json!(t));
        }
        if let Some(t) = limit_at {
            obj.insert("limit_at".into(), json!(t));
        }
        rpc.call("session_status", json!({"session_id":SESSION}))
            .await?;
        rpc.accept(&format!("GET /v1/sessions/{SESSION}?wait_seconds=25"))
            .await?
            .json(answer)
            .await?;
        rpc.accept(&format!(
            "GET /v1/sessions/{SESSION}/commands?after_sequence=0&limit=20"
        ))
        .await?
        .json(json!({"commands":[]}))
        .await?;
        let (text, _) = rpc.success().await?;
        let data: Value = serde_json::from_str(text.lines().last().ok_or("no status")?)?;
        if idx == 0 {
            assert_eq!(data.get("idle_seconds"), Some(&json!(expected_idle)));
            assert_eq!(data.get("remaining_seconds"), Some(&json!(expected_rem)));
        } else {
            assert_eq!(data.get("idle_seconds"), Some(&Value::Null));
            let rem = data
                .get("remaining_seconds")
                .and_then(Value::as_i64)
                .ok_or("missing remaining_seconds")?;
            let target = if idx == 1 { 200 } else { 150 };
            assert!(
                ((target - 15)..=(target + 5)).contains(&rem),
                "case {idx} remaining_seconds={rem}"
            );
        }
    }
    rpc.close().await
}

#[tokio::test]
async fn pool_info_reports_protocol_compatibility_and_survives_health_failure() -> Test {
    let mut rpc = Rpc::open().await?;
    for (status, body, expected_protos, expected_hint) in [
        (
            200,
            json!({"version":"1","worker_protocols":[1,2,3]}),
            json!([1, 2, 3]),
            Some("Worker protocol 4 absent"),
        ),
        (
            200,
            json!({"version":"1","worker_protocols":[3,4]}),
            json!([3, 4]),
            None,
        ),
        (
            200,
            json!({"version":"1","worker_protocols":[]}),
            json!([]),
            Some("did not advertise worker protocol 4"),
        ),
        (
            200,
            json!({"version":"1","worker_protocols":[5]}),
            json!([5]),
            Some("did not advertise worker protocol 4"),
        ),
        (
            503,
            json!({"message":"down"}),
            Value::Null,
            Some("/v1/health failed"),
        ),
    ] {
        rpc.call("pool_info", json!({})).await?;
        rpc.accept("GET /v1/pools").await?.json(pools()).await?;
        rpc.accept("GET /v1/health")
            .await?
            .bytes(status, body.to_string().as_bytes())
            .await?;
        let (text, _) = rpc.success().await?;
        let value: Value = serde_json::from_str(&text)?;
        assert_eq!(value.get("worker_protocols"), Some(&expected_protos));
        assert_eq!(value.pointer("/pools/0/pool"), Some(&json!("mac-1")));
        match expected_hint {
            Some(fragment) => assert!(
                value
                    .get("compatibility_hint")
                    .and_then(Value::as_str)
                    .is_some_and(|h| h.contains(fragment)),
                "{value}"
            ),
            None => assert!(value.get("compatibility_hint").is_none(), "{value}"),
        }
    }
    rpc.close().await
}

#[tokio::test]
async fn start_session_appends_trailing_status_json_for_ready_and_failed_starts() -> Test {
    let mut rpc = Rpc::open().await?;
    rpc.call("start_session", json!({"scene":HASH})).await?;
    rpc.accept("POST /v1/sessions")
        .await?
        .json(session("ready"))
        .await?;
    let (ready_text, _) = rpc.success().await?;
    assert!(ready_text.starts_with(&format!("session_id: {SESSION}\nready")));
    let ready_json: Value = serde_json::from_str(ready_text.lines().last().ok_or("missing json")?)?;
    assert_eq!(ready_json.get("session"), Some(&json!(SESSION)));
    assert_eq!(ready_json.get("state"), Some(&json!("ready")));
    assert_eq!(ready_json.get("worker_protocol"), Some(&json!(4)));
    assert_eq!(ready_json.get("commands_since_save"), Some(&Value::Null));

    rpc.call("start_session", json!({"scene":HASH})).await?;
    rpc.accept("POST /v1/sessions")
        .await?
        .json(session("refused"))
        .await?;
    let refused_text = rpc.failure().await?;
    let refused_json: Value =
        serde_json::from_str(refused_text.lines().last().ok_or("missing json")?)?;
    assert_eq!(refused_json.get("state"), Some(&json!("refused")));
    assert_eq!(refused_json.get("worker_protocol"), Some(&json!(4)));
    assert_eq!(refused_json.get("commands_since_save"), Some(&Value::Null));
    rpc.close().await
}

#[tokio::test]
async fn start_session_waiting_timeout_redacts_hostile_detail_before_json_serialization() -> Test {
    let mut rpc = Rpc::open().await?;
    let mut waiting = session("waiting");
    let obj = waiting.as_object_mut().ok_or("session")?;
    obj.insert("waiting".into(), json!("waiting_for_capacity"));
    obj.insert(
        "waiting_detail".into(),
        json!(format!(
            "api_key=leaked \"quoted\"\nhttps://example.invalid/signed-secret\x1b[31m {}",
            key()
        )),
    );
    rpc.call("start_session", json!({"scene":HASH,"wait_seconds":5}))
        .await?;
    rpc.accept("POST /v1/sessions").await?.json(waiting).await?;
    let _poll = rpc
        .accept(&format!("GET /v1/sessions/{SESSION}?wait_seconds=5"))
        .await?;
    super::deadlines::advance(Duration::from_secs(6)).await;
    let (wait_text, _) = rpc.success().await?;
    assert!(wait_text.contains(&format!("Check session_status(session_id='{SESSION}')")));
    let wait_json: Value = serde_json::from_str(wait_text.lines().last().ok_or("missing json")?)?;
    assert_eq!(wait_json.get("state"), Some(&json!("waiting")));
    assert_eq!(wait_json.get("worker_protocol"), Some(&json!(4)));
    assert_eq!(wait_json.get("commands_since_save"), Some(&Value::Null));
    let detail = wait_json
        .get("waiting_detail")
        .and_then(Value::as_str)
        .ok_or("waiting_detail")?;
    assert!(detail.contains("[redacted]"));
    assert!(!detail.contains("leaked") && !detail.contains("signed-secret"));
    rpc.close().await
}
