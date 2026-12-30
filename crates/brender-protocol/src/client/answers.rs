use serde::{Deserialize, Serialize};

use super::{CommandState, LimitsLeft, Scope};
use crate::types::{
    BlenderVersion, Count, FrameNumber, ImageDigest, JobId, KeyId, Label, Milliseconds, NanoUsd,
    OperationId, PoolId, Positive, ProjectId, SessionId, Sha256, SlotNumber, UtcTime,
};
use crate::wire::{CommandKind, Download, FrameParts, ImageFormat, JobFailure};
use crate::worker::EndReason;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    #[default]
    Ok,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct HealthAnswer {
    #[serde(default)]
    pub status: HealthStatus,
    pub version: String,
    pub worker_protocols: Vec<Positive>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct KeyAnswer {
    pub key_id: KeyId,
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub scopes: Vec<Scope>,
    #[serde(default)]
    pub view: bool,
    pub host_pool: Option<PoolId>,
    pub created_at: UtcTime,
    pub revoked_at: Option<UtcTime>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PinnedImage {
    pub slot: SlotNumber,
    pub digest: ImageDigest,
    pub worker_protocol: Positive,
    pub blender_version: BlenderVersion,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WaitingReason {
    DailyLimit,
    MonthlyLimit,
    WaitingForCapacity,
    Paused,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitWarning {
    MoreThanLeftToday,
    MoreThanLeftThisMonth,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WorkCost {
    pub settled_nano_usd: NanoUsd,
    pub reserved_nano_usd: NanoUsd,
    pub unsettled_estimate_nano_usd: Option<NanoUsd>,
    pub forecast_nano_usd: Option<NanoUsd>,
    pub warning: Option<LimitWarning>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Progress {
    pub total: Positive,
    pub done: Count,
    pub failed: Count,
    pub skipped: Count,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FrameTimes {
    pub middle: FrameParts,
    pub slowest_frame: FrameNumber,
    pub slowest_render_ms: Milliseconds,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Creating,
    Queued,
    Running,
    Finalising,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobState {
    #[must_use]
    pub fn ended(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct JobSummary {
    pub job_id: JobId,
    pub project_id: ProjectId,
    pub label: Option<Label>,
    pub state: JobState,
    pub waiting: Option<WaitingReason>,
    pub waiting_detail: Option<String>,
    pub pool: PoolId,
    pub created_at: UtcTime,
    pub ended_at: Option<UtcTime>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct JobAnswer {
    pub job_id: JobId,
    pub project_id: ProjectId,
    pub label: Option<Label>,
    pub state: JobState,
    pub waiting: Option<WaitingReason>,
    pub waiting_detail: Option<String>,
    pub failure: Option<JobFailure>,
    pub limits_left: Option<LimitsLeft>,
    pub pool: PoolId,
    #[serde(default)]
    pub pool_reason: String,
    pub image: PinnedImage,
    pub scene_sha256: Sha256,
    pub format: ImageFormat,
    pub retry_of: Option<JobId>,
    #[serde(default)]
    pub retry_warning: String,
    pub frames: Progress,
    pub cost: WorkCost,
    pub frame_times: Option<FrameTimes>,
    pub created_at: UtcTime,
    pub ended_at: Option<UtcTime>,
    pub files_until: Option<UtcTime>,
    pub cursor: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct JobList {
    pub jobs: Vec<JobSummary>,
    pub next_page: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameState {
    Missing,
    Done,
    Failed,
    Skipped,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FrameAnswer {
    pub number: FrameNumber,
    pub state: FrameState,
    #[serde(default)]
    pub error: String,
    pub download: Option<Download>,
    pub render_ms: Option<Milliseconds>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FrameList {
    pub frames: Vec<FrameAnswer>,
    pub next_after: Option<FrameNumber>,
}

crate::redacted_display!(FrameAnswer, FrameList);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Waiting,
    Starting,
    Ready,
    Busy,
    Ended,
    Lost,
    Refused,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Save {
    pub scene_sha256: Sha256,
    pub save_id: Option<OperationId>,
    pub saved_at: UtcTime,
    pub last_sequence: Count,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SessionAnswer {
    pub session_id: SessionId,
    pub project_id: ProjectId,
    pub label: Option<Label>,
    pub state: SessionState,
    pub waiting: Option<WaitingReason>,
    #[serde(default)]
    pub waiting_detail: String,
    pub pool: PoolId,
    #[serde(default)]
    pub pool_reason: String,
    pub image: PinnedImage,
    pub scene_sha256: Sha256,
    #[serde(default)]
    pub allow_scripts: bool,
    pub minutes: Positive,
    pub generation: Positive,
    pub running: Option<OperationId>,
    #[serde(default)]
    pub pending: Vec<OperationId>,
    pub last_save: Option<Save>,
    #[serde(default)]
    pub stop_asked: bool,
    pub limit_at: Option<UtcTime>,
    pub end_reason: Option<EndReason>,
    #[serde(default)]
    pub message: String,
    pub failure: Option<JobFailure>,
    pub possible_minutes: Option<Count>,
    pub limits_left: Option<LimitsLeft>,
    pub cost: WorkCost,
    pub created_at: UtcTime,
    pub ended_at: Option<UtcTime>,
    pub cursor: String,
    pub idle_since: Option<UtcTime>,
    pub idle_ends_at: Option<UtcTime>,
    pub price_nano_usd_per_second: Option<NanoUsd>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SessionSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<WorkCost>,
    pub session_id: SessionId,
    pub project_id: ProjectId,
    pub label: Option<Label>,
    pub state: SessionState,
    pub pool: PoolId,
    pub created_at: UtcTime,
    pub ended_at: Option<UtcTime>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SessionList {
    pub sessions: Vec<SessionSummary>,
    pub next_page: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CommandSummary {
    pub command_id: OperationId,
    pub sequence: Positive,
    pub generation: Positive,
    pub kind: CommandKind,
    pub state: CommandState,
    pub submitted_at: UtcTime,
    pub started_at: Option<UtcTime>,
    pub ended_at: Option<UtcTime>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CommandList {
    pub commands: Vec<CommandSummary>,
}
