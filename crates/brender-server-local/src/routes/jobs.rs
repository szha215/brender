use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use brender_core::{
    models::{
        Chunk, Frame, FrameNumber, FrameState, Job, JobSpec, JobState, Milliseconds, Refusal,
        RenderSettings, Scope, UtcTime, WaitingReason, WorkerKind,
    },
    settings::Backend,
    tokens::job_id_for,
    transitions::{host::is_host_fresh, jobs::choose_chunk_frames},
};
use brender_protocol::{
    client::{
        FrameAnswer, FrameList, FrameState as WireFrameState, FrameTimes, JobAnswer, JobList,
        JobRequest, JobSummary, Progress, RetryRequest,
    },
    types::{Count, JobId, Positive},
    wire::{Download, FrameParts, ImageFormat, RenderSettingsIn},
};
use serde::Deserialize;
use tokio::time::Instant;

use super::{
    check_wait_params, compute_cursor, parse_id, read_json_body, read_optional_json_body,
    signed_download, to_wire_pinned_image,
};
use crate::{
    auth::{
        Caller, CallerRole, key_bell_topic, project_key, project_or_admin_key, require_active_key,
    },
    driver::read_all_chunks,
    error::{ApiError, ServerResult, value_of},
    money::{cost_so_far, limits_left, read_money, with_forecast},
    services::Services,
    submission::{
        CHUNKS_AT_ONCE, PlacementFilter, choose_pool, default_image, idempotency_key, request_hash,
        require_job_limits, require_scene, submit_placed_job,
    },
};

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
pub struct FramesQuery {
    pub after: Option<i64>,
    pub limit: Option<usize>,
}

pub async fn submit(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Response> {
    let caller = project_key(&services, &headers, &[Scope::Render]).await?;
    let key = idempotency_key(&headers)?;
    let req: JobRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let job_id = job_id_for(&caller.project_id, &key);
    let hashed = request_hash("/v1/jobs", Some(&req));
    let jid = job_id.clone();
    let (job, is_new) = services
        .blocking(move |svc| {
            submit_placed_job(&svc, &jid, &hashed, |busy| {
                build_new_job_spec(
                    &svc,
                    &caller.project_id,
                    &caller.key_id,
                    &jid,
                    &hashed,
                    &req,
                    busy,
                )
            })
        })
        .await?;
    if matches!(job.state, JobState::Creating | JobState::Queued) {
        services.tick_after_change().await;
    }
    let answer = services
        .blocking(move |svc| read_job_answer(&svc, &job_id, false))
        .await?;
    let status = if is_new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(answer)).into_response())
}

fn build_new_job_spec(
    svc: &Services,
    project_id: &str,
    key_id: &str,
    job_id: &str,
    hashed: &str,
    req: &JobRequest,
    busy: &BTreeSet<String>,
) -> ServerResult<(JobSpec, bool)> {
    let filter = PlacementFilter {
        pool: req.pool.as_ref().map(AsRef::as_ref),
        provider: req.provider,
        region: req.region.as_ref().map(AsRef::as_ref),
        gpu: req.gpu.as_ref().map(AsRef::as_ref),
        session_minutes: None,
    };
    let choice = choose_pool(svc, &filter, project_id, WorkerKind::Render, busy)?;
    let timeout = req
        .frame_timeout_seconds
        .map_or(svc.settings.frame_timeout_seconds, |v| {
            u64::try_from(i64::from(v)).unwrap_or(svc.settings.frame_timeout_seconds)
        });
    require_job_limits(svc, req.frames.len(), timeout)?;
    require_scene(svc, project_id, req.scene_sha256.as_ref())?;
    let max_workers = svc
        .settings
        .pool(&choice.pool_id)
        .map_or(1, |p| usize::try_from(p.max_workers).unwrap_or(1));
    let default_chunk = usize::try_from(svc.settings.chunk_frames).unwrap_or(10);
    let chunk_frames = choose_chunk_frames(req.frames.len(), max_workers, default_chunk)?;
    let spec = JobSpec {
        job_id: job_id.to_owned(),
        project_id: project_id.to_owned(),
        key_id: key_id.to_owned(),
        label: req.label.as_ref().map(ToString::to_string),
        request_hash: hashed.to_owned(),
        scene_sha256: req.scene_sha256.to_string(),
        frames: req.frames.clone(),
        chunk_frames,
        render: to_core_render(&req.render),
        allow_scripts: req.allow_scripts,
        frame_timeout_seconds: timeout,
        pool_id: choice.pool_id,
        pool_reason: choice.reason,
        image: choice.image,
        api_url: svc.settings.public_url.clone(),
        test: false,
        retry_of: None,
        created_at: svc.now(),
    };
    Ok((spec, choice.require_free_single_slot))
}

