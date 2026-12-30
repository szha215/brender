#![forbid(unsafe_code)]

pub mod api;
mod batch;
pub mod blender_process;
pub mod macos_sandbox;
pub mod picture;
mod png;
mod session;
pub mod storage;
mod supervisor;
pub use supervisor::{run, run_with_signal};

use std::time::Duration;

use brender_protocol::{
    types::{Milliseconds, OperationId, Positive},
    wire::FailureReason,
};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("invalid worker configuration")]
    Config,
    #[error("worker identity unavailable")]
    Identity,
    #[error("invalid worker protocol message")]
    Protocol,
    #[error("API refused request ({0})")]
    Refused(u16),
    #[error("API unreachable")]
    Unreachable,
    #[error("stale generation or command sequence")]
    Stale,
    #[error("lease lost")]
    LeaseLost,
    #[error("lease expired")]
    LeaseExpired,
    #[error("frame closed")]
    Closed,
    #[error("object mismatch")]
    Mismatch,
    #[error("save temporarily unavailable")]
    RetrySave,
    #[error("worker authorization ended")]
    WorkerEnded,
    #[error("session ended")]
    Stopped,
    #[error("job ended")]
    JobEnded,
    #[error("storage refused signed URL")]
    Link,
    #[error("storage unreachable")]
    StorageUnavailable,
    #[error("storage transfer failed")]
    Storage,
    #[error("storage integrity check failed")]
    Integrity,
    #[error("invalid Blender output file")]
    Picture,
    #[error("local file or process operation failed")]
    Io,
    #[error("Blender crashed or broke the runner protocol")]
    Runner,
    #[error("Blender timed out")]
    Timeout,
    #[error("Blender code failed")]
    Code {
        output: brender_protocol::types::SecretString,
        traceback: brender_protocol::types::SecretString,
    },
    #[error("{0}")]
    Command(String),
    #[error("{}", format_scene(*reason, detail.as_deref()))]
    Scene {
        reason: FailureReason,
        detail: Option<String>,
    },
    #[error("worker time limit reached")]
    Limit,
}

impl Error {
    #[must_use]
    pub fn scene(reason: FailureReason, detail: Option<String>) -> Self {
        let detail = detail
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        Self::Scene { reason, detail }
    }
}

fn format_scene(reason: FailureReason, detail: Option<&str>) -> String {
    match detail.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => format!("scene failed ({reason:?}): {text}"),
        None => format!("scene failed ({reason:?})"),
    }
}

impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Self::Io
    }
}

impl From<&'static str> for Error {
    fn from(_: &'static str) -> Self {
        Self::Protocol
    }
}

fn operation() -> Result<OperationId> {
    OperationId::random().map_err(|_| Error::Io)
}

fn duration(value: Positive) -> Duration {
    Duration::from_secs(i64::from(value).unsigned_abs())
}

fn millis(time: Duration) -> Milliseconds {
    i64::try_from(time.as_millis().min(604_800_000))
        .ok()
        .and_then(|n| Milliseconds::try_from(n).ok())
        .unwrap_or_default()
}

#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn private_dir() -> Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    Ok(tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?)
}
