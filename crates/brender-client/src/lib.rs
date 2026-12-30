use std::time::Duration;

mod api;
mod config;
mod doctor;
mod error;
mod files;
mod jobs;
mod pools;
mod sessions;
mod target;

pub use api::BrenderApi;
pub use config::ClientConfig;
pub use doctor::{Check, DoctorMode, DoctorReport};
pub use error::ClientError;
pub use target::Placement;

pub const DEFAULT_DOWNLOAD_CONCURRENCY: usize = 4;
pub const DEADLINE: Duration = Duration::from_secs(120);
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_WAIT_SECONDS: u64 = 25;
const KEEP_ALIVE: Duration = Duration::from_secs(300);
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(8);

type Result<T> = std::result::Result<T, ClientError>;