pub async fn retry(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_job): Path<String>,
    body: Body,
) -> ServerResult<Response> {
    let caller = project_key(&services, &headers, &[Scope::Render]).await?;
    let old_id: JobId = parse_id(&raw_job, "job")?;
    let old_str = old_id.to_string();
    let own = Caller {
        key_id: caller.key_id.clone(),
        role: CallerRole::Project(caller.project_id.clone()),
    };
    let old_job = services
        .blocking(move |svc| visible_job(&svc, &own, &old_str))
        .await?;
    let key = idempotency_key(&headers)?;
    let req: Option<RetryRequest> =
        read_optional_json_body(body, services.settings.max_request_bytes).await?;
    let new_id = job_id_for(&caller.project_id, &key);
    let hashed = request_hash(&format!("/v1/jobs/{old_id}/retry"), req.as_ref());
    let nid = new_id.clone();
    let (job, is_new) = services
        .blocking(move |svc| {
            let has_override = req.as_ref().is_some_and(|r| {
                r.auto == Some(true)
                    || r.pool.is_some()
                    || r.provider.is_some()
                    || r.region.is_some()
                    || r.gpu.is_some()
            });
            submit_placed_job(&svc, &nid, &hashed, |busy| {
                build_retry_spec(
                    &svc,
                    &RetryInput {
                        old: &old_job,
                        project_id: &caller.project_id,
                        key_id: &caller.key_id,
                        new_id: &nid,
                        hashed: &hashed,
                        req: req.as_ref(),
                        has_override,
                    },
                    busy,
                )
            })
        })
        .await?;
    if matches!(job.state, JobState::Creating | JobState::Queued) {
        services.tick_after_change().await;
    }
    let answer = services
        .blocking(move |svc| read_job_answer(&svc, &new_id, false))
        .await?;
    let status = if is_new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(answer)).into_response())
}

struct RetryInput<'a> {
    old: &'a Job,
    project_id: &'a str,
    key_id: &'a str,
    new_id: &'a str,
    hashed: &'a str,
    req: Option<&'a RetryRequest>,
    has_override: bool,
}

fn build_retry_spec(
    services: &Services,
    input: &RetryInput<'_>,
    busy: &BTreeSet<String>,
) -> ServerResult<(JobSpec, bool)> {
    let old = input.old;
    if !old.state.ended() {
        return Err(ApiError::refusal(Refusal::WrongState, "this job has not ended yet").into());
    }
    if old.frames_done == old.frames_total {
        return Err(ApiError::refusal(
            Refusal::WrongState,
            "this job has every frame: nothing is missing",
        )
        .into());
    }
    let spec = services
        .state
        .read_job_spec(&old.job_id)?
        .ok_or_else(|| ApiError::not_found("job"))?;
    let missing = missing_frames(services, &spec)?;
    require_job_limits(services, missing.len(), spec.frame_timeout_seconds)?;
    let (pool_id, pool_reason, require_free, image) =
        retry_placement(services, input, &spec, busy)?;
    require_scene(services, input.project_id, &spec.scene_sha256)?;
    let max_workers = services
        .settings
        .pool(&pool_id)
        .map_or(1, |p| usize::try_from(p.max_workers).unwrap_or(1));
    let default_chunk = usize::try_from(services.settings.chunk_frames).unwrap_or(10);
    let chunk_frames = choose_chunk_frames(missing.len(), max_workers, default_chunk)?;
    let new_spec = JobSpec {
        job_id: input.new_id.to_owned(),
        key_id: input.key_id.to_owned(),
        request_hash: input.hashed.to_owned(),
        frames: missing,
        chunk_frames,
        pool_id,
        pool_reason,
        image,
        api_url: services.settings.public_url.clone(),
        test: false,
        retry_of: Some(old.job_id.clone()),
        created_at: services.now(),
        ..spec
    };
    Ok((new_spec, require_free))
}

