#![forbid(unsafe_code)]

use brender_protocol::client::{
    DeployStepRequest, GoBackRequest, ImageRequest, ImagesAnswer, LimitsAnswer, LimitsRequest,
    MAX_PROJECT_NAME_CHARS, PauseRequest, PoolOrderRequest, ProjectAnswer, ProjectRequest,
    SpendGroup, SpendLines, SpendReport, StatusAnswer,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn reject<T: DeserializeOwned + std::fmt::Debug>(value: Value, expected: &[&str]) -> TestResult {
    match serde_json::from_value::<T>(value) {
        Err(err) => {
            let msg = err.to_string();
            assert!(
                expected.iter().any(|needle| msg.contains(needle)),
                "unexpected error: {msg}"
            );
            Ok(())
        }
        Ok(parsed) => Err(format!("expected rejection, got {parsed:?}").into()),
    }
}

#[test]
fn admin_requests_are_strict_and_reject_unknown_or_invalid_fields() -> TestResult {
    reject::<ProjectRequest>(
        json!({"project_id": "demo", "name": "Demo", "extra": true}),
        &["unknown field"],
    )?;
    reject::<ProjectRequest>(json!({"project_id": "demo", "name": ""}), &["empty"])?;
    reject::<ProjectRequest>(
        json!({"project_id": "demo", "name": "a".repeat(MAX_PROJECT_NAME_CHARS + 1)}),
        &["character limit"],
    )?;
    reject::<LimitsRequest>(
        json!({"daily_limit_nano_usd": -1, "monthly_limit_nano_usd": 100}),
        &["NanoUsd below minimum"],
    )?;
    reject::<PauseRequest>(json!({"stop_workers": "true"}), &["boolean"])?;
    reject::<PoolOrderRequest>(
        json!({"pool_order": ["mac-1"], "unexpected": 1}),
        &["unknown field"],
    )?;
    reject::<ImageRequest>(
        json!({"deploy_id": "local-1", "digest": "not-a-digest", "worker_protocol": 4, "blender_version": "5.3.1"}),
        &["ImageDigest", "digest", "invalid", "sha256"],
    )?;
    reject::<DeployStepRequest>(
        json!({"deploy_id": "local-1", "extra": 1}),
        &["unknown field"],
    )?;
    reject::<GoBackRequest>(
        json!({"from_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000", "extra": 1}),
        &["unknown field"],
    )?;
    Ok(())
}

#[test]
fn admin_answers_ignore_unknown_future_fields() -> TestResult {
    let project: ProjectAnswer = serde_json::from_value(json!({
        "project_id": "demo",
        "name": "Demo",
        "created_at": "2026-01-01T00:00:00Z",
        "future_flag": true
    }))?;
    assert_eq!(project.project_id.as_ref(), "demo");
    assert_eq!(project.pool_order.len(), 0);
    let limits: LimitsAnswer = serde_json::from_value(json!({
        "daily_limit_nano_usd": 1000,
        "monthly_limit_nano_usd": 5000,
        "work_that_will_end": 0,
        "future_metric": 42
    }))?;
    assert_eq!(i64::from(limits.daily_limit_nano_usd), 1000);
    let status: StatusAnswer = serde_json::from_value(json!({
        "paused": false,
        "stop_workers": false,
        "today": {"period": "2026-01-01", "limit_nano_usd": 10, "settled_nano_usd": 0, "reserved_nano_usd": 0, "extra": 1},
        "this_month": {"period": "2026-01", "limit_nano_usd": 100, "settled_nano_usd": 0, "reserved_nano_usd": 0},
        "future_section": []
    }))?;
    assert!(!status.paused);
    let images: ImagesAnswer = serde_json::from_value(json!({
        "pool": "mac-1",
        "backend": "metal",
        "default_slot": 1,
        "previous_slot": null,
        "slots": [],
        "future_hint": "v2"
    }))?;
    assert_eq!(images.pool.as_ref(), "mac-1");
    Ok(())
}

#[test]
fn spend_answers_ignore_unknown_future_fields() -> TestResult {
    let row: Value = json!({
        "group": "2026-01-01",
        "cost_nano_usd": 0,
        "render_cost_nano_usd": 0,
        "gpu_nano_usd": 0,
        "cpu_nano_usd": 0,
        "memory_nano_usd": 0,
        "reserved_nano_usd": 0,
        "unconfirmed_nano_usd": 0,
        "workers": 0,
        "frames_done": 0,
        "frames_lost": 0,
        "starting_nano_usd": 0,
        "loading_nano_usd": 0,
        "idle_nano_usd": 0,
        "lost_work_nano_usd": 0,
        "rendering_nano_usd": 0,
        "future_col": 99
    });
    let report: SpendReport = serde_json::from_value(json!({
        "first_day": "2026-01-01",
        "last_day": "2026-01-01",
        "group_by": "day",
        "rows": [row.clone()],
        "total": row,
        "today": null,
        "this_month": null,
        "limits_left": null,
        "future_field": "ok"
    }))?;
    assert_eq!(report.group_by, SpendGroup::Day);
    assert_eq!(report.rows.len(), 1);
    let lines: SpendLines = serde_json::from_value(json!({
        "entries": [],
        "corrections": [],
        "next_page": null,
        "future_cursor": "abc"
    }))?;
    assert!(lines.next_page.is_none());
    Ok(())
}
