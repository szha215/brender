use std::{io::Write, time::Duration};

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{
        HeaderMap, StatusCode,
        header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
};
use brender_core::{
    ledger,
    models::{
        Command, CommandResult, CommandState, Outcome, PreviewSettings, Refusal, RenderSettings,
        Scope, Session, SessionState, StoredObject, UtcTime, WaitingReason, WorkerKind,
    },
    settings::Backend,
    tokens::session_id_for,
    transitions::{host::is_host_fresh, pools::host_digest, sessions::Submission},
};
use brender_protocol::{
    INLINE_PICTURE_BYTES_MAX,
    client::{
        CommandAnswer, CommandList, CommandRequest, CommandSummary, NO_ADDRESS, PictureAnswer,
        SessionAnswer, SessionList, SessionRequest, SessionSummary,
    },
    types::{Count, OperationId, PictureBytes, Positive, Secret, SecretBase64, SessionId},
    wire::{Download, ImageFormat, PreviewSettingsIn},
};
use flate2::{Compression, write::GzEncoder};
use serde::Deserialize;
use tokio::time::Instant;

use super::{
    check_wait_params, compute_cursor, parse_id, read_json_body, to_wire_pinned_image, to_wire_save,
};
use crate::{
    auth::{
        Caller, CallerRole, key_bell_topic, project_key, project_or_admin_key, require_active_key,
    },
    error::{ApiError, ServerResult, value_of},
    localfs::secret_url,
    money::{cost_so_far, limits_left, price_per_second, read_money},
    services::Services,
    submission::{
        PlacementFilter, choose_pool, create_with_retries, idempotency_key, request_hash,
        require_scene,
    },
};

const JPEG_PROTOCOL: u64 = 4;

#[derive(Deserialize)]
pub struct ListQuery {
    pub page: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Deserialize)]
pub struct WatchQuery {
    pub cursor: Option<String>,
    pub wait_seconds: Option<i64>,
}

#[derive(Deserialize)]
pub struct CommandSubmitQuery {
    pub wait_seconds: Option<i64>,
    pub pictures: Option<String>,
}

#[derive(Deserialize)]
pub struct CommandWatchQuery {
    pub cursor: Option<String>,
    pub wait_seconds: Option<i64>,
    pub pictures: Option<String>,
}

#[derive(Deserialize)]
pub struct CommandListQuery {
    pub after_sequence: Option<u64>,
    pub limit: Option<usize>,
}

pub async fn open_session(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Response> {
    let caller = project_key(&services, &headers, &[Scope::Session]).await?;
    let key = idempotency_key(&headers)?;
    let req: SessionRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let session_id = session_id_for(&caller.project_id, &key);
    let hashed = request_hash("/v1/sessions", Some(&req));
    let sid = session_id.clone();
    let (session, is_new) = services
        .blocking(move |svc| {
            create_or_replay_session(
                &svc,
                &caller.project_id,
                &caller.key_id,
                &sid,
                &hashed,
                &req,
            )
        })
        .await?;
    if session.state == SessionState::Waiting {
        services.tick_after_change().await;
    }
    let answer = services
        .blocking(move |svc| read_session_answer(&svc, &session_id))
        .await?;
    let status = if is_new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(answer)).into_response())
}

fn create_or_replay_session(
    services: &Services,
    project_id: &str,
    key_id: &str,
    session_id: &str,
    hashed: &str,
    req: &SessionRequest,
) -> ServerResult<(Session, bool)> {
    let (session, is_new) = if let Some(existing) = services.state.read_session(session_id)? {
        (existing, false)
    } else {
        create_new_session(services, project_id, key_id, session_id, hashed, req)?
    };
    if session.request_hash != hashed {
        return Err(ApiError::refusal(
            Refusal::Mismatch,
            "this idempotency key was used for another request",
        )
        .into());
    }
    Ok((session, is_new))
}

