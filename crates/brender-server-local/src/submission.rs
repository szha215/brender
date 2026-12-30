use std::collections::{BTreeMap, BTreeSet};

use axum::http::HeaderMap;
use brender_core::{
    ledger, limits,
    models::{Job, JobSpec, JobState, Outcome, PinnedImage, Pool, Provider, Refusal, WorkerKind},
    settings::{Backend, PoolSettings},
    transitions::{
        host::is_host_fresh,
        jobs::chunks_of,
        pools::{host_digest, single_slot_busy},
    },
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    error::{ApiError, ServerResult, value_of},
    localfs::hex_lower,
    services::Services,
};

pub const CHUNKS_AT_ONCE: usize = 100;

pub struct PlacementFilter<'a> {
    pub pool: Option<&'a str>,
    pub provider: Option<Provider>,
    pub region: Option<&'a str>,
    pub gpu: Option<&'a str>,
    pub session_minutes: Option<u64>,
}

pub struct PoolChoice {
    pub pool_id: String,
    pub reason: String,
    pub require_free_single_slot: bool,
    pub image: PinnedImage,
}

pub fn idempotency_key(headers: &HeaderMap) -> ServerResult<String> {
    let raw = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::invalid_request("Idempotency-Key: missing header"))?;
    if !(1..=128).contains(&raw.len()) || !raw.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(ApiError::invalid_request("Idempotency-Key: invalid value").into());
    }
    Ok(raw.to_owned())
}

#[must_use]
pub fn request_hash<T: Serialize>(path: &str, message: Option<&T>) -> String {
    let body = match message {
        Some(value) => canonical_json(&serde_json::to_value(value).unwrap_or_default()),
        None => "{}".to_owned(),
    };
    hex_lower(&Sha256::digest(format!("{path}\n{body}").as_bytes()))
}

fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            let mut first = true;
            for k in keys {
                if let Some(v) = map.get(k)
                    && !v.is_null()
                {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    let key_json = serde_json::to_string(k).unwrap_or_default();
                    out.push_str(&key_json);
                    out.push(':');
                    out.push_str(&canonical_json(v));
                }
            }
            out.push('}');
            out
        }
        serde_json::Value::Array(items) => {
            let mut out = String::from("[");
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

pub fn read_pool(services: &Services, pool_id: &str) -> ServerResult<Pool> {
    if services.settings.pool(pool_id).is_none() {
        return Err(ApiError::not_found("pool").into());
    }
    services
        .state
        .read_pools()?
        .into_iter()
        .find(|p| p.pool_id == pool_id)
        .ok_or_else(|| ApiError::not_found("pool").into())
}

pub fn default_image(services: &Services, pool_id: &str) -> ServerResult<PinnedImage> {
    let pool = read_pool(services, pool_id)?;
    pool.default_image()
        .cloned()
        .ok_or_else(|| ApiError::refusal(Refusal::NoImage, "there is no worker image yet").into())
}

pub fn require_scene(services: &Services, project_id: &str, sha256: &str) -> ServerResult<()> {
    let scene = services.state.read_scene(project_id, sha256)?;
    let Some(scene) = scene else {
        return Err(ApiError::refusal(Refusal::SceneMissing, "upload this scene first").into());
    };
    if services.blobs.stat(&scene.upload_key)?.is_none() {
        return Err(ApiError::refusal(Refusal::SceneMissing, "upload this scene first").into());
    }
    Ok(())
}

pub fn require_job_limits(
    services: &Services,
    frames: usize,
    frame_timeout_seconds: u64,
) -> ServerResult<()> {
    if frames as u64 > services.settings.max_frames_per_job {
        return Err(ApiError::invalid_request(format!(
            "frames: at most {} in one job",
            services.settings.max_frames_per_job
        ))
        .into());
    }
    if frame_timeout_seconds > services.settings.max_frame_timeout_seconds {
        return Err(ApiError::invalid_request(format!(
            "frame_timeout_seconds: at most {}",
            services.settings.max_frame_timeout_seconds
        ))
        .into());
    }
    Ok(())
}

pub fn choose_pool(
    services: &Services,
    filter: &PlacementFilter<'_>,
    project_id: &str,
    kind: WorkerKind,
    busy_pools: &BTreeSet<String>,
) -> ServerResult<PoolChoice> {
    if let Some(pool_id) = filter.pool {
        return choose_direct_pool(services, pool_id);
    }
    let candidates = matching_candidates(services, filter, project_id)?;
    let records: BTreeMap<String, Pool> = services
        .state
        .read_pools()?
        .into_iter()
        .map(|p| (p.pool_id.clone(), p))
        .collect();
    let ready = ready_candidates(&candidates, &records)?;
    let available = filter_online_metal(services, &ready, &records, filter.gpu)?;
    pick_best_pool(services, &available, &records, filter, kind, busy_pools)
}

fn choose_direct_pool(services: &Services, pool_id: &str) -> ServerResult<PoolChoice> {
    let Some(direct) = services.settings.pool(pool_id) else {
        return Err(ApiError::not_found("pool").into());
    };
    let image = default_image(services, &direct.pool_id)?;
    if direct.backend == Backend::Metal {
        let host = services.state.read_host(&direct.pool_id)?;
        let now = services.now();
        let Some(host) = host.filter(|h| is_host_fresh(h, now, &services.settings)) else {
            return Err(ApiError::refusal(Refusal::HostOffline, "this Mac is offline").into());
        };
        if host.paused {
            return Err(ApiError::refusal(Refusal::HostPaused, "this Mac is paused").into());
        }
        if host_digest(&host).as_deref() != Some(image.digest.as_str()) {
            return Err(ApiError::refusal(
                Refusal::NoImage,
                "this Mac's Blender version does not match the pinned image",
            )
            .into());
        }
    }
    Ok(PoolChoice {
        pool_id: direct.pool_id.clone(),
        reason: String::new(),
        require_free_single_slot: false,
        image,
    })
}

fn matching_candidates<'a>(
    services: &'a Services,
    filter: &PlacementFilter<'_>,
    project_id: &str,
) -> ServerResult<Vec<&'a PoolSettings>> {
    let enabled: Vec<&PoolSettings> = services
        .settings
        .pools
        .iter()
        .filter(|p| p.enabled)
        .collect();
    let order = services
        .state
        .read_project(project_id)?
        .map_or_default(|p| p.pool_order);
    let has_filters = filter.provider.is_some() || filter.region.is_some() || filter.gpu.is_some();
    let mut candidates: Vec<&PoolSettings> = if has_filters {
        enabled
            .into_iter()
            .filter(|p| {
                filter.provider.is_none_or(|pr| p.provider() == pr)
                    && filter.region.is_none_or(|r| p.region == r)
                    && filter.gpu.is_none_or(|g| {
                        p.gpu == g && ((p.backend == Backend::Metal) == (g == "metal"))
                    })
            })
            .collect()
    } else if !order.is_empty() {
        order
            .iter()
            .filter_map(|id| enabled.iter().find(|p| p.pool_id == *id).copied())
            .collect()
    } else {
        enabled.into_iter().filter(|p| p.allow_auto).collect()
    };
    if candidates.is_empty() {
        return Err(
            ApiError::refusal(Refusal::NotFound, "no enabled pool matches this placement").into(),
        );
    }
    if has_filters {
        candidates.sort_by_key(|p| {
            order
                .iter()
                .position(|id| id == &p.pool_id)
                .unwrap_or(order.len())
        });
    }
    Ok(candidates)
}

