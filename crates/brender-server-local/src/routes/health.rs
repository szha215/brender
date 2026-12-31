use std::{
    collections::{BTreeMap, VecDeque},
    convert::Infallible,
    time::Duration,
};

use axum::{
    Json,
    extract::State,
    http::HeaderMap,
    response::sse::{Event, KeepAlive, Sse},
};
use brender_core::{
    models::{Scope, UtcTime},
    settings::{Backend, PoolSettings},
    transitions::{
        host::is_host_fresh,
        pools::{host_digest, pool_status},
    },
};
use brender_protocol::{
    SERVED_WORKER_PROTOCOLS,
    client::{
        HealthStatus, PoolAvailability, PoolsAnswer,
        fleet::{FleetEvent, FleetSnapshot, HostActivity},
    },
    types::{NanoUsd, PoolId, Positive},
};
use futures_util::{Stream, stream};
use serde::Serialize;
use tokio::sync::broadcast::error::RecvError;

use crate::{
    auth::{Caller, fleet_reader_key, key_bell_topic, project_or_admin_key, require_active_key},
    bell::{BellListener, FleetDelta, StoredFleetEvent},
    error::{ApiError, ServerResult},
    money::{Money, limits_left, price_per_second},
    services::Services,
};

const HEARTBEAT_SECONDS: u64 = 20;

#[derive(Serialize)]
pub struct HealthResponse {
    pub status: HealthStatus,
    pub ok: bool,
    pub version: &'static str,
    pub worker_protocols: Vec<Positive>,
}

pub async fn read_health() -> Json<HealthResponse> {
    let protocols = SERVED_WORKER_PROTOCOLS
        .iter()
        .filter_map(|&p| Positive::try_from(p).ok())
        .collect();
    Json(HealthResponse {
        status: HealthStatus::Ok,
        ok: true,
        version: env!("CARGO_PKG_VERSION"),
        worker_protocols: protocols,
    })
}

pub async fn list_pools(
    State(services): State<Services>,
    headers: HeaderMap,
) -> ServerResult<Json<PoolsAnswer>> {
    let caller =
        project_or_admin_key(&services, &headers, &[Scope::Render, Scope::Session]).await?;
    let answer = services
        .blocking(move |svc| build_pools_answer(&svc, &caller))
        .await?;
    Ok(Json(answer))
}

fn build_pools_answer(services: &Services, caller: &Caller) -> ServerResult<PoolsAnswer> {
    let now = services.now();
    let view = services.state.read_pools_view(now, caller.project_id())?;
    let snap = brender_core::scheduler::Snapshot {
        controls: view.controls,
        day: view.day,
        month: view.month,
        pools: view.pools,
        hosts: view.hosts,
        ..Default::default()
    };
    let money = Money {
        now,
        controls: snap.controls,
        day: snap.day.clone(),
        month: snap.month.clone(),
    };
    let left = limits_left(&services.settings, Some(&money));
    let default_pool_order = default_order(services, view.project.as_ref())?;
    let mut pools = Vec::with_capacity(services.settings.pools.len());
    for cfg in &services.settings.pools {
        let status = pool_status(&services.settings, &snap, cfg, now)?;
        let image_ready = is_image_ready(cfg, &snap, now, &services.settings);
        let price = price_per_second(&services.settings, &cfg.pool_id).unwrap_or(0);
        pools.push(PoolAvailability {
            pool: cfg.pool_id.parse().map_err(|_| ApiError::unavailable())?,
            provider: cfg.provider(),
            backend: backend_name(cfg.backend).to_owned(),
            region: cfg.region.clone(),
            gpu: cfg.gpu.clone(),
            cpu: Positive::try_from(i64::try_from(cfg.cpu).map_err(|_| ApiError::unavailable())?)
                .map_err(|_| ApiError::unavailable())?,
            memory_gib: Positive::try_from(
                i64::try_from(cfg.memory_gib).map_err(|_| ApiError::unavailable())?,
            )
            .map_err(|_| ApiError::unavailable())?,
            enabled: cfg.enabled,
            allow_auto: cfg.allow_auto,
            image_ready,
            price_nano_usd_per_second: NanoUsd::try_from(price.max(0)).unwrap_or_default(),
            max_workers: Positive::try_from(
                i64::try_from(cfg.max_workers).map_err(|_| ApiError::unavailable())?,
            )
            .map_err(|_| ApiError::unavailable())?,
            status,
        });
    }
    Ok(PoolsAnswer {
        paused: snap.controls.paused,
        limits_left: left,
        default_pool_order,
        pools,
    })
}