fn create_new_session(
    services: &Services,
    project_id: &str,
    key_id: &str,
    session_id: &str,
    hashed: &str,
    req: &SessionRequest,
) -> ServerResult<(Session, bool)> {
    let minutes = req.minutes.map_or(services.settings.session_minutes, |m| {
        u64::try_from(i64::from(m)).unwrap_or(services.settings.session_minutes)
    });
    if minutes > services.settings.max_session_minutes {
        return Err(ApiError::invalid_request(format!(
            "minutes: at most {}",
            services.settings.max_session_minutes
        ))
        .into());
    }
    let filter = PlacementFilter {
        pool: req.pool.as_ref().map(AsRef::as_ref),
        provider: req.provider,
        region: req.region.as_ref().map(AsRef::as_ref),
        gpu: req.gpu.as_ref().map(AsRef::as_ref),
        session_minutes: Some(minutes),
    };
    let (_, created, is_new) = create_with_retries(
        |busy| {
            let choice = choose_pool(services, &filter, project_id, WorkerKind::Session, busy)?;
            require_scene(services, project_id, req.scene_sha256.as_ref())?;
            let session = new_session_record(
                &NewSessionInput {
                    services,
                    project_id,
                    key_id,
                    session_id,
                    hashed,
                    req,
                    minutes,
                },
                &choice,
            );
            Ok((session, choice.require_free_single_slot))
        },
        |session, req_free| services.state.create_session(session.clone(), req_free),
        |session| &session.pool_id,
    )?;
    Ok((created, is_new))
}

struct NewSessionInput<'a> {
    services: &'a Services,
    project_id: &'a str,
    key_id: &'a str,
    session_id: &'a str,
    hashed: &'a str,
    req: &'a SessionRequest,
    minutes: u64,
}

fn new_session_record(
    input: &NewSessionInput<'_>,
    choice: &crate::submission::PoolChoice,
) -> Session {
    Session {
        session_id: input.session_id.to_owned(),
        project_id: input.project_id.to_owned(),
        key_id: input.key_id.to_owned(),
        label: input.req.label.as_ref().map(ToString::to_string),
        request_hash: input.hashed.to_owned(),
        scene_sha256: input.req.scene_sha256.to_string(),
        allow_scripts: input.req.allow_scripts,
        minutes: input.minutes,
        pool_id: choice.pool_id.clone(),
        pool_reason: choice.reason.clone(),
        image: choice.image.clone(),
        api_url: input.services.settings.public_url.clone(),
        state: SessionState::Waiting,
        created_at: input.services.now(),
        worker_id: None,
        limit_at: None,
        generation: 1,
        last_sequence: 0,
        last_started: 0,
        idle_since: None,
        pending: Vec::new(),
        running: None,
        last_save: None,
        stop_asked: false,
        end_reason: None,
        message: String::new(),
        failure: None,
        possible_minutes: None,
        ended_at: None,
        cleanup_at: None,
    }
}

