use std::time::Duration;

mod admin;
mod api;
mod config;
mod doctor;
mod error;
mod files;
mod fleet;
mod jobs;
mod pools;
mod sessions;
mod spend;
mod target;
pub mod workflow;
pub use workflow::{
    PictureDelivery, SettleMode, StopOutcome, StopWarning, WaitOutcome, command_ended,
    session_ended,
};

pub use api::{BrenderApi, CallPolicy, Retry};
pub use brender_protocol::client::{Placed, Placement, fleet::FleetEventEnvelope};
pub use config::{ClientConfig, read_private_key};
pub use doctor::{
    Check, DoctorMode, DoctorReport, NamedCheck, ServerProtocolSupport,
    protocol_compatibility_hint, protocol_support,
};
pub use error::{ClientError, ConfigProblem, ErrorClass};
pub use files::Overwrite;
pub use fleet::FleetEventStream;
pub use target::{PlacementDefault, ResolvedTarget, SkipReason, SkippedEntry};

pub const BLANK_CYCLES_BLEND: &[u8] = include_bytes!("../assets/blank_cycles.blend");

pub const DEFAULT_DOWNLOAD_CONCURRENCY: usize = 4;
pub const DEADLINE: Duration = Duration::from_secs(120);
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_WAIT_SECONDS: u64 = brender_protocol::types::MAX_WAIT_SECONDS.cast_unsigned();
const KEEP_ALIVE: Duration = Duration::from_secs(300);
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(8);

type Result<T> = std::result::Result<T, ClientError>;
