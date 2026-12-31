use base64::{Engine, engine::general_purpose::STANDARD};
use brender_protocol::{
    client::{CommandAnswer, CommandRequest, JobRequest, SceneUploadRequest},
    runner::{Device, RunnerFailure, RunnerRequest, parse_reply_line},
    types::{FrameNumber, Milliseconds, SecretBase64, SecretHeaders, SecretUrl, WorkerSecret},
    wire::{PreviewSettings, PreviewSettingsIn},
    worker::{CommandResultIn, CommandWork, NextCommandRequest},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn rejects<T: DeserializeOwned>(input: Value, reason: &str) -> TestResult {
    let Err(error) = serde_json::from_value::<T>(input) else {
        return Err(format!("expected {reason}").into());
    };
    assert!(error.to_string().contains(reason), "{error}");
    if reason == "invalid secret field" {
        assert_eq!(error.to_string(), reason);
    }
    Ok(())
}

fn inline_pictures(second: usize) -> Value {
    let pictures = [614_399, second].map(|len| {
        json!({
            "name": "frame.png",
            "data": STANDARD.encode(vec![0; len]),
            "md5": "a".repeat(32),
        })
    });
    json!({"pictures": pictures})
}

fn command_answer(second: usize) -> Value {
    let pictures = [614_399, second].map(|len| {
        json!({
            "name": "frame.png",
            "data": STANDARD.encode(vec![0; len]),
            "download": {"url":"https://download.invalid", "size":len, "md5":"a".repeat(32)},
        })
    });
    json!({
        "command_id":"command", "generation":1, "kind":"run", "sequence":1, "state":"done",
        "submitted_at":"2026-01-01T00:00:00Z", "cursor":"next", "pictures":pictures,
    })
}

#[test]
fn decoded_inline_budget_is_shared_across_padded_pictures_in_both_directions() -> TestResult {
    let result: CommandResultIn = serde_json::from_value(inline_pictures(1))?;
    let answer: CommandAnswer = serde_json::from_value(command_answer(1))?;
    assert_eq!(result.pictures.len(), 2);
    assert_eq!(answer.pictures.len(), 2);
    rejects::<CommandResultIn>(inline_pictures(2), "inline pictures exceed byte limit")?;
    rejects::<CommandAnswer>(command_answer(2), "inline pictures exceed byte limit")?;
    rejects::<SecretBase64>(
        json!(STANDARD.encode(vec![0; 614_401])),
        "invalid secret field",
    )
}

#[test]
fn wrong_secret_formats_cannot_echo_scalar_values_or_header_contents() -> TestResult {
    let marker = "invalid-secret-probe!";
    rejects::<SecretUrl>(json!(marker), "invalid secret field")?;
    rejects::<SecretBase64>(json!(marker), "invalid secret field")?;
    rejects::<WorkerSecret>(json!(marker), "invalid secret field")?;
    rejects::<SecretHeaders>(json!({(marker): 123_456_789}), "invalid secret field")
}

#[test]
fn strict_numbers_enforce_blender_and_worker_limits() -> TestResult {
    rejects::<FrameNumber>(json!(1_048_575), "FrameNumber above maximum")?;
    rejects::<Milliseconds>(json!(604_800_001), "Milliseconds above maximum")?;
    rejects::<JobRequest>(
        json!({"frames":[1,1], "scene_sha256":"0".repeat(64)}),
        "strictly increasing",
    )?;
    rejects::<SceneUploadRequest>(
        json!({"size":0, "sha256":"0".repeat(64), "md5":"0".repeat(32)}),
        "Positive below minimum",
    )?;
    let poll: NextCommandRequest = serde_json::from_value(json!({"generation":1}))?;
    assert_eq!(i64::from(poll.wait_seconds), 25);
    for wait in [json!(4.0), json!(true), Value::Null] {
        rejects::<NextCommandRequest>(
            json!({"generation":1, "wait_seconds":wait}),
            "expected i64",
        )?;
    }
    Ok(())
}

#[test]
fn preview_options_are_strict_only_on_requests_and_code_is_byte_limited() -> TestResult {
    let preview = json!({"frames":[0], "render":{"future_setting":1}});
    rejects::<PreviewSettingsIn>(preview.clone(), "unknown field `future_setting`")?;
    let decoded: PreviewSettings = serde_json::from_value(preview)?;
    assert_eq!(
        serde_json::to_value(decoded)?.pointer("/render/future_setting"),
        None
    );
    rejects::<CommandRequest>(
        json!({
            "command_id":"run", "generation":1, "code":"é".repeat(131_073)
        }),
        "code exceeds byte limit",
    )
}

#[test]
fn worker_code_accepts_the_utf8_byte_limit_and_rejects_one_more_byte() -> TestResult {
    let command = |code: &str| {
        json!({
            "command_id":"run", "sequence":1, "kind":"run", "code":code, "timeout_seconds":60
        })
    };
    let mut code = "é".repeat(131_072);
    let accepted: CommandWork = serde_json::from_value(command(&code))?;
    assert_eq!(accepted.code, code);
    code.push('!');
    rejects::<CommandWork>(command(&code), "code exceeds byte limit")
}

#[test]
fn untrusted_lines_require_one_object_and_an_unambiguous_response() -> TestResult {
    let request: RunnerRequest = serde_json::from_value(json!({"id":1, "op":"quit"}))?;
    for line in [
        "[1,true,{},null]",
        r#"{"id":1,"id":1,"ok":true,"result":{}}"#,
        r#"{"id":1,"ok":true,"result":[]}"#,
        r#"{"id":1,"ok":false,"result":{}}"#,
        r#"{"id":1,"ok":true,"result":{},"error":{"code":"x","message":"","details":{}}}"#,
        "{\"id\":1,\n\"ok\":true,\"result\":{}}",
    ] {
        assert_eq!(
            parse_reply_line(format!("{line}\n").as_bytes(), &request, Device::Metal),
            Err(RunnerFailure::BlenderCrashed)
        );
    }
    Ok(())
}

#[test]
fn implicit_preview_format_survives_forwarding_and_null_is_rejected() -> TestResult {
    let default: PreviewSettingsIn = serde_json::from_value(json!({"frames":[1]}))?;
    assert_eq!(
        serde_json::to_value(default)?.pointer("/render/format"),
        None
    );
    let explicit: PreviewSettingsIn =
        serde_json::from_value(json!({"frames":[1],"render":{"format":"png"}}))?;
    assert_eq!(
        serde_json::to_value(explicit)?.pointer("/render/format"),
        Some(&json!("png"))
    );
    rejects::<PreviewSettingsIn>(
        json!({"frames":[1],"render":{"format":null}}),
        "invalid type: null",
    )
}

#[test]
fn signed_header_names_are_absent_from_tracked_error_paths() -> TestResult {
    let input = r#"{"url":"https://example.invalid","headers":{"private-header":123456}}"#;
    let mut de = serde_json::Deserializer::from_str(input);
    let Err(error) =
        serde_path_to_error::deserialize::<_, brender_protocol::wire::SignedUpload>(&mut de)
    else {
        return Err("accepted numeric header value".into());
    };
    let diagnostics = format!("{error} {error:?} {}", error.path());
    assert!(diagnostics.contains("invalid secret field"));
    assert!(!diagnostics.contains("private-header"));
    assert!(!diagnostics.contains("123456"));
    Ok(())
}

#[test]
fn gpu_aliases_are_canonical_even_outside_placement() -> TestResult {
    use brender_protocol::types::Gpu;
    assert_eq!(Gpu::try_from(String::from("l4"))?.as_ref(), "nvidia-l4");
    assert_eq!(
        serde_json::from_value::<Gpu>(json!("pro6000"))?.as_ref(),
        "nvidia-rtx-pro-6000"
    );
    Ok(())
}

#[test]
fn frame_lists_and_picture_counts_follow_their_own_bounds() -> TestResult {
    use brender_protocol::worker::ChunkWork;
    for frames in [vec![], vec![1; 21]] {
        rejects::<PreviewSettingsIn>(json!({"frames":frames}), "preview requires 1 to 20 frames")?;
    }
    let picture = json!({"name":"frame.png","key":"pictures/frame.png"});
    rejects::<CommandResultIn>(json!({"pictures":vec![picture;21]}), "at most 20 pictures")?;
    rejects::<JobRequest>(
        json!({"frames":[],"scene_sha256":"a".repeat(64)}),
        "nonempty",
    )?;
    rejects::<ChunkWork>(
        json!({"frames":[],"epoch":1,"chunk_index":0}),
        "at least one frame",
    )
}

#[test]
fn labels_reject_line_breaks_and_nul() -> TestResult {
    for invalid in ["line\nbreak", "nul\0byte"] {
        rejects::<brender_protocol::types::Label>(json!(invalid), "invalid Label")?;
    }
    Ok(())
}

#[test]
fn inline_bytes_are_bounded_at_construction_and_survive_transport() -> TestResult {
    use brender_protocol::types::{PictureBytes, Secret};
    use brender_protocol::worker::PictureIn;

    let bytes = vec![0xab; 614_400];
    let picture = PictureIn::Inline {
        name: "frame.png".parse()?,
        data: Secret::new(PictureBytes::try_from(bytes.clone())?),
        md5: "a".repeat(32).parse()?,
    };
    let wire = serde_json::to_vec(&picture)?;
    let decoded = serde_json::from_slice::<PictureIn>(&wire)?;
    assert_eq!(decoded, picture);
    let PictureIn::Inline { data, .. } = decoded else {
        return Err("inline picture lost".into());
    };
    assert_eq!(data.expose().clone().into_bytes(), bytes);
    assert!(matches!(
        PictureBytes::try_from(vec![0; 614_401]),
        Err("inline picture too large")
    ));
    Ok(())
}

#[test]
fn rust_callers_can_revalidate_edited_payloads_before_sending() -> TestResult {
    let mut job: JobRequest =
        serde_json::from_value(json!({"frames":[1], "scene_sha256":"a".repeat(64)}))?;
    job.render.width = Some("512".parse()?);
    assert_eq!(
        job.validate(),
        Err("width and height must be supplied together")
    );
    job.render.height = Some("288".parse()?);
    job.frames.push(FrameNumber::try_from("1")?);
    assert_eq!(
        job.validate(),
        Err("frames must be nonempty and strictly increasing")
    );
    Ok(())
}

#[test]
fn worker_validation_checks_text_after_rust_side_edits() -> TestResult {
    use brender_protocol::worker::EndRequest;

    let mut result: CommandResultIn = serde_json::from_value(json!({}))?;
    result.error = "é".repeat(16_384);
    assert_eq!(result.validate(), Ok(()));
    result.error.push('!');
    assert_eq!(result.validate(), Err("text exceeds character limit"));

    let mut end: EndRequest = serde_json::from_value(json!({
        "reason":"scene_failed", "report":{"failure":{"reason":"scene_unreadable","message":"failed"}}
    }))?;
    end.report
        .failure
        .as_mut()
        .ok_or("missing failure")?
        .output_tail = "x".repeat(4_001);
    assert_eq!(end.validate(), Err("text exceeds character limit"));
    Ok(())
}

#[test]
fn frame_page_accepts_extensions_without_exposing_nested_signed_urls() -> TestResult {
    use brender_protocol::client::FrameList;

    let url = "https://storage.invalid/file?signature=sensitive";
    let page: FrameList = serde_json::from_value(json!({
        "frames":[{"number":3,"state":"done","future":true,"download":{
            "url":url,"size":10,"md5":"a".repeat(32),"extra":7
        }}],
        "next_after":3,"new_field":"ignored"
    }))?;
    let frame = page.frames.first().ok_or("missing frame")?;
    assert_eq!(page.next_after, Some(frame.number));
    let download = frame.download.as_ref().ok_or("missing download")?;
    assert_eq!(download.url.expose().as_ref(), url);
    for rendered in [
        format!("{page:?}"),
        format!("{page}"),
        format!("{frame:?}"),
        format!("{frame}"),
    ] {
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains("storage.invalid"));
        assert!(!rendered.contains("sensitive"));
    }
    Ok(())
}