pub async fn list_sessions(
    State(services): State<Services>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> ServerResult<Json<SessionList>> {
    let caller = project_or_admin_key(&services, &headers, &[Scope::Session]).await?;
    let limit = query.limit.unwrap_or(100);
    if !(1..=100).contains(&limit) {
        return Err(ApiError::invalid_request("limit: must be between 1 and 100").into());
    }
    let list = services
        .blocking(move |svc| {
            let page =
                svc.state
                    .list_sessions(caller.project_id(), query.page.as_deref(), limit)?;
            let sessions = page
                .items
                .iter()
                .map(|s| {
                    Ok(SessionSummary {
                        cost: None,
                        session_id: s.session_id.parse().map_err(|_| ApiError::unavailable())?,
                        project_id: s.project_id.parse().map_err(|_| ApiError::unavailable())?,
                        label: s
                            .label
                            .as_deref()
                            .map(|l| l.parse().map_err(|_| ApiError::unavailable()))
                            .transpose()?,
                        state: s.state,
                        pool: s.pool_id.parse().map_err(|_| ApiError::unavailable())?,
                        created_at: s.created_at,
                        ended_at: s.ended_at,
                    })
                })
                .collect::<ServerResult<Vec<_>>>()?;
            Ok(SessionList {
                sessions,
                next_page: page.next_page,
            })
        })
        .await?;
    Ok(Json(list))
}

pub async fn watch_session(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_session): Path<String>,
    Query(query): Query<WatchQuery>,
) -> ServerResult<Json<SessionAnswer>> {
    let caller = project_or_admin_key(&services, &headers, &[Scope::Session]).await?;
    let session_id: SessionId = parse_id(&raw_session, "session")?;
    let wait_secs = check_wait_params(query.cursor.as_deref(), query.wait_seconds)?;
    let mut listener = services.bell.listen(session_id.as_ref());
    let mut key_listener = services.bell.listen(&key_bell_topic(&caller.key_id));
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    loop {
        let c = caller.clone();
        let sid = session_id.to_string();
        let answer = services
            .blocking(move |svc| {
                require_active_key(&svc, &c.key_id)?;
                let session = visible_session(&svc, &c, &sid)?;
                build_session_answer(&svc, &session)
            })
            .await?;
        let changed = query
            .cursor
            .as_deref()
            .is_none_or(|prev| prev != answer.cursor);
        let now = Instant::now();
        if changed || now >= deadline {
            return Ok(Json(answer));
        }
        let poll_ms = if is_session_busy(&answer) {
            services.settings.session_poll_ms
        } else {
            services.settings.job_poll_ms
        };
        let left = deadline.saturating_duration_since(now);
        wait_either(
            &mut listener,
            &mut key_listener,
            Duration::from_millis(poll_ms).min(left),
        )
        .await;
    }
}

pub async fn stop(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_session): Path<String>,
) -> ServerResult<Json<SessionAnswer>> {
    let caller = project_or_admin_key(&services, &headers, &[Scope::Session]).await?;
    let session_id: SessionId = parse_id(&raw_session, "session")?;
    let sid = session_id.to_string();
    services
        .blocking(move |svc| {
            let _ = visible_session(&svc, &caller, &sid)?;
            value_of(svc.state.stop_session(&sid, svc.now())?)?;
            svc.bell.ring(&sid);
            Ok(())
        })
        .await?;
    services.tick_after_change().await;
    let sid = session_id.to_string();
    let answer = services
        .blocking(move |svc| read_session_answer(&svc, &sid))
        .await?;
    Ok(Json(answer))
}

fn command_idle_before(session: &Session, command: &Command, repeated: bool) -> Option<Count> {
    if repeated {
        return None;
    }
    let since = session.idle_since?;
    let secs = command.submitted_at.duration_since(since).as_secs().max(0);
    Some(Count::try_from(secs).unwrap_or_default())
}

fn accepts_gzip_header(headers: &HeaderMap) -> bool {
    headers
        .get(ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("gzip"))
}

