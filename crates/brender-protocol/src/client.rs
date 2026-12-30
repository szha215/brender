use serde::{Deserialize, Serialize, Serializer};

use crate::types::{
    Count, FrameNumber, Gpu, KeyId, Label, Md5, NanoUsd, OperationId, PoolId, Positive, ProjectId,
    Region, SecretBase64, SecretString, Sha256, UtcTime,
};
use crate::wire::{
    CommandKind, Download, ImageFormat, PreviewSettings, PreviewSettingsIn, RenderSettingsIn,
    SignedUpload, check_code_bytes, check_inline_budget,
};
use crate::{checked_struct, redacted_display};

pub use crate::types::WaitSeconds;
mod admin;
mod answers;
pub mod fleet;
mod spend;
pub use admin::*;
pub use answers::*;
pub use spend::*;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SceneUploadRequest {
    pub sha256: Sha256,
    pub size: Positive,
    pub md5: Md5,
}

pub type SceneRequest = SceneUploadRequest;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SceneState {
    Uploading,
    Ready,
    Marked,
    Deleted,
}

pub type SceneStatus = SceneState;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SceneChunkRef {
    pub sha256: Sha256,
    pub size: Positive,
}

checked_struct! {
    #[serde(deny_unknown_fields)]
    pub struct SceneChunkPlanRequest {
        pub sha256: Sha256,
        pub size: Positive,
        pub chunks: Vec<SceneChunkRef>,
    }
}

