use std::collections::BTreeSet;
use std::fmt::Debug;
use std::path::Path;

use brender_protocol::{self as protocol, client::*, host::*, runner::*, wire::*, worker::*};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

const CLIENT: &str = include_str!("../../../contracts/v4/client_v1_fixtures.json");
const HOST: &str = include_str!("../../../contracts/v4/host_v1_fixtures.json");
const WORKER: &str = include_str!("../../../contracts/v4/worker_v4_fixtures.json");
const RUNNER: &str = include_str!("../../../contracts/v4/runner_v1_fixtures.json");

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Deserialize)]
struct Cases<T> {
    positive: Vec<T>,
    negative: Vec<T>,
    #[serde(default)]
    secret_fields: BTreeSet<String>,
}

#[derive(Deserialize)]
struct HttpCase {
    name: String,
    model: String,
    body: Value,
    #[serde(default)]
    normalized: serde_json::Map<String, Value>,
    error: Option<String>,
    #[serde(default)]
    loc: Vec<Value>,
}

#[test]
fn manifest_pins_all_four_protocols_and_transport_constants() -> TestResult {
    let manifest: Value =
        serde_json::from_str(include_str!("../../../contracts/v4/manifest.json"))?;
    let constants = json!({
        "client_http_version": protocol::CLIENT_HTTP_VERSION,
        "host_http_version": protocol::HOST_HTTP_VERSION,
        "worker_protocol": protocol::WORKER_PROTOCOL,
        "served_worker_protocols": protocol::SERVED_WORKER_PROTOCOLS,
        "runner_jsonl_version": protocol::RUNNER_JSONL_VERSION,
        "expected_blender_version": protocol::EXPECTED_BLENDER_VERSION,
        "inline_picture_bytes_max": protocol::INLINE_PICTURE_BYTES_MAX,
        "frame_parts_header": protocol::FRAME_PARTS_HEADER,
        "api_socket": protocol::API_SOCKET,
    });
    assert_fields(&constants, &manifest);
    Ok(())
}

fn assert_fields(expected: &Value, actual: &Value) {
    match (expected, actual) {
        (Value::Object(fields), Value::Object(output)) => {
            for (key, value) in fields {
                if key == "future_field" {
                    assert!(!output.contains_key(key));
                } else {
                    assert!(output.contains_key(key), "missing {key}");
                    if let Some(field) = output.get(key) {
                        assert_fields(value, field);
                    }
                }
            }
        }
        (Value::Array(items), Value::Array(values)) => {
            assert_eq!(items.len(), values.len());
            for (item, value) in items.iter().zip(values) {
                assert_fields(item, value);
            }
        }
        _ => assert_eq!(expected, actual),
    }
}

fn invariant(case: &HttpCase) -> &'static str {
    match case.model.as_str() {
        "JobRequest" => match case.name.as_str() {
            "jpeg_batch" => "jpeg is only supported",
            "pool_and_filter" => "pool conflicts",
            "unordered_frames" => "strictly increasing",
            _ => "unrecognized job rejection",
        },
        "RenderSettingsIn" => "width and height",
        "CommandRequest" => "run requires code or preview",
        "KeyRequest" => "exactly one key mode",
        "RetryRequest" => "auto conflicts",
        "HeartbeatRequest" => "current_frame requires a lease",
        "ClaimAnswer" => "exactly one of chunk or end",
        "EndRequest" => "report.failure must be present",
        "PictureIn" => "key or data with md5",
        _ => "unrecognized invariant",
    }
}

