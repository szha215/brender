use std::collections::{BTreeMap, BTreeSet};

use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::HeaderMap,
};
use brender_core::{
    limits,
    models::{
        ApiKey, Controls, JobState, KeyRole, PeriodTotals, PinnedImage as CorePinnedImage, Pool,
        Project, Refusal, Scope as CoreScope, SessionState, Work, WorkerKind, WorkerState,
    },
    settings::Backend,
    tokens::{TokenKind, hash_secret, new_key_id, new_secret, token_text},
};
use brender_protocol::{
    SERVED_WORKER_PROTOCOLS,
    client::{
        AdminImageSlot, AdminPool, DeployStepRequest, GoBackRequest, ImageRequest, ImagesAnswer,
        KeyAnswer, KeyList, KeyRequest, LimitsAnswer, LimitsRequest, NewKeyAnswer, PauseRequest,
        PoolOrderRequest, ProjectAnswer, ProjectList, ProjectRequest, Scope, SlotHolder,
        StatusAnswer, WorkerAnswer,
    },
    types::{Count, KeyId, PoolId, ProjectId, SlotNumber},
    wire::HttpError,
};

use super::{health::backend_name, parse_id, read_json_body, to_wire_pinned_image};
use crate::{
    auth::{admin_key, key_bell_topic},
    error::{ApiError, ServerResult, fill_random, value_of},
    money::period_limit,
    services::Services,
    submission::read_pool,
};

pub async fn read_status(
    State(services): State<Services>,
    headers: HeaderMap,
) -> ServerResult<Json<StatusAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let status = services.blocking(|svc| build_status(&svc)).await?;
    Ok(Json(status))
}

pub async fn list_projects(
    State(services): State<Services>,
    headers: HeaderMap,
) -> ServerResult<Json<ProjectList>> {
    let _caller = admin_key(&services, &headers).await?;
    let projects = services
        .blocking(|svc| {
            svc.state
                .list_projects()?
                .iter()
                .map(project_answer)
                .collect::<ServerResult<Vec<_>>>()
        })
        .await?;
    Ok(Json(ProjectList { projects }))
}

pub async fn create_project(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<ProjectAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let req: ProjectRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let answer = services
        .blocking(move |svc| {
            let project = Project {
                project_id: req.project_id.to_string(),
                name: req.name,
                created_at: svc.now(),
                pool_order: Vec::new(),
            };
            let created = value_of(svc.state.create_project(project)?)?;
            project_answer(&created)
        })
        .await?;
    Ok(Json(answer))
}

pub async fn set_pool_order(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_project): Path<String>,
    body: Body,
) -> ServerResult<Json<ProjectAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let project_id: ProjectId = parse_id(&raw_project, "project")?;
    let req: PoolOrderRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let known: BTreeSet<&str> = services
        .settings
        .pools
        .iter()
        .map(|p| p.pool_id.as_str())
        .collect();
    let order: Vec<String> = req.pool_order.iter().map(ToString::to_string).collect();
    let unique: BTreeSet<&str> = order.iter().map(String::as_str).collect();
    if unique.len() < order.len() || !unique.is_subset(&known) {
        return Err(
            ApiError::invalid_request("pool_order: each configured pool at most once").into(),
        );
    }
    let answer = services
        .blocking(move |svc| {
            let updated = value_of(svc.state.set_pool_order(project_id.as_ref(), order)?)?;
            project_answer(&updated)
        })
        .await?;
    Ok(Json(answer))
}

pub async fn list_keys(
    State(services): State<Services>,
    headers: HeaderMap,
) -> ServerResult<Json<KeyList>> {
    let _caller = admin_key(&services, &headers).await?;
    let keys = services
        .blocking(|svc| {
            svc.state
                .list_keys(None)?
                .iter()
                .map(key_answer)
                .collect::<ServerResult<Vec<_>>>()
        })
        .await?;
    Ok(Json(KeyList { keys }))
}

pub async fn create_key(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<NewKeyAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let req: KeyRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let answer = services
        .blocking(move |svc| create_key_record(&svc, req))
        .await?;
    Ok(Json(answer))
}

