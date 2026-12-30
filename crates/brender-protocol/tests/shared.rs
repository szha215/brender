use brender_protocol::{
    client::{Placed, Placement, RetryRequest},
    redact::{format_refusal, printable, redact_text},
    types::OperationId,
    wire::{Download, IntegrityError},
};
use serde_json::json;

type Test = Result<(), Box<dyn std::error::Error>>;

#[test]
fn diagnostics_hide_credentials_and_cannot_move_the_cursor() -> Test {
    let text = "ok\r\n\t\x1b[31merror\x1b[0m\rtext\u{009b}2J\u{0085}\0";
    assert_eq!(printable(text), "ok\n\terrortext");
    assert_eq!(
        printable("雪\u{202e}ab\u{2028}c\u{2029}\u{200b}\u{feff}d"),
        "雪abcd"
    );
    for source in [
        "HTTP://user:secret@host/path?q=s",
        "https://host/?X-Goog-Signature=secret",
        "https://host/?X-Amz-Credential=secret",
        "api_key=secret",
        "Authorization: Bearer secret",
        "X-Goog-Signature: secret",
        "x-amz-security-token=secret",
        "brender_id_secret",
        "brender_abcdefghijkl_secret",
        "BRENDER_ABCDEFGHIJKL_012345",
        "brw_id_secret",
        "brt_id_secret",
        "BRENDER_API_KEY=supersecret",
        "ht\x1b[1mtp://secret",
        "\x1b]8;;https://secret\x07link",
    ] {
        assert!(!redact_text(source).contains("secret"), "{source}");
        assert!(!redact_text(source).contains("012345"), "{source}");
    }
    let env_usage =
        "Set BRENDER_API_URL and BRENDER_API_KEY or BRENDER_API_KEY_FILE or BRENDER_SETTINGS_FILE";
    assert_eq!(redact_text(env_usage), env_usage);
    let more_env = "BRENDER_URL BRENDER_CONFIG";
    assert_eq!(redact_text(more_env), more_env);
    let custom_key = format!("custom-app_a2b3c4d5e6f7_{}", "a1b2".repeat(16));
    assert_eq!(redact_text(&custom_key), "[redacted]");
    assert_eq!(redact_text("brender_abcdefghijkl_012345"), "[redacted]");
    assert_eq!(redact_text("BRENDER_ABCDEFGHIJKL_012345"), "[redacted]");
    assert_eq!(redact_text("brt_worker_token"), "[redacted]");
    assert_eq!(redact_text("brw_worker_token"), "[redacted]");
    assert!(!redact_text("BRENDER_API_KEY=supersecret").contains("supersecret"));
    for assignment in [
        "brender_api_key = CANARY",
        "\"brender_api_key\": \"CANARY\"",
        "BRENDER_API_KEY=CANARY",
    ] {
        let redacted = redact_text(assignment);
        assert!(!redacted.contains("CANARY"), "{assignment} -> {redacted}");
        assert!(
            redacted.contains("[redacted]"),
            "{assignment} -> {redacted}"
        );
    }
    let refusal = serde_json::from_value(
        json!({"code":"limit","message":"try \u{001b}[31mhttps://secret",
        "possible_seconds":125,"needed_nano_usd":123,"work":4}),
    )?;
    assert_eq!(
        format_refusal(&refusal),
        "[limit] try [redacted] (125 seconds available, 2 whole minutes) (123 nano-USD needed) (4 work items)"
    );
    Ok(())
}