fn check_error(
    case: &HttpCase,
    error: &serde_path_to_error::Error<serde_json::Error>,
) -> TestResult {
    let mut path = error.path().to_string();
    let message = error.inner().to_string();
    let kind = case.error.as_deref().ok_or("missing rejection category")?;
    let expected = match kind {
        "value_error" => invariant(case),
        "extra_forbidden" => "unknown field",
        "missing" => "missing field",
        "tuple_type" => "invalid type: null, expected a sequence",
        "int_type" => "expected i64",
        "greater_than" | "greater_than_equal" => "below minimum",
        "less_than_equal" => "above maximum",
        "enum" | "union_tag_invalid" => "unknown variant",
        "string_pattern_mismatch" => "invalid ",
        "timezone_aware" => "offset",
        _ => return Err(format!("unexpected category {kind}").into()),
    };
    assert!(
        message.contains(expected),
        "{} expected {expected}, got {message}",
        case.name
    );
    let mut location = String::new();
    for item in &case.loc {
        if let Some(field) = item.as_str() {
            if !location.is_empty() {
                location.push('.');
            }
            location.push_str(field);
        } else {
            use std::fmt::Write;
            write!(location, "[{item}]")?;
        }
    }
    if path == "." {
        path.clear();
    }
    if matches!(kind, "missing" | "extra_forbidden") {
        let field = case
            .loc
            .last()
            .and_then(Value::as_str)
            .ok_or("missing field name")?;
        assert!(message.contains(&format!("`{field}`")), "{message}");
        if !path.ends_with(field) {
            if !path.is_empty() {
                path.push('.');
            }
            path.push_str(field);
        }
    }
    if kind == "union_tag_invalid" {
        location.push_str(".type");
    }
    assert_eq!(path, location, "{}", case.name);
    Ok(())
}

fn replay<T: DeserializeOwned + Serialize + Debug + PartialEq>(case: &HttpCase) -> TestResult {
    let decoded = serde_path_to_error::deserialize::<_, T>(&case.body);
    if case.name == "coerced_wait" {
        assert_eq!(case.normalized.get("wait_seconds"), Some(&json!(4)));
        let Err(error) = decoded else {
            return Err("coerced wait accepted".into());
        };
        assert_eq!(error.path().to_string(), "wait_seconds");
        assert!(
            error
                .inner()
                .to_string()
                .contains("invalid type: string \"4\", expected i64")
        );
        return Ok(());
    }
    if case.name == "jpeg_batch" {
        let value = decoded?;
        let encoded = serde_json::to_value(&value)?;
        assert_eq!(encoded.pointer("/render/format"), Some(&json!("jpeg")));
        assert_eq!(serde_json::from_value::<T>(encoded)?, value);
        return Ok(());
    }
    if case.error.is_some() {
        let Err(error) = decoded else {
            return Err(format!("accepted {}", case.name).into());
        };
        return check_error(case, &error);
    }
    let value = decoded?;
    let mut expected = case.body.clone();
    if let Some(fields) = expected.as_object_mut() {
        fields.extend(case.normalized.clone());
    }
    let encoded = serde_json::to_value(&value)?;
    assert_fields(&expected, &encoded);
    assert_eq!(
        serde_json::from_value::<T>(encoded)?,
        value,
        "{}",
        case.name
    );
    Ok(())
}

fn http_suite(input: &str, counts: (usize, usize)) -> TestResult {
    let cases: Cases<HttpCase> = serde_json::from_str(input)?;
    assert_eq!((cases.positive.len(), cases.negative.len()), counts);
    let mut names = BTreeSet::new();
    for (cases, rejected) in [(&cases.positive, false), (&cases.negative, true)] {
        for case in cases {
            assert!(names.insert(&case.name));
            assert_eq!(case.error.is_some(), rejected, "{}", case.name);
            dispatch(case)?;
        }
    }
    Ok(())
}

fn dispatch(case: &HttpCase) -> TestResult {
    macro_rules! models {
        ($($model:ident),+ $(,)?) => {
            match case.model.as_str() {
                $(stringify!($model) => replay::<$model>(case),)+
                other => Err(format!("unmapped fixture model {other}").into()),
            }
        };
    }
    models!(
        SceneAnswer,
        KeyRequest,
        NewKeyAnswer,
        JobRequest,
        RetryRequest,
        SessionRequest,
        CommandRequest,
        CommandAnswer,
        WaitSeconds,
        PoolsAnswer,
        ErrorAnswer,
        RenderSettingsIn,
        HostPollRequest,
        HostPollAnswer,
        HostTakeRequest,
        HostTakeAnswer,
        HostEndedRequest,
        HostDisconnectRequest,
        RegisterRequest,
        RegisterAnswer,
        HeartbeatRequest,
        ClaimRequest,
        ClaimAnswer,
        FrameUploadRequest,
        FrameCommitRequest,
        FramePartsIn,
        FrameFailureRequest,
        FrameFailureAnswer,
        EndRequest,
        NextCommandRequest,
        NextCommandAnswer,
        PictureUploadRequest,
        PictureUploadAnswer,
        PictureIn,
        FinishCommandRequest,
        InterruptRequest,
        SaveUploadRequest,
        SaveUploadAnswer,
        SaveCommitRequest,
    )
}

