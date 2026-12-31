use std::time::Duration;

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::Uri,
    response::IntoResponse,
    routing::{get, post, put},
};
use brender_core::models::{PinnedImage as CorePinnedImage, Save as CoreSave, StoredObject};
use brender_protocol::{
    client::{PinnedImage, Save},
    types::{Count, Positive, SlotNumber},
    wire::{Download, HttpError},
};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::{
    error::{ApiError, ServerResult},
    localfs::{hex_lower, secret_url},
    services::Services,
};

pub mod admin;
pub mod blobs;
pub mod health;
pub mod host;
pub mod internal;
pub mod jobs;
pub mod scenes;
pub mod session_worker;
pub mod sessions;
pub mod spend;
pub mod worker;

pub fn build_router(services: Services) -> Router {
    let mut router = Router::new()
        .merge(client_routes())
        .merge(admin_routes())
        .merge(host_and_worker_routes())
        .route("/internal/tick", post(internal::run_tick))
        .route("/internal/bill", post(internal::read_the_bill));
    if !services.blobs.is_gcs() {
        router = router.route("/blobs/{*key}", put(blobs::upload).get(blobs::download));
    }
    router
        .fallback(fallback)
        .layer(axum::middleware::from_fn(
            crate::compression::zstd_json_middleware,
        ))
        .with_state(services)
}

fn client_routes() -> Router<Services> {
    Router::new()
        .route("/v1/health", get(health::read_health))
        .route("/v1/pools", get(health::list_pools))
        .route("/v1/fleet", get(health::read_fleet))
        .route("/v1/fleet/events", get(health::fleet_events))
        .route("/v1/scenes", post(scenes::announce_scene))
        .route("/v1/scenes/chunks/plan", post(scenes::plan_scene_chunks))
        .route(
            "/v1/scenes/chunks/commit",
            post(scenes::commit_scene_chunks),
        )
        .route(
            "/v1/scenes/chunks/{chunk_sha256}",
            put(scenes::upload_scene_chunk),
        )
        .route("/v1/scenes/{sha256}/confirm", post(scenes::confirm_scene))
        .route("/v1/scenes/{sha256}", get(scenes::read_scene))
        .route("/v1/jobs", post(jobs::submit).get(jobs::list_jobs))
        .route("/v1/jobs/{job_id}/retry", post(jobs::retry))
        .route("/v1/jobs/{job_id}", get(jobs::watch_job))
        .route("/v1/jobs/{job_id}/cancel", post(jobs::cancel))
        .route("/v1/jobs/{job_id}/frames", get(jobs::list_frames))
        .route("/v1/jobs/{job_id}/manifest", get(jobs::read_manifest))
        .route(
            "/v1/sessions",
            post(sessions::open_session).get(sessions::list_sessions),
        )
        .route("/v1/sessions/{session_id}", get(sessions::watch_session))
        .route("/v1/sessions/{session_id}/stop", post(sessions::stop))
        .route(
            "/v1/sessions/{session_id}/commands",
            post(sessions::submit_command).get(sessions::list_commands),
        )
        .route(
            "/v1/sessions/{session_id}/commands/{command_id}",
            get(sessions::watch_command),
        )
        .route("/v1/spend", get(spend::read_spend))
        .route("/v1/spend/lines", get(spend::read_lines))
        .route("/v1/spend/actual", get(spend::read_actual))
}

fn admin_routes() -> Router<Services> {
    Router::new()
        .route("/v1/admin/status", get(admin::read_status))
        .route(
            "/v1/admin/projects",
            get(admin::list_projects).post(admin::create_project),
        )
        .route(
            "/v1/admin/projects/{project_id}/pool-order",
            put(admin::set_pool_order),
        )
        .route(
            "/v1/admin/keys",
            get(admin::list_keys).post(admin::create_key),
        )
        .route("/v1/admin/keys/{key_id}/revoke", post(admin::revoke_key))
        .route("/v1/admin/limits", put(admin::set_limits))
        .route("/v1/admin/pause", post(admin::pause))
        .route("/v1/admin/resume", post(admin::resume))
        .route(
            "/v1/admin/pools/{pool}/images",
            get(admin::read_images).post(admin::hold_slot),
        )
        .route(
            "/v1/admin/pools/{pool}/images/{slot}/ready",
            post(admin::image_ready),
        )
        .route(
            "/v1/admin/pools/{pool}/images/{slot}/default",
            post(admin::make_default),
        )
        .route(
            "/v1/admin/pools/{pool}/images/{slot}/release",
            post(admin::release_slot),
        )
        .route(
            "/v1/admin/pools/{pool}/images/go-back",
            post(admin::go_back),
        )
}

fn host_and_worker_routes() -> Router<Services> {
    Router::new()
        .route("/host/v1/pools/{pool_id}/poll", post(host::poll))
        .route(
            "/host/v1/pools/{pool_id}/orders/{execution_id}/take",
            post(host::take_order),
        )
        .route(
            "/host/v1/pools/{pool_id}/orders/{execution_id}/ended",
            post(host::report_ended),
        )
        .route(
            "/host/v1/pools/{pool_id}/disconnect",
            post(host::disconnect),
        )
        .route("/worker/v1/register", post(worker::register))
        .route("/worker/v1/heartbeat", post(worker::heartbeat))
        .route("/worker/v1/claim", post(worker::claim))
        .route("/worker/v1/frames/upload", post(worker::upload_frame))
        .route("/worker/v1/frames/commit", post(worker::commit_frame))
        .route("/worker/v1/frames/failure", post(worker::report_failure))
        .route("/worker/v1/end", post(worker::end))
        .route("/worker/v1/session/ready", post(session_worker::ready))
        .route(
            "/worker/v1/session/next",
            post(session_worker::next_command),
        )
        .route(
            "/worker/v1/session/pictures/upload",
            post(session_worker::upload_picture),
        )
        .route(
            "/worker/v1/session/commands/finish",
            post(session_worker::finish_command),
        )
        .route(
            "/worker/v1/session/commands/interrupt",
            post(session_worker::interrupt_command),
        )
        .route(
            "/worker/v1/session/saves/upload",
            post(session_worker::upload_save),
        )
        .route(
            "/worker/v1/session/saves/commit",
            post(session_worker::commit_save),
        )
}