fn missing_frames(services: &Services, spec: &JobSpec) -> ServerResult<Vec<FrameNumber>> {
    let done: BTreeSet<FrameNumber> = read_all_chunks(services, spec)?
        .into_iter()
        .flat_map(|c| c.frames)
        .filter(|f| f.state == FrameState::Done)
        .map(|f| f.number)
        .collect();
    Ok(spec
        .frames
        .iter()
        .copied()
        .filter(|n| !done.contains(n))
        .collect())
}

fn retry_placement(
    services: &Services,
    input: &RetryInput<'_>,
    spec: &JobSpec,
    busy: &BTreeSet<String>,
) -> ServerResult<(String, String, bool, brender_core::models::PinnedImage)> {
    if input.has_override
        && let Some(r) = input.req
    {
        let filter = PlacementFilter {
            pool: r.pool.as_ref().map(AsRef::as_ref),
            provider: r.provider,
            region: r.region.as_ref().map(AsRef::as_ref),
            gpu: r.gpu.as_ref().map(AsRef::as_ref),
            session_minutes: None,
        };
        let choice = choose_pool(
            services,
            &filter,
            input.project_id,
            WorkerKind::Render,
            busy,
        )?;
        Ok((
            choice.pool_id,
            choice.reason,
            choice.require_free_single_slot,
            choice.image,
        ))
    } else {
        let image = default_image(services, &spec.pool_id)?;
        Ok((spec.pool_id.clone(), String::new(), false, image))
    }
}

