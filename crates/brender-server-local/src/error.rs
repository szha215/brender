use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use brender_core::models::{Outcome, Refusal, RefusalDetail};
use brender_protocol::{redact::redact_text, wire::HttpError};
use serde::Serialize;

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub possible_seconds: Option<u64>,
    pub needed_nano_usd: Option<i64>,
    pub work: Option<u64>,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    possible_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    needed_nano_usd: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    work: Option<u64>,
}

impl ApiError {
    #[must_use]
    pub fn http(code: HttpError, message: impl Into<String>) -> Self {
        let status = match code {
            HttpError::InvalidRequest => StatusCode::BAD_REQUEST,
            HttpError::Unauthorized => StatusCode::UNAUTHORIZED,
            HttpError::Forbidden => StatusCode::FORBIDDEN,
            HttpError::ProtocolNotServed => StatusCode::NOT_FOUND,
            HttpError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            HttpError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            HttpError::WouldEndWork => StatusCode::CONFLICT,
        };
        Self {
            status,
            code: http_code(code),
            message: redact_text(&message.into()),
            possible_seconds: None,
            needed_nano_usd: None,
            work: None,
        }
    }

    #[must_use]
    pub fn refusal(code: Refusal, message: impl Into<String>) -> Self {
        let status = match code {
            Refusal::TokenInvalid => StatusCode::UNAUTHORIZED,
            Refusal::NotFound | Refusal::ProtocolNotServed => StatusCode::NOT_FOUND,
            _ => StatusCode::CONFLICT,
        };
        Self {
            status,
            code: refusal_code(code),
            message: redact_text(&message.into()),
            possible_seconds: None,
            needed_nano_usd: None,
            work: None,
        }
    }

    #[must_use]
    pub fn from_detail(detail: RefusalDetail) -> Self {
        let mut err = Self::refusal(detail.reason, detail.message);
        err.possible_seconds = detail.possible_seconds;
        err.needed_nano_usd = detail.needed_nano_usd.map(i64::from);
        err
    }

    #[must_use]
    pub fn not_found(kind: &str) -> Self {
        Self::refusal(Refusal::NotFound, format!("there is no such {kind}"))
    }

    #[must_use]
    pub fn unauthorized() -> Self {
        Self::http(HttpError::Unauthorized, "this key is not valid")
    }

    #[must_use]
    pub fn forbidden() -> Self {
        Self::http(HttpError::Forbidden, "this key may not do that")
    }

    #[must_use]
    pub fn token_invalid() -> Self {
        Self::refusal(Refusal::TokenInvalid, "this token is not valid")
    }

    #[must_use]
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::http(HttpError::InvalidRequest, message)
    }

    #[must_use]
    pub fn too_large(message: impl Into<String>) -> Self {
        Self::http(HttpError::TooLarge, message)
    }

    #[must_use]
    pub fn unavailable() -> Self {
        Self::http(
            HttpError::Unavailable,
            "no clear answer, send the request again",
        )
    }

    #[must_use]
    pub fn with_work(mut self, work: u64) -> Self {
        self.work = Some(work);
        self
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorBody {
            code: self.code,
            message: &self.message,
            possible_seconds: self.possible_seconds,
            needed_nano_usd: self.needed_nano_usd,
            work: self.work,
        };
        (self.status, Json(body)).into_response()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("{}", .0.message)]
    Api(ApiError),
    #[error("state store unavailable: {0}")]
    StoreUnavailable(String),
    #[error("blob store unavailable: {0}")]
    BlobsUnavailable(String),
    #[error("invalid pagination cursor")]
    BadPage,
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl From<ApiError> for ServerError {
    fn from(value: ApiError) -> Self {
        Self::Api(value)
    }
}

impl From<Refusal> for ServerError {
    fn from(value: Refusal) -> Self {
        Self::Api(ApiError::from_detail(value.into()))
    }
}

impl From<RefusalDetail> for ServerError {
    fn from(value: RefusalDetail) -> Self {
        Self::Api(ApiError::from_detail(value))
    }
}

impl IntoResponse for ServerError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(err) => err.into_response(),
            Self::BadPage => {
                ApiError::invalid_request("page: not a page of this list").into_response()
            }
            Self::StoreUnavailable(_)
            | Self::BlobsUnavailable(_)
            | Self::Config(_)
            | Self::Io(_) => ApiError::unavailable().into_response(),
        }
    }
}

pub type ServerResult<T> = Result<T, ServerError>;

pub fn fill_random(buf: &mut [u8]) -> ServerResult<()> {
    getrandom::fill(buf)
        .map_err(|_| ServerError::StoreUnavailable("random generator failed".into()))
}

pub fn value_of<T>(outcome: Outcome<T>) -> ServerResult<T> {
    match outcome {
        Outcome::Done { value, .. } => Ok(value),
        Outcome::Refused(detail) => Err(ServerError::Api(ApiError::from_detail(detail))),
    }
}

fn http_code(code: HttpError) -> &'static str {
    match code {
        HttpError::InvalidRequest => "invalid_request",
        HttpError::Unauthorized => "unauthorized",
        HttpError::Forbidden => "forbidden",
        HttpError::TooLarge => "too_large",
        HttpError::WouldEndWork => "would_end_work",
        HttpError::ProtocolNotServed => "protocol_not_served",
        HttpError::Unavailable => "unavailable",
    }
}

fn refusal_code(code: Refusal) -> &'static str {
    match code {
        Refusal::NotFound => "not_found",
        Refusal::WrongState => "wrong_state",
        Refusal::Mismatch => "mismatch",
        Refusal::TooEarly => "too_early",
        Refusal::SceneMissing => "scene_missing",
        Refusal::TooMuchOpenWork => "too_much_open_work",
        Refusal::PoolDisabled => "pool_disabled",
        Refusal::NoImage => "no_image",
        Refusal::TurnLost => "turn_lost",
        Refusal::Paused => "paused",
        Refusal::PoolFull => "pool_full",
        Refusal::SessionShareFull => "session_share_full",
        Refusal::ProviderProblem => "provider_problem",
        Refusal::DailyLimit => "daily_limit",
        Refusal::MonthlyLimit => "monthly_limit",
        Refusal::LimitTooSmall => "limit_too_small",
        Refusal::TokenInvalid => "token_invalid",
        Refusal::WorkerEnded => "worker_ended",
        Refusal::JobEnded => "job_ended",
        Refusal::SessionEnded => "session_ended",
        Refusal::LeaseExpired => "lease_expired",
        Refusal::LeaseLost => "lease_lost",
        Refusal::FrameNotInChunk => "frame_not_in_chunk",
        Refusal::FrameClosed => "frame_closed",
        Refusal::ObjectMismatch => "object_mismatch",
        Refusal::OldGeneration => "old_generation",
        Refusal::TooManyPending => "too_many_pending",
        Refusal::NoFreeSlot => "no_free_slot",
        Refusal::SlotNotHeld => "slot_not_held",
        Refusal::HostOffline => "host_offline",
        Refusal::HostPaused => "host_paused",
        Refusal::HostConflict => "host_conflict",
        Refusal::ProtocolNotServed => "protocol_not_served",
        Refusal::Overflow => "overflow",
        Refusal::InvalidSettings => "invalid_settings",
        Refusal::IncompleteSnapshot => "incomplete_snapshot",
    }
}
