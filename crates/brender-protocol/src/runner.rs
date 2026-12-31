use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, Error},
};
use serde_json::{Map, Value, value::RawValue};

use crate::RUNNER_JSONL_VERSION;
use crate::types::{
    BlenderVersion, Camera, Count, Dimension, FrameNumber, Positive, RunnerCode, Samples,
};
use crate::wire::FrameParts;

pub const MAX_UNPACKED_FILES: i64 = 1_000_000;
pub const MAX_RUNNER_LINE_BYTES: usize = 1_048_576;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Device {
    Optix,
    Metal,
    Cpu,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ReportedDevice {
    Optix,
    Metal,
    Cpu,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Format {
    Png,
    Exr,
    Jpeg,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ReadyEvent {
    pub event: String,
    pub protocol: u8,
    pub blender_version: BlenderVersion,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum RunnerRequest {
    Open {
        id: Positive,
        protocol: u8,
        scene: String,
        blender_version: BlenderVersion,
        device: Device,
        allow_scripts: bool,
        resolution: Option<[Dimension; 2]>,
        samples: Option<Samples>,
        camera: Option<Camera>,
        format: Format,
    },
    OpenLive {
        id: Positive,
        protocol: u8,
        scene: String,
        blender_version: BlenderVersion,
        device: Device,
        allow_scripts: bool,
    },
    RunCode {
        id: Positive,
        code: String,
    },
    RenderFrame {
        id: Positive,
        frame: FrameNumber,
        output: String,
    },
    RenderPreview {
        id: Positive,
        frame: FrameNumber,
        output: String,
        resolution: Option<[Dimension; 2]>,
        samples: Option<Samples>,
        camera: Option<Camera>,
        format: Format,
    },
    Save {
        id: Positive,
        output: String,
    },
    Quit {
        id: Positive,
    },
}

impl RunnerRequest {
    #[must_use]
    pub fn id(&self) -> Positive {
        match self {
            Self::Open { id, .. }
            | Self::OpenLive { id, .. }
            | Self::RunCode { id, .. }
            | Self::RenderFrame { id, .. }
            | Self::RenderPreview { id, .. }
            | Self::Save { id, .. }
            | Self::Quit { id } => *id,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct UsedSettings {
    pub resolution: [Positive; 2],
    pub samples: Positive,
    pub camera: String,
    pub format: Format,
    pub blender_version: BlenderVersion,
    pub engine: String,
    pub device: ReportedDevice,
    pub device_names: Vec<String>,
    pub test_only_cpu: bool,
    pub color_mode: String,
    pub color_depth: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RunnerErrorPayload {
    pub code: RunnerCode,
    pub message: String,
    #[serde(default)]
    pub details: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FrameResult {
    pub frame: FrameNumber,
    #[serde(deserialize_with = "frame_seconds")]
    pub seconds: f64,
    pub bytes: Positive,
    pub used: UsedSettings,
    #[serde(default, deserialize_with = "optional_telemetry")]
    pub parts: FrameParts,
}

fn frame_seconds<'de, D: Deserializer<'de>>(de: D) -> Result<f64, D::Error> {
    let seconds = f64::deserialize(de)?;
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(D::Error::custom("invalid frame duration"));
    }
    Ok(seconds)
}

fn optional_telemetry<'de, D: Deserializer<'de>>(de: D) -> Result<FrameParts, D::Error> {
    let value = Value::deserialize(de)?;
    if !value.is_object() {
        return Ok(FrameParts::default());
    }
    Ok(serde_json::from_value(value).unwrap_or_default())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct OpenResult {
    pub used: UsedSettings,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CodeResult {
    pub output: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SaveResult {
    pub bytes: Positive,
    pub not_packed: Vec<String>,
    #[serde(deserialize_with = "unpacked_count")]
    pub count: Count,
}

fn unpacked_count<'de, D: Deserializer<'de>>(de: D) -> Result<Count, D::Error> {
    let count = Count::deserialize(de)?;
    if i64::from(count) > MAX_UNPACKED_FILES {
        return Err(D::Error::custom("too many unpacked files"));
    }
    Ok(count)
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum RunnerResult {
    Open(OpenResult),
    Render(FrameResult),
    Code(CodeResult),
    Save(SaveResult),
    Empty {},
}

#[derive(Deserialize)]
struct Envelope<'a> {
    id: Positive,
    ok: bool,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    error: Option<RunnerErrorPayload>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RunnerReply {
    Success {
        id: Positive,
        result: RunnerResult,
    },
    Refused {
        id: Positive,
        error: RunnerErrorPayload,
    },
}

impl Serialize for RunnerReply {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut reply = serializer.serialize_struct("RunnerReply", 3)?;
        match self {
            Self::Success { id, result } => {
                reply.serialize_field("id", id)?;
                reply.serialize_field("ok", &true)?;
                reply.serialize_field("result", result)?;
            }
            Self::Refused { id, error } => {
                reply.serialize_field("id", id)?;
                reply.serialize_field("ok", &false)?;
                reply.serialize_field("error", error)?;
            }
        }
        reply.end()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunnerFailure {
    BlenderCrashed,
    GpuInactive,
    CommandFailed,
}

#[must_use]
pub fn validate_used_device(used: &UsedSettings, requested: Device) -> bool {
    let expected = match requested {
        Device::Optix => ReportedDevice::Optix,
        Device::Metal => ReportedDevice::Metal,
        Device::Cpu => ReportedDevice::Cpu,
    };
    used.device == expected && used.test_only_cpu == (requested == Device::Cpu)
}

fn line_body(line: &[u8]) -> Result<&[u8], RunnerFailure> {
    if line.len() > MAX_RUNNER_LINE_BYTES {
        return Err(RunnerFailure::BlenderCrashed);
    }
    let body = line
        .strip_suffix(b"\n")
        .ok_or(RunnerFailure::BlenderCrashed)?;
    if body.contains(&b'\n') || body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(RunnerFailure::BlenderCrashed);
    }
    Ok(body)
}

pub fn parse_ready_line(
    line: &[u8],
    expected_blender_version: &str,
) -> Result<ReadyEvent, RunnerFailure> {
    let event: ReadyEvent =
        serde_json::from_slice(line_body(line)?).map_err(|_| RunnerFailure::BlenderCrashed)?;
    if event.event != "ready"
        || event.protocol != RUNNER_JSONL_VERSION
        || event.blender_version.as_ref() != expected_blender_version
    {
        return Err(RunnerFailure::BlenderCrashed);
    }
    Ok(event)
}

pub fn parse_ready_line_supported(line: &[u8]) -> Result<ReadyEvent, RunnerFailure> {
    let event: ReadyEvent =
        serde_json::from_slice(line_body(line)?).map_err(|_| RunnerFailure::BlenderCrashed)?;
    if event.event != "ready"
        || event.protocol != RUNNER_JSONL_VERSION
        || !crate::is_supported_blender_version(event.blender_version.as_ref())
    {
        return Err(RunnerFailure::BlenderCrashed);
    }
    Ok(event)
}

pub fn parse_reply_line(
    line: &[u8],
    request: &RunnerRequest,
    expected_device: Device,
) -> Result<RunnerReply, RunnerFailure> {
    let Envelope {
        id,
        ok,
        result,
        error,
    } = serde_json::from_slice(line_body(line)?).map_err(|_| RunnerFailure::BlenderCrashed)?;
    if id != request.id() {
        return Err(RunnerFailure::BlenderCrashed);
    }
    match (ok, result, error) {
        (false, None, Some(error)) => Ok(RunnerReply::Refused { id, error }),
        (true, Some(raw), None) if raw.get().starts_with('{') => {
            let result = parse_result(request, expected_device, raw)?;
            Ok(RunnerReply::Success { id, result })
        }
        _ => Err(RunnerFailure::BlenderCrashed),
    }
}

fn decode<T: DeserializeOwned>(result: &RawValue) -> Result<T, RunnerFailure> {
    serde_json::from_str(result.get()).map_err(|_| RunnerFailure::BlenderCrashed)
}

fn parse_result(
    request: &RunnerRequest,
    device: Device,
    result: &RawValue,
) -> Result<RunnerResult, RunnerFailure> {
    use RunnerFailure::{BlenderCrashed, CommandFailed, GpuInactive};

    match request {
        RunnerRequest::Open {
            device: requested, ..
        } => {
            let open: OpenResult = decode(result)?;
            if *requested != device || !validate_used_device(&open.used, device) {
                return Err(GpuInactive);
            }
            Ok(RunnerResult::Open(open))
        }
        RunnerRequest::RenderFrame { frame, .. } | RunnerRequest::RenderPreview { frame, .. } => {
            let rendered: FrameResult = decode(result)?;
            if rendered.frame != *frame {
                return Err(BlenderCrashed);
            }
            if !validate_used_device(&rendered.used, device) {
                return Err(if matches!(request, RunnerRequest::RenderPreview { .. }) {
                    CommandFailed
                } else {
                    GpuInactive
                });
            }
            Ok(RunnerResult::Render(rendered))
        }
        RunnerRequest::RunCode { .. } => decode(result).map(RunnerResult::Code),
        RunnerRequest::Save { .. } => decode(result).map(RunnerResult::Save),
        RunnerRequest::OpenLive { .. } | RunnerRequest::Quit { .. } => Ok(RunnerResult::Empty {}),
    }
}