pub async fn submit_command(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_session): Path<String>,
    Query(query): Query<CommandSubmitQuery>,
    body: Body,
) -> ServerResult<Response> {
    let caller = project_key(&services, &headers, &[Scope::Session]).await?;
    let session_id: SessionId = parse_id(&raw_session, "session")?;
    let wait_secs = check_wait_params(None, query.wait_seconds)?;
    let inline = parse_pictures_param(query.pictures.as_deref())?;
    let key_id = caller.key_id.clone();
    let own = Caller {
        key_id: caller.key_id,
        role: CallerRole::Project(caller.project_id),
    };
    let sid = session_id.to_string();
    let session = services
        .blocking(move |svc| visible_session(&svc, &own, &sid))
        .await?;
    let req: CommandRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let submission = build_submission(&services, &session, &session_id, req)?;
    let mut listener = services.bell.listen(&session.session_id);
    let mut key_listener = services.bell.listen(&key_bell_topic(&key_id));
    let sid = session.session_id.clone();
    let (mut command, repeated) = services
        .blocking(move |svc| {
            let outcome = svc.state.submit_command(&sid, submission, svc.now())?;
            let repeated = matches!(outcome, Outcome::Done { repeated: true, .. });
            let cmd = value_of(outcome)?;
            svc.bell.ring(&cmd.session_id);
            Ok((cmd, repeated))
        })
        .await?;
    command = wait_for_command_end(
        &services,
        &key_id,
        &session.session_id,
        command,
        wait_secs,
        &mut listener,
        &mut key_listener,
    )
    .await?;
    let status = if repeated {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    let idle_before = command_idle_before(&session, &command, repeated);
    let gzip = accepts_gzip_header(&headers);
    services
        .blocking(move |svc| {
            build_command_response(&svc, &session, &command, inline, status, idle_before, gzip)
        })
        .await
}

fn build_submission(
    services: &Services,
    session: &Session,
    session_id: &SessionId,
    mut req: CommandRequest,
) -> ServerResult<Submission> {
    let preview = resolve_preview(session, req.preview.as_ref())?;
    if let (Some(in_preview), Some(resolved)) = (&mut req.preview, &preview) {
        in_preview.render.format = Some(resolved.render.format);
    }
    let hashed = request_hash(&format!("/v1/sessions/{session_id}/commands"), Some(&req));
    let timeout = req
        .timeout_seconds
        .map_or(services.settings.command_timeout_seconds, |t| {
            u64::try_from(i64::from(t)).unwrap_or(services.settings.command_timeout_seconds)
        });
    let generation = u64::try_from(i64::from(req.generation))
        .map_err(|_| ApiError::invalid_request("generation"))?;
    Ok(Submission {
        command_id: req.command_id.to_string(),
        request_hash: hashed,
        generation,
        kind: req.kind,
        code: req.code,
        preview,
        timeout_seconds: timeout,
    })
}

async fn wait_either(
    first: &mut crate::bell::BellListener,
    second: &mut crate::bell::BellListener,
    timeout: Duration,
) {
    let _ = tokio::time::timeout(timeout, async {
        tokio::select! {
            _ = first.changed() => {}
            _ = second.changed() => {}
        }
    })
    .await;
}

async fn wait_for_command_end(
    services: &Services,
    key_id: &str,
    session_id: &str,
    mut command: Command,
    wait_secs: u64,
    listener: &mut crate::bell::BellListener,
    key_listener: &mut crate::bell::BellListener,
) -> ServerResult<Command> {
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    let poll = Duration::from_millis(services.settings.session_poll_ms);
    while matches!(command.state, CommandState::Pending | CommandState::Running) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let left = deadline.saturating_duration_since(now);
        wait_either(listener, key_listener, poll.min(left)).await;
        let kid = key_id.to_owned();
        let sid = session_id.to_owned();
        let cid = command.command_id.clone();
        command = services
            .blocking(move |svc| {
                require_active_key(&svc, &kid)?;
                svc.state
                    .read_command(&sid, &cid)?
                    .ok_or_else(|| ApiError::not_found("command").into())
            })
            .await?;
    }
    Ok(command)
}

