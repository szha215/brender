use axum::{Json, body::Body, extract::State, http::HeaderMap};
use brender_core::{
    models::{
        EndReason, JobFailure, Outcome, Phases, Refusal, SecretString, Work, Worker, WorkerReport,
    },
    tokens::hash_secret,
    transitions::{
        chunks::{Claim, ClaimRequest, Commit, FrameCall, LeaseId, decide_frame_upload},
        workers::{End, Registration},
    },
};
use brender_protocol::{
    FRAME_PARTS_HEADER, SERVED_WORKER_PROTOCOLS,
    types::{Count, Positive},
    wire::{Download, FrameParts, FramePartsIn, HttpError, ImageFormat, PhasesIn, SignedUpload},
    worker::{
        ChunkWork, ClaimAnswer, ClaimRequest as WireClaimRequest, EndRequest, FrameCommitRequest,
        FrameFailureAnswer, FrameFailureRequest, FrameUploadRequest, HeartbeatRequest,
        RegisterAnswer, RegisterRequest, WorkAssignment, WorkerEndReason,
    },
};
use serde_json::{Value, json};

use super::read_json_body;
use crate::{
    auth::{start_token, worker_token},
    error::{ApiError, ServerResult, value_of},
    localfs::secret_url,
    services::Services,
};

const MAX_PARTS_CHARS: usize = 200;