fn create_key_record(services: &Services, req: KeyRequest) -> ServerResult<NewKeyAnswer> {
    let role = match req {
        KeyRequest::Admin => KeyRole::Admin,
        KeyRequest::View => KeyRole::View,
        KeyRequest::Host(pool_id) => {
            let valid = services
                .settings
                .pool(pool_id.as_ref())
                .is_some_and(|p| p.backend == Backend::Metal);
            if !valid {
                return Err(ApiError::invalid_request(format!(
                    "host_pool: '{pool_id}' is not a configured metal pool"
                ))
                .into());
            }
            KeyRole::Host(pool_id.to_string())
        }
        KeyRequest::Project { project_id, scopes } => KeyRole::Project {
            project_id: project_id.to_string(),
            scopes: scopes
                .into_iter()
                .map(|s| match s {
                    Scope::Render => CoreScope::Render,
                    Scope::Session => CoreScope::Session,
                })
                .collect(),
        },
    };
    let mut id_bytes = [0u8; 8];
    let mut sec_bytes = [0u8; 32];
    fill_random(&mut id_bytes)?;
    fill_random(&mut sec_bytes)?;
    let key_id = new_key_id(id_bytes);
    let secret = new_secret(sec_bytes);
    let record = ApiKey::new(key_id, role, hash_secret(secret.expose()), services.now());
    let created = value_of(services.state.create_key(record)?)?;
    let info = key_answer(&created)?;
    let full = token_text(TokenKind::ApiKey, &created.key_id, &secret);
    Ok(NewKeyAnswer {
        key_id: info.key_id,
        project_id: info.project_id,
        scopes: info.scopes,
        view: info.view,
        host_pool: info.host_pool,
        created_at: info.created_at,
        revoked_at: info.revoked_at,
        key: full,
    })
}

pub async fn revoke_key(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_key): Path<String>,
) -> ServerResult<Json<KeyAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let key_id: KeyId = parse_id(&raw_key, "key")?;
    let answer = services
        .blocking(move |svc| {
            let revoked = value_of(svc.state.revoke_key(key_id.as_ref(), svc.now())?)?;
            svc.bell.ring(&key_bell_topic(key_id.as_ref()));
            key_answer(&revoked)
        })
        .await?;
    Ok(Json(answer))
}

pub async fn set_limits(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<LimitsAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let req: LimitsRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let answer = services
        .blocking(move |svc| {
            let ending = work_that_would_end(&svc, req.daily_limit_nano_usd, req.monthly_limit_nano_usd)?;
            if ending > 0 && !req.even_if_work_ends {
                return Err(ApiError::http(
                    HttpError::WouldEndWork,
                    format!("{ending} waiting jobs or sessions would end: these limits cannot pay for them"),
                )
                .with_work(ending)
                .into());
            }
            value_of(
                svc.state
                    .set_limits(req.daily_limit_nano_usd, req.monthly_limit_nano_usd)?,
            )?;
            Ok(LimitsAnswer {
                daily_limit_nano_usd: req.daily_limit_nano_usd,
                monthly_limit_nano_usd: req.monthly_limit_nano_usd,
                work_that_will_end: Count::try_from(i64::try_from(ending).unwrap_or(0))
                    .unwrap_or_default(),
            })
        })
        .await?;
    services.tick_after_change().await;
    Ok(Json(answer))
}

pub async fn pause(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<StatusAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let req: PauseRequest =
        super::read_optional_json_body(body, services.settings.max_request_bytes)
            .await?
            .unwrap_or_default();
    services
        .blocking(move |svc| {
            value_of(svc.state.set_paused(true, req.stop_workers)?)?;
            Ok(())
        })
        .await?;
    services.tick_after_change().await;
    let status = services.blocking(|svc| build_status(&svc)).await?;
    Ok(Json(status))
}

pub async fn resume(
    State(services): State<Services>,
    headers: HeaderMap,
) -> ServerResult<Json<StatusAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    services
        .blocking(|svc| {
            value_of(svc.state.set_paused(false, false)?)?;
            Ok(())
        })
        .await?;
    services.tick_after_change().await;
    let status = services.blocking(|svc| build_status(&svc)).await?;
    Ok(Json(status))
}

pub async fn read_images(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_pool): Path<String>,
) -> ServerResult<Json<ImagesAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let pool: PoolId = parse_id(&raw_pool, "pool")?;
    let answer = services
        .blocking(move |svc| build_images(&svc, pool.as_ref()))
        .await?;
    Ok(Json(answer))
}

pub async fn hold_slot(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_pool): Path<String>,
    body: Body,
) -> ServerResult<Json<ImagesAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let pool: PoolId = parse_id(&raw_pool, "pool")?;
    let req: ImageRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    require_served_protocol(i64::from(req.worker_protocol))?;
    let answer = services
        .blocking(move |svc| {
            let _ = read_pool(&svc, pool.as_ref())?;
            let image = CorePinnedImage {
                slot: 1,
                digest: req.digest.to_string(),
                worker_protocol: u64::try_from(i64::from(req.worker_protocol))
                    .map_err(|_| ApiError::invalid_request("worker_protocol"))?,
                blender_version: req.blender_version.to_string(),
            };
            value_of(svc.state.hold_image_slot(
                pool.as_ref(),
                req.deploy_id.as_ref(),
                image,
                svc.now(),
            )?)?;
            build_images(&svc, pool.as_ref())
        })
        .await?;
    Ok(Json(answer))
}