#[test]
fn client_v1() -> TestResult {
    http_suite(CLIENT, (27, 30))
}

#[test]
fn host_v1() -> TestResult {
    http_suite(HOST, (9, 8))
}

#[test]
fn worker_v4() -> TestResult {
    http_suite(WORKER, (31, 17))
}

#[derive(Deserialize)]
struct RunnerCase {
    name: String,
    event: Option<Value>,
    request: Option<Value>,
    answer: Option<Value>,
    line_bytes: Option<usize>,
    error: Option<String>,
}

fn exchange(case: &RunnerCase) -> TestResult {
    let request = case
        .request
        .clone()
        .map(serde_json::from_value::<RunnerRequest>)
        .transpose()?;
    if let Some(request) = &request {
        assert_eq!(Some(serde_json::to_value(request)?), case.request);
    }
    let payload = case
        .event
        .as_ref()
        .or(case.answer.as_ref())
        .ok_or("missing runner line")?;
    let mut line = serde_json::to_vec(payload)?;
    if let Some(size) = case.line_bytes {
        assert!(line.len() < size);
        line.resize(size - 1, b' ');
    }
    line.push(b'\n');
    match request {
        Some(request) => check_runner(case, payload, &line, |line| {
            parse_reply_line(line, &request, Device::Metal)
        }),
        None => check_runner(case, payload, &line, |line| {
            parse_ready_line(line, protocol::EXPECTED_BLENDER_VERSION)
        }),
    }
}

fn check_runner<T: Debug + PartialEq + Serialize>(
    case: &RunnerCase,
    payload: &Value,
    line: &[u8],
    parse: impl Fn(&[u8]) -> Result<T, RunnerFailure>,
) -> TestResult {
    let response = parse(line);
    let failure = match case.error.as_deref() {
        Some("BlenderCrashed") => RunnerFailure::BlenderCrashed,
        Some("SceneFailed(gpu_inactive)") => RunnerFailure::GpuInactive,
        Some("CommandFailed") => RunnerFailure::CommandFailed,
        Some(other) => return Err(format!("unknown runner failure {other}").into()),
        None => {
            let value =
                response.map_err(|failure| format!("{} failed with {failure:?}", case.name))?;
            assert_fields(payload, &serde_json::to_value(&value)?);
            let mut encoded = serde_json::to_vec(&value)?;
            encoded.push(b'\n');
            assert_eq!(parse(&encoded), Ok(value));
            return Ok(());
        }
    };
    assert_eq!(response, Err(failure), "{}", case.name);
    Ok(())
}

#[test]
fn runner_jsonl_v1() -> TestResult {
    let cases: Cases<RunnerCase> = serde_json::from_str(RUNNER)?;
    assert_eq!((cases.positive.len(), cases.negative.len()), (11, 8));
    for (cases, rejected) in [(&cases.positive, false), (&cases.negative, true)] {
        for case in cases {
            assert_eq!(case.error.is_some(), rejected);
            exchange(case)?;
        }
    }
    Ok(())
}