pub async fn list_jobs(
    State(services): State<Services>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> ServerResult<Json<JobList>> {
    let caller = project_or_admin_key(&services, &headers, &[Scope::Render]).await?;
    let limit = query.limit.unwrap_or(100);
    if !(1..=100).contains(&limit) {
        return Err(ApiError::invalid_request("limit: must be between 1 and 100").into());
    }
    let list = services
        .blocking(move |svc| {
            let page = svc
                .state
                .list_jobs(caller.project_id(), query.page.as_deref(), limit)?;
            let jobs = page
                .items
                .iter()
                .map(|job| {
                    Ok(JobSummary {
                        job_id: job.job_id.parse().map_err(|_| ApiError::unavailable())?,
                        project_id: job
                            .project_id
                            .parse()
                            .map_err(|_| ApiError::unavailable())?,
                        label: job
                            .label
                            .as_deref()
                            .map(|l| l.parse().map_err(|_| ApiError::unavailable()))
                            .transpose()?,
                        state: job.state,
                        waiting: job.waiting,
                        waiting_detail: waiting_detail(&svc, job)?,
                        pool: job.pool_id.parse().map_err(|_| ApiError::unavailable())?,
                        created_at: job.created_at,
                        ended_at: job.ended_at,
                    })
                })
                .collect::<ServerResult<Vec<_>>>()?;
            Ok(JobList {
                jobs,
                next_page: page.next_page,
            })
        })
        .await?;
    Ok(Json(list))
}

pub async fn watch_job(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_job): Path<String>,
    Query(query): Query<WatchQuery>,
) -> ServerResult<Json<JobAnswer>> {
    let caller = project_or_admin_key(&services, &headers, &[Scope::Render]).await?;
    let job_id: JobId = parse_id(&raw_job, "job")?;
    let wait_secs = check_wait_params(query.cursor.as_deref(), query.wait_seconds)?;
    let include_times = query.cursor.is_none() && wait_secs == 0;
    let mut key_listener = services.bell.listen(&key_bell_topic(&caller.key_id));
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    let poll = Duration::from_millis(services.settings.job_poll_ms);
    loop {
        let c = caller.clone();
        let jid = job_id.to_string();
        let answer = services
            .blocking(move |svc| {
                require_active_key(&svc, &c.key_id)?;
                let job = visible_job(&svc, &c, &jid)?;
                let spec = svc
                    .state
                    .read_job_spec(&jid)?
                    .ok_or_else(|| ApiError::not_found("job"))?;
                build_job_answer(&svc, &job, &spec, include_times)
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
        let left = deadline.saturating_duration_since(now);
        key_listener.wait(poll.min(left)).await;
    }
}

pub async fn cancel(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_job): Path<String>,
) -> ServerResult<Json<JobAnswer>> {
    let caller = project_or_admin_key(&services, &headers, &[Scope::Render]).await?;
    let job_id: JobId = parse_id(&raw_job, "job")?;
    let jid = job_id.to_string();
    let job = services
        .blocking(move |svc| {
            let _ = visible_job(&svc, &caller, &jid)?;
            value_of(svc.state.cancel_job(&jid)?)
        })
        .await?;
    if !job.state.ended() {
        services.tick_after_change().await;
    }
    let jid = job_id.to_string();
    let answer = services
        .blocking(move |svc| read_job_answer(&svc, &jid, false))
        .await?;
    Ok(Json(answer))
}

pub async fn list_frames(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_job): Path<String>,
    Query(query): Query<FramesQuery>,
) -> ServerResult<Json<FrameList>> {
    let caller = project_or_admin_key(&services, &headers, &[Scope::Render]).await?;
    let job_id: JobId = parse_id(&raw_job, "job")?;
    let limit = query.limit.unwrap_or(100);
    if !(1..=100).contains(&limit) {
        return Err(ApiError::invalid_request("limit: must be between 1 and 100").into());
    }
    if query.after.is_some_and(|n| n < 0) {
        return Err(ApiError::invalid_request("after: must be non-negative").into());
    }
    let jid = job_id.to_string();
    let list = services
        .blocking(move |svc| build_frame_list(&svc, &caller, &jid, query.after, limit))
        .await?;
    Ok(Json(list))
}

pub async fn read_manifest(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_job): Path<String>,
) -> ServerResult<Json<Download>> {
    let caller = project_or_admin_key(&services, &headers, &[Scope::Render]).await?;
    let job_id: JobId = parse_id(&raw_job, "job")?;
    let jid = job_id.to_string();
    let download = services
        .blocking(move |svc| {
            let job = visible_job(&svc, &caller, &jid)?;
            if !job.state.ended() {
                return Err(
                    ApiError::refusal(Refusal::WrongState, "this job has not ended yet").into(),
                );
            }
            let Some(manifest) = job.manifest.as_ref().filter(|_| has_files(&job)) else {
                return Err(ApiError::not_found("manifest").into());
            };
            signed_download(&svc, manifest)
        })
        .await?;
    Ok(Json(download))
}

fn visible_job(services: &Services, caller: &Caller, job_id: &str) -> ServerResult<Job> {
    let job = services
        .state
        .read_job(job_id)?
        .ok_or_else(|| ApiError::not_found("job"))?;
    caller.must_see(&job.project_id, "job")?;
    Ok(job)
}