fn ready_candidates<'a>(
    candidates: &[&'a PoolSettings],
    records: &BTreeMap<String, Pool>,
) -> ServerResult<Vec<&'a PoolSettings>> {
    let ready: Vec<&PoolSettings> = candidates
        .iter()
        .copied()
        .filter(|p| {
            records
                .get(&p.pool_id)
                .and_then(Pool::default_image)
                .is_some()
        })
        .collect();
    if ready.is_empty() {
        return Err(ApiError::refusal(Refusal::NoImage, "there is no worker image yet").into());
    }
    Ok(ready)
}

fn filter_online_metal<'a>(
    services: &Services,
    ready: &[&'a PoolSettings],
    records: &BTreeMap<String, Pool>,
    gpu: Option<&str>,
) -> ServerResult<Vec<&'a PoolSettings>> {
    let now = services.now();
    let mut available = Vec::new();
    let mut saw_paused = false;
    let mut saw_offline = false;
    let mut saw_mismatch = false;
    for &pool in ready {
        if pool.backend != Backend::Metal {
            available.push(pool);
            continue;
        }
        let host = services.state.read_host(&pool.pool_id)?;
        let Some(host) = host.filter(|h| is_host_fresh(h, now, &services.settings)) else {
            saw_offline = true;
            continue;
        };
        if host.paused {
            saw_paused = true;
            continue;
        }
        let img = records.get(&pool.pool_id).and_then(Pool::default_image);
        if img.is_none_or(|i| host_digest(&host).as_deref() != Some(i.digest.as_str())) {
            saw_mismatch = true;
            continue;
        }
        available.push(pool);
    }
    if available.is_empty() {
        if saw_paused {
            return Err(ApiError::refusal(Refusal::HostPaused, "this Mac is paused").into());
        }
        if saw_offline {
            let msg = if gpu == Some("metal") {
                "no Mac for this GPU is online"
            } else {
                "this Mac is offline"
            };
            return Err(ApiError::refusal(Refusal::HostOffline, msg).into());
        }
        if saw_mismatch {
            return Err(ApiError::refusal(
                Refusal::NoImage,
                "the online Mac's Blender version does not match the pinned image",
            )
            .into());
        }
        return Err(ApiError::refusal(Refusal::HostOffline, "this Mac is offline").into());
    }
    Ok(available)
}