pub async fn register(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<RegisterAnswer>> {
    let worker = start_token(&services, &headers).await?;
    let req: RegisterRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    if !SERVED_WORKER_PROTOCOLS.contains(&i64::from(req.protocol)) {
        return Err(
            ApiError::http(HttpError::ProtocolNotServed, "this version is not served").into(),
        );
    }
    let answer = services
        .blocking(move |svc| {
            let reg = Registration {
                start_token_hash: worker.start_token_hash.expose(),
                worker_token_hash: SecretString::new(hash_secret(
                    req.worker_secret.expose().as_ref(),
                )),
                uptime_ms: req.uptime_ms,
            };
            let registered = value_of(svc.state.register_worker(
                &worker.worker_id,
                reg,
                svc.now(),
            )?)?;
            let _ = svc.publish_fleet_sync();
            build_register_answer(&svc, &registered)
        })
        .await?;
    Ok(Json(answer))
}

fn work_assignment_for(
    services: &Services,
    worker: &Worker,
) -> ServerResult<(String, String, bool, WorkAssignment)> {
    match &worker.work {
        Work::Job(job_id) => {
            let spec = services
                .state
                .read_job_spec(job_id)?
                .ok_or_else(|| ApiError::not_found("job"))?;
            let work = WorkAssignment::Render {
                job_id: spec.job_id.parse().map_err(|_| ApiError::unavailable())?,
                render: spec.render.clone(),
                frame_timeout_seconds: Positive::try_from(
                    i64::try_from(spec.frame_timeout_seconds)
                        .map_err(|_| ApiError::unavailable())?,
                )
                .map_err(|_| ApiError::unavailable())?,
            };
            Ok((spec.project_id, spec.scene_sha256, spec.allow_scripts, work))
        }
        Work::Session(session_id) => {
            let session = services
                .state
                .read_session(session_id)?
                .ok_or_else(|| ApiError::not_found("session"))?;
            let work = WorkAssignment::Session {
                session_id: session
                    .session_id
                    .parse()
                    .map_err(|_| ApiError::unavailable())?,
                generation: Positive::try_from(
                    i64::try_from(session.generation).map_err(|_| ApiError::unavailable())?,
                )
                .map_err(|_| ApiError::unavailable())?,
                idle_seconds: Positive::try_from(
                    i64::try_from(services.settings.session_idle_seconds)
                        .map_err(|_| ApiError::unavailable())?,
                )
                .map_err(|_| ApiError::unavailable())?,
            };
            Ok((
                session.project_id,
                session.scene_sha256,
                session.allow_scripts,
                work,
            ))
        }
    }
}

fn build_register_answer(services: &Services, worker: &Worker) -> ServerResult<RegisterAnswer> {
    let settings = &services.settings;
    let pool = settings
        .pool(&worker.pool_id)
        .ok_or_else(|| ApiError::refusal(Refusal::SceneMissing, "the scene is gone"))?;
    let (project_id, scene_sha256, allow_scripts, work) = work_assignment_for(services, worker)?;
    let scene = services
        .state
        .read_scene(&project_id, &scene_sha256)?
        .and_then(|s| s.object)
        .ok_or_else(|| ApiError::refusal(Refusal::SceneMissing, "the scene is gone"))?;
    let url = services
        .blobs
        .sign_get(&scene, settings.scene_url_seconds, services.now())?;
    Ok(RegisterAnswer {
        time_limit_seconds: Positive::try_from(
            i64::try_from(worker.time_limit_seconds).map_err(|_| ApiError::unavailable())?,
        )
        .map_err(|_| ApiError::unavailable())?,
        heartbeat_seconds: Positive::try_from(
            i64::try_from(settings.heartbeat_seconds).map_err(|_| ApiError::unavailable())?,
        )
        .map_err(|_| ApiError::unavailable())?,
        api_unreachable_seconds: Positive::try_from(
            i64::try_from(settings.api_unreachable_seconds).map_err(|_| ApiError::unavailable())?,
        )
        .map_err(|_| ApiError::unavailable())?,
        renders_on: pool.renders_on(),
        allow_scripts,
        scene: Download {
            url: secret_url(url)?,
            size: Count::try_from(i64::try_from(scene.size).map_err(|_| ApiError::unavailable())?)
                .map_err(|_| ApiError::unavailable())?,
            md5: scene.md5.parse().map_err(|_| ApiError::unavailable())?,
        },
        scene_sha256: scene_sha256.parse().map_err(|_| ApiError::unavailable())?,
        work,
    })
}

pub async fn heartbeat(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<Value>> {
    let worker = worker_token(&services, &headers, false).await?;
    let req: HeartbeatRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    services
        .blocking(move |svc| {
            let (phases, lease) = match req {
                HeartbeatRequest::Idle { phases } => (to_phases(&phases), None),
                HeartbeatRequest::Leased {
                    phases,
                    lease,
                    current_frame,
                } => (
                    to_phases(&phases),
                    Some((
                        LeaseId {
                            index: u64::try_from(i64::from(lease.chunk_index))
                                .map_err(|_| ApiError::invalid_request("chunk_index"))?,
                            epoch: u64::try_from(i64::from(lease.epoch))
                                .map_err(|_| ApiError::invalid_request("epoch"))?,
                        },
                        current_frame,
                    )),
                ),
            };
            value_of(
                svc.state
                    .heartbeat(&worker.worker_id, &phases, lease, svc.now())?,
            )?;
            let _ = svc.publish_fleet_sync();
            Ok(())
        })
        .await?;
    Ok(Json(json!({})))
}

pub async fn claim(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<ClaimAnswer>> {
    let worker = worker_token(&services, &headers, false).await?;
    let req: WireClaimRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let (answer, should_tick) = services
        .blocking(move |svc| {
            let previous = req
                .previous
                .map(|l| {
                    Ok::<_, ApiError>(LeaseId {
                        index: u64::try_from(i64::from(l.chunk_index))
                            .map_err(|_| ApiError::invalid_request("chunk_index"))?,
                        epoch: u64::try_from(i64::from(l.epoch))
                            .map_err(|_| ApiError::invalid_request("epoch"))?,
                    })
                })
                .transpose()?;
            let claimed = value_of(svc.state.claim_chunk(
                &worker.worker_id,
                ClaimRequest {
                    claim_id: req.claim_id.as_ref(),
                    previous,
                    now: svc.now(),
                },
            )?)?;
            let _ = svc.publish_fleet_sync();
            match claimed {
                Claim::End(reason) => Ok((ClaimAnswer::End(reason), true)),
                Claim::Chunk(chunk) => {
                    let lease = chunk.lease.ok_or_else(ApiError::unavailable)?;
                    let work = ChunkWork {
                        chunk_index: Count::try_from(
                            i64::try_from(chunk.index).map_err(|_| ApiError::unavailable())?,
                        )
                        .map_err(|_| ApiError::unavailable())?,
                        epoch: Positive::try_from(
                            i64::try_from(chunk.epoch).map_err(|_| ApiError::unavailable())?,
                        )
                        .map_err(|_| ApiError::unavailable())?,
                        frames: lease.order,
                    };
                    Ok((ClaimAnswer::Chunk(work), false))
                }
            }
        })
        .await?;
    if should_tick {
        services.tick_after_change().await;
    }
    Ok(Json(answer))
}

pub async fn upload_frame(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<SignedUpload>> {
    let worker = worker_token(&services, &headers, false).await?;
    let req: FrameUploadRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let signed = services
        .blocking(move |svc| {
            let job_id = job_of(&worker)?;
            let idx = u64::try_from(i64::from(req.chunk_index))
                .map_err(|_| ApiError::invalid_request("chunk_index"))?;
            let epoch = u64::try_from(i64::from(req.epoch))
                .map_err(|_| ApiError::invalid_request("epoch"))?;
            let job = svc
                .state
                .read_job(job_id)?
                .ok_or_else(|| ApiError::not_found("job"))?;
            let chunks = svc.state.read_chunks(job_id, &[idx])?;
            let chunk = chunks
                .first()
                .ok_or_else(|| ApiError::refusal(Refusal::LeaseLost, "chunk not found"))?;
            let call = FrameCall {
                worker_id: &worker.worker_id,
                lease: LeaseId { index: idx, epoch },
                frame: req.frame,
                now: svc.now(),
            };
            value_of(decide_frame_upload(&job, chunk, call).outcome)?;
            let size = u64::try_from(i64::from(req.size))
                .map_err(|_| ApiError::invalid_request("size"))?;
            let limit = svc.settings.max_frame_bytes;
            if size > limit {
                return Err(
                    ApiError::too_large(format!("a frame has at most {limit} bytes")).into(),
                );
            }
            let key = frame_key(&svc, job_id, req.frame, req.attempt_id.as_ref())?;
            svc.blobs.sign_put(
                &key,
                size,
                req.md5.as_ref(),
                svc.settings.url_seconds,
                svc.now(),
            )
        })
        .await?;
    Ok(Json(signed))
}

pub async fn commit_frame(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<Value>> {
    let worker = worker_token(&services, &headers, false).await?;
    let parts_raw = headers
        .get(FRAME_PARTS_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let req: FrameCommitRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let scale_out = services
        .blocking(move |svc| {
            let job_id = job_of(&worker)?;
            let idx = u64::try_from(i64::from(req.chunk_index))
                .map_err(|_| ApiError::invalid_request("chunk_index"))?;
            let epoch = u64::try_from(i64::from(req.epoch))
                .map_err(|_| ApiError::invalid_request("epoch"))?;
            let size = u64::try_from(i64::from(req.size))
                .map_err(|_| ApiError::invalid_request("size"))?;
            let key = frame_key(&svc, job_id, req.frame, req.attempt_id.as_ref())?;
            let stored = svc
                .blobs
                .stat(&key)?
                .filter(|s| s.size == size && s.md5 == req.md5.as_ref())
                .ok_or_else(|| {
                    ApiError::refusal(Refusal::ObjectMismatch, "storage does not hold this file")
                })?;
            let call = FrameCall {
                worker_id: &worker.worker_id,
                lease: LeaseId { index: idx, epoch },
                frame: req.frame,
                now: svc.now(),
            };
            let commit = Commit {
                attempt_id: req.attempt_id.to_string(),
                stored,
                render_ms: req.render_ms,
                next_frame: req.next_frame,
                parts: parse_frame_parts(parts_raw.as_deref()),
            };
            let outcome = svc.state.commit_frame(job_id, call, commit)?;
            let committed = value_of(outcome)?;
            let _ = svc.publish_fleet_sync();
            Ok(committed.scale_out)
        })
        .await?;
    if scale_out {
        services.tick_after_change().await;
    }
    Ok(Json(json!({})))
}

pub async fn report_failure(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<FrameFailureAnswer>> {
    let worker = worker_token(&services, &headers, false).await?;
    let req: FrameFailureRequest =
        read_json_body(body, services.settings.max_request_bytes).await?;
    let may_try_again = services
        .blocking(move |svc| {
            let job_id = job_of(&worker)?;
            let idx = u64::try_from(i64::from(req.chunk_index))
                .map_err(|_| ApiError::invalid_request("chunk_index"))?;
            let epoch = u64::try_from(i64::from(req.epoch))
                .map_err(|_| ApiError::invalid_request("epoch"))?;
            let call = FrameCall {
                worker_id: &worker.worker_id,
                lease: LeaseId { index: idx, epoch },
                frame: req.frame,
                now: svc.now(),
            };
            let failed = value_of(svc.state.report_frame_failure(
                job_id,
                call,
                req.attempt_id.to_string(),
                &req.error,
            )?)?;
            Ok(failed.may_try_again)
        })
        .await?;
    Ok(Json(FrameFailureAnswer { may_try_again }))
}

pub async fn end(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<Value>> {
    let worker = worker_token(&services, &headers, true).await?;
    let req: EndRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let should_tick = services
        .blocking(move |svc| {
            let end = End {
                reason: map_end_reason(req.reason),
                report: WorkerReport {
                    phases: to_phases(&req.report.phases),
                    unfinished_frame_ms: req.report.unfinished_frame_ms,
                    failure: req.report.failure.map(|f| JobFailure {
                        reason: f.reason,
                        message: f.message,
                        frame: f.frame,
                        output_tail: f.output_tail,
                        needed_nano_usd: f.needed_nano_usd,
                    }),
                    message: req.report.message,
                },
                machine_ended: false,
            };
            let outcome = svc.state.end_worker(&worker.worker_id, &end, svc.now())?;
            let repeated = matches!(outcome, Outcome::Done { repeated: true, .. });
            let ended = value_of(outcome)?;
            if let Work::Session(sid) = &ended.work {
                svc.bell.ring(sid);
            }
            Ok(!repeated)
        })
        .await?;
    if should_tick {
        services.tick_after_change().await;
    }
    Ok(Json(json!({})))
}

fn job_of(worker: &Worker) -> ServerResult<&str> {
    match &worker.work {
        Work::Job(id) => Ok(id),
        Work::Session(_) => {
            Err(ApiError::refusal(Refusal::WrongState, "a session worker renders no frames").into())
        }
    }
}

fn frame_key(
    services: &Services,
    job_id: &str,
    frame: brender_core::models::FrameNumber,
    attempt_id: &str,
) -> ServerResult<String> {
    let spec = services
        .state
        .read_job_spec(job_id)?
        .ok_or_else(|| ApiError::not_found("job"))?;
    let ext = match spec.render.format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::Webp => "webp",
        ImageFormat::Exr => "exr",
    };
    Ok(format!("jobs/{job_id}/frames/{frame}/{attempt_id}.{ext}"))
}

fn parse_frame_parts(raw: Option<&str>) -> Option<FrameParts> {
    let raw = raw?;
    if raw.len() > MAX_PARTS_CHARS {
        return None;
    }
    let parsed: FramePartsIn = serde_json::from_str(raw).ok()?;
    Some(FrameParts {
        prepare_ms: parsed.prepare_ms,
        sampling_ms: parsed.sampling_ms,
        save_ms: parsed.save_ms,
        upload_ms: parsed.upload_ms,
    })
}

fn to_phases(phases: &PhasesIn) -> Phases {
    Phases {
        starting_ms: phases.starting_ms,
        loading_ms: phases.loading_ms,
        rendering_ms: phases.rendering_ms,
        uploading_ms: phases.uploading_ms,
        idle_ms: phases.idle_ms,
    }
}

fn map_end_reason(reason: WorkerEndReason) -> EndReason {
    match reason {
        WorkerEndReason::NoWork => EndReason::NoWork,
        WorkerEndReason::JobEnded => EndReason::JobEnded,
        WorkerEndReason::Yielded => EndReason::Yielded,
        WorkerEndReason::TimeLimit => EndReason::TimeLimit,
        WorkerEndReason::Maintenance => EndReason::Maintenance,
        WorkerEndReason::SceneFailed => EndReason::SceneFailed,
        WorkerEndReason::Crashed => EndReason::Crashed,
        WorkerEndReason::Idle => EndReason::Idle,
        WorkerEndReason::Stopped => EndReason::Stopped,
    }
}
