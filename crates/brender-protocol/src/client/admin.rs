use serde::{Deserialize, Serialize};

use super::{KeyAnswer, PinnedImage};
use crate::types::{
    BlenderVersion, Count, ImageDigest, JobId, NanoUsd, OperationId, PoolId, Positive, ProjectId,
    SessionId, SlotNumber, UtcTime, WorkerId,
};
use crate::wire::bounded_text;
use crate::worker::EndReason;

pub const MAX_PROJECT_NAME_CHARS: usize = 100;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRequest {
    pub project_id: ProjectId,
    #[serde(deserialize_with = "project_name")]
    pub name: String,
}

fn project_name<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let value = bounded_text::<_, MAX_PROJECT_NAME_CHARS>(de)?;
    if value.is_empty() {
        return Err(serde::de::Error::custom("project name must not be empty"));
    }
    Ok(value)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PoolOrderRequest {
    pub pool_order: Vec<PoolId>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ProjectAnswer {
    pub project_id: ProjectId,
    pub name: String,
    pub created_at: UtcTime,
    #[serde(default)]
    pub pool_order: Vec<PoolId>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ProjectList {
    pub projects: Vec<ProjectAnswer>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct KeyList {
    pub keys: Vec<KeyAnswer>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsRequest {
    pub daily_limit_nano_usd: NanoUsd,
    pub monthly_limit_nano_usd: NanoUsd,
    #[serde(default)]
    pub even_if_work_ends: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LimitsAnswer {
    pub daily_limit_nano_usd: NanoUsd,
    pub monthly_limit_nano_usd: NanoUsd,
    pub work_that_will_end: Count,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PauseRequest {
    #[serde(default)]
    pub stop_workers: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PeriodLimit {
    pub period: String,
    pub limit_nano_usd: NanoUsd,
    pub settled_nano_usd: NanoUsd,
    pub reserved_nano_usd: NanoUsd,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AdminImageSlot {
    pub number: SlotNumber,
    pub image: Option<PinnedImage>,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub pins: Count,
    pub held_by: Option<String>,
    pub held_until: Option<UtcTime>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AdminPool {
    pub pool_id: PoolId,
    pub enabled: Option<bool>,
    pub default_slot: Option<SlotNumber>,
    pub previous_slot: Option<SlotNumber>,
    #[serde(default)]
    pub image_slots: Vec<AdminImageSlot>,
    #[serde(default)]
    pub problem: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WorkerAnswer {
    pub worker_id: WorkerId,
    pub kind: String,
    pub state: String,
    pub pool: PoolId,
    pub project_id: ProjectId,
    pub job_id: Option<JobId>,
    pub session_id: Option<SessionId>,
    pub execution_id: Option<String>,
    pub launched_at: UtcTime,
    pub end_reason: Option<EndReason>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct StatusAnswer {
    pub paused: bool,
    pub stop_workers: bool,
    pub today: PeriodLimit,
    pub this_month: PeriodLimit,
    #[serde(default)]
    pub pools: Vec<AdminPool>,
    #[serde(default)]
    pub workers: Vec<WorkerAnswer>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageRequest {
    pub deploy_id: OperationId,
    pub digest: ImageDigest,
    pub worker_protocol: Positive,
    pub blender_version: BlenderVersion,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeployStepRequest {
    pub deploy_id: OperationId,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GoBackRequest {
    pub from_digest: ImageDigest,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SlotHolder {
    pub slot: SlotNumber,
    pub oldest: String,
    pub since: UtcTime,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ImagesAnswer {
    pub pool: PoolId,
    pub backend: Option<String>,
    pub default_slot: Option<SlotNumber>,
    pub previous_slot: Option<SlotNumber>,
    pub slots: Vec<AdminImageSlot>,
    #[serde(default)]
    pub holders: Vec<SlotHolder>,
}