fn default_order(
    services: &Services,
    project: Option<&brender_core::models::Project>,
) -> ServerResult<Vec<PoolId>> {
    if let Some(project) = project
        && !project.pool_order.is_empty()
    {
        return project
            .pool_order
            .iter()
            .filter(|id| services.settings.pool(id).is_some_and(|cfg| cfg.enabled))
            .map(|id| id.parse().map_err(|_| ApiError::unavailable().into()))
            .collect();
    }
    services
        .settings
        .pools
        .iter()
        .filter(|p| p.enabled && p.allow_auto)
        .map(|p| {
            p.pool_id
                .parse()
                .map_err(|_| ApiError::unavailable().into())
        })
        .collect()
}

fn is_image_ready(
    cfg: &PoolSettings,
    snap: &brender_core::scheduler::Snapshot,
    now: UtcTime,
    settings: &brender_core::settings::Settings,
) -> bool {
    let Ok(pool) = snap.pool(&cfg.pool_id) else {
        return false;
    };
    let Some(image) = pool.default_image() else {
        return false;
    };
    if cfg.backend == Backend::Metal
        && let Some(host) = snap.host(&cfg.pool_id)
        && is_host_fresh(host, now, settings)
    {
        return host_digest(host).as_deref() == Some(image.digest.as_str());
    }
    true
}

#[must_use]
pub fn backend_name(backend: Backend) -> &'static str {
    match backend {
        Backend::CloudRun => "cloudrun",
        Backend::Ec2 => "ec2",
        Backend::Metal => "metal",
        Backend::Container => "container",
        Backend::Fake => "fake",
    }
}

pub async fn read_fleet(
    State(services): State<Services>,
    headers: HeaderMap,
) -> ServerResult<Json<FleetSnapshot>> {
    let caller = fleet_reader_key(&services, &headers).await?;
    let project = caller.project_id().map(str::to_owned);
    let snapshot = services
        .blocking(move |svc| svc.fleet_snapshot_for(project.as_deref()))
        .await?;
    Ok(Json(snapshot))
}

struct FleetStreamState {
    services: Services,
    key_id: String,
    key_listener: BellListener,
    project_id: Option<String>,
    last_hosts: BTreeMap<String, HostActivity>,
    rx: tokio::sync::broadcast::Receiver<StoredFleetEvent>,
    pending: VecDeque<Event>,
    last_sent_seq: u64,
}

pub async fn fleet_events(
    State(services): State<Services>,
    headers: HeaderMap,
) -> ServerResult<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    let caller = fleet_reader_key(&services, &headers).await?;
    let project_id = caller.project_id().map(str::to_owned);
    let key_listener = services.bell.listen(&key_bell_topic(&caller.key_id));
    let rx = services.fleet.subscribe();
    let last_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let mut pending = VecDeque::new();
    let mut last_hosts = BTreeMap::new();
    let mut last_sent_seq = services.fleet.current_seq();
    let replayed = last_id.and_then(|id| services.fleet.replay_after(id));
    if let Some(events) = replayed {
        for item in events {
            if let Some(ev) =
                build_sse_event(&services, project_id.as_deref(), &mut last_hosts, &item).await?
            {
                pending.push_back(ev);
            }
            last_sent_seq = last_sent_seq.max(item.seq);
        }
        if let Some(id) = last_id {
            last_sent_seq = last_sent_seq.max(id);
        }
    } else {
        let proj = project_id.clone();
        let snap = services
            .blocking(move |svc| svc.fleet_snapshot_and_seed(proj.as_deref()))
            .await?;
        record_hosts(&mut last_hosts, &snap);
        if let Some(ev) = make_sse_event(last_sent_seq, &FleetEvent::Snapshot(snap)) {
            pending.push_back(ev);
        }
    }
    let state = FleetStreamState {
        services,
        key_id: caller.key_id,
        key_listener,
        project_id,
        last_hosts,
        rx,
        pending,
        last_sent_seq,
    };
    let stream = stream::unfold(state, next_sse_item);
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(30))))
}

enum SseWake {
    Shutdown,
    KeyEvent,
    Broadcast(Result<Box<StoredFleetEvent>, RecvError>),
    Heartbeat,
}

