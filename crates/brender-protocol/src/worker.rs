use serde::{Deserialize, Deserializer, Serialize};

use crate::types::{
    BlobKey, Count, FrameNumber, JobId, Md5, Milliseconds, OperationId, PictureName, Positive,
    SecretBase64, SessionId, Sha256, WaitSeconds, WorkerSecret, default_worker_wait_seconds,
};
use crate::wire::{
    CommandKind, Download, PhasesIn, PreviewSettings, RenderSettings, SignedUpload, WorkerReportIn,
    bounded_text, check_chars, check_code_bytes, check_inline_budget,
};
use crate::{
    MAX_COMMAND_ERROR_CHARS, MAX_COMMAND_OUTPUT_CHARS, MAX_COMMAND_PICTURES, MAX_ERROR_CHARS,
    MAX_OUTPUT_TAIL_CHARS, checked_struct, redacted_display,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterRequest {
    pub protocol: Positive,
    #[serde(serialize_with = "crate::types::wire_secret")]
    pub worker_secret: WorkerSecret,
    pub uptime_ms: Milliseconds,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkAssignment {
    Render {
        job_id: JobId,
        render: RenderSettings,
        frame_timeout_seconds: Positive,
    },
    Session {
        session_id: SessionId,
        generation: Positive,
        idle_seconds: Positive,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RendersOn {
    Optix,
    Metal,
    CpuForTests,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RegisterAnswer {
    pub time_limit_seconds: Positive,
    pub heartbeat_seconds: Positive,
    pub api_unreachable_seconds: Positive,
    pub renders_on: RendersOn,
    pub allow_scripts: bool,
    pub scene: Download,
    pub scene_sha256: Sha256,
    pub work: WorkAssignment,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseName {
    pub chunk_index: Count,
    pub epoch: Positive,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeartbeatFields {
    phases: PhasesIn,
    lease: Option<LeaseName>,
    current_frame: Option<FrameNumber>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(try_from = "HeartbeatFields", untagged)]
pub enum HeartbeatRequest {
    Idle {
        phases: PhasesIn,
    },
    Leased {
        phases: PhasesIn,
        lease: LeaseName,
        current_frame: Option<FrameNumber>,
    },
}

impl TryFrom<HeartbeatFields> for HeartbeatRequest {
    type Error = &'static str;

    fn try_from(fields: HeartbeatFields) -> Result<Self, Self::Error> {
        let HeartbeatFields {
            phases,
            lease,
            current_frame,
        } = fields;
        match (lease, current_frame) {
            (Some(lease), _) => Ok(Self::Leased {
                phases,
                lease,
                current_frame,
            }),
            (None, None) => Ok(Self::Idle { phases }),
            (None, Some(_)) => Err("current_frame requires a lease"),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimRequest {
    pub claim_id: OperationId,
    pub previous: Option<LeaseName>,
}

checked_struct! {
    pub struct ChunkWork {
        pub chunk_index: Count,
        pub epoch: Positive,
        pub frames: Vec<FrameNumber>,
    }
}

impl ChunkWork {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.frames.is_empty() {
            return Err("chunk requires at least one frame");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    NoWork,
    JobEnded,
    Yielded,
    TimeLimit,
    Maintenance,
    SceneFailed,
    Crashed,
    Idle,
    Stopped,
    Paused,
    Lost,
    NeverRegistered,
    StartTimeout,
    LaunchRefused,
    Abandoned,
}

#[derive(Deserialize)]
struct ClaimFields {
    chunk: Option<ChunkWork>,
    end: Option<EndReason>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(try_from = "ClaimFields", rename_all = "snake_case")]
pub enum ClaimAnswer {
    Chunk(ChunkWork),
    End(EndReason),
}

impl TryFrom<ClaimFields> for ClaimAnswer {
    type Error = &'static str;

    fn try_from(fields: ClaimFields) -> Result<Self, Self::Error> {
        match (fields.chunk, fields.end) {
            (Some(chunk), None) => Ok(Self::Chunk(chunk)),
            (None, Some(end)) => Ok(Self::End(end)),
            _ => Err("claim requires exactly one of chunk or end"),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FrameUploadRequest {
    pub chunk_index: Count,
    pub epoch: Positive,
    pub frame: FrameNumber,
    pub attempt_id: OperationId,
    pub size: Positive,
    pub md5: Md5,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FrameCommitRequest {
    pub chunk_index: Count,
    pub epoch: Positive,
    pub frame: FrameNumber,
    pub attempt_id: OperationId,
    pub size: Positive,
    pub md5: Md5,
    pub render_ms: Milliseconds,
    pub next_frame: Option<FrameNumber>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FrameFailureRequest {
    pub chunk_index: Count,
    pub epoch: Positive,
    pub frame: FrameNumber,
    pub attempt_id: OperationId,
    #[serde(deserialize_with = "bounded_text::<_, MAX_ERROR_CHARS>")]
    pub error: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FrameFailureAnswer {
    pub may_try_again: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerEndReason {
    NoWork,
    JobEnded,
    Yielded,
    TimeLimit,
    Maintenance,
    SceneFailed,
    Crashed,
    Idle,
    Stopped,
}

checked_struct! {
    #[serde(deny_unknown_fields)]
    pub struct EndRequest {
        pub reason: WorkerEndReason,
        pub report: WorkerReportIn,
    }
}

impl EndRequest {
    pub fn validate(&self) -> Result<(), &'static str> {
        check_chars(&self.report.message, MAX_ERROR_CHARS)?;
        if let Some(failure) = &self.report.failure {
            check_chars(&failure.message, MAX_ERROR_CHARS)?;
            check_chars(&failure.output_tail, MAX_OUTPUT_TAIL_CHARS)?;
        }
        if (self.reason == WorkerEndReason::SceneFailed) != self.report.failure.is_some() {
            return Err("report.failure must be present exactly for scene_failed");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCall {
    pub generation: Positive,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NextCommandRequest {
    pub generation: Positive,
    #[serde(default = "default_worker_wait_seconds")]
    pub wait_seconds: WaitSeconds,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CommandWork {
    pub command_id: OperationId,
    pub sequence: Positive,
    pub kind: CommandKind,
    #[serde(default, deserialize_with = "command_code")]
    pub code: String,
    pub preview: Option<PreviewSettings>,
    pub timeout_seconds: Positive,
}

fn command_code<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let code = String::deserialize(de)?;
    check_code_bytes(&code).map_err(serde::de::Error::custom)?;
    Ok(code)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct NextCommandAnswer {
    pub command: Option<CommandWork>,
    #[serde(default)]
    pub stop: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PictureUploadRequest {
    pub generation: Positive,
    pub command_id: OperationId,
    pub name: PictureName,
    pub size: Positive,
    pub md5: Md5,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PictureUploadAnswer {
    pub key: BlobKey,
    pub upload: SignedUpload,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PictureFields {
    name: PictureName,
    key: Option<BlobKey>,
    data: Option<SecretBase64>,
    md5: Option<Md5>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(try_from = "PictureFields", untagged)]
pub enum PictureIn {
    Uploaded {
        name: PictureName,
        key: BlobKey,
    },
    Inline {
        name: PictureName,
        #[serde(serialize_with = "crate::types::wire_secret")]
        data: SecretBase64,
        md5: Md5,
    },
}

impl TryFrom<PictureFields> for PictureIn {
    type Error = &'static str;

    fn try_from(fields: PictureFields) -> Result<Self, Self::Error> {
        let PictureFields {
            name,
            key,
            data,
            md5,
        } = fields;
        match (key, data, md5) {
            (Some(key), None, None) => Ok(Self::Uploaded { name, key }),
            (None, Some(data), Some(md5)) => Ok(Self::Inline { name, data, md5 }),
            _ => Err("picture requires key or data with md5"),
        }
    }
}

checked_struct! {
    #[serde(deny_unknown_fields)]
    pub struct CommandResultIn {
        #[serde(default)]
        pub output: String,
        #[serde(default)]
        pub error: String,
        #[serde(default)]
        pub pictures: Vec<PictureIn>,
        pub scene_sha256: Option<Sha256>,
        #[serde(default)]
        pub run_ms: Milliseconds,
    }
}

impl CommandResultIn {
    pub fn validate(&self) -> Result<(), &'static str> {
        check_chars(&self.output, MAX_COMMAND_OUTPUT_CHARS)?;
        check_chars(&self.error, MAX_COMMAND_ERROR_CHARS)?;
        if self.pictures.len() > MAX_COMMAND_PICTURES {
            return Err("at most 20 pictures per command");
        }
        check_inline_budget(self.pictures.iter().filter_map(|picture| match picture {
            PictureIn::Inline { data, .. } => Some(data),
            PictureIn::Uploaded { .. } => None,
        }))
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FinishCommandRequest {
    pub generation: Positive,
    pub command_id: OperationId,
    pub succeeded: bool,
    pub result: CommandResultIn,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptRequest {
    pub generation: Positive,
    pub command_id: Option<OperationId>,
    pub result: CommandResultIn,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct GenerationAnswer {
    pub generation: Positive,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SaveUploadRequest {
    pub generation: Positive,
    pub sha256: Sha256,
    pub size: Positive,
    pub md5: Md5,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SaveUploadAnswer {
    #[serde(deserialize_with = "required_nullable")]
    pub upload: Option<SignedUpload>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SaveCommitRequest {
    pub generation: Positive,
    pub save_id: OperationId,
    pub sha256: Sha256,
    pub last_sequence: Count,
}

fn required_nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    de: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(de)
}

redacted_display!(
    RegisterRequest,
    RegisterAnswer,
    PictureUploadAnswer,
    PictureIn,
    CommandResultIn,
    FinishCommandRequest,
    InterruptRequest,
    SaveUploadAnswer,
);
