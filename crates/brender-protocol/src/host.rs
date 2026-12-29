use serde::{Deserialize, Serialize};

use crate::types::{
    BlenderVersion, ImageDigest, OperationId, Positive, SecretString, SlotNumber, Url, UtcTime,
    WorkerId,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostPollRequest {
    pub session_id: OperationId,
    pub previous_session_id: Option<OperationId>,
    #[serde(default)]
    pub paused: bool,
    pub blender_version: BlenderVersion,
    pub worker_protocol: Positive,
    pub running_execution_id: Option<OperationId>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct HostPollAnswer {
    pub pending_execution_id: Option<OperationId>,
    pub cancel_execution_id: Option<OperationId>,
    pub held_execution_id: Option<OperationId>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostTakeRequest {
    pub session_id: OperationId,
    pub blender_version: Option<BlenderVersion>,
    pub worker_protocol: Option<Positive>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct HostTakeAnswer {
    pub execution_id: OperationId,
    pub worker_id: WorkerId,
    pub api_url: Url,
    #[serde(serialize_with = "crate::types::wire_secret")]
    pub start_token: SecretString,
    pub timeout_seconds: Positive,
    pub image_slot: SlotNumber,
    pub image_digest: ImageDigest,
}

crate::redacted_display!(HostTakeAnswer);

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostEndedRequest {
    pub session_id: OperationId,
    pub started_at: Option<UtcTime>,
    pub ended_at: UtcTime,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostDisconnectRequest {
    pub session_id: OperationId,
}