#[test]
fn structured_keys_are_redacted_without_changing_paths_or_identifiers() {
    let digest = "af09".repeat(16);
    let text = format!(
        "brender_aaaaaaaaaaaa_{digest} render_aaaaaaaaaaaa_{digest} abc_bbbbbbbbbbbb_{digest} (STUDIO-2_234567ABCDEF_{digest})"
    );
    assert_eq!(
        redact_text(&text),
        "[redacted] [redacted] [redacted] ([redacted])"
    );
    let paths =
        format!("render_output/scene_file_name.blend render_aaaaaaaaaaaa_{digest}.png.bak_suffix");
    assert_eq!(
        redact_text(&paths),
        "render_output/scene_file_name.blend [redacted].png.bak_suffix"
    );
    let benign = format!(
        "render_frame_index render_aaaaaaaaaaaa_{digest}_preview.png render_123456789012_{digest}"
    );
    assert_eq!(redact_text(&benign), benign);
}

#[test]
fn generated_operations_are_distinct_valid_wire_ids() -> Test {
    let mut ids = std::collections::HashSet::new();
    for _ in 0..128 {
        let id = OperationId::random()?;
        assert_eq!(id.to_string().parse::<OperationId>()?, id);
        assert!(ids.insert(id));
    }
    Ok(())
}

#[test]
fn download_checks_decoded_length_and_digest_against_known_vector() -> Test {
    let file: Download = serde_json::from_value(
        json!({"url":"https://example.org","size":3,"md5":"900150983cd24fb0d6963f7d28e17f72"}),
    )?;
    assert_eq!(file.verify(b"abc"), Ok(()));
    assert_eq!(file.verify(b"abcd"), Err(IntegrityError::SizeMismatch));
    assert_eq!(file.verify(b"abd"), Err(IntegrityError::Md5Mismatch));
    Ok(())
}

#[test]
fn placement_replaces_conflicting_retry_fields_atomically() -> Test {
    let mut retry: RetryRequest = serde_json::from_value(json!({"pool":"a"}))?;
    retry.set_placement(Placement::Auto)?;
    assert_eq!(serde_json::to_value(&retry)?, json!({"auto":true}));
    retry
        .set_placement(Placement::filter(None, None, Some("l4".parse()?)).ok_or("missing GPU")?)?;
    assert_eq!(Placement::filter(None, None, None), None);
    assert_eq!(serde_json::to_value(&retry)?, json!({"gpu":"nvidia-l4"}));
    Ok(())
}

#[cfg(feature = "schemars")]
#[test]
fn schemas_expose_wire_values_and_validation_bounds() {
    use brender_protocol::{
        client::Provider,
        types::{CameraName, Dimension, FrameNumber, Positive, SessionId},
        wire::ImageFormat,
    };
    use schemars::schema_for;
    assert_eq!(
        schema_for!(Provider).get("enum"),
        Some(&json!(["local", "gcp", "aws"]))
    );
    assert_eq!(
        schema_for!(ImageFormat).get("enum"),
        Some(&json!(["png", "jpeg", "webp", "exr"]))
    );
    assert_eq!(
        schema_for!(SessionId).get("pattern"),
        Some(&json!("^ses-[a-z2-7]{20}$"))
    );
    assert_eq!(schema_for!(CameraName).get("maxLength"), Some(&json!(63)));
    assert_eq!(schema_for!(Dimension).get("minimum"), Some(&json!(16)));
    assert_eq!(schema_for!(Positive).get("minimum"), Some(&json!(1)));
    assert_eq!(
        schema_for!(FrameNumber).get("maximum"),
        Some(&json!(1_048_574))
    );
}