fn read_job_answer(
    services: &Services,
    job_id: &str,
    include_times: bool,
) -> ServerResult<JobAnswer> {
    let job = services
        .state
        .read_job(job_id)?
        .ok_or_else(|| ApiError::not_found("job"))?;
    let spec = services
        .state
        .read_job_spec(job_id)?
        .ok_or_else(|| ApiError::not_found("job"))?;
    build_job_answer(services, &job, &spec, include_times)
}

struct LiveFrameCounts {
    done: u64,
    failed: u64,
    render_ms: u64,
    timed: u64,
}

fn live_frame_counts(job: &Job, leased: &[Chunk]) -> LiveFrameCounts {
    let mut counts = LiveFrameCounts {
        done: job.frames_done,
        failed: job.frames_failed,
        render_ms: job.timing.render_ms,
        timed: job.timing.frames_timed,
    };
    for chunk in leased {
        if let Some(lease) = &chunk.lease {
            for frame in &chunk.frames {
                if lease.order.contains(&frame.number) {
                    if let Some(res) = &frame.result {
                        counts.done = counts.done.saturating_add(1);
                        counts.timed = counts.timed.saturating_add(1);
                        counts.render_ms = counts
                            .render_ms
                            .saturating_add(i64::from(res.render_ms).unsigned_abs());
                    } else if frame.state == FrameState::Failed {
                        counts.failed = counts.failed.saturating_add(1);
                    }
                }
            }
        }
    }
    counts
}

fn job_cost_and_limits(
    services: &Services,
    job: &Job,
    counts: &LiveFrameCounts,
) -> ServerResult<(
    brender_protocol::client::WorkCost,
    Option<brender_protocol::client::LimitsLeft>,
)> {
    let open_frames = if job.outcome.is_some() {
        0
    } else {
        job.frames_total
            .saturating_sub(counts.done)
            .saturating_sub(counts.failed)
            .saturating_sub(job.frames_skipped)
    };
    let money = read_money(services)?;
    let cost = with_forecast(
        services,
        cost_so_far(services, &job.job_id, job.ended_at)?,
        &job.pool_id,
        open_frames,
        counts.render_ms,
        counts.timed,
        Some(&money),
    );
    let for_money = matches!(
        job.waiting,
        Some(WaitingReason::DailyLimit | WaitingReason::MonthlyLimit)
    );
    let left = for_money
        .then(|| limits_left(&services.settings, Some(&money)))
        .flatten();
    Ok((cost, left))
}

fn parse_job_progress(job: &Job, counts: &LiveFrameCounts) -> ServerResult<Progress> {
    Ok(Progress {
        total: Positive::try_from(
            i64::try_from(job.frames_total).map_err(|_| ApiError::unavailable())?,
        )
        .map_err(|_| ApiError::unavailable())?,
        done: Count::try_from(i64::try_from(counts.done).unwrap_or(0)).unwrap_or_default(),
        failed: Count::try_from(i64::try_from(counts.failed).unwrap_or(0)).unwrap_or_default(),
        skipped: Count::try_from(i64::try_from(job.frames_skipped).unwrap_or(0))
            .unwrap_or_default(),
    })
}

fn job_files_until(services: &Services, job: &Job) -> Option<UtcTime> {
    let end = has_files(job).then_some(job.ended_at).flatten()?;
    end.checked_add(Duration::from_secs(
        services.settings.frames_days.saturating_mul(86_400),
    ))
    .ok()
}