async fn fallback(uri: Uri) -> impl IntoResponse {
    let path = uri.path();
    for prefix in ["/worker/", "/host/"] {
        if let Some(rest) = path.strip_prefix(prefix) {
            let version = rest.split('/').next().unwrap_or("");
            if version != "v1" {
                return ApiError::http(HttpError::ProtocolNotServed, "this version is not served")
                    .into_response();
            }
        }
    }
    ApiError::not_found("route").into_response()
}

const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

fn is_length_limit_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = current {
        if e.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        current = e.source();
    }
    false
}

pub(crate) async fn read_body_bytes(body: Body, max_bytes: u64) -> ServerResult<Bytes> {
    let limit = usize::try_from(max_bytes).unwrap_or(1_048_576);
    match tokio::time::timeout(BODY_READ_TIMEOUT, to_bytes(body, limit)).await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(err)) => {
            if is_length_limit_error(&err) {
                Err(ApiError::too_large(format!("a request has at most {max_bytes} bytes")).into())
            } else {
                Err(ApiError::unavailable().into())
            }
        }
        Err(_) => Err(ApiError::unavailable().into()),
    }
}

pub async fn read_json_body<T: DeserializeOwned>(body: Body, max_bytes: u64) -> ServerResult<T> {
    let bytes = read_body_bytes(body, max_bytes).await?;
    serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::invalid_request("invalid request body").into())
}

pub async fn read_optional_json_body<T: DeserializeOwned>(
    body: Body,
    max_bytes: u64,
) -> ServerResult<Option<T>> {
    let bytes = read_body_bytes(body, max_bytes).await?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| ApiError::invalid_request("invalid request body").into())
}

pub fn parse_id<T: std::str::FromStr>(raw: &str, kind: &str) -> ServerResult<T> {
    raw.parse().map_err(|_| ApiError::not_found(kind).into())
}

pub fn to_wire_pinned_image(image: &CorePinnedImage) -> ServerResult<PinnedImage> {
    Ok(PinnedImage {
        slot: SlotNumber::try_from(i64::from(image.slot)).map_err(|_| ApiError::unavailable())?,
        digest: image.digest.parse().map_err(|_| ApiError::unavailable())?,
        worker_protocol: Positive::try_from(
            i64::try_from(image.worker_protocol).map_err(|_| ApiError::unavailable())?,
        )
        .map_err(|_| ApiError::unavailable())?,
        blender_version: image
            .blender_version
            .parse()
            .map_err(|_| ApiError::unavailable())?,
    })
}

pub fn to_wire_save(save: &CoreSave) -> ServerResult<Save> {
    Ok(Save {
        scene_sha256: save
            .scene_sha256
            .parse()
            .map_err(|_| ApiError::unavailable())?,
        save_id: save
            .save_id
            .as_deref()
            .map(|id| id.parse().map_err(|_| ApiError::unavailable()))
            .transpose()?,
        saved_at: save.saved_at,
        last_sequence: Count::try_from(
            i64::try_from(save.last_sequence).map_err(|_| ApiError::unavailable())?,
        )
        .map_err(|_| ApiError::unavailable())?,
    })
}

pub fn signed_download(services: &Services, stored: &StoredObject) -> ServerResult<Download> {
    let url = services
        .blobs
        .sign_get(stored, services.settings.url_seconds, services.now())?;
    Ok(Download {
        url: secret_url(url)?,
        size: Count::try_from(i64::try_from(stored.size).map_err(|_| ApiError::unavailable())?)
            .map_err(|_| ApiError::unavailable())?,
        md5: stored.md5.parse().map_err(|_| ApiError::unavailable())?,
    })
}

pub fn compute_cursor<T: Serialize>(answer: &T) -> String {
    let mut val = serde_json::to_value(answer).unwrap_or_default();
    if let Some(obj) = val.as_object_mut() {
        obj.remove("cursor");
        if let Some(cost) = obj
            .get_mut("cost")
            .and_then(serde_json::Value::as_object_mut)
        {
            cost.remove("unsettled_estimate_nano_usd");
            cost.remove("forecast_nano_usd");
        }
    }
    let bytes = serde_json::to_vec(&val).unwrap_or_default();
    let hex = hex_lower(&Sha256::digest(bytes));
    hex.chars().take(20).collect()
}

pub fn check_wait_params(cursor: Option<&str>, wait_seconds: Option<i64>) -> ServerResult<u64> {
    if let Some(c) = cursor
        && c.len() > 64
    {
        return Err(ApiError::invalid_request("cursor: too long").into());
    }
    let wait = wait_seconds.unwrap_or(0);
    if !(0..=25).contains(&wait) {
        return Err(ApiError::invalid_request("wait_seconds: must be between 0 and 25").into());
    }
    Ok(u64::try_from(wait).unwrap_or(0))
}
