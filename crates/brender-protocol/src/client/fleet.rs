use serde::{Deserialize, Deserializer, Serialize};

use super::{Provider, SessionState};
use crate::{
    redact::redact_text,
    types::{
        BlenderVersion, Count, FrameNumber, Gpu, HostId, JobId, Label, PoolId, Positive, Region,
        SessionId, UtcTime, WorkerId,
    },
};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FleetSnapshot {
    pub observed_at: UtcTime,
    pub paused: bool,
    #[serde(default)]
    pub hosts: Vec<HostActivity>,
    #[serde(default)]
    pub workers: Vec<WorkerActivity>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostStatus {
    Online,
    Paused,
    Draining,
    Offline,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct HostActivity {
    pub host_id: HostId,
    pub pool: PoolId,
    pub provider: Provider,
    pub region: Region,
    pub gpu: Gpu,
    pub status: HostStatus,
    pub last_seen_at: Option<UtcTime>,
    pub active_workers: Count,
    pub max_workers: Positive,
    pub blender_version: Option<BlenderVersion>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerActivityState {
    Starting,
    Idle,
    Rendering,
    SessionReady,
    SessionBusy,
    Stopping,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WorkerActivity {
    pub worker_id: WorkerId,
    pub pool: PoolId,
    pub host_id: Option<HostId>,
    pub state: WorkerActivityState,
    pub work: Option<ActiveWork>,
    pub started_at: UtcTime,
    pub heartbeat_at: Option<UtcTime>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActiveWork {
    Job {
        job_id: JobId,
        #[serde(default, deserialize_with = "label")]
        label: Option<Label>,
        current_frame: Option<FrameNumber>,
        frames_done: Count,
        frames_total: Positive,
    },
    Session {
        session_id: SessionId,
        #[serde(default, deserialize_with = "label")]
        label: Option<Label>,
        state: SessionState,
        commands_run: Count,
        idle_seconds: Option<Count>,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FleetEvent {
    Snapshot(FleetSnapshot),
    HostUpdated(HostActivity),
    WorkerUpdated(WorkerActivity),
    Heartbeat { observed_at: UtcTime },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FleetEventEnvelope {
    #[serde(default, deserialize_with = "cursor")]
    pub id: Option<String>,
    pub event: FleetEvent,
}

pub fn validate_event_id(value: &str) -> Result<(), &'static str> {
    if value.contains(char::is_control) || redact_text(value) != value {
        return Err("invalid fleet event ID");
    }
    Ok(())
}

fn cursor<'de, D: Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    let id = Option::<String>::deserialize(de)?.filter(|s| !s.is_empty());
    if let Some(value) = &id {
        validate_event_id(value).map_err(serde::de::Error::custom)?;
    }
    Ok(id)
}

fn label<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Label>, D::Error> {
    Option::<Label>::deserialize(de)?
        .map(|value| redact_text(value.as_ref()))
        .filter(|text| !text.is_empty())
        .map(|text| Label::try_from(text).or_else(|_| Label::try_from("[redacted]")))
        .transpose()
        .map_err(serde::de::Error::custom)
}
