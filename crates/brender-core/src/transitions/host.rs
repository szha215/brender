use super::pools::host_digest;
use crate::tokens::{hash_secret, same_hash};
use crate::{
    models::{
        ApiKey, Checked, Decision, HostOrder, HostOrderState, HostOrderSummary, HostState, KeyRole,
        Refusal, Seconds, SecretString, StoredSecret, UtcTime, Worker, add, after, done, refused,
        repeated, write,
    },
    settings::Settings,
};
pub const HARD_DEADLINE_GRACE_SECONDS: Seconds = 60;
pub const SIGN_OF_LIFE_SECONDS: Seconds = 30;
pub const PICKUP_DEADLINE_SECONDS: Seconds = 25;
#[must_use]
pub fn metal_image_digest(version: &str, protocol: u64) -> String {
    let key = brender_protocol::metal_image_version_key(version);
    let payload = format!("metal\nblender={key}\nprotocol={protocol}\n");
    format!("sha256:{}", hash_secret(&payload))
}
fn pickup(o: &HostOrder) -> UtcTime {
    o.pickup_expires_at.unwrap_or(o.expires_at)
}
pub fn hard_deadline_of(o: &HostOrder) -> Checked<UtcTime> {
    after(
        o.started_at.unwrap_or(o.created_at),
        add(o.timeout_seconds, HARD_DEADLINE_GRACE_SECONDS)?,
    )
}
fn live(h: &HostState, now: UtcTime, s: &Settings) -> bool {
    h.session_id.is_some()
        && h.seen_at.is_some_and(|seen| {
            now.duration_since(seen).as_nanos() <= i128::from(s.host_stale_seconds) * 1_000_000_000
        })
}
#[must_use]
pub fn is_host_fresh(h: &HostState, now: UtcTime, s: &Settings) -> bool {
    !h.missed_pickup && live(h, now, s)
}
#[derive(Clone, Copy)]
pub struct Auth<'a> {
    pub key_id: &'a str,
    pub key_hash: &'a str,
    pub session_id: &'a str,
    pub api_key: Option<&'a ApiKey>,
}
#[must_use]
pub fn authenticate_host(h: &HostState, a: Auth<'_>) -> bool {
    if let Some(key) = a.api_key
        && (key.revoked_at.is_some()
            || key.key_id != a.key_id
            || key.role != KeyRole::Host(h.pool_id.clone())
            || !same_hash(a.key_hash, key.secret_hash.expose()))
    {
        return false;
    }
    h.key_hashes
        .get(a.key_id)
        .is_some_and(|stored| same_hash(a.key_hash, stored.expose()))
}
fn remember(h: &mut HostState, id: String) {
    h.dead_sessions.retain(|v| v != &id);
    h.dead_sessions.insert(0, id);
    h.dead_sessions.truncate(200);
}
fn archive(
    h: &mut HostState,
    o: HostOrder,
    start: Option<UtcTime>,
    end: UtcTime,
) -> HostOrderSummary {
    let summary = HostOrderSummary {
        execution_id: o.execution_id,
        worker_id: o.worker_id,
        pool_id: o.pool_id,
        created_at: o.created_at,
        started_at: start,
        ended_at: start.unwrap_or(end).max(end),
    };
    h.recent.retain(|v| v.execution_id != summary.execution_id);
    h.recent.insert(0, summary.clone());
    h.recent.truncate(200);
    h.order = None;
    summary
}
#[derive(Clone, Copy)]
pub struct Poll<'a> {
    pub paused: bool,
    pub blender_version: &'a str,
    pub worker_protocol: u64,
    pub running_execution_id: Option<&'a str>,
    pub previous_session_id: Option<&'a str>,
}
#[derive(Clone, Debug, PartialEq, Default)]
pub struct HostPollResult {
    pub pending_execution_id: Option<String>,
    pub cancel_execution_id: Option<String>,
    pub held_execution_id: Option<String>,
    pub unpaused_changed: bool,
}
fn poll_result(h: &HostState, stale: Option<&str>, changed: bool, now: UtcTime) -> HostPollResult {
    let mut result = HostPollResult {
        unpaused_changed: changed,
        ..HostPollResult::default()
    };
    if let Some(id) = stale {
        result.cancel_execution_id = Some(id.into());
        return result;
    }
    if let Some(o) = &h.order {
        let id = Some(o.execution_id.clone());
        match o.state {
            HostOrderState::Pending
                if !o.cancel_requested
                    && now < pickup(o)
                    && !h.paused
                    && host_digest(h).as_ref() == Some(&o.image_digest) =>
            {
                result.pending_execution_id = id;
            }
            HostOrderState::Running if o.taken_by_session == h.session_id => {
                if o.cancel_requested {
                    result.cancel_execution_id = id;
                } else {
                    result.held_execution_id = id;
                }
            }
            _ => {}
        }
    }
    result
}
pub fn decide_host_poll(
    old: &HostState,
    a: Auth<'_>,
    poll: Poll<'_>,
    s: &Settings,
    now: UtcTime,
) -> Decision<HostPollResult> {
    if !authenticate_host(old, a) {
        return refused(Refusal::TokenInvalid);
    }
    let takeover = old.session_id.as_deref() != Some(a.session_id);
    if old.dead_sessions.iter().any(|id| id == a.session_id)
        || takeover && live(old, now, s) && poll.previous_session_id != old.session_id.as_deref()
    {
        return refused(Refusal::HostConflict);
    }
    let mut h = old.clone();
    if takeover && let Some(id) = h.session_id.take() {
        remember(&mut h, id);
    }
    h.session_id = Some(a.session_id.into());
    if let Some(o) = &mut h.order
        && o.state == HostOrderState::Running
    {
        if takeover {
            o.taken_by_session.clone_from(&h.session_id);
        }
        if takeover || now >= o.expires_at {
            o.start_token = None;
        }
    }
    let stale = poll
        .running_execution_id
        .filter(|id| h.order.as_ref().is_none_or(|o| o.execution_id != *id));
    if stale.is_none() {
        h.missed_pickup = false;
    }
    h.paused = poll.paused;
    h.blender_version = Some(poll.blender_version.into());
    h.worker_protocol = Some(poll.worker_protocol);
    let changed = old.paused && !h.paused || old.missed_pickup && !h.missed_pickup;
    let result = poll_result(&h, stale, changed, now);
    if &h == old
        && h.seen_at.is_some_and(|t| {
            i128::from(now.duration_since(t).as_secs()) < i128::from(SIGN_OF_LIFE_SECONDS)
        })
    {
        return repeated(result);
    }
    h.seen_at = Some(now);
    done(result, vec![h.into()])
}

