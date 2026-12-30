use std::{fmt, io};

use brender_protocol::{types::PoolId, wire::ErrorAnswer};
use thiserror::Error;

#[derive(Error)]
pub enum ClientError {
    #[error("request refused by the service")]
    Refused(ErrorAnswer),
    #[error("API key rejected")]
    Unauthorized,
    #[error("permission denied")]
    Forbidden,
    #[error("resource not found")]
    NotFound,
    #[error("transfer exceeds size limit")]
    TooLarge,
    #[error("service unavailable")]
    Unavailable,
    #[error("an earlier attempt may have succeeded")]
    OutcomeUnknown,
    #[error("HTTPS required outside loopback")]
    InsecureUrl,
    #[error("invalid client configuration")]
    InvalidConfig,
    #[error("invalid request")]
    InvalidRequest,
    #[error("ambiguous target, matching pools {candidates:?}")]
    AmbiguousTarget {
        selector: String,
        candidates: Vec<PoolId>,
    },
    #[error("unknown placement target")]
    UnknownTarget(String),
    #[error("file identity, size or checksum mismatch")]
    IntegrityMismatch,
    #[error("destination exists")]
    DestinationExists,
    #[error("file operation failed ({0:?})")]
    Io(io::ErrorKind),
    #[error("HTTP transfer failed")]
    Http,
    #[error("invalid protocol message")]
    Json,
    #[error("deadline exceeded")]
    DeadlineExceeded,
}

impl fmt::Debug for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl From<io::Error> for ClientError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

impl From<reqwest::Error> for ClientError {
    fn from(_: reqwest::Error) -> Self {
        Self::Http
    }
}