#[test]
fn job_and_session_accept_future_fields_but_enforce_known_wire_types() -> TestResult {
    use brender_protocol::client::{JobAnswer, SessionAnswer, SessionState, WaitingReason};

    let workspace = "demo";
    let image = json!({"slot":1,"digest":format!("sha256:{}","b".repeat(64)),
        "worker_protocol":4,"blender_version":"5.3.1","extra":null});
    let cost = json!({"settled_nano_usd":0,"reserved_nano_usd":2,"extra":"ok"});
    let mut job = json!({
        "job_id":"job-aaaaaaaaaaaaaaaaaaaa","project_id":workspace,"pool":"east",
        "created_at":"2026-01-01T00:00:00Z","cursor":"a","image":image,"cost":cost,
        "scene_sha256":"a".repeat(64),"format":"exr","extra":false,
        "state":"queued","waiting":"waiting_for_capacity",
        "frames":{"total":3,"done":1,"failed":0,"skipped":0,"extra":true}
    });
    let queued: JobAnswer = serde_json::from_value(job.clone())?;
    assert_eq!(queued.waiting, Some(WaitingReason::WaitingForCapacity));
    *job.pointer_mut("/frames/total").ok_or("missing progress")? = json!(0);
    rejects::<JobAnswer>(job, "Positive below minimum")?;

    let mut session = json!({
        "session_id":"ses-aaaaaaaaaaaaaaaaaaaa","project_id":workspace,"pool":"east",
        "created_at":"2026-01-01T00:00:00Z","cursor":"b","image":image,"cost":cost,
        "scene_sha256":"a".repeat(64),"minutes":15,"generation":2,"state":"ready","extra":true
    });
    let ready: SessionAnswer = serde_json::from_value(session.clone())?;
    assert_eq!(ready.state, SessionState::Ready);
    assert_eq!(ready.pending, Vec::new());
    *session.get_mut("generation").ok_or("missing generation")? = json!("2");
    rejects::<SessionAnswer>(session, "expected i64")
}

