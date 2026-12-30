use super::{Rpc, SESSION, TIME, Test, sessions::session};
use serde_json::{Value, json};
use std::time::Duration;

const EXCEED_POLL_BUDGET: Duration = Duration::from_secs(65);

pub(super) async fn expire_wait() {
    advance(EXCEED_POLL_BUDGET).await;
}

pub(super) async fn exceed_short_rpc_window() {
    advance(Duration::from_secs(50)).await;
}

pub(super) async fn advance(duration: Duration) {
    tokio::time::pause();
    tokio::time::advance(duration).await;
    tokio::time::resume();
}

#[tokio::test]
async fn session_poll_deadline_preserves_the_latest_status_json() -> Test {
    let mut rpc = Rpc::open().await?;
    rpc.call("session_status", json!({"session_id":SESSION}))
        .await?;
    rpc.accept(&format!("GET /v1/sessions/{SESSION}?wait_seconds=25"))
        .await?
        .json(session("starting"))
        .await?;
    let _poll = rpc
        .accept(&format!(
            "GET /v1/sessions/{SESSION}?cursor=a&wait_seconds=25"
        ))
        .await?;
    expire_wait().await;
    let (text, _) = rpc.success().await?;
    let status: Value = serde_json::from_str(text.lines().last().ok_or("no status")?)?;
    assert_eq!(status.get("state"), Some(&json!("starting")));
    assert_eq!(status.get("session"), Some(&json!(SESSION)));
    assert_eq!(status.get("commands_since_save"), Some(&Value::Null));
    rpc.close().await
}

#[tokio::test]
async fn history_timeout_is_not_an_empty_history_or_a_lost_session() -> Test {
    let mut rpc = Rpc::open().await?;
    for (tool, route) in [
        (
            "session_status",
            format!("GET /v1/sessions/{SESSION}?wait_seconds=25"),
        ),
        ("stop_session", format!("POST /v1/sessions/{SESSION}/stop")),
    ] {
        rpc.call(tool, json!({"session_id":SESSION})).await?;
        rpc.accept(&route).await?.json(session("ended")).await?;
        let _history = rpc
            .accept(&format!(
                "GET /v1/sessions/{SESSION}/commands?after_sequence=0&limit=20"
            ))
            .await?;
        expire_wait().await;
        let text = if tool == "stop_session" {
            rpc.failure().await?
        } else {
            rpc.success().await?.0
        };
        assert!(
            text.contains(SESSION) && text.contains("ended") && text.contains("unverified"),
            "{text}"
        );
        if tool == "session_status" {
            let data: Value = serde_json::from_str(text.lines().last().ok_or("no JSON")?)?;
            assert_eq!(data.get("commands_since_save"), Some(&Value::Null));
        }
    }
    rpc.close().await
}

#[tokio::test]
async fn accepted_stop_returns_stopping_on_deadline_and_warns_on_poll_failure() -> Test {
    let mut rpc = Rpc::open().await?;
    for status in [None, Some(401)] {
        rpc.call("stop_session", json!({"session_id":SESSION}))
            .await?;
        rpc.accept(&format!("POST /v1/sessions/{SESSION}/stop"))
            .await?
            .json(session("busy"))
            .await?;
        let poll = rpc
            .accept(&format!(
                "GET /v1/sessions/{SESSION}?cursor=a&wait_seconds=25"
            ))
            .await?;
        let text = if let Some(code) = status {
            poll.bytes(code, b"").await?;
            rpc.failure().await?
        } else {
            expire_wait().await;
            rpc.success().await?.0
        };
        assert!(text.contains(SESSION) && text.contains("stopping") && text.contains("billing"));
        if status.is_some() {
            assert!(text.contains("[unauthorized]") && text.contains("retry stop_session"));
        }
    }
    rpc.close().await
}

#[tokio::test]
async fn command_watch_and_save_resume_keep_the_latest_id_at_deadline() -> Test {
    let mut rpc = Rpc::open().await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("work.blend");
    let answer = json!({"command_id":"keep","sequence":2,"generation":3,"kind":"save",
        "state":"running","submitted_at":TIME,"cursor":"abc"});
    for (tool, args, route) in [
        (
            "session_status",
            json!({"session_id":SESSION,"command_id":"keep"}),
            format!("GET /v1/sessions/{SESSION}/commands/keep?wait_seconds=25&pictures=inline"),
        ),
        (
            "save_session",
            json!({"session_id":SESSION,"command_id":"keep","generation":3,"download_to":path}),
            format!("POST /v1/sessions/{SESSION}/commands?wait_seconds=10&pictures=inline"),
        ),
    ] {
        rpc.call(tool, args).await?;
        rpc.accept(&route).await?.json(answer.clone()).await?;
        let _poll = rpc.accept(&format!("GET /v1/sessions/{SESSION}/commands/keep?wait_seconds=25&cursor=abc&pictures=inline")).await?;
        expire_wait().await;
        let (text, _) = rpc.success().await?;
        assert!(text.contains("still pending or running") && text.contains("command_id='keep'"));
        if tool == "save_session" {
            assert!(
                text.contains("download_to") && text.contains("generation=3") && !path.exists()
            );
        }
    }
    rpc.close().await
}

#[tokio::test]
async fn pagination_retains_open_sessions_on_a_cycle_or_late_page_timeout() -> Test {
    let mut rpc = Rpc::open().await?;
    for next in [Some("first"), None] {
        rpc.call("session_status", json!({})).await?;
        rpc.accept("GET /v1/sessions")
            .await?
            .json(json!({"sessions":[session("ready")],"next_page":"first"}))
            .await?;
        rpc.accept("GET /v1/sessions?page=first")
            .await?
            .json(json!({"sessions":[],"next_page":"second"}))
            .await?;
        let last = rpc.accept("GET /v1/sessions?page=second").await?;
        if let Some(page) = next {
            last.json(json!({"sessions":[],"next_page":page})).await?;
        } else {
            expire_wait().await;
        }
        let (text, _) = rpc.success().await?;
        assert!(text.contains(SESSION) && text.contains("incomplete"));
        assert!(text.contains(if next.is_some() { "cycle" } else { "deadline" }));
    }
    rpc.close().await
}
