use brender_protocol::{
    client::fleet::{FleetEvent, FleetEventEnvelope, FleetSnapshot},
    types::{HostId, Label, WorkerId},
};
use serde_json::json;

type Test = Result<(), Box<dyn std::error::Error>>;
const TIME: &str = "2026-01-01T00:00:00Z";

#[test]
fn fleet_answers_ignore_extensions_and_drop_private_fields() -> Test {
    let snapshot: FleetSnapshot = serde_json::from_value(json!({
        "observed_at":TIME, "paused":true, "future":"secret"
    }))?;
    assert_eq!(
        serde_json::to_value(snapshot)?,
        json!({
            "observed_at":TIME, "paused":true, "hosts":[], "workers":[]
        })
    );
    let event: FleetEvent = serde_json::from_value(json!({
        "type":"snapshot", "observed_at":TIME, "paused":false, "future":true,
        "hosts":[{"host_id":"mac-1", "pool":"local", "provider":"local", "region":"lan",
            "gpu":"metal", "status":"draining", "active_workers":1, "max_workers":2,
            "blender_version":"5.3.1", "token":"secret"}],
        "workers":[{"worker_id":"wrk-aaaaaaaaaaaaaaaaaaaa", "pool":"local",
            "state":"rendering", "started_at":TIME, "future":123,
            "work":{"kind":"job", "job_id":"job-aaaaaaaaaaaaaaaaaaaa", "label":"brw_id_secret",
                "frames_done":3, "frames_total":10, "scene":"secret"}}]
    }))?;
    assert!(!format!("{event:?}").contains("secret"));
    let value = serde_json::to_value(event)?;
    assert_eq!(
        value.pointer("/workers/0/work/frames_done"),
        Some(&json!(3))
    );
    assert_eq!(value.pointer("/hosts/0/status"), Some(&json!("draining")));
    assert!(!value.to_string().contains("secret"));
    Ok(())
}

#[test]
fn redaction_cannot_invalidate_a_valid_fleet_label() -> Test {
    for (label, expected) in [
        ("brt_x ".repeat(10), json!("[redacted]")),
        (
            format!("{} https://x", "雪".repeat(54)),
            json!("[redacted]"),
        ),
        ("\u{2028}".into(), json!(null)),
        ("\u{202e}".into(), json!(null)),
    ] {
        let snapshot = json!({
            "type":"snapshot", "observed_at":TIME, "paused":false,
            "workers":[{"worker_id":"wrk-aaaaaaaaaaaaaaaaaaaa", "pool":"local",
                "state":"rendering", "started_at":TIME,
                "work":{"kind":"job", "job_id":"job-aaaaaaaaaaaaaaaaaaaa", "label":label,
                    "frames_done":3, "frames_total":10}}]
        });
        let event: FleetEvent = serde_json::from_value(snapshot.clone())?;
        let direct: FleetSnapshot = serde_json::from_value(snapshot)?;
        assert_eq!(event, FleetEvent::Snapshot(direct));
        assert_eq!(
            serde_json::to_value(event)?.pointer("/workers/0/work/label"),
            Some(&expected)
        );
    }
    Ok(())
}

#[test]
fn ndjson_envelopes_preserve_safe_cursors_and_reject_private_ones() -> Test {
    let event = json!({"type":"heartbeat", "observed_at":TIME});
    let line = json!({"id":"42","event":event});
    let envelope: FleetEventEnvelope = serde_json::from_value(line.clone())?;
    assert_eq!(serde_json::to_value(envelope)?, line);
    for id in ["id\t42", "brw_id_secret"] {
        let error = serde_json::from_value::<FleetEventEnvelope>(json!({"id":id,"event":event}))
            .err()
            .ok_or("accepted unsafe ID")?;
        assert_eq!(error.to_string(), "invalid fleet event ID");
    }
    Ok(())
}

#[test]
fn fleet_host_rejects_invalid_blender_versions_without_echoing_them() -> Test {
    for version in ["https://example.org/?signature=secret", "1234567890123.1.2"] {
        let event = serde_json::from_value::<FleetEvent>(json!({
            "type":"host_updated", "host_id":"mac-1", "pool":"local", "provider":"local",
            "region":"lan", "gpu":"metal", "status":"online", "active_workers":1,
            "max_workers":2, "blender_version":version
        }));
        let error = event.err().ok_or("accepted invalid version")?;
        assert!(error.to_string().contains("invalid BlenderVersion"));
        assert!(!error.to_string().contains(version));
    }
    Ok(())
}

#[test]
fn fleet_identifiers_and_labels_enforce_wire_bounds() -> Test {
    assert_eq!(HostId::try_from("a".repeat(64))?.as_ref().len(), 64);
    for bad in ["", "-machine", "host/1", &"a".repeat(65)] {
        assert_eq!(bad.parse::<HostId>(), Err("invalid HostId"));
    }
    for bad in [
        "wrk-aaaaaaaaaaaaaaaaaaa",
        "wrk-aaaaaaaaaaaaaaaaaaaa0",
        "wrk-aaaaaaaaaaaaaaaaaaa1",
    ] {
        assert_eq!(bad.parse::<WorkerId>(), Err("invalid WorkerId"));
    }
    assert_eq!(
        Label::try_from("雪".repeat(64))?.as_ref().chars().count(),
        64
    );
    for bad in ["", "line\nbreak", &"雪".repeat(65)] {
        assert_eq!(bad.parse::<Label>(), Err("invalid Label"));
    }
    Ok(())
}
