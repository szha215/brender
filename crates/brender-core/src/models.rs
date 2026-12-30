pub use brender_protocol::{
    client::{
        CommandState, JobState, PoolStatus, Provider, SceneState, SessionState, WaitingReason,
    },
    types::{FrameNumber, Milliseconds, NanoUsd, SecretString, UtcTime},
    wire::{
        CommandKind, FailureReason, FrameParts, JobFailure, Phases, PreviewSettings,
        RenderSettings, WorkerReport,
    },
    worker::EndReason,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
pub type Seconds = u64;
pub type ProviderTimes = BTreeMap<String, UtcTime>;
macro_rules! stored_credential {
    ($name:ident) => {
        #[derive(Clone, Eq)]
        pub struct $name(String);
        impl $name {
            #[must_use]
            pub fn new(value: String) -> Self {
                Self(value)
            }
            #[must_use]
            pub fn expose(&self) -> &str {
                &self.0
            }
        }
        impl From<SecretString> for $name {
            fn from(secret: SecretString) -> Self {
                Self(secret.expose().clone())
            }
        }
        impl PartialEq for $name {
            fn eq(&self, other: &Self) -> bool {
                crate::tokens::same_hash(&self.0, &other.0)
            }
        }
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("[redacted]")
            }
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("[redacted]")
            }
        }
        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                self.0.serialize(s)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let value = String::deserialize(d)
                    .map_err(|_| serde::de::Error::custom("invalid stored credential"))?;
                if value.is_empty() || value.eq_ignore_ascii_case("[redacted]") {
                    return Err(serde::de::Error::custom("invalid stored credential"));
                }
                Ok(Self(value))
            }
        }
    };
}
stored_credential!(StoredHash);
stored_credential!(StoredSecret);
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChunkState {
    Pending,
    Leased,
    Done,
    Failed,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FrameState {
    Missing,
    Done,
    Failed,
    Skipped,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkerKind {
    Render,
    Session,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    Launching,
    Starting,
    Active,
    Ended,
    Lost,
    Abandoned,
    Settled,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MoneyState {
    Reserved,
    Settled,
    Unconfirmed,
    NeverStarted,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    NotFound,
    WrongState,
    Mismatch,
    TooEarly,
    SceneMissing,
    TooMuchOpenWork,
    PoolDisabled,
    NoImage,
    TurnLost,
    Paused,
    PoolFull,
    SessionShareFull,
    ProviderProblem,
    DailyLimit,
    MonthlyLimit,
    LimitTooSmall,
    TokenInvalid,
    WorkerEnded,
    JobEnded,
    SessionEnded,
    LeaseExpired,
    LeaseLost,
    FrameNotInChunk,
    FrameClosed,
    ObjectMismatch,
    OldGeneration,
    TooManyPending,
    NoFreeSlot,
    SlotNotHeld,
    HostOffline,
    HostPaused,
    HostConflict,
    ProtocolNotServed,
    Overflow,
    InvalidSettings,
    IncompleteSnapshot,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredObject {
    pub key: String,
    pub size: u64,
    pub md5: String,
    pub generation: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub project_id: String,
    pub sha256: String,
    pub size: u64,
    pub md5: String,
    pub state: SceneState,
    pub upload_key: String,
    pub object: Option<StoredObject>,
    pub created_at: UtcTime,
    #[serde(default)]
    pub open_uses: u64,
    pub cleanup_at: Option<UtcTime>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinnedImage {
    pub slot: u8,
    pub digest: String,
    pub worker_protocol: u64,
    pub blender_version: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobSpec {
    pub job_id: String,
    pub project_id: String,
    pub key_id: String,
    pub label: Option<String>,
    pub request_hash: String,
    pub scene_sha256: String,
    pub frames: Vec<FrameNumber>,
    pub chunk_frames: usize,
    pub render: RenderSettings,
    #[serde(default)]
    pub allow_scripts: bool,
    pub frame_timeout_seconds: Seconds,
    pub pool_id: String,
    #[serde(default)]
    pub pool_reason: String,
    pub image: PinnedImage,
    pub api_url: String,
    #[serde(default)]
    pub test: bool,
    pub retry_of: Option<String>,
    pub created_at: UtcTime,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default, Copy)]
pub struct JobTiming {
    #[serde(default)]
    pub frames_timed: u64,
    #[serde(default)]
    pub render_ms: u64,
    #[serde(default)]
    pub startup_ms: u64,
    #[serde(default)]
    pub unfinished_frame_ms: u64,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LeasedChunk {
    pub index: u64,
    pub worker_id: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub job_id: String,
    pub project_id: String,
    pub pool_id: String,
    pub image_slot: u8,
    pub scene_sha256: String,
    pub label: Option<String>,
    pub state: JobState,
    pub waiting: Option<WaitingReason>,
    pub created_at: UtcTime,
    #[serde(default)]
    pub pending_chunks: Vec<u64>,
    #[serde(default)]
    pub leased_chunks: Vec<LeasedChunk>,
    pub frames_total: u64,
    #[serde(default)]
    pub frames_done: u64,
    #[serde(default)]
    pub frames_failed: u64,
    #[serde(default)]
    pub frames_skipped: u64,
    #[serde(default)]
    pub timing: JobTiming,
    #[serde(default)]
    pub workers_without_frame: u64,
    pub failed_frame: Option<JobFailure>,
    pub outcome: Option<JobState>,
    pub failure: Option<JobFailure>,
    pub manifest: Option<StoredObject>,
    pub ended_at: Option<UtcTime>,
    pub cleanup_at: Option<UtcTime>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameResult {
    pub attempt_id: String,
    pub worker_id: String,
    pub object: StoredObject,
    pub render_ms: Milliseconds,
    pub parts: Option<FrameParts>,
    pub committed_at: UtcTime,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub number: FrameNumber,
    pub state: FrameState,
    pub charged: u64,
    pub failure_ids: Vec<String>,
    pub last_error: String,
    pub result: Option<FrameResult>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lease {
    pub worker_id: String,
    pub claim_id: String,
    pub expires_at: UtcTime,
    pub order: Vec<FrameNumber>,
    pub current_frame: Option<FrameNumber>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Chunk {
    pub job_id: String,
    pub index: u64,
    pub state: ChunkState,
    pub epoch: u64,
    pub frames: Vec<Frame>,
    pub lease: Option<Lease>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy)]
#[serde(deny_unknown_fields)]
pub struct UnitPrices {
    pub gpu_nano_usd_per_second: NanoUsd,
    pub cpu_nano_usd_per_second: NanoUsd,
    pub memory_nano_usd_per_second: NanoUsd,
    #[serde(default = "minimum_billed_ms")]
    pub minimum_billed_ms: u64,
    #[serde(default = "billed_step_ms")]
    pub billed_step_ms: u64,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PriceTable {
    pub version: u64,
    pub pools: BTreeMap<String, UnitPrices>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default, Copy)]
pub struct Cost {
    pub gpu_nano_usd: i64,
    pub cpu_nano_usd: i64,
    pub memory_nano_usd: i64,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Worker {
    pub work: Work,
    pub worker_id: String,
    pub project_id: String,
    pub pool_id: String,
    pub image_slot: u8,
    pub state: WorkerState,
    pub start_token_hash: StoredHash,
    pub worker_token_hash: Option<StoredHash>,
    pub launched_at: UtcTime,
    pub not_found_at: Option<UtcTime>,
    pub start_deadline_at: UtcTime,
    pub latest_end_at: UtcTime,
    pub time_limit_seconds: Seconds,
    pub execution_id: Option<String>,
    pub registered_at: Option<UtcTime>,
    pub last_seen_at: Option<UtcTime>,
    pub chunk_index: Option<u64>,
    #[serde(default)]
    pub yield_asked: bool,
    #[serde(default)]
    pub phases: Phases,
    #[serde(default)]
    pub frames_done: u64,
    #[serde(default)]
    pub frames_lost: u64,
    pub end_reason: Option<EndReason>,
    pub ended_at: Option<UtcTime>,
    #[serde(default)]
    pub corrections: u64,
    pub expected_at: Option<UtcTime>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub work: Work,
    pub worker_id: String,
    pub project_id: String,
    pub label: Option<String>,
    pub key_id: String,
    pub pool_id: String,
    pub gpu: String,
    pub cpu: u64,
    pub memory_gib: u64,
    pub region: String,
    pub image_digest: String,
    pub execution_id: Option<String>,
    pub launched_at: UtcTime,
    pub process_started_at: Option<UtcTime>,
    pub day: String,
    pub month: String,
    pub started_at: Option<UtcTime>,
    pub ended_at: Option<UtcTime>,
    pub provider_times: ProviderTimes,
    pub phases: Phases,
    pub frames_done: u64,
    pub frames_lost: u64,
    pub end_reason: Option<EndReason>,
    pub money: MoneyState,
    pub reserved: Cost,
    pub price_version: u64,
    pub prices: UnitPrices,
    pub cost: Option<Cost>,
    pub settled_at: Option<UtcTime>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Correction {
    pub work: Work,
    pub worker_id: String,
    pub number: u64,
    pub project_id: String,
    pub day: String,
    pub month: String,
    pub made_at: UtcTime,
    pub started_at: Option<UtcTime>,
    pub ended_at: Option<UtcTime>,
    #[serde(default)]
    pub provider_times: ProviderTimes,
    pub change: Cost,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct PeriodTotals {
    pub period: String,
    pub reserved_nano_usd: NanoUsd,
    pub settled_nano_usd: NanoUsd,
}
impl PeriodTotals {
    #[must_use]
    pub fn new(period: String) -> Self {
        Self {
            period,
            reserved_nano_usd: NanoUsd::default(),
            settled_nano_usd: NanoUsd::default(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BillPart {
    Gpu,
    Cpu,
    Memory,
    Other,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BillLine {
    pub day: String,
    pub item: String,
    pub part: BillPart,
    pub pool_id: Option<String>,
    #[serde(default)]
    pub project_wide: bool,
    pub currency: String,
    pub per_usd: Option<String>,
    pub list_amount: String,
    pub cost_amount: String,
    pub credit_amount: String,
    #[serde(default)]
    pub rows: u64,
    pub read_at: Option<UtcTime>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ended {
    pub started_at: UtcTime,
    pub ended_at: UtcTime,
    #[serde(default)]
    pub provider_times: ProviderTimes,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default, Copy)]
pub struct Controls {
    pub daily_limit_nano_usd: NanoUsd,
    pub monthly_limit_nano_usd: NanoUsd,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub stop_workers: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct TickTurn {
    pub tick_id: Option<String>,
    pub expires_at: Option<UtcTime>,
    #[serde(default)]
    pub round: u64,
    #[serde(default)]
    pub run_again: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct ImageSlot {
    pub number: u8,
    pub image: Option<PinnedImage>,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub pins: u64,
    pub held_by: Option<String>,
    pub held_until: Option<UtcTime>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenWorker {
    pub worker_id: String,
    pub kind: WorkerKind,
    pub project_id: String,
    pub image_slot: u8,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AbandonedLaunch {
    pub worker_id: String,
    pub image_slot: u8,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KeptSlot {
    pub waiter: Waiter,
    pub worker_id: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Pool {
    pub enabled: Option<bool>,
    pub pool_id: String,
    pub open_workers: Vec<OpenWorker>,
    pub abandoned: Vec<AbandonedLaunch>,
    pub kept_slots: Vec<KeptSlot>,
    pub to_confirm: Vec<String>,
    pub image_slots: Vec<ImageSlot>,
    pub default_slot: Option<u8>,
    pub previous_slot: Option<u8>,
    pub last_kind: Option<WorkerKind>,
    pub last_served: BTreeMap<String, UtcTime>,
    pub launch_failures: u64,
    pub backoff_until: Option<UtcTime>,
    pub problem: String,
    pub shutting_down_vcpus: u64,
    pub extra_active_vcpus: u64,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Save {
    pub scene_sha256: String,
    pub save_id: Option<String>,
    pub saved_at: UtcTime,
    pub last_sequence: u64,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub session_id: String,
    pub project_id: String,
    pub key_id: String,
    pub label: Option<String>,
    pub request_hash: String,
    pub scene_sha256: String,
    pub allow_scripts: bool,
    pub minutes: u64,
    pub pool_id: String,
    pub pool_reason: String,
    pub image: PinnedImage,
    pub api_url: String,
    pub state: SessionState,
    pub created_at: UtcTime,
    pub worker_id: Option<String>,
    pub limit_at: Option<UtcTime>,
    pub generation: u64,
    pub last_sequence: u64,
    pub last_started: u64,
    pub idle_since: Option<UtcTime>,
    pub pending: Vec<String>,
    pub running: Option<String>,
    pub last_save: Option<Save>,
    pub stop_asked: bool,
    pub end_reason: Option<EndReason>,
    pub message: String,
    pub failure: Option<JobFailure>,
    pub possible_minutes: Option<u64>,
    pub ended_at: Option<UtcTime>,
    pub cleanup_at: Option<UtcTime>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Picture {
    pub name: String,
    pub object: StoredObject,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct CommandResult {
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub pictures: Vec<Picture>,
    pub scene_sha256: Option<String>,
    #[serde(default)]
    pub run_ms: Milliseconds,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Command {
    pub session_id: String,
    pub command_id: String,
    pub request_hash: String,
    pub sequence: u64,
    pub generation: u64,
    pub kind: CommandKind,
    #[serde(default)]
    pub code: String,
    pub preview: Option<PreviewSettings>,
    pub timeout_seconds: Seconds,
    pub state: CommandState,
    pub submitted_at: UtcTime,
    pub started_at: Option<UtcTime>,
    pub ended_at: Option<UtcTime>,
    pub result: Option<CommandResult>,
    #[serde(default)]
    pub texts_deleted: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Render,
    Session,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub project_id: String,
    pub name: String,
    pub created_at: UtcTime,
    #[serde(default)]
    pub pool_order: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApiKey {
    pub role: KeyRole,
    pub key_id: String,
    pub secret_hash: StoredHash,
    pub created_at: UtcTime,
    pub revoked_at: Option<UtcTime>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostOrderState {
    Pending,
    Running,
    Ended,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostOrder {
    pub execution_id: String,
    pub worker_id: String,
    pub pool_id: String,
    pub image_slot: u8,
    pub image_digest: String,
    pub timeout_seconds: Seconds,
    pub api_url: String,
    pub state: HostOrderState,
    pub created_at: UtcTime,
    pub pickup_expires_at: Option<UtcTime>,
    pub expires_at: UtcTime,
    pub taken_at: Option<UtcTime>,
    pub taken_by_session: Option<String>,
    pub started_at: Option<UtcTime>,
    pub ended_at: Option<UtcTime>,
    #[serde(default)]
    pub cancel_requested: bool,
    pub start_token: Option<StoredSecret>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostOrderSummary {
    pub execution_id: String,
    pub worker_id: String,
    pub pool_id: String,
    pub created_at: UtcTime,
    pub started_at: Option<UtcTime>,
    pub ended_at: UtcTime,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct HostState {
    pub pool_id: String,
    #[serde(default)]
    pub key_hashes: BTreeMap<String, StoredHash>,
    pub session_id: Option<String>,
    pub seen_at: Option<UtcTime>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub missed_pickup: bool,
    pub blender_version: Option<String>,
    pub worker_protocol: Option<u64>,
    pub order: Option<HostOrder>,
    #[serde(default)]
    pub recent: Vec<HostOrderSummary>,
    #[serde(default)]
    pub dead_sessions: Vec<String>,
}

fn minimum_billed_ms() -> u64 {
    60000
}
fn billed_step_ms() -> u64 {
    100
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BillDay {
    pub day: String,
    pub lines: Vec<BillLine>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Work {
    Job(String),
    Session(String),
}
impl Work {
    #[must_use]
    pub fn kind(&self) -> WorkerKind {
        match self {
            Self::Job(_) => WorkerKind::Render,
            Self::Session(_) => WorkerKind::Session,
        }
    }
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Job(id) | Self::Session(id) => id,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Waiter {
    Project(String),
    Session(String),
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum KeyRole {
    Admin,
    View,
    Host(String),
    Project {
        project_id: String,
        scopes: Vec<Scope>,
    },
}
#[derive(Clone, Debug, PartialEq)]
pub enum EndEvidence {
    Ended(Ended),
    EndedWithoutStart,
    NotThere {
        looked_at: UtcTime,
        may_be_forgotten: bool,
    },
    CouldNotLook {
        reason: String,
        saw_a_machine: bool,
    },
}
macro_rules! records {
    ($($name:ident),+) => {
        #[derive(Clone, Debug, PartialEq)]
        pub enum Record {
            $($name($name)),+
        }
        $(
            impl From<$name> for Record {
                fn from(record: $name) -> Self {
                    Self::$name(record)
                }
            }
        )+
    };
}

records!(
    Project,
    ApiKey,
    Controls,
    PeriodTotals,
    Pool,
    Scene,
    Job,
    JobSpec,
    Chunk,
    Session,
    Command,
    Worker,
    LedgerEntry,
    Correction,
    BillDay,
    HostState,
    TickTurn
);

#[derive(Clone, Debug, PartialEq)]
pub struct RefusalDetail {
    pub reason: Refusal,
    pub message: String,
    pub possible_seconds: Option<Seconds>,
    pub needed_nano_usd: Option<NanoUsd>,
}
impl From<Refusal> for RefusalDetail {
    fn from(reason: Refusal) -> Self {
        Self {
            reason,
            message: format!("{reason:?}"),
            possible_seconds: None,
            needed_nano_usd: None,
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome<T> {
    Done { value: T, repeated: bool },
    Refused(RefusalDetail),
}
#[derive(Clone, Debug, PartialEq)]
#[must_use]
pub struct Decision<T> {
    pub outcome: Outcome<T>,
    pub writes: Vec<Record>,
}
pub(crate) fn done<T>(value: T, writes: Vec<Record>) -> Decision<T> {
    Decision {
        outcome: Outcome::Done {
            value,
            repeated: false,
        },
        writes,
    }
}
pub(crate) fn write<T: Clone + Into<Record>>(value: T) -> Decision<T> {
    done(value.clone(), vec![value.into()])
}
pub(crate) fn repeated<T>(value: T) -> Decision<T> {
    Decision {
        outcome: Outcome::Done {
            value,
            repeated: true,
        },
        writes: vec![],
    }
}
pub(crate) fn refused<T>(reason: impl Into<RefusalDetail>) -> Decision<T> {
    Decision {
        outcome: Outcome::Refused(reason.into()),
        writes: vec![],
    }
}
pub type Checked<T> = Result<T, Refusal>;
pub(crate) fn after(now: UtcTime, seconds: Seconds) -> Checked<UtcTime> {
    now.checked_add(std::time::Duration::from_secs(seconds))
        .map_err(|_| Refusal::Overflow)
}
pub(crate) fn days(now: UtcTime, count: u64) -> Checked<UtcTime> {
    after(now, count.checked_mul(86400).ok_or(Refusal::Overflow)?)
}
pub(crate) fn count(len: usize) -> Checked<u64> {
    u64::try_from(len).map_err(|_| Refusal::Overflow)
}
pub(crate) fn add(a: u64, b: u64) -> Checked<u64> {
    a.checked_add(b).ok_or(Refusal::Overflow)
}
pub(crate) fn nano(value: i64) -> Checked<NanoUsd> {
    NanoUsd::try_from(value).map_err(|_| Refusal::Overflow)
}
impl Worker {
    #[must_use]
    pub fn at_work(&self) -> bool {
        matches!(
            self.state,
            WorkerState::Launching | WorkerState::Starting | WorkerState::Active
        )
    }
}
impl Job {
    #[must_use]
    pub fn runnable(&self) -> bool {
        matches!(self.state, JobState::Queued | JobState::Running)
    }
}
impl Session {
    #[must_use]
    pub fn open(&self) -> bool {
        matches!(self.state, SessionState::Ready | SessionState::Busy)
    }
    #[must_use]
    pub fn ended(&self) -> bool {
        matches!(
            self.state,
            SessionState::Ended | SessionState::Lost | SessionState::Refused
        )
    }
}
impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Refusal {}
impl std::fmt::Display for RefusalDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for RefusalDetail {}