pub async fn list_commands(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_session): Path<String>,
    Query(query): Query<CommandListQuery>,
) -> ServerResult<Json<CommandList>> {
    let caller = project_or_admin_key(&services, &headers, &[Scope::Session]).await?;
    let session_id: SessionId = parse_id(&raw_session, "session")?;
    let limit = query.limit.unwrap_or(20);
    if !(1..=20).contains(&limit) {
        return Err(ApiError::invalid_request("limit: must be between 1 and 20").into());
    }
    let after = query.after_sequence.unwrap_or(0);
    let sid = session_id.to_string();
    let list = services
        .blocking(move |svc| {
            let _ = visible_session(&svc, &caller, &sid)?;
            let cmds = svc.state.list_commands(&sid, after, limit, false)?;
            let commands = cmds
                .iter()
                .map(|c| {
                    Ok(CommandSummary {
                        command_id: c.command_id.parse().map_err(|_| ApiError::unavailable())?,
                        sequence: Positive::try_from(
                            i64::try_from(c.sequence).map_err(|_| ApiError::unavailable())?,
                        )
                        .map_err(|_| ApiError::unavailable())?,
                        generation: Positive::try_from(
                            i64::try_from(c.generation).map_err(|_| ApiError::unavailable())?,
                        )
                        .map_err(|_| ApiError::unavailable())?,
                        kind: c.kind,
                        state: c.state,
                        submitted_at: c.submitted_at,
                        started_at: c.started_at,
                        ended_at: c.ended_at,
                    })
                })
                .collect::<ServerResult<Vec<_>>>()?;
            Ok(CommandList { commands })
        })
        .await?;
    Ok(Json(list))
}

pub async fn watch_command(
    State(services): State<Services>,
    headers: HeaderMap,
    Path((raw_session, raw_cmd)): Path<(String, String)>,
    Query(query): Query<CommandWatchQuery>,
) -> ServerResult<Response> {
    let caller = project_or_admin_key(&services, &headers, &[Scope::Session]).await?;
    let session_id: SessionId = parse_id(&raw_session, "session")?;
    let cmd_id: OperationId = parse_id(&raw_cmd, "command")?;
    let wait_secs = check_wait_params(query.cursor.as_deref(), query.wait_seconds)?;
    let inline = parse_pictures_param(query.pictures.as_deref())?;
    let mut listener = services.bell.listen(session_id.as_ref());
    let mut key_listener = services.bell.listen(&key_bell_topic(&caller.key_id));
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    let (session, command) = loop {
        let c = caller.clone();
        let sid = session_id.to_string();
        let cid = cmd_id.to_string();
        let (session, command, cursor) = services
            .blocking(move |svc| {
                require_active_key(&svc, &c.key_id)?;
                let session = visible_session(&svc, &c, &sid)?;
                let command = svc
                    .state
                    .read_command(&sid, &cid)?
                    .ok_or_else(|| ApiError::not_found("command"))?;
                let answer = base_command_answer(&command)?;
                Ok((session, command, answer.cursor))
            })
            .await?;
        let changed = query.cursor.as_deref().is_none_or(|prev| prev != cursor);
        let now = Instant::now();
        if changed || now >= deadline {
            break (session, command);
        }
        let poll_ms = if matches!(command.state, CommandState::Pending | CommandState::Running) {
            services.settings.session_poll_ms
        } else {
            services.settings.job_poll_ms
        };
        let left = deadline.saturating_duration_since(now);
        wait_either(
            &mut listener,
            &mut key_listener,
            Duration::from_millis(poll_ms).min(left),
        )
        .await;
    };
    let gzip = accepts_gzip_header(&headers);
    services
        .blocking(move |svc| {
            build_command_response(&svc, &session, &command, inline, StatusCode::OK, None, gzip)
        })
        .await
}

fn parse_pictures_param(raw: Option<&str>) -> ServerResult<bool> {
    match raw {
        None => Ok(false),
        Some("inline") => Ok(true),
        Some(_) => Err(ApiError::invalid_request("pictures: expected inline").into()),
    }
}