pub struct LaunchOrder {
    pub worker_id: String,
    pub pool_id: String,
    pub image_slot: u8,
    pub image_digest: String,
    pub timeout_seconds: Seconds,
    pub api_url: String,
    pub start_token: SecretString,
}
pub fn decide_host_launch_order(
    mut h: HostState,
    request: LaunchOrder,
    id: String,
    w: Option<&Worker>,
    s: &Settings,
    now: UtcTime,
) -> Decision<String> {
    if request.pool_id != h.pool_id || request.timeout_seconds == 0 || id.starts_with("never-") {
        return refused(Refusal::Mismatch);
    }
    if let Some(w) = w {
        if w.worker_id != request.worker_id || w.pool_id != h.pool_id {
            return refused(Refusal::Mismatch);
        }
        if let Some(id) = &w.execution_id {
            return repeated(id.clone());
        }
        if !w.at_work() {
            return refused(Refusal::WrongState);
        }
    }
    if let Some(o) = &h.order
        && o.worker_id == request.worker_id
    {
        return repeated(o.execution_id.clone());
    }
    if let Some(o) = h.recent.iter().find(|o| o.worker_id == request.worker_id) {
        return if o.execution_id.starts_with("never-") {
            refused(Refusal::WrongState)
        } else {
            repeated(o.execution_id.clone())
        };
    }
    check!(available(&h, &request, s, now));
    h.order = Some(HostOrder {
        execution_id: id.clone(),
        worker_id: request.worker_id,
        pool_id: request.pool_id,
        image_slot: request.image_slot,
        image_digest: request.image_digest,
        timeout_seconds: request.timeout_seconds,
        api_url: request.api_url,
        state: HostOrderState::Pending,
        created_at: now,
        pickup_expires_at: Some(check!(after(
            now,
            s.host_pickup_seconds.min(PICKUP_DEADLINE_SECONDS)
        ))),
        expires_at: check!(after(now, s.host_pickup_seconds)),
        taken_at: None,
        taken_by_session: None,
        started_at: None,
        ended_at: None,
        cancel_requested: false,
        start_token: Some(StoredSecret::from(request.start_token)),
    });
    done(id, vec![h.into()])
}
pub fn decide_host_take(
    mut h: HostState,
    a: Auth<'_>,
    id: &str,
    reported: Option<(&str, u64)>,
    s: &Settings,
    now: UtcTime,
) -> Decision<Option<HostOrder>> {
    if !authenticate_host(&h, a) {
        return refused(Refusal::TokenInvalid);
    }
    if !live(&h, now, s)
        || h.session_id.as_deref() != Some(a.session_id)
        || h.dead_sessions.iter().any(|v| v == a.session_id)
    {
        return refused(Refusal::HostConflict);
    }
    if h.paused {
        return refused(Refusal::HostPaused);
    }
    let Some(mut o) = h.order.take().filter(|o| o.execution_id == id) else {
        return refused(Refusal::WrongState);
    };
    let digest = host_digest(&h);
    if digest.as_ref().is_some_and(|d| d != &o.image_digest)
        || reported
            .map(|(v, p)| metal_image_digest(v, p))
            .or(digest)
            .as_ref()
            != Some(&o.image_digest)
    {
        return refused(Refusal::NoImage);
    }
    if o.state == HostOrderState::Running {
        if o.taken_by_session != h.session_id {
            return refused(Refusal::HostConflict);
        }
        if o.start_token.is_some() && now >= o.expires_at {
            o.start_token = None;
            h.order = Some(o);
            h.seen_at = Some(now);
            return done(None, vec![h.into()]);
        }
        if o.start_token.is_some() && !o.cancel_requested {
            return repeated(Some(o));
        }
        return refused(Refusal::WrongState);
    }
    if o.state != HostOrderState::Pending {
        return refused(Refusal::WrongState);
    }
    let deadline = pickup(&o);
    if o.cancel_requested || now >= deadline || o.start_token.is_none() {
        h.missed_pickup |= !o.cancel_requested && now >= deadline;
        archive(&mut h, o, None, deadline.min(now));
        return done(None, vec![h.into()]);
    }
    o.state = HostOrderState::Running;
    o.started_at = Some(now);
    o.taken_at = Some(now);
    o.taken_by_session.clone_from(&h.session_id);
    h.seen_at = Some(now);
    h.missed_pickup = false;
    h.order = Some(o.clone());
    done(Some(o), vec![h.into()])
}
pub fn decide_host_ended(
    mut h: HostState,
    a: Auth<'_>,
    id: &str,
    started: Option<UtcTime>,
    ended: UtcTime,
    worker: Option<&Worker>,
    now: UtcTime,
) -> Decision<HostOrderSummary> {
    if !authenticate_host(&h, a) {
        return refused(Refusal::TokenInvalid);
    }
    if let Some(summary) = h.recent.iter().find(|v| v.execution_id == id) {
        return repeated(summary.clone());
    }
    let Some(o) = h.order.take().filter(|o| o.execution_id == id) else {
        return refused(Refusal::NotFound);
    };
    if o.state != HostOrderState::Running {
        return refused(Refusal::WrongState);
    }
    if o.taken_by_session.as_deref() != Some(a.session_id) {
        return refused(Refusal::HostConflict);
    }
    let start = started.or_else(|| {
        worker
            .filter(|w| w.worker_id == o.worker_id)
            .and_then(|w| w.registered_at)
            .map(|t| o.started_at.unwrap_or(t))
    });
    let summary = archive(&mut h, o, start, ended);
    if h.session_id.as_deref() == Some(a.session_id)
        && !h.dead_sessions.iter().any(|v| v == a.session_id)
    {
        h.seen_at = Some(now);
    }
    done(summary, vec![h.into()])
}
pub fn decide_host_cancel(mut h: HostState, id: &str, now: UtcTime) -> Decision<()> {
    let Some(mut o) = h.order.take().filter(|o| o.execution_id == id) else {
        return repeated(());
    };
    if o.state == HostOrderState::Pending {
        let end = pickup(&o).min(now);
        archive(&mut h, o, None, end);
    } else {
        if o.cancel_requested && o.start_token.is_none() {
            return repeated(());
        }
        o.cancel_requested = true;
        o.start_token = None;
        h.order = Some(o);
    }
    done((), vec![h.into()])
}
pub fn decide_host_disconnect(mut h: HostState, a: Auth<'_>, now: UtcTime) -> Decision<HostState> {
    if !authenticate_host(&h, a) {
        return refused(Refusal::TokenInvalid);
    }
    if h.dead_sessions.iter().any(|v| v == a.session_id) {
        return repeated(h);
    }
    remember(&mut h, a.session_id.into());
    let Some(id) = h.session_id.take() else {
        return write(h);
    };
    if id != a.session_id {
        return refused(Refusal::HostConflict);
    }
    if let Some(mut o) = h.order.take() {
        if o.state == HostOrderState::Pending {
            let end = pickup(&o).min(now);
            archive(&mut h, o, None, end);
        } else {
            o.start_token = None;
            h.order = Some(o);
        }
    }
    h.seen_at = None;
    h.paused = false;
    h.missed_pickup = false;
    write(h)
}
#[derive(Clone, Debug, PartialEq)]
pub enum Lookup {
    Active {
        execution_id: String,
        worker_id: String,
        state: HostOrderState,
    },
    Ended(HostOrderSummary),
    NotThere {
        looked_at: UtcTime,
    },
    CouldNotLook {
        reason: String,
        saw_a_machine: bool,
    },
}
fn offline(reason: &str) -> Lookup {
    Lookup::CouldNotLook {
        reason: reason.into(),
        saw_a_machine: true,
    }
}
fn inspect(h: &mut HostState, w: Option<&Worker>, s: &Settings, now: UtcTime) -> Checked<Lookup> {
    let fresh = is_host_fresh(h, now, s);
    let Some(mut o) = h.order.take() else {
        return Ok(if fresh {
            Lookup::NotThere { looked_at: now }
        } else {
            offline("host offline")
        });
    };
    let pending = o.state == HostOrderState::Pending;
    if pending && now >= pickup(&o)
        || !pending
            && now >= o.expires_at
            && w.is_some_and(|w| w.worker_id == o.worker_id && w.registered_at.is_none())
    {
        let deadline = if pending { pickup(&o) } else { o.expires_at };
        h.missed_pickup = true;
        return Ok(Lookup::Ended(archive(h, o, None, deadline)));
    }
    if !pending && !fresh && now >= hard_deadline_of(&o)? {
        let start = o.started_at;
        let end = hard_deadline_of(&o)?;
        return Ok(Lookup::Ended(archive(h, o, start, end)));
    }
    if !pending && now >= o.expires_at {
        o.start_token = None;
    }
    let result = if !pending && !fresh {
        offline("host went offline during execution")
    } else {
        Lookup::Active {
            execution_id: o.execution_id.clone(),
            worker_id: o.worker_id.clone(),
            state: o.state,
        }
    };
    h.order = Some(o);
    Ok(result)
}
pub fn decide_host_list_active(
    old: &HostState,
    w: Option<&Worker>,
    s: &Settings,
    now: UtcTime,
) -> Decision<Lookup> {
    let mut h = old.clone();
    let mut result = check!(inspect(&mut h, w, s, now));
    if !is_host_fresh(&h, now, s) {
        result = offline(if h.missed_pickup {
            "missed pickup or registration"
        } else {
            "host offline"
        });
    }
    if &h == old {
        repeated(result)
    } else {
        done(result, vec![h.into()])
    }
}
pub fn decide_host_lookup_worker(
    old: &HostState,
    w: &Worker,
    s: &Settings,
    now: UtcTime,
) -> Decision<Lookup> {
    let mut h = old.clone();
    if let Some(summary) = h.recent.iter().find(|v| v.worker_id == w.worker_id) {
        return repeated(if summary.execution_id.starts_with("never-") {
            Lookup::NotThere { looked_at: now }
        } else {
            Lookup::Ended(summary.clone())
        });
    }
    if h.order.as_ref().is_some_and(|o| o.worker_id == w.worker_id) {
        let result = check!(inspect(&mut h, Some(w), s, now));
        return if &h == old {
            repeated(result)
        } else {
            done(result, vec![h.into()])
        };
    }
    if w.execution_id.is_none() && (!w.at_work() || now >= w.start_deadline_at) {
        h.recent.insert(
            0,
            HostOrderSummary {
                execution_id: format!("never-{}", w.worker_id),
                worker_id: w.worker_id.clone(),
                pool_id: h.pool_id.clone(),
                created_at: w.launched_at,
                started_at: None,
                ended_at: now,
            },
        );
        h.recent.truncate(200);
        return done(Lookup::NotThere { looked_at: now }, vec![h.into()]);
    }
    if !is_host_fresh(&h, now, s) {
        return repeated(offline("host offline"));
    }
    repeated(Lookup::NotThere { looked_at: now })
}

fn available(h: &HostState, request: &LaunchOrder, s: &Settings, now: UtcTime) -> Checked<()> {
    if !is_host_fresh(h, now, s) {
        return Err(Refusal::HostOffline);
    }
    if h.paused {
        return Err(Refusal::HostPaused);
    }
    if host_digest(h).as_ref() != Some(&request.image_digest) {
        return Err(Refusal::NoImage);
    }
    if let Some(o) = &h.order {
        return Err(if o.state == HostOrderState::Pending && now >= pickup(o) {
            Refusal::HostOffline
        } else {
            Refusal::PoolFull
        });
    }
    Ok(())
}