pub async fn image_ready(
    State(services): State<Services>,
    headers: HeaderMap,
    Path((raw_pool, raw_slot)): Path<(String, String)>,
    body: Body,
) -> ServerResult<Json<ImagesAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let pool: PoolId = parse_id(&raw_pool, "pool")?;
    let slot = parse_slot(&raw_slot)?;
    let req: DeployStepRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let answer = services
        .blocking(move |svc| {
            let record = read_pool(&svc, pool.as_ref())?;
            let held = record
                .image_slots
                .iter()
                .find(|s| s.number == slot && s.held_by.as_deref() == Some(req.deploy_id.as_ref()))
                .ok_or_else(|| {
                    ApiError::refusal(Refusal::SlotNotHeld, "this deploy does not hold this slot")
                })?;
            let image = held.image.as_ref().ok_or_else(|| {
                ApiError::refusal(Refusal::NoImage, "there is no worker image yet")
            })?;
            value_of(svc.state.image_is_in_slot(
                pool.as_ref(),
                req.deploy_id.as_ref(),
                image,
                svc.now(),
            )?)?;
            build_images(&svc, pool.as_ref())
        })
        .await?;
    Ok(Json(answer))
}

pub async fn make_default(
    State(services): State<Services>,
    headers: HeaderMap,
    Path((raw_pool, raw_slot)): Path<(String, String)>,
    body: Body,
) -> ServerResult<Json<ImagesAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let pool: PoolId = parse_id(&raw_pool, "pool")?;
    let slot = parse_slot(&raw_slot)?;
    let req: DeployStepRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let answer = services
        .blocking(move |svc| {
            let record = read_pool(&svc, pool.as_ref())?;
            if let Some(img) = record
                .image_slots
                .iter()
                .find(|s| s.number == slot)
                .and_then(|s| s.image.as_ref())
            {
                require_served_protocol(i64::try_from(img.worker_protocol).unwrap_or(0))?;
            }
            value_of(
                svc.state
                    .make_image_default(pool.as_ref(), req.deploy_id.as_ref(), slot)?,
            )?;
            build_images(&svc, pool.as_ref())
        })
        .await?;
    Ok(Json(answer))
}

pub async fn release_slot(
    State(services): State<Services>,
    headers: HeaderMap,
    Path((raw_pool, raw_slot)): Path<(String, String)>,
    body: Body,
) -> ServerResult<Json<ImagesAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let pool: PoolId = parse_id(&raw_pool, "pool")?;
    let slot = parse_slot(&raw_slot)?;
    let req: DeployStepRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let answer =
        services
            .blocking(move |svc| {
                let record = read_pool(&svc, pool.as_ref())?;
                if record.image_slots.iter().any(|s| {
                    s.number == slot && s.held_by.as_deref() == Some(req.deploy_id.as_ref())
                }) {
                    value_of(
                        svc.state
                            .release_image_slot(pool.as_ref(), req.deploy_id.as_ref())?,
                    )?;
                }
                build_images(&svc, pool.as_ref())
            })
            .await?;
    Ok(Json(answer))
}

pub async fn go_back(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_pool): Path<String>,
    body: Body,
) -> ServerResult<Json<ImagesAnswer>> {
    let _caller = admin_key(&services, &headers).await?;
    let pool: PoolId = parse_id(&raw_pool, "pool")?;
    let req: GoBackRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let answer = services
        .blocking(move |svc| {
            let record = read_pool(&svc, pool.as_ref())?;
            if let Some(prev) = record.previous_slot
                && let Some(img) = record
                    .image_slots
                    .iter()
                    .find(|s| s.number == prev)
                    .and_then(|s| s.image.as_ref())
            {
                require_served_protocol(i64::try_from(img.worker_protocol).unwrap_or(0))?;
            }
            value_of(
                svc.state
                    .go_back_image(pool.as_ref(), req.from_digest.as_ref())?,
            )?;
            build_images(&svc, pool.as_ref())
        })
        .await?;
    Ok(Json(answer))
}

fn parse_slot(raw: &str) -> ServerResult<u8> {
    let num: u8 = raw.parse().map_err(|_| ApiError::not_found("slot"))?;
    if !(1..=4).contains(&num) {
        return Err(ApiError::not_found("slot").into());
    }
    Ok(num)
}

