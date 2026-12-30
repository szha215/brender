use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    time::timeout,
};

use super::{LIMIT, Server, TIME, Test, finish, key, result};

const HEAD: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";

fn snapshot() -> Value {
    json!({
        "observed_at":TIME, "paused":true,
        "hosts":[{"host_id":"host-1","pool":"west","provider":"gcp","region":"west",
            "gpu":"nvidia-l4","status":"online","active_workers":2,"max_workers":3}],
        "workers":[
            {"worker_id":"wrk-aaaaaaaaaaaaaaaaaaaa","pool":"west","host_id":"host-1",
            "state":"rendering","started_at":TIME,"work":{"kind":"job",
                "job_id":"job-aaaaaaaaaaaaaaaaaaaa","label":"night sky",
                "frames_done":4,"frames_total":12,"current_frame":7}},
            {"worker_id":"wrk-bbbbbbbbbbbbbbbbbbbb","pool":"west","state":"session_ready",
            "started_at":TIME,"work":{"kind":"session","session_id":"ses-bbbbbbbbbbbbbbbbbbbb",
                "state":"ready","commands_run":1,"idle_seconds":23,"label":"brw_id_secret"}}
        ],
        "future":key()
    })
}

#[tokio::test]
async fn ps_describes_capacity_work_and_an_empty_fleet() -> Test {
    let server = Server::new().await?;
    let child = server.start(&["ps"])?;
    server.reply("GET /v1/fleet", snapshot()).await?;
    let output = finish(child, 0).await?;
    let text = std::str::from_utf8(&output.stdout)?;
    for field in [
        "Fleet paused",
        "host-1",
        "online",
        "west",
        "nvidia-l4",
        "2/3",
        "wrk-aaaaaaaaaaaaaaaaaaaa",
        "rendering",
        "job-aaaaaaaaaaaaaaaaaaaa",
        "4/12 frames",
        "frame 7",
        "night sky",
        "session_ready",
        "ses-bbbbbbbbbbbbbbbbbbbb",
        "1 command, idle 23s",
        "[redacted]",
    ] {
        assert!(text.contains(field), "missing {field}");
    }
    assert!(!text.contains("secret"));
    let empty = server.start(&["ps"])?;
    server
        .reply("GET /v1/fleet", json!({"observed_at":TIME, "paused":false}))
        .await?;
    assert_eq!(
        finish(empty, 0).await?.stdout,
        b"No active hosts or workers\n"
    );
    Ok(())
}

#[tokio::test]
async fn ps_json_only_exposes_typed_redacted_snapshot_fields() -> Test {
    let server = Server::new().await?;
    let child = server.start(&["ps", "--json"])?;
    server.reply("GET /v1/fleet", snapshot()).await?;
    let data = result(child, 0).await?;
    assert_eq!(data.pointer("/hosts/0/max_workers"), Some(&json!(3)));
    assert_eq!(
        data.pointer("/workers/0/work/current_frame"),
        Some(&json!(7))
    );
    assert_eq!(
        data.pointer("/workers/1/work/label"),
        Some(&json!("[redacted]"))
    );
    assert!(data.get("future").is_none());
    Ok(())
}

#[tokio::test]
async fn ps_watch_emits_each_json_line_before_disconnect() -> Test {
    let server = Server::new().await?;
    for flag in ["--compact", "--json"] {
        let mut child = server.start(&["ps", "--watch", flag])?;
        let mut out = BufReader::new(child.stdout.take().ok_or("missing stdout")?).lines();
        let mut socket = server.accept("GET /v1/fleet/events").await?.stream;
        socket.write_all(HEAD).await?;
        let mut event = snapshot();
        event
            .as_object_mut()
            .ok_or("missing snapshot")?
            .insert("type".into(), json!("snapshot"));
        socket
            .write_all(format!("id: 7\ndata: {event}\n\n").as_bytes())
            .await?;
        let line = timeout(LIMIT, out.next_line())
            .await??
            .ok_or("missing snapshot")?;
        assert!(!line.contains("secret") && !line.contains(&key()));
        let value: Value = serde_json::from_str(&line)?;
        assert_eq!(value.get("id"), Some(&json!("7")));
        assert_eq!(value.pointer("/event/type"), Some(&json!("snapshot")));
        assert_eq!(
            value.pointer("/event/hosts/0/last_seen_at").is_some(),
            flag == "--json"
        );
        let beat = json!({"type":"heartbeat","observed_at":TIME});
        socket
            .write_all(format!("data: {beat}\n\n").as_bytes())
            .await?;
        let line = timeout(LIMIT, out.next_line())
            .await??
            .ok_or("missing heartbeat")?;
        let value: Value = serde_json::from_str(&line)?;
        assert_eq!(value.get("event"), Some(&beat));
        drop(socket);
        assert_eq!(finish(child, 0).await?.stderr, b"");
        assert_eq!(out.next_line().await?, None);
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn ps_watch_redacts_human_updates_and_stops_on_interrupt() -> Test {
    let server = Server::new().await?;
    let mut child = server.start(&["ps", "--watch"])?;
    let mut socket = server.accept("GET /v1/fleet/events").await?.stream;
    socket.write_all(HEAD).await?;
    let mut worker = snapshot()
        .pointer("/workers/1")
        .ok_or("missing worker")?
        .clone();
    worker
        .as_object_mut()
        .ok_or("missing worker")?
        .insert("type".into(), json!("worker_updated"));
    *worker
        .pointer_mut("/work/commands_run")
        .ok_or("missing command count")? = json!(5);
    socket
        .write_all(format!("data: {worker}\n\n").as_bytes())
        .await?;
    let mut out = BufReader::new(child.stdout.take().ok_or("missing stdout")?).lines();
    let line = timeout(LIMIT, out.next_line())
        .await??
        .ok_or("missing update")?;
    assert!(line.contains("5 commands, idle 23s") && line.contains("[redacted]"));
    assert!(!line.contains("secret"));
    let pid = child.id().ok_or("missing PID")?;
    let status = tokio::process::Command::new("kill")
        .arg("-INT")
        .arg(pid.to_string())
        .status()
        .await?;
    assert_eq!(status.code(), Some(0));
    assert_eq!(finish(child, 130).await?.stderr, b"");
    Ok(())
}

#[tokio::test]
async fn ps_explains_missing_routes_without_printing_the_response() -> Test {
    let server = Server::new().await?;
    for (args, route) in [
        (["ps"].as_slice(), "GET /v1/fleet"),
        (&["ps", "--watch"], "GET /v1/fleet/events"),
    ] {
        let child = server.start(args)?;
        server
            .accept(route)
            .await?
            .answer(404, json!({"message":key()}))
            .await?;
        let output = finish(child, 1).await?;
        assert_eq!(output.stdout, b"");
        let text = std::str::from_utf8(&output.stderr)?;
        for hint in [
            route.trim_start_matches("GET "),
            "brender pools",
            "brender session list",
        ] {
            assert!(text.contains(hint));
        }
    }
    Ok(())
}