fn resolve_preview(
    session: &Session,
    preview: Option<&PreviewSettingsIn>,
) -> ServerResult<Option<PreviewSettings>> {
    let Some(preview) = preview else {
        return Ok(None);
    };
    let knows_jpeg = session.image.worker_protocol >= JPEG_PROTOCOL;
    let format = match preview.render.format {
        None => {
            if knows_jpeg {
                ImageFormat::Jpeg
            } else {
                ImageFormat::Png
            }
        }
        Some(ImageFormat::Exr) => {
            return Err(ApiError::invalid_request("exr is not supported for previews").into());
        }
        Some(ImageFormat::Jpeg) if !knows_jpeg => {
            return Err(ApiError::invalid_request(
                "the worker image of this session cannot write JPEG: use --format png",
            )
            .into());
        }
        Some(ImageFormat::Webp) if !knows_jpeg => {
            return Err(ApiError::invalid_request(
                "the worker image of this session cannot write WebP: use --format png",
            )
            .into());
        }
        Some(fmt) => fmt,
    };
    Ok(Some(PreviewSettings {
        frames: preview.frames.clone(),
        render: RenderSettings {
            width: preview.render.width,
            height: preview.render.height,
            samples: preview.render.samples,
            camera: preview.render.camera.clone(),
            format,
        },
    }))
}

fn visible_session(
    services: &Services,
    caller: &Caller,
    session_id: &str,
) -> ServerResult<Session> {
    let session = services
        .state
        .read_session(session_id)?
        .ok_or_else(|| ApiError::not_found("session"))?;
    caller.must_see(&session.project_id, "session")?;
    Ok(session)
}

fn read_session_answer(services: &Services, session_id: &str) -> ServerResult<SessionAnswer> {
    let session = services
        .state
        .read_session(session_id)?
        .ok_or_else(|| ApiError::not_found("session"))?;
    build_session_answer(services, &session)
}

fn is_session_busy(answer: &SessionAnswer) -> bool {
    matches!(answer.state, SessionState::Starting | SessionState::Busy)
        || (answer.state == SessionState::Ready
            && (!answer.pending.is_empty() || answer.stop_asked))
}

fn read_idle_since(services: &Services, session: &Session) -> Option<UtcTime> {
    if session.state != SessionState::Ready
        || session.running.is_some()
        || !session.pending.is_empty()
        || session.stop_asked
    {
        return None;
    }
    if let Some(since) = session.idle_since {
        return Some(since);
    }
    let last_save = session.last_save.as_ref()?;
    if session.last_sequence == 0 {
        return Some(last_save.saved_at);
    }
    let newest = services
        .state
        .list_commands(&session.session_id, session.last_sequence - 1, 1, true)
        .ok()?;
    newest.first().and_then(|c| c.ended_at)
}

fn session_waiting(
    services: &Services,
    session: &Session,
) -> ServerResult<(Option<WaitingReason>, String)> {
    if session.state != SessionState::Waiting {
        return Ok((None, String::new()));
    }
    let controls = services.state.read_controls()?;
    if controls.paused {
        return Ok((Some(WaitingReason::Paused), "service is paused".into()));
    }
    let Some(pool) = services.settings.pool(&session.pool_id) else {
        return Ok((
            Some(WaitingReason::WaitingForCapacity),
            "this pool is disabled".into(),
        ));
    };
    if !pool.enabled {
        return Ok((
            Some(WaitingReason::WaitingForCapacity),
            "this pool is disabled".into(),
        ));
    }
    if pool.backend == Backend::Metal {
        let host = services.state.read_host(&pool.pool_id)?;
        if host
            .as_ref()
            .is_none_or(|h| !is_host_fresh(h, services.now(), &services.settings))
        {
            return Ok((
                Some(WaitingReason::WaitingForCapacity),
                "this Mac is offline".into(),
            ));
        }
        if let Some(h) = host {
            if h.paused {
                return Ok((
                    Some(WaitingReason::WaitingForCapacity),
                    "this Mac is paused".into(),
                ));
            }
            if host_digest(&h).as_deref() != Some(session.image.digest.as_str()) {
                return Ok((
                    Some(WaitingReason::WaitingForCapacity),
                    "this Mac's Blender version does not match the pinned image".into(),
                ));
            }
        }
    }
    Ok((None, String::new()))
}