#[test]
fn health_and_key_answers_ignore_extensions_but_never_promote_a_key_to_metadata() -> TestResult {
    use brender_protocol::client::{HealthAnswer, HealthStatus, KeyAnswer};

    let health: HealthAnswer = serde_json::from_value(json!({
        "version":"v1","worker_protocols":[4],"extra":"ignored"
    }))?;
    assert_eq!(health.status, HealthStatus::Ok);
    rejects::<HealthAnswer>(
        json!({"status":"broken","version":"v1","worker_protocols":[4]}),
        "unknown variant `broken`",
    )?;
    let key: KeyAnswer = serde_json::from_value(json!({
        "key_id":"abcdefghijkl","created_at":"2026-01-01T00:00:00Z",
        "view":true,"key":"secret-marker","extra":true
    }))?;
    assert!(key.view);
    assert!(!format!("{key:?}").contains("secret-marker"));
    assert_eq!(serde_json::to_value(key)?.get("key"), None);
    Ok(())
}

#[test]
fn session_call_requires_a_positive_generation_and_forbids_poll_fields() -> TestResult {
    use brender_protocol::worker::SessionCall;

    rejects::<SessionCall>(
        json!({"generation":1,"wait_seconds":3}),
        "unknown field `wait_seconds`",
    )?;
    rejects::<SessionCall>(json!({"generation":0}), "Positive below minimum")?;
    rejects::<SessionCall>(json!({}), "missing field `generation`")
}

