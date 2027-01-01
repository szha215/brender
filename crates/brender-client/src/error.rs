use std::{fmt, io};

use crate::SkippedEntry;
use brender_protocol::redact::{format_refusal, redact_text};
use brender_protocol::{types::PoolId, wire::ErrorAnswer};
use thiserror::Error;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum ConfigProblem {
    #[error("no configuration directory found")]
    MissingPath,
    #[error("could not read configuration file")]
    ReadConfig,
    #[error("invalid TOML or unknown configuration field")]
    InvalidToml,
    #[error("missing API URL")]
    MissingUrl,
    #[error("expected an API origin without path, query or fragment")]
    InvalidUrl,
    #[error("missing API key")]
    MissingKey,
    #[error("invalid API key")]
    InvalidApiKey,
    #[error("choose either api_key or api_key_file")]
    ConflictingKeySources,
    #[error("could not read API key file")]
    ReadKey,
    #[error("expected a regular private file, symlinks are forbidden")]
    NotRegular,
    #[error("private files require mode 0600")]
    KeyPermissions,
    #[error("targets require nonempty names and entries and cannot reference presets")]
    InvalidTarget,
    #[error("invalid project routing rule")]
    InvalidProject,
    #[error("duplicate project routing directory")]
    DuplicateProject,
    #[error("API URL override does not match the selected project origin")]
    OriginMismatch,
    #[error("configuration file with project rules must not be group- or world-writable")]
    InsecurePermissions,
    #[error("unable to configure TLS trust roots")]
    Tls,
}

pub(crate) fn with_webp_hint(error: ClientError, requested_webp: bool) -> ClientError {
    match error {
        ClientError::Refused(mut answer) if requested_webp && answer.code == "invalid_request" => {
            answer.message = redact_text(&answer.message);
            answer.message.push_str(
                "\nIf this service lacks WebP support, choose png or jpg or run 'brender doctor'.",
            );
            ClientError::Refused(answer)
        }
        other => other,
    }
}

pub(crate) fn pool_names(ids: &[PoolId]) -> String {
    ids.iter().map(AsRef::as_ref).collect::<Vec<_>>().join(", ")
}

fn presets(names: &[String]) -> String {
    if names.is_empty() {
        return "none".into();
    }
    names
        .iter()
        .map(|name| redact_text(name))
        .collect::<Vec<_>>()
        .join(", ")
}

fn skipped_entries(skipped: &[SkippedEntry]) -> String {
    skipped
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Error)]
pub enum ClientError {
    #[error("{}", format_refusal(.0))]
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
    #[error("invalid client configuration ({0})")]
    InvalidConfig(#[from] ConfigProblem),
    #[error("invalid request")]
    InvalidRequest,
    #[error(
        "ambiguous target '{}', matching pools {}",
        redact_text(.selector),
        pool_names(.candidates)
    )]
    AmbiguousTarget {
        selector: String,
        candidates: Vec<PoolId>,
    },
    #[error(
        "unknown target '{}'. Configured presets include {}",
        redact_text(.selector),
        presets(.available_presets)
    )]
    UnknownTarget {
        selector: String,
        available_presets: Vec<String>,
    },
    #[error(
        "no usable pool for '{}' ({})",
        redact_text(.selector),
        skipped_entries(.skipped)
    )]
    NoUsablePool {
        selector: String,
        skipped: Vec<SkippedEntry>,
    },
    #[error("file identity, size or checksum mismatch")]
    IntegrityMismatch,
    #[error("destination exists")]
    DestinationExists,
    #[error("file operation failed ({0})")]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorClass {
    Failed,
    TransientUnavailable,
    AuthOrConfig,
    OutcomeUnknown,
}

impl ClientError {
    #[must_use]
    pub fn class(&self) -> ErrorClass {
        match self {
            Self::OutcomeUnknown => ErrorClass::OutcomeUnknown,
            Self::Unauthorized
            | Self::Forbidden
            | Self::InvalidConfig(_)
            | Self::InsecureUrl
            | Self::UnknownTarget { .. }
            | Self::AmbiguousTarget { .. } => ErrorClass::AuthOrConfig,
            Self::Unavailable | Self::Http | Self::DeadlineExceeded | Self::NoUsablePool { .. } => {
                ErrorClass::TransientUnavailable
            }
            Self::Refused(_)
            | Self::NotFound
            | Self::TooLarge
            | Self::InvalidRequest
            | Self::IntegrityMismatch
            | Self::DestinationExists
            | Self::Io(_)
            | Self::Json => ErrorClass::Failed,
        }
    }

    #[must_use]
    pub fn is_outcome_unknown(&self) -> bool {
        self.class() == ErrorClass::OutcomeUnknown
    }
}

#[cfg(test)]
mod tests {
    use super::{ClientError as E, ConfigProblem, ErrorClass};
    use std::io::ErrorKind;

    #[test]
    fn error_classes_distinguish_refusal_outage_configuration_and_uncertain_writes()
    -> Result<(), serde_json::Error> {
        let refusal = serde_json::from_str(r#"{"code":"limit","message":"insufficient time"}"#)?;
        for (expected, errors) in [
            (
                ErrorClass::Failed,
                vec![
                    E::Refused(refusal),
                    E::NotFound,
                    E::TooLarge,
                    E::InvalidRequest,
                    E::IntegrityMismatch,
                    E::DestinationExists,
                    E::Io(ErrorKind::PermissionDenied),
                    E::Json,
                ],
            ),
            (
                ErrorClass::TransientUnavailable,
                vec![
                    E::Unavailable,
                    E::Http,
                    E::DeadlineExceeded,
                    E::NoUsablePool {
                        selector: "local".into(),
                        skipped: vec![],
                    },
                ],
            ),
            (
                ErrorClass::AuthOrConfig,
                vec![
                    E::Unauthorized,
                    E::Forbidden,
                    E::InvalidConfig(ConfigProblem::MissingKey),
                    E::InsecureUrl,
                    E::UnknownTarget {
                        selector: "missing".into(),
                        available_presets: vec![],
                    },
                    E::AmbiguousTarget {
                        selector: "l4".into(),
                        candidates: vec![],
                    },
                ],
            ),
            (ErrorClass::OutcomeUnknown, vec![E::OutcomeUnknown]),
        ] {
            for error in errors {
                assert_eq!(error.class(), expected, "{error}");
            }
        }
        Ok(())
    }
}