fn require_served_protocol(protocol: i64) -> ServerResult<()> {
    if !SERVED_WORKER_PROTOCOLS.contains(&protocol) {
        return Err(ApiError::refusal(
            Refusal::ProtocolNotServed,
            format!("worker protocol {protocol} is not served by this API"),
        )
        .into());
    }
    Ok(())
}

fn project_answer(project: &Project) -> ServerResult<ProjectAnswer> {
    let pool_order = project
        .pool_order
        .iter()
        .map(|id| id.parse().map_err(|_| ApiError::unavailable().into()))
        .collect::<ServerResult<Vec<PoolId>>>()?;
    Ok(ProjectAnswer {
        project_id: project
            .project_id
            .parse()
            .map_err(|_| ApiError::unavailable())?,
        name: project.name.clone(),
        created_at: project.created_at,
        pool_order,
    })
}

fn key_answer(key: &ApiKey) -> ServerResult<KeyAnswer> {
    let (project_id, scopes, view, host_pool) = match &key.role {
        KeyRole::Admin => (None, Vec::new(), false, None),
        KeyRole::View => (None, Vec::new(), true, None),
        KeyRole::Host(pool) => (
            None,
            Vec::new(),
            false,
            Some(pool.parse().map_err(|_| ApiError::unavailable())?),
        ),
        KeyRole::Project { project_id, scopes } => (
            Some(project_id.parse().map_err(|_| ApiError::unavailable())?),
            scopes
                .iter()
                .map(|s| match s {
                    CoreScope::Render => Scope::Render,
                    CoreScope::Session => Scope::Session,
                })
                .collect(),
            false,
            None,
        ),
    };
    Ok(KeyAnswer {
        key_id: key.key_id.parse().map_err(|_| ApiError::unavailable())?,
        project_id,
        scopes,
        view,
        host_pool,
        created_at: key.created_at,
        revoked_at: key.revoked_at,
    })
}

fn work_that_would_end(
    services: &Services,
    daily: brender_core::models::NanoUsd,
    monthly: brender_core::models::NanoUsd,
) -> ServerResult<u64> {
    let snap = services.state.scheduler_snapshot(services.now())?;
    let controls = Controls {
        daily_limit_nano_usd: daily,
        monthly_limit_nano_usd: monthly,
        paused: false,
        stop_workers: false,
    };
    let empty_day = PeriodTotals::new(snap.day.period.clone());
    let empty_month = PeriodTotals::new(snap.month.period.clone());
    let mut ending: u64 = 0;
    for job in &snap.jobs {
        if job.state == JobState::Finalising {
            continue;
        }
        let Some(cfg) = services.settings.pool(&job.pool_id) else {
            continue;
        };
        if limits::grant_time(
            &services.settings,
            &controls,
            &empty_day,
            &empty_month,
            cfg,
            WorkerKind::Render,
            services.settings.minimum_time_limit_seconds,
        )
        .is_err()
        {
            ending = ending.saturating_add(1);
        }
    }
    for session in &snap.sessions {
        if session.state != SessionState::Waiting {
            continue;
        }
        let Some(cfg) = services.settings.pool(&session.pool_id) else {
            continue;
        };
        if limits::grant_time(
            &services.settings,
            &controls,
            &snap.day,
            &snap.month,
            cfg,
            WorkerKind::Session,
            session.minutes.saturating_mul(60),
        )
        .is_err()
        {
            ending = ending.saturating_add(1);
        }
    }
    Ok(ending)
}

fn build_status(services: &Services) -> ServerResult<StatusAnswer> {
    let snap = services.state.scheduler_snapshot(services.now())?;
    let pools = snap
        .pools
        .iter()
        .map(to_admin_pool)
        .collect::<ServerResult<Vec<_>>>()?;
    let workers = snap
        .workers
        .iter()
        .map(to_worker_answer)
        .collect::<ServerResult<Vec<_>>>()?;
    Ok(StatusAnswer {
        paused: snap.controls.paused,
        stop_workers: snap.controls.stop_workers,
        today: period_limit(&snap.day, snap.controls.daily_limit_nano_usd),
        this_month: period_limit(&snap.month, snap.controls.monthly_limit_nano_usd),
        pools,
        workers,
    })
}

