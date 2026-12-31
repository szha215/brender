#![forbid(unsafe_code)]

pub mod metal_app;
pub mod orphan;
pub mod runner;
pub mod runner_files;
pub mod state;
mod subprocess;

use sha2::{Digest, Sha256};

pub const IDLE_POLL_SECONDS: f64 = 6.0;
pub const RECENT_IDLE_POLL_SECONDS: f64 = 1.5;
pub const RECENT_IDLE_WINDOW_SECONDS: f64 = 600.0;
pub const ACTIVE_POLL_SECONDS: f64 = 3.0;
pub const STOP_GRACE_SECONDS: f64 = 12.0;
pub const HARD_DEADLINE_GRACE_SECONDS: u64 = 60;

#[must_use]
pub fn metal_image_digest(blender_version: &str, worker_protocol: u32) -> String {
    let key = brender_protocol::metal_image_version_key(blender_version);
    let image = format!("metal\nblender={key}\nprotocol={worker_protocol}\n");
    format!("sha256:{}", brender_worker::hex(&Sha256::digest(image)))
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("host file or process error ({0})")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Api(#[from] brender_client::ClientError),
    #[error(transparent)]
    Worker(#[from] brender_worker::Error),
}

impl From<&'static str> for Error {
    fn from(reason: &'static str) -> Self {
        Self::Invalid(reason)
    }
}