#[test]
fn image_format_supports_webp_and_batch_jpeg_and_rejects_preview_exr() -> Test {
    use brender_protocol::{
        client::{CommandRequest, JobRequest},
        wire::ImageFormat,
    };
    let hash = "a".repeat(64);
    for (wire_in, expected, wire_out) in [
        ("webp", ImageFormat::Webp, "webp"),
        ("jpeg", ImageFormat::Jpeg, "jpeg"),
        ("jpg", ImageFormat::Jpeg, "jpeg"),
        ("png", ImageFormat::Png, "png"),
        ("exr", ImageFormat::Exr, "exr"),
    ] {
        let job: JobRequest = serde_json::from_value(json!({
            "scene_sha256": hash,
            "frames": [1],
            "render": {"format": wire_in}
        }))?;
        assert_eq!(job.render.format, Some(expected));
        assert_eq!(
            serde_json::to_value(&job)?.pointer("/render/format"),
            Some(&json!(wire_out))
        );
    }
    for (wire_in, expected) in [
        ("webp", ImageFormat::Webp),
        ("jpeg", ImageFormat::Jpeg),
        ("jpg", ImageFormat::Jpeg),
        ("png", ImageFormat::Png),
    ] {
        let cmd: CommandRequest = serde_json::from_value(json!({
            "command_id": "cmd-1",
            "generation": 1,
            "kind": "run",
            "preview": {"frames": [1], "render": {"format": wire_in}}
        }))?;
        assert_eq!(
            cmd.preview.as_ref().and_then(|p| p.render.format),
            Some(expected)
        );
    }
    let exr_preview = serde_json::from_value::<CommandRequest>(json!({
        "command_id": "cmd-1",
        "generation": 1,
        "kind": "run",
        "preview": {"frames": [1], "render": {"format": "exr"}}
    }));
    let Err(err) = exr_preview else {
        return Err("accepted exr preview".into());
    };
    assert!(
        err.to_string()
            .contains("exr is not supported for previews"),
        "{err}"
    );
    Ok(())
}

#[test]
fn scene_chunk_requests_enforce_bounds_and_answers_ignore_future_fields() -> Test {
    use brender_protocol::client::{
        SceneChunkCommitRequest, SceneChunkPlanAnswer, SceneChunkPlanRequest, SceneState,
    };
    let (h1, h2) = ("1".repeat(64), "2".repeat(64));
    let valid: SceneChunkPlanRequest = serde_json::from_value(json!({
        "sha256": h1, "size": 100_000,
        "chunks": [{"sha256": h1, "size": 60_000}, {"sha256": h2, "size": 40_000}]
    }))?;
    assert_eq!(valid.chunks.len(), 2);
    let answer: SceneChunkPlanAnswer = serde_json::from_value(json!({
        "status": "uploading", "sha256": h1, "missing": [h2], "future_field": true
    }))?;
    assert_eq!(
        (answer.status, answer.missing.len()),
        (SceneState::Uploading, 1)
    );
    let too_many: Vec<_> = (0..32_769)
        .map(|_| json!({"sha256": h1, "size": 1}))
        .collect();
    for (body, expected) in [
        (
            json!({"sha256": h1, "size": 100, "chunks": []}),
            "1 to 32768",
        ),
        (
            json!({"sha256": h1, "size": 1_048_577, "chunks": [{"sha256": h1, "size": 1_048_577}]}),
            "chunk exceeds maximum byte size",
        ),
        (
            json!({"sha256": h1, "size": 500, "chunks": [{"sha256": h1, "size": 400}]}),
            "chunk sizes must sum to scene size",
        ),
        (
            json!({"sha256": h1, "size": 4_294_967_297_i64, "chunks": [{"sha256": h1, "size": 100}]}),
            "scene exceeds maximum byte size",
        ),
        (
            json!({"sha256": h1, "size": 32_769, "chunks": too_many}),
            "1 to 32768",
        ),
        (
            json!({"sha256": h1, "size": 300, "chunks": [
                {"sha256": h1, "size": 100}, {"sha256": h1, "size": 200}
            ]}),
            "conflicting sizes",
        ),
    ] {
        let Err(err) = serde_json::from_value::<SceneChunkPlanRequest>(body) else {
            return Err(format!("accepted invalid plan expecting {expected}").into());
        };
        assert!(err.to_string().contains(expected), "{err}");
    }
    let Err(err) = serde_json::from_value::<SceneChunkCommitRequest>(
        json!({"sha256": h1, "size": 100, "chunks": []}),
    ) else {
        return Err("accepted empty commit".into());
    };
    assert!(err.to_string().contains("1 to 32768"), "{err}");
    Ok(())
}