fn build_job_answer(
    services: &Services,
    job: &Job,
    spec: &JobSpec,
    include_times: bool,
) -> ServerResult<JobAnswer> {
    let (job, leased) = with_leased_chunks(services, job.clone())?;
    let counts = live_frame_counts(&job, &leased);
    let (cost, limits_left_val) = job_cost_and_limits(services, &job, &counts)?;
    let frame_times = if include_times {
        compute_frame_times(services, spec)?
    } else {
        None
    };
    let mut answer = JobAnswer {
        job_id: job.job_id.parse().map_err(|_| ApiError::unavailable())?,
        project_id: job
            .project_id
            .parse()
            .map_err(|_| ApiError::unavailable())?,
        label: job
            .label
            .as_deref()
            .map(|l| l.parse().map_err(|_| ApiError::unavailable()))
            .transpose()?,
        state: job.state,
        waiting: job.waiting,
        waiting_detail: waiting_detail(services, &job)?,
        failure: job.failure.clone(),
        limits_left: limits_left_val,
        pool: job.pool_id.parse().map_err(|_| ApiError::unavailable())?,
        pool_reason: spec.pool_reason.clone(),
        image: to_wire_pinned_image(&spec.image)?,
        scene_sha256: job
            .scene_sha256
            .parse()
            .map_err(|_| ApiError::unavailable())?,
        format: spec.render.format,
        retry_of: spec
            .retry_of
            .as_deref()
            .map(|id| id.parse().map_err(|_| ApiError::unavailable()))
            .transpose()?,
        retry_warning: retry_warning(services, spec),
        frames: parse_job_progress(&job, &counts)?,
        cost,
        frame_times,
        created_at: job.created_at,
        ended_at: job.ended_at,
        files_until: job_files_until(services, &job),
        cursor: String::new(),
    };
    answer.cursor = compute_cursor(&answer);
    Ok(answer)
}

fn with_leased_chunks(services: &Services, mut job: Job) -> ServerResult<(Job, Vec<Chunk>)> {
    while !job.leased_chunks.is_empty() {
        let indexes: Vec<u64> = job.leased_chunks.iter().map(|c| c.index).collect();
        let chunks = services.state.read_chunks(&job.job_id, &indexes)?;
        let again = services
            .state
            .read_job(&job.job_id)?
            .ok_or_else(|| ApiError::not_found("job"))?;
        if again == job {
            return Ok((job, chunks));
        }
        job = again;
    }
    Ok((job, Vec::new()))
}

fn waiting_detail(services: &Services, job: &Job) -> ServerResult<Option<String>> {
    if job.state.ended() || job.waiting != Some(WaitingReason::WaitingForCapacity) {
        return Ok(None);
    }
    let Some(pool) = services.settings.pool(&job.pool_id) else {
        return Ok(None);
    };
    if pool.backend == Backend::Metal {
        let host = services.state.read_host(&pool.pool_id)?;
        if host
            .as_ref()
            .is_none_or(|h| !is_host_fresh(h, services.now(), &services.settings))
        {
            return Ok(Some("this Mac is offline".into()));
        }
        if host.is_some_and(|h| h.paused) {
            return Ok(Some("this Mac is paused".into()));
        }
    }
    Ok(None)
}

fn retry_warning(services: &Services, spec: &JobSpec) -> String {
    let Some(parent_id) = &spec.retry_of else {
        return String::new();
    };
    let Ok(Some(parent)) = services.state.read_job_spec(parent_id) else {
        return "could not compare renderer or image with parent job".into();
    };
    let mut diffs = Vec::new();
    if spec.image.blender_version != parent.image.blender_version {
        diffs.push(format!(
            "Blender version changed from {} to {}",
            parent.image.blender_version, spec.image.blender_version
        ));
    } else if spec.image.digest != parent.image.digest {
        diffs.push("worker image digest changed".into());
    }
    if diffs.is_empty() {
        String::new()
    } else {
        format!("output may differ from parent job: {}", diffs.join("; "))
    }
}