#[test]
fn placed_requests_reject_unknown_fields_despite_shared_placement() -> TestResult {
    use brender_protocol::client::{RetryRequest, SessionRequest};
    let reason = "unknown field `regoin`";
    let hash = "a".repeat(64);
    rejects::<RetryRequest>(json!({"gpu":"l4","regoin":"east"}), reason)?;
    rejects::<SessionRequest>(
        json!({"scene_sha256":hash,"provider":"gcp","regoin":"east"}),
        reason,
    )?;
    rejects::<JobRequest>(
        json!({"scene_sha256":hash,"frames":[1],"regoin":"east"}),
        reason,
    )?;
    rejects::<RetryRequest>(json!({"auto":null}), "boolean")
}

#[test]
fn blender_version_range_helpers_enforce_canonical_bounds() {
    use brender_protocol::{
        EXPECTED_BLENDER_VERSION, is_supported_blender_version, metal_image_version_key,
        parse_blender_semver,
    };

    assert_eq!(parse_blender_semver("0.0.0"), Some((0, 0, 0)));
    assert_eq!(parse_blender_semver("5.3.1"), Some((5, 3, 1)));
    assert_eq!(parse_blender_semver("5.3.2"), Some((5, 3, 2)));
    assert_eq!(parse_blender_semver("5.3.10"), Some((5, 3, 10)));
    for malformed in ["5.03.1", "5.3.01", "5.3", "5.3.1.0", "5.3.2 Alpha", ""] {
        assert_eq!(parse_blender_semver(malformed), None, "{malformed}");
    }
    for supported in ["5.3.1", "5.3.2", "5.3.10"] {
        assert!(is_supported_blender_version(supported), "{supported}");
        assert_eq!(metal_image_version_key(supported), EXPECTED_BLENDER_VERSION);
    }
    for unsupported in [
        "5.3.0",
        "5.4.0",
        "4.5.9",
        "6.0.0",
        "5.03.1",
        "5.3.01",
        "5.3",
        "5.3.1.0",
        "5.3.2 Alpha",
    ] {
        assert!(!is_supported_blender_version(unsupported), "{unsupported}");
        assert_eq!(metal_image_version_key(unsupported), unsupported);
    }
}

