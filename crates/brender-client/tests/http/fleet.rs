use std::time::Duration;

use brender_client::{ANSWER_TIMEOUT, ClientError, FleetEventEnvelope};
use brender_protocol::client::fleet::FleetEvent;
use futures_util::TryStreamExt;
use serde_json::json;
use tokio::io::AsyncWriteExt;

use super::{Server, TIME, Test, key};

const SSE: &str = "Content-Type: text/event-stream; charset=utf-8\r\n";
const EVENTS: &str = "GET /v1/fleet/events";
const BEAT: &str = r#"data: {"type":"heartbeat","observed_at":"2026-01-01T00:00:00Z"}"#;

async fn read_events(chunks: &[&[u8]]) -> Test<Result<Vec<FleetEventEnvelope>, ClientError>> {
    let server = Server::start().await?;
    let api = server.api()?;
    let serve = async {
        let mut socket = server.accept(EVENTS).await?.stream;
        let head = format!("HTTP/1.1 200 OK\r\n{SSE}Transfer-Encoding: chunked\r\n\r\n");
        socket.write_all(head.as_bytes()).await?;
        for chunk in chunks {
            socket
                .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                .await?;
            socket.write_all(chunk).await?;
            socket.write_all(b"\r\n").await?;
        }
        socket.write_all(b"0\r\n\r\n").await?;
        Test::Ok(())
    };
    let read = async { api.fleet_events(None).await?.try_collect().await };
    let (events, wire_result) = tokio::join!(read, serve);
    wire_result?;
    Ok(events)
}

#[tokio::test]
async fn stream_handles_split_bom_utf8_and_crlf_without_dispatching_partial_records() -> Test {
    let events = read_events(&[
        b"\xef",
        b"\xbb\xbfda",
        b"ta: {\"type\":\"snap",
        b"shot\",\"paused\":true,\r",
        b"\ndata: \"observed_at\":\"2026-01-01T00:00:00Z\"}\r",
        b"\n\r",
        b"\nid: \xe9",
        b"\x9b",
        b"\xaa\r",
        b"\n",
        BEAT.as_bytes(),
        b"\r\n\r",
        b"\n",
        BEAT.as_bytes(),
        b"\n",
    ])
    .await??;
    let [first, second] = events.as_slice() else {
        return Err("expected two complete events".into());
    };
    assert!(matches!(&first.event, FleetEvent::Snapshot(s) if s.paused));
    assert_eq!(second.id.as_deref(), Some("雪"));
    assert!(matches!(second.event, FleetEvent::Heartbeat { .. }));
    Ok(())
}

#[tokio::test]
async fn bare_cr_delimits_events_and_only_the_initial_bom_is_stripped() -> Test {
    let body = format!("\u{feff}{BEAT}\r\r\u{feff}{BEAT}\r\rid: 2\r{BEAT}\r\r");
    let events = read_events(&[body.as_bytes()]).await??;
    let ids: Vec<_> = events.iter().map(|event| event.id.as_deref()).collect();
    assert_eq!(ids, [None, Some("2")]);
    Ok(())
}

#[tokio::test]
async fn empty_ids_clear_the_cursor_and_nul_ids_are_ignored() -> Test {
    let body =
        format!("id: 1\nid:\n{BEAT}\n\nid: 2\nid: \n{BEAT}\n\nid: 3\nid: bad\0id\n{BEAT}\n\n");
    let events = read_events(&[body.as_bytes()]).await??;
    let ids: Vec<_> = events.iter().map(|event| event.id.as_deref()).collect();
    assert_eq!(ids, [None, None, Some("3")]);
    Ok(())
}