fn session_limits_left(
    services: &Services,
    session: &Session,
) -> ServerResult<Option<brender_protocol::client::LimitsLeft>> {
    let refused_today = session.state == SessionState::Refused
        && session.message.is_empty()
        && session.ended_at.is_some_and(|end| {
            ledger::periods_of(end, &services.settings.time_zone)
                .ok()
                .map(|p| p.0)
                == ledger::periods_of(services.now(), &services.settings.time_zone)
                    .ok()
                    .map(|p| p.0)
        });
    if !refused_today {
        return Ok(None);
    }
    let money = read_money(services)?;
    Ok(limits_left(&services.settings, Some(&money)))
}

fn session_idle_info(
    services: &Services,
    session: &Session,
) -> (
    Option<UtcTime>,
    Option<UtcTime>,
    Option<brender_core::models::NanoUsd>,
) {
    let idle_since = read_idle_since(services, session);
    let idle_ends_at = idle_since.zip(session.limit_at).and_then(|(since, limit)| {
        since
            .checked_add(Duration::from_secs(services.settings.session_idle_seconds))
            .ok()
            .map(|end| end.min(limit))
    });
    let price = idle_since.and_then(|_| {
        price_per_second(&services.settings, &session.pool_id)
            .and_then(|v| brender_core::models::NanoUsd::try_from(v.max(0)).ok())
    });
    (idle_since, idle_ends_at, price)
}

fn positive_u64(value: u64) -> ServerResult<Positive> {
    Positive::try_from(i64::try_from(value).map_err(|_| ApiError::unavailable())?)
        .map_err(|_| ApiError::unavailable().into())
}

fn parse_wire<T: std::str::FromStr>(raw: &str) -> ServerResult<T> {
    raw.parse().map_err(|_| ApiError::unavailable().into())
}

fn build_session_answer(services: &Services, session: &Session) -> ServerResult<SessionAnswer> {
    let (idle_since, idle_ends_at, price) = session_idle_info(services, session);
    let (waiting, waiting_detail) = session_waiting(services, session)?;
    let pending = session
        .pending
        .iter()
        .map(|id| parse_wire::<OperationId>(id))
        .collect::<ServerResult<Vec<_>>>()?;
    let mut answer = SessionAnswer {
        session_id: parse_wire(&session.session_id)?,
        project_id: parse_wire(&session.project_id)?,
        label: session.label.as_deref().map(parse_wire).transpose()?,
        state: session.state,
        waiting,
        waiting_detail,
        pool: parse_wire(&session.pool_id)?,
        pool_reason: session.pool_reason.clone(),
        image: to_wire_pinned_image(&session.image)?,
        scene_sha256: parse_wire(&session.scene_sha256)?,
        allow_scripts: session.allow_scripts,
        minutes: positive_u64(session.minutes)?,
        generation: positive_u64(session.generation)?,
        running: session.running.as_deref().map(parse_wire).transpose()?,
        pending,
        last_save: session.last_save.as_ref().map(to_wire_save).transpose()?,
        stop_asked: session.stop_asked,
        limit_at: session.limit_at,
        end_reason: session.end_reason,
        message: session.message.clone(),
        failure: session.failure.clone(),
        possible_minutes: session.possible_minutes.map(|m| {
            Count::try_from(i64::try_from((m / 15) * 15).unwrap_or(0)).unwrap_or_default()
        }),
        limits_left: session_limits_left(services, session)?,
        cost: cost_so_far(services, &session.session_id, session.ended_at)?,
        created_at: session.created_at,
        ended_at: session.ended_at,
        cursor: String::new(),
        idle_since,
        idle_ends_at,
        price_nano_usd_per_second: price,
    };
    answer.cursor = compute_cursor(&answer);
    Ok(answer)
}