fn to_admin_pool(pool: &Pool) -> ServerResult<AdminPool> {
    Ok(AdminPool {
        pool_id: pool.pool_id.parse().map_err(|_| ApiError::unavailable())?,
        enabled: pool.enabled,
        default_slot: pool
            .default_slot
            .map(|s| SlotNumber::try_from(i64::from(s)).map_err(|_| ApiError::unavailable()))
            .transpose()?,
        previous_slot: pool
            .previous_slot
            .map(|s| SlotNumber::try_from(i64::from(s)).map_err(|_| ApiError::unavailable()))
            .transpose()?,
        image_slots: pool
            .image_slots
            .iter()
            .map(to_admin_slot)
            .collect::<ServerResult<Vec<_>>>()?,
        problem: pool.problem.clone(),
    })
}

fn to_admin_slot(slot: &brender_core::models::ImageSlot) -> ServerResult<AdminImageSlot> {
    Ok(AdminImageSlot {
        number: SlotNumber::try_from(i64::from(slot.number))
            .map_err(|_| ApiError::unavailable())?,
        image: slot.image.as_ref().map(to_wire_pinned_image).transpose()?,
        ready: slot.ready,
        pins: Count::try_from(i64::try_from(slot.pins).unwrap_or(0)).unwrap_or_default(),
        held_by: slot.held_by.clone(),
        held_until: slot.held_until,
    })
}

fn to_worker_answer(worker: &brender_core::models::Worker) -> ServerResult<WorkerAnswer> {
    let (job_id, session_id, kind) = match &worker.work {
        Work::Job(id) => (
            Some(id.parse().map_err(|_| ApiError::unavailable())?),
            None,
            "render",
        ),
        Work::Session(id) => (
            None,
            Some(id.parse().map_err(|_| ApiError::unavailable())?),
            "session",
        ),
    };
    let state = match worker.state {
        WorkerState::Launching => "launching",
        WorkerState::Starting => "starting",
        WorkerState::Active => "active",
        WorkerState::Ended => "ended",
        WorkerState::Lost => "lost",
        WorkerState::Abandoned => "abandoned",
        WorkerState::Settled => "settled",
    };
    Ok(WorkerAnswer {
        worker_id: worker
            .worker_id
            .parse()
            .map_err(|_| ApiError::unavailable())?,
        kind: kind.to_owned(),
        state: state.to_owned(),
        pool: worker
            .pool_id
            .parse()
            .map_err(|_| ApiError::unavailable())?,
        project_id: worker
            .project_id
            .parse()
            .map_err(|_| ApiError::unavailable())?,
        job_id,
        session_id,
        execution_id: worker.execution_id.clone(),
        launched_at: worker.launched_at,
        end_reason: worker.end_reason,
    })
}

fn build_images(services: &Services, pool_id: &str) -> ServerResult<ImagesAnswer> {
    let record = read_pool(services, pool_id)?;
    let cfg = services
        .settings
        .pool(pool_id)
        .ok_or_else(|| ApiError::not_found("pool"))?;
    let snap = services.state.scheduler_snapshot(services.now())?;
    let mut work: Vec<(brender_core::models::UtcTime, u8, String)> = Vec::new();
    for job in snap.jobs.iter().filter(|j| j.pool_id == pool_id) {
        work.push((job.created_at, job.image_slot, job.job_id.clone()));
    }
    for s in snap.sessions.iter().filter(|s| s.pool_id == pool_id) {
        work.push((s.created_at, s.image.slot, s.session_id.clone()));
    }
    for w in snap.workers.iter().filter(|w| w.pool_id == pool_id) {
        work.push((w.launched_at, w.image_slot, w.work.id().to_owned()));
    }
    work.sort_by_key(|(since, _, _)| *since);
    let mut oldest: BTreeMap<u8, SlotHolder> = BTreeMap::new();
    for (since, slot, id) in work {
        if let Ok(slot_num) = SlotNumber::try_from(i64::from(slot)) {
            oldest.entry(slot).or_insert(SlotHolder {
                slot: slot_num,
                oldest: id,
                since,
            });
        }
    }
    Ok(ImagesAnswer {
        pool: pool_id.parse().map_err(|_| ApiError::unavailable())?,
        backend: Some(backend_name(cfg.backend).to_owned()),
        default_slot: record
            .default_slot
            .map(|s| SlotNumber::try_from(i64::from(s)).map_err(|_| ApiError::unavailable()))
            .transpose()?,
        previous_slot: record
            .previous_slot
            .map(|s| SlotNumber::try_from(i64::from(s)).map_err(|_| ApiError::unavailable()))
            .transpose()?,
        slots: record
            .image_slots
            .iter()
            .map(to_admin_slot)
            .collect::<ServerResult<Vec<_>>>()?,
        holders: oldest.into_values().collect(),
    })
}