async fn next_sse_item(
    mut state: FleetStreamState,
) -> Option<(Result<Event, Infallible>, FleetStreamState)> {
    loop {
        if let Some(ev) = state.pending.pop_front() {
            if !key_is_active(&state.services, &state.key_id).await {
                return None;
            }
            return Some((Ok(ev), state));
        }
        let wake = tokio::select! {
            () = state.services.shutdown.cancelled() => SseWake::Shutdown,
            _ = state.key_listener.changed() => SseWake::KeyEvent,
            res = state.rx.recv() => SseWake::Broadcast(res.map(Box::new)),
            () = tokio::time::sleep(Duration::from_secs(HEARTBEAT_SECONDS)) => SseWake::Heartbeat,
        };
        match wake {
            SseWake::Shutdown => return None,
            SseWake::KeyEvent => {
                if !key_is_active(&state.services, &state.key_id).await {
                    return None;
                }
            }
            SseWake::Broadcast(res) => {
                if !key_is_active(&state.services, &state.key_id).await {
                    return None;
                }
                if let Some(ev) = handle_broadcast(&mut state, res).await? {
                    return Some((Ok(ev), state));
                }
            }
            SseWake::Heartbeat => {
                if !key_is_active(&state.services, &state.key_id).await {
                    return None;
                }
                let hb = FleetEvent::Heartbeat {
                    observed_at: state.services.now(),
                };
                if let Some(ev) = make_sse_event(state.last_sent_seq, &hb) {
                    return Some((Ok(ev), state));
                }
            }
        }
    }
}

async fn handle_broadcast(
    state: &mut FleetStreamState,
    res: Result<Box<StoredFleetEvent>, RecvError>,
) -> Option<Option<Event>> {
    match res {
        Ok(stored) => {
            if stored.seq <= state.last_sent_seq {
                return Some(None);
            }
            let ev = build_sse_event(
                &state.services,
                state.project_id.as_deref(),
                &mut state.last_hosts,
                &stored,
            )
            .await
            .ok()?;
            state.last_sent_seq = stored.seq;
            Some(ev)
        }
        Err(RecvError::Lagged(_)) => {
            let seq = state.services.fleet.current_seq();
            let proj = state.project_id.clone();
            let snap = state
                .services
                .blocking(move |svc| svc.fleet_snapshot_for(proj.as_deref()))
                .await
                .ok()?;
            state.last_sent_seq = seq;
            record_hosts(&mut state.last_hosts, &snap);
            Some(make_sse_event(seq, &FleetEvent::Snapshot(snap)))
        }
        Err(RecvError::Closed) => None,
    }
}

async fn key_is_active(services: &Services, key_id: &str) -> bool {
    let kid = key_id.to_owned();
    services
        .blocking(move |svc| require_active_key(&svc, &kid))
        .await
        .is_ok()
}

fn record_hosts(cache: &mut BTreeMap<String, HostActivity>, snap: &FleetSnapshot) {
    cache.clear();
    for host in &snap.hosts {
        cache.insert(host.host_id.to_string(), host.clone());
    }
}

async fn build_sse_event(
    services: &Services,
    project_id: Option<&str>,
    last_hosts: &mut BTreeMap<String, HostActivity>,
    stored: &StoredFleetEvent,
) -> ServerResult<Option<Event>> {
    match &stored.delta {
        FleetDelta::FullSnapshot => {
            let proj = project_id.map(str::to_owned);
            let snap = services
                .blocking(move |svc| svc.fleet_snapshot_for(proj.as_deref()))
                .await?;
            record_hosts(last_hosts, &snap);
            Ok(make_sse_event(stored.seq, &FleetEvent::Snapshot(snap)))
        }
        FleetDelta::HostUpdated(host) => {
            let filtered = match project_id {
                None => host.clone(),
                Some(proj) => {
                    let proj = proj.to_owned();
                    let snap = services
                        .blocking(move |svc| svc.fleet_snapshot_for(Some(&proj)))
                        .await?;
                    let Some(matched) = snap.hosts.into_iter().find(|h| h.host_id == host.host_id)
                    else {
                        return Ok(None);
                    };
                    if last_hosts.get(matched.host_id.as_ref()) == Some(&matched) {
                        return Ok(None);
                    }
                    matched
                }
            };
            last_hosts.insert(filtered.host_id.to_string(), filtered.clone());
            Ok(make_sse_event(
                stored.seq,
                &FleetEvent::HostUpdated(filtered),
            ))
        }
        FleetDelta::WorkerUpdated {
            worker,
            project_id: worker_proj,
        } => {
            if let Some(caller_proj) = project_id
                && caller_proj != worker_proj
            {
                return Ok(None);
            }
            Ok(make_sse_event(
                stored.seq,
                &FleetEvent::WorkerUpdated(worker.clone()),
            ))
        }
    }
}

fn make_sse_event(seq: u64, event: &FleetEvent) -> Option<Event> {
    let name = match event {
        FleetEvent::Snapshot(_) => "snapshot",
        FleetEvent::HostUpdated(_) => "host_updated",
        FleetEvent::WorkerUpdated(_) => "worker_updated",
        FleetEvent::Heartbeat { .. } => "heartbeat",
    };
    let data = serde_json::to_string(event).ok()?;
    let mut ev = Event::default().event(name).data(data);
    if seq > 0 {
        ev = ev.id(seq.to_string());
    }
    Some(ev)
}