fn base_command_answer(command: &Command) -> ServerResult<CommandAnswer> {
    let default_res = CommandResult::default();
    let res = command.result.as_ref().unwrap_or(&default_res);
    let mut answer = CommandAnswer {
        command_id: command
            .command_id
            .parse()
            .map_err(|_| ApiError::unavailable())?,
        sequence: Positive::try_from(
            i64::try_from(command.sequence).map_err(|_| ApiError::unavailable())?,
        )
        .map_err(|_| ApiError::unavailable())?,
        generation: Positive::try_from(
            i64::try_from(command.generation).map_err(|_| ApiError::unavailable())?,
        )
        .map_err(|_| ApiError::unavailable())?,
        kind: command.kind,
        state: command.state,
        code: command.code.clone(),
        preview: command.preview.clone(),
        output: res.output.clone(),
        error: res.error.clone(),
        pictures: Vec::new(),
        scene_sha256: res
            .scene_sha256
            .as_deref()
            .map(|s| s.parse().map_err(|_| ApiError::unavailable()))
            .transpose()?,
        run_ms: Count::try_from(i64::from(res.run_ms)).unwrap_or_default(),
        submitted_at: command.submitted_at,
        started_at: command.started_at,
        ended_at: command.ended_at,
        cursor: String::new(),
        idle_before_seconds: None,
    };
    answer.cursor = compute_cursor(&answer);
    Ok(answer)
}

fn build_command_response(
    services: &Services,
    session: &Session,
    command: &Command,
    inline: bool,
    status: StatusCode,
    idle_before: Option<Count>,
    accepts_gzip: bool,
) -> ServerResult<Response> {
    let mut answer = base_command_answer(command)?;
    if let Some(res) = &command.result
        && !(session.ended() && session.cleanup_at.is_none())
    {
        answer.pictures = collect_picture_answers(services, &res.pictures, inline)?;
    }
    answer.idle_before_seconds = idle_before;
    let body = serde_json::to_vec(&answer).map_err(|_| ApiError::unavailable())?;
    if answer.pictures.iter().any(|p| p.data.is_some()) && accepts_gzip {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        if encoder.write_all(&body).is_ok()
            && let Ok(compressed) = encoder.finish()
        {
            return Ok((
                status,
                [
                    (CONTENT_TYPE, "application/json"),
                    (CONTENT_ENCODING, "gzip"),
                ],
                compressed,
            )
                .into_response());
        }
    }
    Ok((status, [(CONTENT_TYPE, "application/json")], body).into_response())
}

fn collect_picture_answers(
    services: &Services,
    pictures: &[brender_core::models::Picture],
    inline: bool,
) -> ServerResult<Vec<PictureAnswer>> {
    let mut room = if inline { INLINE_PICTURE_BYTES_MAX } else { 0 };
    let mut out = Vec::with_capacity(pictures.len());
    for pic in pictures {
        let stored = &pic.object;
        let inline_data = if usize::try_from(stored.size).is_ok_and(|sz| sz <= room) {
            read_picture_bytes(services, stored)
        } else {
            None
        };
        let (url, data) = match inline_data {
            Some(bytes) => {
                room = room.saturating_sub(bytes.len());
                (
                    NO_ADDRESS.to_owned(),
                    PictureBytes::try_from(bytes).ok().map(Secret::new),
                )
            }
            None => (
                services
                    .blobs
                    .sign_get(stored, services.settings.url_seconds, services.now())
                    .unwrap_or_else(|_| NO_ADDRESS.to_owned()),
                None,
            ),
        };
        out.push(PictureAnswer {
            name: pic.name.clone(),
            download: Download {
                url: secret_url(url)?,
                size: Count::try_from(i64::try_from(stored.size).unwrap_or(0)).unwrap_or_default(),
                md5: stored.md5.parse().map_err(|_| ApiError::unavailable())?,
            },
            data: data.map(|d: SecretBase64| d),
        });
    }
    Ok(out)
}

fn read_picture_bytes(services: &Services, stored: &StoredObject) -> Option<Vec<u8>> {
    if let Some(cached) = services.recent.get(stored) {
        return Some(cached);
    }
    services.blobs.read(stored).ok()
}