impl SceneChunkPlanRequest {
    pub fn validate(&self) -> Result<(), &'static str> {
        if i64::from(self.size) > crate::MAX_SCENE_BYTES {
            return Err("scene exceeds maximum byte size");
        }
        if self.chunks.is_empty() || self.chunks.len() > crate::MAX_SCENE_CHUNKS {
            return Err("chunks must contain 1 to 32768 entries");
        }
        let mut total = 0_i64;
        let mut seen = std::collections::HashMap::with_capacity(self.chunks.len());
        for chunk in &self.chunks {
            let len = i64::from(chunk.size);
            if len > crate::MAX_SCENE_CHUNK_BYTES {
                return Err("chunk exceeds maximum byte size");
            }
            if let Some(&prev) = seen.get(&chunk.sha256) {
                if prev != len {
                    return Err("conflicting sizes for repeated chunk sha256");
                }
            } else {
                seen.insert(&chunk.sha256, len);
            }
            total = total.checked_add(len).ok_or("chunk size sum overflow")?;
        }
        if total != i64::from(self.size) {
            return Err("chunk sizes must sum to scene size");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SceneChunkPlanAnswer {
    pub status: SceneStatus,
    pub sha256: Sha256,
    #[serde(default)]
    pub missing: Vec<Sha256>,
}

checked_struct! {
    #[serde(deny_unknown_fields)]
    pub struct SceneChunkCommitRequest {
        pub sha256: Sha256,
        pub size: Positive,
        pub chunks: Vec<Sha256>,
    }
}

impl SceneChunkCommitRequest {
    pub fn validate(&self) -> Result<(), &'static str> {
        if i64::from(self.size) > crate::MAX_SCENE_BYTES {
            return Err("scene exceeds maximum byte size");
        }
        if self.chunks.is_empty() || self.chunks.len() > crate::MAX_SCENE_CHUNKS {
            return Err("chunks must contain 1 to 32768 entries");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SceneAnswer {
    pub sha256: Sha256,
    pub state: SceneState,
    pub upload: Option<SignedUpload>,
    pub download: Option<Download>,
    pub kept_until: Option<UtcTime>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Local,
    Gcp,
    Aws,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Placement {
    Auto,
    Pool(PoolId),
    #[non_exhaustive]
    Filter {
        provider: Option<Provider>,
        region: Option<Region>,
        gpu: Option<Gpu>,
    },
}

impl Placement {
    #[must_use]
    pub fn filter(
        provider: Option<Provider>,
        region: Option<Region>,
        gpu: Option<Gpu>,
    ) -> Option<Self> {
        (provider.is_some() || region.is_some() || gpu.is_some()).then_some(Self::Filter {
            provider,
            region,
            gpu,
        })
    }
}

pub trait Placed {
    fn set_placement(&mut self, placement: Placement) -> Result<(), &'static str>;
}

macro_rules! placed_request {
    ($name:ident $(with $auto:ident)? { $($fields:tt)* } $(, $validate:ident)?) => {
        checked_struct! {
            #[serde(deny_unknown_fields)]
            pub struct $name {
                #[serde(skip_serializing_if = "Option::is_none")]
                pub pool: Option<PoolId>,
                #[serde(skip_serializing_if = "Option::is_none")]
                pub provider: Option<Provider>,
                #[serde(skip_serializing_if = "Option::is_none")]
                pub region: Option<Region>,
                #[serde(skip_serializing_if = "Option::is_none")]
                pub gpu: Option<Gpu>,
                $($fields)*
            }
        }

        impl Placed for $name {
            fn set_placement(&mut self, placement: Placement) -> Result<(), &'static str> {
                $(let $auto = (placement == Placement::Auto).then_some(true);)?
                let fields = match placement {
                    Placement::Auto => (None, None, None, None),
                    Placement::Pool(pool) => (Some(pool), None, None, None),
                    Placement::Filter { provider: None, region: None, gpu: None } => {
                        return Err("empty placement filter");
                    }
                    Placement::Filter { provider, region, gpu } => (None, provider, region, gpu),
                };
                (self.pool, self.provider, self.region, self.gpu) = fields;
                $(self.$auto = $auto;)?
                Ok(())
            }
        }

        impl $name {
            pub fn validate(&self) -> Result<(), &'static str> {
                let filtered = self.provider.is_some() || self.region.is_some() || self.gpu.is_some();
                if self.pool.is_some() && filtered {
                    return Err("pool conflicts with placement filters");
                }
                $(self.$validate()?;)?
                Ok(())
            }
        }
    };
}

placed_request!(JobRequest {
    pub scene_sha256: Sha256,
    pub frames: Vec<FrameNumber>,
    #[serde(default)]
    pub render: RenderSettingsIn,
    #[serde(default)]
    pub allow_scripts: bool,
    pub frame_timeout_seconds: Option<Positive>,
    pub label: Option<Label>,
}, validate_request);

impl JobRequest {
    fn validate_request(&self) -> Result<(), &'static str> {
        if self.frames.is_empty() || !self.frames.is_sorted_by(|a, b| a < b) {
            return Err("frames must be nonempty and strictly increasing");
        }
        self.render.validate()?;
        Ok(())
    }
}

fn present_auto<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(de).map(Some)
}

placed_request!(RetryRequest with auto {
    #[serde(default, deserialize_with = "present_auto", skip_serializing_if = "Option::is_none")]
    pub auto: Option<bool>,
}, validate_request);

pub type JobRetryRequest = RetryRequest;

impl RetryRequest {
    fn validate_request(&self) -> Result<(), &'static str> {
        if self.auto == Some(true)
            && (self.pool.is_some()
                || self.provider.is_some()
                || self.region.is_some()
                || self.gpu.is_some())
        {
            return Err("auto conflicts with explicit placement");
        }
        Ok(())
    }
}

placed_request!(SessionRequest {
    pub scene_sha256: Sha256,
    pub minutes: Option<Positive>,
    #[serde(default)]
    pub allow_scripts: bool,
    pub label: Option<Label>,
});

checked_struct! {
    #[serde(deny_unknown_fields)]
    pub struct CommandRequest {
        pub command_id: OperationId,
        pub generation: Positive,
        #[serde(default)]
        pub kind: CommandKind,
        #[serde(default)]
        pub code: String,
        pub preview: Option<PreviewSettingsIn>,
        pub timeout_seconds: Option<Positive>,
    }
}