fn compute_frame_times(services: &Services, spec: &JobSpec) -> ServerResult<Option<FrameTimes>> {
    let chunks = read_all_chunks(services, spec)?;
    let results: Vec<(FrameNumber, &brender_core::models::FrameResult)> = chunks
        .iter()
        .flat_map(|c| c.frames.iter())
        .filter_map(|f| f.result.as_ref().map(|r| (f.number, r)))
        .collect();
    if results.is_empty() {
        return Ok(None);
    }
    let median = |extract: fn(&FrameParts) -> Option<Milliseconds>| -> Option<Milliseconds> {
        let mut vals: Vec<i64> = results
            .iter()
            .filter_map(|(_, r)| r.parts.as_ref().and_then(extract).map(i64::from))
            .collect();
        if vals.is_empty() {
            return None;
        }
        vals.sort_unstable();
        vals.get((vals.len() - 1) / 2)
            .copied()
            .and_then(|v| Milliseconds::try_from(v).ok())
    };
    let middle = FrameParts {
        prepare_ms: median(|p| p.prepare_ms),
        sampling_ms: median(|p| p.sampling_ms),
        save_ms: median(|p| p.save_ms),
        upload_ms: median(|p| p.upload_ms),
    };
    if middle == FrameParts::default() {
        return Ok(None);
    }
    let Some(&(slowest_frame, slowest)) = results.iter().max_by_key(|(_, r)| r.render_ms) else {
        return Ok(None);
    };
    Ok(Some(FrameTimes {
        middle,
        slowest_frame,
        slowest_render_ms: slowest.render_ms,
    }))
}

fn build_frame_list(
    services: &Services,
    caller: &Caller,
    job_id: &str,
    after: Option<i64>,
    limit: usize,
) -> ServerResult<FrameList> {
    let job = visible_job(services, caller, job_id)?;
    let spec = services
        .state
        .read_job_spec(job_id)?
        .ok_or_else(|| ApiError::not_found("job"))?;
    let start = match after {
        None => 0,
        Some(n) => spec.frames.partition_point(|&f| i64::from(f) <= n),
    };
    let end = start.saturating_add(limit).min(spec.frames.len());
    let numbers = spec.frames.get(start..end).unwrap_or(&[]);
    let first_chunk = start / spec.chunk_frames;
    let last_chunk = end.div_ceil(spec.chunk_frames);
    let indexes: Vec<u64> = (first_chunk..last_chunk)
        .filter_map(|i| u64::try_from(i).ok())
        .collect();
    let mut stored: BTreeMap<FrameNumber, Frame> = BTreeMap::new();
    for batch in indexes.chunks(CHUNKS_AT_ONCE) {
        for chunk in services.state.read_chunks(job_id, batch)? {
            for frame in chunk.frames {
                stored.insert(frame.number, frame);
            }
        }
    }
    let mut frames = Vec::with_capacity(numbers.len());
    for &number in numbers {
        let frame = stored.get(&number);
        let state = match frame.map_or(FrameState::Missing, |f| f.state) {
            FrameState::Missing if job.state.ended() => WireFrameState::Skipped,
            FrameState::Missing => WireFrameState::Missing,
            FrameState::Done => WireFrameState::Done,
            FrameState::Failed => WireFrameState::Failed,
            FrameState::Skipped => WireFrameState::Skipped,
        };
        let download = match frame.and_then(|f| f.result.as_ref()) {
            Some(res) if has_files(&job) => Some(signed_download(services, &res.object)?),
            _ => None,
        };
        frames.push(FrameAnswer {
            number,
            state,
            error: frame.map_or_default(|f| f.last_error.clone()),
            download,
            render_ms: frame.and_then(|f| f.result.as_ref().map(|r| r.render_ms)),
        });
    }
    let next_after = (end < spec.frames.len())
        .then(|| numbers.last().copied())
        .flatten();
    Ok(FrameList { frames, next_after })
}

fn has_files(job: &Job) -> bool {
    !job.state.ended() || job.cleanup_at.is_some()
}

fn to_core_render(render: &RenderSettingsIn) -> RenderSettings {
    RenderSettings {
        width: render.width,
        height: render.height,
        samples: render.samples,
        camera: render.camera.clone(),
        format: render.format.unwrap_or(ImageFormat::Png),
    }
}