fn probe<T: DeserializeOwned + Serialize + Debug + std::fmt::Display>(
    body: &Value,
    pointer: &str,
) -> TestResult {
    let original = body.pointer(pointer).ok_or("missing secret")?;
    let value: T = serde_json::from_value(body.clone())?;
    let debug = format!("{value:?}");
    assert!(debug.contains("[REDACTED]"));
    assert_eq!(format!("{value}"), "[REDACTED]");
    if pointer.is_empty() {
        assert_eq!(debug, "[REDACTED]");
        assert_eq!(serde_json::to_value(&value)?, "[REDACTED]");
    }

    let mut invalid = body.clone();
    *invalid.pointer_mut(pointer).ok_or("missing secret")? =
        json!(["secret-input-probe", original]);
    let Err(error) = serde_json::from_slice::<T>(&serde_json::to_vec(&invalid)?) else {
        return Err("accepted malformed secret".into());
    };
    assert!(error.to_string().contains("invalid secret field"));
    let diagnostics = format!("{debug} {value} {error} {error:?}");
    assert!(!diagnostics.contains("secret-input-probe"));
    if let Some(headers) = original.as_object() {
        for (key, value) in headers {
            assert!(!diagnostics.contains(key));
            assert!(!diagnostics.contains(value.as_str().ok_or("expected header value")?));
        }
    } else {
        assert!(!diagnostics.contains(original.as_str().ok_or("expected string")?));
    }
    Ok(())
}

fn probe_owner(owner: &str, body: &Value, pointer: &str) -> TestResult {
    use brender_protocol::types::{
        SecretBase64, SecretHeaders, SecretString, SecretUrl, WorkerSecret,
    };

    let (parent, key) = pointer.rsplit_once('/').ok_or("invalid secret path")?;
    let model = body.pointer(parent).ok_or("missing direct model")?;
    let field = format!("/{key}");
    let secret = model.pointer(&field).ok_or("missing secret field")?;
    match owner {
        "SignedUpload.url" => {
            probe::<SignedUpload>(model, &field)?;
            probe::<SecretUrl>(secret, "")
        }
        "SignedUpload.headers" => {
            probe::<SignedUpload>(model, &field)?;
            probe::<SecretHeaders>(secret, "")
        }
        "Download.url" => {
            probe::<Download>(model, &field)?;
            probe::<SecretUrl>(secret, "")
        }
        "PictureAnswer.data" => {
            probe::<PictureAnswer>(model, &field)?;
            probe::<SecretBase64>(secret, "")
        }
        "PictureIn.data" => {
            probe::<PictureIn>(model, &field)?;
            probe::<SecretBase64>(secret, "")
        }
        "NewKeyAnswer.key" | "HostTakeAnswer.start_token" => probe::<SecretString>(secret, ""),
        "RegisterRequest.worker_secret" => probe::<WorkerSecret>(secret, ""),
        _ => Err(format!("unknown secret field {owner}").into()),
    }
}

#[test]
fn secrets_are_redacted_directly_in_parent_models_and_in_rejections() -> TestResult {
    for input in [CLIENT, HOST, WORKER] {
        let cases: Cases<HttpCase> = serde_json::from_str(input)?;
        let mut covered = BTreeSet::new();
        for case in cases.positive {
            macro_rules! check {
                ($model:ty, $path:literal, $owner:literal) => {{
                    probe::<$model>(&case.body, $path)?;
                    probe_owner($owner, &case.body, $path)?;
                    covered.insert($owner.to_string());
                }};
            }
            match case.name.as_str() {
                "scene_upload" => {
                    check!(SceneAnswer, "/upload/url", "SignedUpload.url");
                    check!(SceneAnswer, "/upload/headers", "SignedUpload.headers");
                }
                "scene_download" => check!(SceneAnswer, "/download/url", "Download.url"),
                "new_key" => check!(NewKeyAnswer, "/key", "NewKeyAnswer.key"),
                "inline_picture" => {
                    check!(CommandAnswer, "/pictures/0/data", "PictureAnswer.data");
                    check!(CommandAnswer, "/pictures/0/download/url", "Download.url");
                }
                "launch" => check!(HostTakeAnswer, "/start_token", "HostTakeAnswer.start_token"),
                "register" => check!(
                    RegisterRequest,
                    "/worker_secret",
                    "RegisterRequest.worker_secret"
                ),
                "batch_work" | "session_work" => {
                    check!(RegisterAnswer, "/scene/url", "Download.url");
                }
                "picture_target" => {
                    check!(PictureUploadAnswer, "/upload/url", "SignedUpload.url");
                    check!(
                        PictureUploadAnswer,
                        "/upload/headers",
                        "SignedUpload.headers"
                    );
                }
                "save_target" => {
                    check!(SaveUploadAnswer, "/upload/url", "SignedUpload.url");
                    check!(SaveUploadAnswer, "/upload/headers", "SignedUpload.headers");
                }
                "inline" => check!(PictureIn, "/data", "PictureIn.data"),
                "finish_preview" => check!(
                    FinishCommandRequest,
                    "/result/pictures/0/data",
                    "PictureIn.data"
                ),
                _ => {}
            }
        }
        assert_eq!(covered, cases.secret_fields);
    }
    Ok(())
}