#[tokio::test]
async fn stream_rejects_unsafe_cursors_and_conflicting_event_types() -> Test {
    for field in [
        "id: brt_id_secret",
        "id: x\ty",
        "id: x\u{7f}y",
        "event: snapshot",
    ] {
        let body = format!("{field}\n{BEAT}\n\n");
        assert!(matches!(
            read_events(&[body.as_bytes()]).await?,
            Err(ClientError::Json)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn record_limit_counts_raw_line_endings_including_the_final_byte() -> Test {
    for ending in ["\n", "\r", "\r\n"] {
        let suffix = format!("{ending}{BEAT}{ending}{ending}");
        let padding = "x".repeat(1_048_576 - 1 - suffix.len());
        let exact = format!(":{padding}{suffix}");
        let events = read_events(&[exact.as_bytes()]).await??;
        assert!(matches!(
            events.as_slice(),
            [FleetEventEnvelope {
                event: FleetEvent::Heartbeat { .. },
                ..
            }]
        ));
        let (prefix, last_byte) = exact.split_at(exact.len() - 1);
        assert!(matches!(
            read_events(&[b":", prefix.as_bytes(), last_byte.as_bytes()]).await?,
            Err(ClientError::TooLarge)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn fleet_snapshot_authenticates_and_reports_missing_telemetry() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let serve = async {
        server
            .accept("GET /v1/fleet")
            .await?
            .answer(200, json!({"observed_at":TIME,"paused":true,"future":1}))
            .await?;
        server
            .accept("GET /v1/fleet")
            .await?
            .answer(404, json!({"message":key()}))
            .await
    };
    let calls = async { (api.fleet().await, api.fleet().await) };
    let ((first, second), wire_result) = tokio::join!(calls, serve);
    wire_result?;
    let snapshot = first?;
    assert!(snapshot.paused);
    assert_eq!(snapshot.observed_at.to_string(), TIME);
    assert!(matches!(second, Err(ClientError::NotFound)));
    Ok(())
}

#[tokio::test]
async fn resumes_sse_without_a_total_deadline_and_skips_unknown_records() -> Test {
    let server = Server::start().await?;
    let api = server.api()?.with_deadline(Duration::ZERO);
    let serve = async {
        let request = server.accept(EVENTS).await?;
        assert_eq!(
            request.headers.get("accept").map(String::as_str),
            Some("text/event-stream")
        );
        assert_eq!(
            request.headers.get("last-event-id").map(String::as_str),
            Some("9")
        );
        request.bytes(200, SSE, concat!(
            ":keepalive\r\n\r\nid: 10\r\nevent: snapshot\r\n",
            "data: {\"type\":\"snapshot\",\"paused\":false,\r\n",
            "data: \"observed_at\":\"2026-01-01T00:00:00Z\"}\r\n\r\n",
            "id: 11\nevent: future\ndata: unknown\n\n",
            "data: {\"type\":\"future\"}\n\n",
            ":another\ndata:{\"type\":\"heartbeat\",\"observed_at\":\"2026-01-01T00:00:01Z\"}\n\n",
        ).as_bytes()).await
    };
    let (events, wire_result) = tokio::join!(api.fleet_events(Some("9")), serve);
    wire_result?;
    let mut events = events?;
    let first = events.try_next().await?.ok_or("missing snapshot")?;
    assert_eq!(first.id.as_deref(), Some("10"));
    assert!(matches!(first.event, FleetEvent::Snapshot(s) if !s.paused));
    let second = events.try_next().await?.ok_or("missing heartbeat")?;
    assert_eq!(second.id, None);
    assert!(
        matches!(second.event, FleetEvent::Heartbeat { observed_at } if observed_at.to_string() == "2026-01-01T00:00:01Z")
    );
    assert!(events.try_next().await?.is_none());
    Ok(())
}

#[tokio::test]
async fn idle_timeout_is_measured_from_the_last_stream_read() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let serve = async {
        let mut socket = server.accept(EVENTS).await?.stream;
        let host = json!({"type":"host_updated","host_id":"host-1","pool":"lan","provider":"local",
            "region":"lan","gpu":"metal","status":"online","active_workers":1,"max_workers":2});
        socket
            .write_all(format!("HTTP/1.1 200 OK\r\n{SSE}\r\ndata: {host}\n\n").as_bytes())
            .await?;
        Test::Ok(socket)
    };
    let (events, socket) = tokio::join!(api.fleet_events(None), serve);
    let socket = socket?;
    let mut events = events?;
    assert!(matches!(events.try_next().await?.map(|e| e.event),
        Some(FleetEvent::HostUpdated(host)) if host.host_id.as_ref() == "host-1"));
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    assert!(matches!(
        events.try_next().await,
        Err(ClientError::DeadlineExceeded)
    ));
    assert!((ANSWER_TIMEOUT..ANSWER_TIMEOUT + Duration::from_secs(1)).contains(&start.elapsed()));
    drop(socket);
    Ok(())
}

#[tokio::test]
async fn stream_checks_status_and_media_type_before_parsing() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    for status in [404, 503, 200] {
        let serve = async {
            let request = server.accept(EVENTS).await?;
            assert!(!request.headers.contains_key("last-event-id"));
            request
                .bytes(
                    status,
                    "Content-Type: text/event-stream-fake\r\n",
                    key().as_bytes(),
                )
                .await
        };
        let (events, wire_result) = tokio::join!(api.fleet_events(Some("")), serve);
        wire_result?;
        assert!(matches!(
            (status, events),
            (404, Err(ClientError::NotFound))
                | (503, Err(ClientError::Unavailable))
                | (200, Err(ClientError::Http))
        ));
    }
    for invalid in ["bad\r\nheader", "bad\tid", "brt_id_secret"] {
        assert!(matches!(
            api.fleet_events(Some(invalid)).await,
            Err(ClientError::InvalidRequest)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn stream_bounds_single_lines_and_multiline_events_and_redacts_invalid_data() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    for body in [
        "a".repeat(1_048_577),
        "data: x\n".repeat(131_073),
        format!(
            "data: {{\"type\":\"heartbeat\",\"observed_at\":\"{}\"}}\n\n",
            key()
        ),
    ] {
        let serve = async {
            server
                .accept(EVENTS)
                .await?
                .bytes(200, SSE, body.as_bytes())
                .await
        };
        let read = async { api.fleet_events(None).await?.try_next().await };
        let (item, wire_result) = tokio::join!(read, serve);
        wire_result?;
        let error = item.err().ok_or("expected stream failure")?;
        if body.contains(&key()) {
            assert!(matches!(error, ClientError::Json));
            assert!(!format!("{error:?}{error}").contains(&key()));
        } else {
            assert!(matches!(error, ClientError::TooLarge));
        }
    }
    Ok(())
}