impl CommandRequest {
    pub fn validate(&self) -> Result<(), &'static str> {
        check_code_bytes(&self.code)?;
        if let Some(preview) = &self.preview {
            preview.validate()?;
            if preview.render.format == Some(ImageFormat::Exr) {
                return Err("exr is not supported for previews");
            }
        }
        let has_action = !self.code.is_empty() || self.preview.is_some();
        if has_action != (self.kind == CommandKind::Run) {
            return Err("run requires code or preview and save permits neither");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CommandState {
    Pending,
    Running,
    Done,
    Failed,
    Interrupted,
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PictureAnswer {
    pub name: String,
    pub download: Download,
    #[serde(serialize_with = "crate::types::wire_optional_secret")]
    pub data: Option<SecretBase64>,
}

checked_struct! {
    pub struct CommandAnswer {
        pub command_id: OperationId,
        pub sequence: Positive,
        pub generation: Positive,
        pub kind: CommandKind,
        pub state: CommandState,
        #[serde(default)]
        pub code: String,
        pub preview: Option<PreviewSettings>,
        #[serde(default)]
        pub output: String,
        #[serde(default)]
        pub error: String,
        #[serde(default)]
        pub pictures: Vec<PictureAnswer>,
        pub scene_sha256: Option<Sha256>,
        #[serde(default)]
        pub run_ms: Count,
        pub submitted_at: UtcTime,
        pub started_at: Option<UtcTime>,
        pub ended_at: Option<UtcTime>,
        pub cursor: String,
        pub idle_before_seconds: Option<Count>,
    }
}

impl CommandAnswer {
    pub fn validate(&self) -> Result<(), &'static str> {
        if let Some(preview) = &self.preview {
            preview.validate()?;
        }
        check_inline_budget(
            self.pictures
                .iter()
                .filter_map(|picture| picture.data.as_ref()),
        )
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PoolStatus {
    Ready,
    Busy,
    Full,
    Offline,
    Paused,
    VcpuBlocked,
    Backoff,
    NoImage,
    Disabled,
}

pub type PoolSummary = PoolAvailability;

fn default_allow_auto() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PoolAvailability {
    pub pool: PoolId,
    pub provider: Provider,
    pub backend: String,
    pub region: String,
    pub gpu: String,
    pub cpu: Positive,
    pub memory_gib: Positive,
    pub enabled: bool,
    #[serde(default = "default_allow_auto")]
    pub allow_auto: bool,
    pub image_ready: bool,
    pub price_nano_usd_per_second: NanoUsd,
    pub max_workers: Positive,
    pub status: PoolStatus,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LimitLeft {
    pub limit_nano_usd: NanoUsd,
    pub left_nano_usd: NanoUsd,
    pub next_at: UtcTime,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LimitsLeft {
    pub day: LimitLeft,
    pub month: LimitLeft,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PoolsAnswer {
    pub paused: bool,
    pub limits_left: Option<LimitsLeft>,
    #[serde(default)]
    pub default_pool_order: Vec<PoolId>,
    pub pools: Vec<PoolAvailability>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Render,
    Session,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct KeyFields {
    admin: bool,
    view: bool,
    host_pool: Option<PoolId>,
    project_id: Option<ProjectId>,
    scopes: Vec<Scope>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(try_from = "KeyFields")]
pub enum KeyRequest {
    Admin,
    View,
    Host(PoolId),
    Project {
        project_id: ProjectId,
        scopes: Vec<Scope>,
    },
}

impl TryFrom<KeyFields> for KeyRequest {
    type Error = &'static str;

    fn try_from(fields: KeyFields) -> Result<Self, Self::Error> {
        let KeyFields {
            admin,
            view,
            host_pool,
            project_id,
            scopes,
        } = fields;
        match (admin, view, host_pool, project_id, scopes.is_empty()) {
            (true, false, None, None, true) => Ok(Self::Admin),
            (false, true, None, None, true) => Ok(Self::View),
            (false, false, Some(pool), None, true) => Ok(Self::Host(pool)),
            (false, false, None, Some(project_id), false) => {
                Ok(Self::Project { project_id, scopes })
            }
            _ => Err("select exactly one key mode with scopes only for a project"),
        }
    }
}

impl Serialize for KeyRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        match self {
            Self::Admin => map.serialize_entry("admin", &true)?,
            Self::View => map.serialize_entry("view", &true)?,
            Self::Host(pool) => map.serialize_entry("host_pool", pool)?,
            Self::Project { project_id, scopes } => {
                map.serialize_entry("project_id", project_id)?;
                map.serialize_entry("scopes", scopes)?;
            }
        }
        map.end()
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct NewKeyAnswer {
    pub key_id: KeyId,
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub scopes: Vec<Scope>,
    #[serde(default)]
    pub view: bool,
    pub host_pool: Option<PoolId>,
    pub created_at: UtcTime,
    pub revoked_at: Option<UtcTime>,
    #[serde(serialize_with = "crate::types::wire_secret")]
    pub key: SecretString,
}

redacted_display!(SceneAnswer, CommandAnswer, PictureAnswer, NewKeyAnswer);