#[test]
fn parse_ready_line_supported_accepts_patch_range_and_rejects_others() {
    use brender_protocol::runner::{RunnerFailure, parse_ready_line_supported};

    for supported in ["5.3.1", "5.3.2", "5.3.10"] {
        let line =
            format!("{{\"event\":\"ready\",\"protocol\":1,\"blender_version\":\"{supported}\"}}\n");
        let ready = parse_ready_line_supported(line.as_bytes());
        assert!(
            matches!(ready, Ok(ev) if ev.blender_version.as_ref() == supported),
            "{supported}"
        );
    }
    for unsupported in [
        "5.3.0",
        "5.4.0",
        "4.5.9",
        "6.0.0",
        "5.03.1",
        "5.3.01",
        "5.3",
        "5.3.1.0",
        "5.3.2 Alpha",
    ] {
        let line = format!(
            "{{\"event\":\"ready\",\"protocol\":1,\"blender_version\":\"{unsupported}\"}}\n"
        );
        assert_eq!(
            parse_ready_line_supported(line.as_bytes()),
            Err(RunnerFailure::BlenderCrashed),
            "{unsupported}"
        );
    }
    assert_eq!(
        parse_ready_line_supported(
            b"{\"event\":\"other\",\"protocol\":1,\"blender_version\":\"5.3.2\"}\n"
        ),
        Err(RunnerFailure::BlenderCrashed)
    );
    assert_eq!(
        parse_ready_line_supported(
            b"{\"event\":\"ready\",\"protocol\":2,\"blender_version\":\"5.3.2\"}\n"
        ),
        Err(RunnerFailure::BlenderCrashed)
    );
}
