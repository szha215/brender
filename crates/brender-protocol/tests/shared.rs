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
        Some(&json!(["png", "jpeg", "exr"]))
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
