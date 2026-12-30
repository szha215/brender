use crate::{
    models::{Checked, Refusal, SessionState, UtcTime, Work, Worker, WorkerState, add, count},
    settings::Settings,
};
use crate::{scheduler::Snapshot, settings::Backend};
use brender_protocol::{
    client::fleet::{
        ActiveWork, FleetSnapshot, HostActivity, HostStatus, WorkerActivity, WorkerActivityState,
    },
    redact::redact_text,
    types::{Count, Label, Positive},
};
fn parse<T: std::str::FromStr>(s: &str) -> Checked<T> {
    s.parse().map_err(|_| Refusal::Mismatch)
}
fn has_hex_secret(text: &str) -> bool {
    let mut run = 0usize;
    for byte in text.bytes() {
        if byte.is_ascii_hexdigit() {
            run += 1;
            if run >= 64 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}
fn label(text: Option<&str>) -> Checked<Option<Label>> {
    let Some(cleaned) = text.map(redact_text).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if has_hex_secret(&cleaned) {
        return Ok(None);
    }
    parse(&cleaned).or_else(|_| parse("[redacted]")).map(Some)
}
fn number<T: TryFrom<i64>>(n: u64) -> Checked<T> {
    i64::try_from(n)
        .ok()
        .and_then(|v| T::try_from(v).ok())
        .ok_or(Refusal::Overflow)
}
fn job_activity(
    snap: &Snapshot,
    w: &Worker,
    id: &str,
) -> Checked<(ActiveWork, WorkerActivityState)> {
    let job = snap.job(id)?;
    let (current, state) = if let Some(idx) = w.chunk_index {
        let chunk = snap
            .leased(job)
            .find(|c| c.index == idx)
            .ok_or(Refusal::IncompleteSnapshot)?;
        let lease = chunk.lease.as_ref().ok_or(Refusal::IncompleteSnapshot)?;
        if lease.worker_id != w.worker_id {
            return Err(Refusal::Mismatch);
        }
        if !job
            .leased_chunks
            .iter()
            .any(|lc| lc.index == idx && lc.worker_id == w.worker_id)
        {
            return Err(if job.leased_chunks.iter().any(|lc| lc.index == idx) {
                Refusal::Mismatch
            } else {
                Refusal::IncompleteSnapshot
            });
        }
        (lease.current_frame, WorkerActivityState::Rendering)
    } else {
        (None, WorkerActivityState::Idle)
    };
    let mut frames = job.frames_done;
    for c in snap.leased(job) {
        let l = c.lease.as_ref().ok_or(Refusal::IncompleteSnapshot)?;
        frames = add(
            frames,
            count(
                c.frames
                    .iter()
                    .filter(|f| l.order.contains(&f.number) && f.result.is_some())
                    .count(),
            )?,
        )?;
    }
    Ok((
        ActiveWork::Job {
            job_id: parse(id)?,
            label: label(job.label.as_deref())?,
            current_frame: current,
            frames_done: number::<Count>(frames)?,
            frames_total: number::<Positive>(job.frames_total)?,
        },
        state,
    ))
}
fn activity(
    snap: &Snapshot,
    w: &Worker,
    now: UtcTime,
) -> Checked<(ActiveWork, WorkerActivityState)> {
    match &w.work {
        Work::Job(id) => job_activity(snap, w, id),
        Work::Session(id) => {
            let session = snap.session(id)?;
            let owned = session.worker_id.as_deref() == Some(w.worker_id.as_str());
            let state = match session.state {
                SessionState::Busy if owned => WorkerActivityState::SessionBusy,
                SessionState::Ready if owned => WorkerActivityState::SessionReady,
                _ => WorkerActivityState::Starting,
            };
            let idle_seconds = idle(session.idle_since, now)?;
            Ok((
                ActiveWork::Session {
                    session_id: parse(id)?,
                    label: label(session.label.as_deref())?,
                    state: session.state,
                    commands_run: number(session.last_started)?,
                    idle_seconds,
                },
                state,
            ))
        }
    }
}
pub fn fleet_snapshot(
    s: &Settings,
    snap: &Snapshot,
    now: UtcTime,
    project: Option<&str>,
) -> Checked<FleetSnapshot> {
    let mut hosts = vec![];
    let mut workers = vec![];
    for p in &s.pools {
        if snap.unreadable.contains(&p.pool_id) {
            return Err(Refusal::ProviderProblem);
        }
        let host_id = if p.backend == Backend::Metal {
            Some(parse::<brender_protocol::types::HostId>(&p.pool_id)?)
        } else {
            None
        };
        let mut active = 0;
        for w in snap.workers.iter().filter(|w| {
            w.pool_id == p.pool_id && w.at_work() && project.is_none_or(|id| id == w.project_id)
        }) {
            let (work, mut state) = activity(snap, w, now)?;
            if snap.stopping(w)? || w.yield_asked {
                state = WorkerActivityState::Stopping;
            } else if w.state != WorkerState::Active {
                state = WorkerActivityState::Starting;
            }
            workers.push(WorkerActivity {
                worker_id: parse(&w.worker_id)?,
                pool: parse(&p.pool_id)?,
                host_id: host_id.clone(),
                state,
                work: Some(work),
                started_at: w.launched_at,
                heartbeat_at: w.last_seen_at,
            });
            active = add(active, 1)?;
        }
        if let Some(host_id) = host_id {
            let h = snap.host(&p.pool_id).ok_or(Refusal::IncompleteSnapshot)?;
            let status = host_status(h, s, snap, now, active)?;
            hosts.push(HostActivity {
                host_id,
                pool: parse(&p.pool_id)?,
                provider: p.provider(),
                region: parse(&p.region)?,
                gpu: parse(&p.gpu)?,
                status,
                last_seen_at: h.seen_at,
                active_workers: number(active)?,
                max_workers: number(p.max_workers)?,
                blender_version: h.blender_version.as_deref().map(parse).transpose()?,
            });
        }
    }
    Ok(FleetSnapshot {
        observed_at: now,
        paused: snap.controls.paused,
        hosts,
        workers,
    })
}

fn idle(since: Option<UtcTime>, now: UtcTime) -> Checked<Option<Count>> {
    since
        .map(|t| Count::try_from(now.duration_since(t).as_secs().max(0)))
        .transpose()
        .map_err(|_| Refusal::Overflow)
}
fn host_status(
    h: &crate::models::HostState,
    s: &Settings,
    snap: &Snapshot,
    now: UtcTime,
    active: u64,
) -> Checked<HostStatus> {
    let p = s.pool(&h.pool_id).ok_or(Refusal::InvalidSettings)?;
    Ok(if !super::host::is_host_fresh(h, now, s) {
        HostStatus::Offline
    } else if h.paused || snap.controls.paused || !snap.pool(&p.pool_id)?.enabled(p) {
        if active > 0 {
            HostStatus::Draining
        } else {
            HostStatus::Paused
        }
    } else {
        HostStatus::Online
    })
}