#[test]
fn duplicate_device_claims_cannot_mask_cpu_fallback() -> TestResult {
    let (request, frame) = runner_example("render_frame")?;
    let answer = serde_json::to_string(&frame)?;
    let line = answer.replace(r#""device":"METAL""#, r#""device":"CPU","device":"METAL""#);
    assert_ne!(line, answer);
    assert_eq!(
        parse_reply_line(format!("{line}\n").as_bytes(), &request, Device::Metal),
        Err(RunnerFailure::BlenderCrashed)
    );
    Ok(())
}

fn runner_example(name: &str) -> Result<(RunnerRequest, Value), Box<dyn std::error::Error>> {
    let cases: Cases<RunnerCase> = serde_json::from_str(RUNNER)?;
    let case = cases
        .positive
        .into_iter()
        .find(|case| case.name == name)
        .ok_or("missing runner case")?;
    Ok((
        serde_json::from_value(case.request.ok_or("missing request")?)?,
        case.answer.ok_or("missing answer")?,
    ))
}

fn wire_line(payload: &Value) -> Vec<u8> {
    format!("{payload}\n").into_bytes()
}

#[test]
fn missing_refusal_details_default_to_an_empty_object() -> TestResult {
    let (request, mut answer) = runner_example("code_failure")?;
    answer
        .pointer_mut("/error")
        .and_then(Value::as_object_mut)
        .ok_or("missing error")?
        .remove("details");
    let reply = parse_reply_line(&wire_line(&answer), &request, Device::Metal);
    let Ok(RunnerReply::Refused { error, .. }) = reply else {
        return Err("lost runner refusal".into());
    };
    assert_eq!(error.code.as_ref(), "code_failed");
    assert!(error.details.is_empty());
    Ok(())
}

#[test]
fn frame_telemetry_is_optional_but_duration_must_be_valid() -> TestResult {
    let (request, mut answer) = runner_example("render_frame")?;
    let result = answer
        .pointer_mut("/result")
        .and_then(Value::as_object_mut)
        .ok_or("missing result")?;
    result.remove("parts");
    for parts in [None, Some(json!({"sampling_ms":"bad"})), Some(json!(false))] {
        if let Some(parts) = parts {
            answer
                .pointer_mut("/result")
                .and_then(Value::as_object_mut)
                .ok_or("missing result")?
                .insert("parts".into(), parts);
        }
        let reply = parse_reply_line(&wire_line(&answer), &request, Device::Metal);
        let Ok(RunnerReply::Success {
            result: RunnerResult::Render(frame),
            ..
        }) = reply
        else {
            return Err("discarded rendered frame".into());
        };
        assert_eq!(frame.parts, FrameParts::default());
    }
    *answer
        .pointer_mut("/result/seconds")
        .ok_or("missing seconds")? = json!(-1);
    assert_eq!(
        parse_reply_line(&wire_line(&answer), &request, Device::Metal),
        Err(RunnerFailure::BlenderCrashed)
    );
    Ok(())
}

#[test]
fn save_count_is_bounded() -> TestResult {
    let (request, mut answer) = runner_example("save")?;
    *answer.pointer_mut("/result/count").ok_or("missing count")? = json!(1_000_000);
    let Ok(RunnerReply::Success {
        result: RunnerResult::Save(saved),
        ..
    }) = parse_reply_line(&wire_line(&answer), &request, Device::Metal)
    else {
        return Err("rejected an in-range unpacked file count".into());
    };
    assert_eq!(i64::from(saved.count), 1_000_000);
    *answer.pointer_mut("/result/count").ok_or("missing count")? = json!(1_000_001);
    assert_eq!(
        parse_reply_line(&wire_line(&answer), &request, Device::Metal),
        Err(RunnerFailure::BlenderCrashed)
    );
    Ok(())
}

#[test]
fn unrequested_devices_fail_the_render_without_reporting_a_crash() -> TestResult {
    for (name, failure) in [
        ("render_frame", RunnerFailure::GpuInactive),
        ("render_preview", RunnerFailure::CommandFailed),
    ] {
        let (request, mut answer) = runner_example(name)?;
        *answer
            .pointer_mut("/result/used/device")
            .ok_or("missing device")? = json!("CUDA");
        assert_eq!(
            parse_reply_line(&wire_line(&answer), &request, Device::Metal),
            Err(failure)
        );
    }
    Ok(())
}

#[test]
fn runner_requires_line_feeds_and_the_callers_blender_version() -> TestResult {
    let ready = json!({"event":"ready", "protocol":1, "blender_version":"5.4.0"});
    assert_eq!(
        parse_ready_line(&serde_json::to_vec(&ready)?, "5.4.0"),
        Err(RunnerFailure::BlenderCrashed)
    );
    assert_eq!(
        parse_ready_line(&wire_line(&ready), "5.3.1"),
        Err(RunnerFailure::BlenderCrashed)
    );
    assert_eq!(
        parse_ready_line(&wire_line(&ready), "5.4.0"),
        Ok(serde_json::from_value(ready)?)
    );
    let (request, answer) = runner_example("quit")?;
    assert_eq!(
        parse_reply_line(&serde_json::to_vec(&answer)?, &request, Device::Metal),
        Err(RunnerFailure::BlenderCrashed)
    );
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> Result<String, std::fmt::Error> {
    use sha2::Digest;
    use std::fmt::Write;

    let digest = sha2::Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        write!(hex, "{byte:02x}")?;
    }
    Ok(hex)
}

fn collect_python_files(root: &Path, dir: &Path, found: &mut BTreeSet<String>) -> TestResult {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            collect_python_files(root, &path, found)?;
        } else if path.extension().is_some_and(|ext| ext == "py") {
            assert!(
                metadata.is_file(),
                "runner python file must be regular: {}",
                path.display()
            );
            let relative = path.strip_prefix(root)?;
            found.insert(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

#[test]
fn manifest_runner_files_match_bundled_sha256_digests() -> TestResult {
    let manifest: Value =
        serde_json::from_str(include_str!("../../../contracts/v4/manifest.json"))?;
    let entries = manifest
        .get("runner_files")
        .and_then(Value::as_object)
        .ok_or("missing runner_files in manifest")?;
    assert!(!entries.is_empty());

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut manifest_paths = BTreeSet::new();
    for (relative, expected) in entries {
        assert!(
            relative.starts_with("runtime/blender/"),
            "unexpected runner path {relative}"
        );
        let expected_hex = expected.as_str().ok_or("runner digest must be string")?;
        let full_path = root.join(relative);
        let metadata = std::fs::symlink_metadata(&full_path)
            .map_err(|err| format!("missing runner file {relative}: {err}"))?;
        assert!(metadata.is_file(), "runner file {relative} must be regular");
        let actual_hex = sha256_hex(&std::fs::read(&full_path)?)?;
        assert_eq!(actual_hex, expected_hex, "digest mismatch for {relative}");
        manifest_paths.insert(relative.clone());
    }

    let mut disk_paths = BTreeSet::new();
    collect_python_files(&root, &root.join("runtime/blender"), &mut disk_paths)?;
    assert_eq!(disk_paths, manifest_paths);
    Ok(())
}