fn pick_best_pool(
    services: &Services,
    available: &[&PoolSettings],
    records: &BTreeMap<String, Pool>,
    filter: &PlacementFilter<'_>,
    kind: WorkerKind,
    busy_pools: &BTreeSet<String>,
) -> ServerResult<PoolChoice> {
    let controls = services.state.read_controls()?;
    let (day_key, month_key) = ledger::periods_of(services.now(), &services.settings.time_zone)?;
    let (day, month) = services.state.read_totals(&day_key, &month_key)?;
    let min_seconds = match kind {
        WorkerKind::Session => filter
            .session_minutes
            .unwrap_or(services.settings.session_minutes)
            .saturating_mul(60),
        WorkerKind::Render => services.settings.minimum_time_limit_seconds,
    };
    let is_free = |p: &PoolSettings| -> bool {
        let Some(rec) = records.get(&p.pool_id) else {
            return false;
        };
        if rec.slot(p.max_workers, kind, None).is_err() {
            return false;
        }
        if limits::grant_time(
            &services.settings,
            &controls,
            &day,
            &month,
            p,
            kind,
            min_seconds,
        )
        .is_err()
        {
            return false;
        }
        !(p.max_workers == 1
            && (busy_pools.contains(&p.pool_id) || single_slot_busy(rec, &services.settings)))
    };
    let free = available.iter().copied().find(|p| is_free(p));
    let chosen = free
        .or_else(|| available.first().copied())
        .ok_or_else(|| ApiError::refusal(Refusal::NoImage, "there is no worker image yet"))?;
    let image = records
        .get(&chosen.pool_id)
        .and_then(Pool::default_image)
        .cloned()
        .ok_or_else(|| ApiError::refusal(Refusal::NoImage, "there is no worker image yet"))?;
    let require_free = free.is_some() && chosen.max_workers == 1 && available.len() > 1;
    let reason = if free.is_some() {
        "the first in the service's order with a free machine".into()
    } else {
        "every matching machine is taken: it waits in the first of the service's order".into()
    };
    Ok(PoolChoice {
        pool_id: chosen.pool_id.clone(),
        reason,
        require_free_single_slot: require_free,
        image,
    })
}

pub fn create_with_retries<S, T>(
    mut make: impl FnMut(&BTreeSet<String>) -> ServerResult<(S, bool)>,
    mut create: impl FnMut(&S, bool) -> ServerResult<Outcome<T>>,
    pool_of: impl Fn(&S) -> &str,
) -> ServerResult<(S, T, bool)> {
    let mut no_image_tries: u8 = 3;
    let mut busy_pools = BTreeSet::new();
    loop {
        let (candidate, require_free) = make(&busy_pools)?;
        match create(&candidate, require_free)? {
            Outcome::Done { value, repeated } => return Ok((candidate, value, !repeated)),
            Outcome::Refused(detail) if detail.reason == Refusal::PoolFull && require_free => {
                if busy_pools.insert(pool_of(&candidate).to_owned()) {
                    continue;
                }
                return Err(ApiError::from_detail(detail).into());
            }
            Outcome::Refused(detail) if detail.reason == Refusal::NoImage && no_image_tries > 1 => {
                no_image_tries -= 1;
            }
            Outcome::Refused(detail) => return Err(ApiError::from_detail(detail).into()),
        }
    }
}

pub fn submit_placed_job(
    services: &Services,
    job_id: &str,
    req_hash: &str,
    make_spec: impl FnMut(&BTreeSet<String>) -> ServerResult<(JobSpec, bool)>,
) -> ServerResult<(Job, bool)> {
    let (spec, is_new) = if let Some(existing) = services.state.read_job_spec(job_id)? {
        (existing, false)
    } else {
        let (made, _job, created) = create_with_retries(
            make_spec,
            |spec, req_free| services.state.create_job(spec.clone(), req_free),
            |spec| &spec.pool_id,
        )?;
        let final_spec = if created {
            made
        } else {
            services.state.read_job_spec(job_id)?.unwrap_or(made)
        };
        (final_spec, created)
    };
    if spec.request_hash != req_hash {
        return Err(ApiError::refusal(
            Refusal::Mismatch,
            "this idempotency key was used for another request",
        )
        .into());
    }
    let job = services
        .state
        .read_job(job_id)?
        .ok_or_else(|| ApiError::not_found("job"))?;
    if job.state == JobState::Creating {
        let chunks = chunks_of(&spec)?;
        for batch in chunks.chunks(CHUNKS_AT_ONCE) {
            value_of(services.state.add_chunks(job_id, batch)?)?;
        }
        let _ = value_of(services.state.queue_job(job_id)?)?;
    }
    let job = services
        .state
        .read_job(job_id)?
        .ok_or_else(|| ApiError::not_found("job"))?;
    Ok((job, is_new))
}
