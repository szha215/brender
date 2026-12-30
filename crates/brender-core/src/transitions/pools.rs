use super::host::{is_host_fresh, metal_image_digest};
use crate::{
    models::{
        Checked, Decision, HostState, ImageSlot, KeptSlot, OpenWorker, PinnedImage, Pool,
        PoolStatus, Refusal, UtcTime, Waiter, Worker, WorkerKind, WorkerState, add, after, count,
        done, refused, repeated, write,
    },
    settings::Settings,
};
use crate::{
    scheduler::Snapshot,
    settings::{Backend, PoolSettings},
};

impl Pool {
    #[must_use]
    pub fn new(pool_id: String) -> Self {
        Self {
            pool_id,
            image_slots: (1..=4)
                .map(|number| ImageSlot {
                    number,
                    ..ImageSlot::default()
                })
                .collect(),
            ..Self::default()
        }
    }
    #[must_use]
    pub fn image(&self, number: u8) -> Option<&PinnedImage> {
        self.image_slots
            .iter()
            .find(|s| s.number == number && s.ready)?
            .image
            .as_ref()
    }
    #[must_use]
    pub fn default_image(&self) -> Option<&PinnedImage> {
        self.image(self.default_slot?)
    }
    #[must_use]
    pub fn enabled(&self, p: &PoolSettings) -> bool {
        p.enabled && self.enabled != Some(false)
    }
    #[must_use]
    pub fn backoff(&self, s: &Settings, now: UtcTime) -> bool {
        self.abandoned.len() as u64 >= s.max_abandoned_launches
            || self.backoff_until.is_some_and(|t| t > now)
    }
    #[must_use]
    pub fn session_count(&self) -> u64 {
        self.open_workers
            .iter()
            .filter(|w| w.kind == WorkerKind::Session)
            .count() as u64
    }
    #[must_use]
    pub fn open(&self, id: &str) -> bool {
        self.open_workers.iter().any(|w| w.worker_id == id)
    }
    #[must_use]
    pub fn kept_for(&self, waiter: &Waiter) -> bool {
        self.kept_slots
            .iter()
            .any(|k| &k.waiter == waiter && !self.open(&k.worker_id))
    }
    pub fn slot(&self, max: u64, kind: WorkerKind, waiter: Option<&Waiter>) -> Checked<()> {
        let kept = self
            .kept_slots
            .iter()
            .filter(|k| Some(&k.waiter) != waiter && !self.open(&k.worker_id))
            .count();
        if add(count(self.open_workers.len())?, count(kept)?)? >= max {
            return Err(Refusal::PoolFull);
        }
        if kind == WorkerKind::Session && self.session_count() >= max.saturating_sub(1).max(1) {
            return Err(Refusal::SessionShareFull);
        }
        Ok(())
    }
    fn pins(&self) -> Checked<u64> {
        self.image_slots
            .iter()
            .try_fold(0, |n, slot| add(n, slot.pins))
    }
    pub fn serve(&mut self, project: &str, now: UtcTime) {
        let at = self.last_served.entry(project.into()).or_insert(now);
        *at = now.max(*at);
        if self.last_served.len() > 200
            && let Some((oldest, _)) = self.last_served.iter().min_by_key(|(_, t)| *t)
        {
            self.last_served.remove(&oldest.clone());
        }
    }
    pub fn occupy(&mut self, worker: OpenWorker, waiter: &Waiter, now: UtcTime) {
        if self.kept_for(waiter) {
            self.kept_slots.retain(|k| &k.waiter != waiter);
        }
        if worker.kind == WorkerKind::Render {
            self.serve(&worker.project_id, now);
        }
        self.last_kind = Some(worker.kind);
        self.open_workers.push(worker);
    }
}
#[must_use]
pub fn without_worker(mut pool: Pool, w: &Worker) -> Pool {
    if w.work.kind() == WorkerKind::Render {
        pool.serve(&w.project_id, w.ended_at.unwrap_or(w.launched_at));
    }
    pool.open_workers.retain(|one| one.worker_id != w.worker_id);
    pool.abandoned.retain(|one| one.worker_id != w.worker_id);
    pool
}
pub fn launch_failed(
    mut pool: Pool,
    problem: &str,
    s: &Settings,
    now: UtcTime,
    double: bool,
) -> Checked<Pool> {
    let exponent = if double {
        pool.launch_failures.min(63)
    } else {
        0
    };
    let delay = s
        .launch_backoff_seconds
        .saturating_mul(1u64 << exponent)
        .min(s.launch_backoff_max_seconds);
    let until = after(now, delay)?;
    if double {
        pool.launch_failures = add(pool.launch_failures, 1)?;
    } else if pool.backoff_until.is_none_or(|t| t <= until) {
        pool.launch_failures = 1;
    }
    pool.backoff_until = pool.backoff_until.max(Some(until));
    pool.problem = problem.chars().take(1000).collect();
    Ok(pool)
}
pub fn launches_work(pool: &mut Pool) {
    pool.launch_failures = 0;
    pool.backoff_until = None;
    pool.problem.clear();
}
pub fn decide_set_pool_enabled(mut pool: Pool, enabled: bool) -> Decision<Pool> {
    if pool.enabled == Some(enabled) {
        return repeated(pool);
    }
    pool.enabled = Some(enabled);
    write(pool)
}
#[must_use]
pub fn single_slot_busy(pool: &Pool, s: &Settings) -> bool {
    s.pool(&pool.pool_id).is_some_and(|p| p.max_workers == 1)
        && (!pool.open_workers.is_empty()
            || !pool.kept_slots.is_empty()
            || pool.image_slots.iter().any(|slot| slot.pins > 0))
}
pub fn pin(mut pool: Pool, image: &PinnedImage, s: &Settings, any_slot: bool) -> Checked<Pool> {
    if !s.pool(&pool.pool_id).is_some_and(|p| pool.enabled(p)) {
        return Err(Refusal::PoolDisabled);
    }
    if pool.image(image.slot) != Some(image) || (!any_slot && pool.default_slot != Some(image.slot))
    {
        return Err(Refusal::NoImage);
    }
    if pool.pins()? >= s.max_open_work_per_pool {
        return Err(Refusal::TooMuchOpenWork);
    }
    let slot = pool
        .image_slots
        .iter_mut()
        .find(|slot| slot.number == image.slot)
        .ok_or(Refusal::NoImage)?;
    slot.pins = add(slot.pins, 1)?;
    Ok(pool)
}
pub fn unpin(mut pool: Pool, number: u8) -> Checked<Pool> {
    let slot = pool
        .image_slots
        .iter_mut()
        .find(|s| s.number == number)
        .ok_or(Refusal::NoImage)?;
    slot.pins = slot.pins.checked_sub(1).ok_or(Refusal::WrongState)?;
    Ok(pool)
}
fn in_use(pool: &Pool, slot: &ImageSlot, now: UtcTime) -> bool {
    slot.pins > 0
        || [pool.default_slot, pool.previous_slot].contains(&Some(slot.number))
        || pool
            .open_workers
            .iter()
            .any(|w| w.image_slot == slot.number)
        || pool.abandoned.iter().any(|w| w.image_slot == slot.number)
        || slot.held_until.is_some_and(|t| now < t)
}
fn release(slot: &mut ImageSlot) {
    slot.held_by = None;
    slot.held_until = None;
}
pub fn decide_hold_image_slot(
    mut pool: Pool,
    id: &str,
    mut image: PinnedImage,
    s: &Settings,
    now: UtcTime,
) -> Decision<ImageSlot> {
    for slot in &mut pool.image_slots {
        if slot.held_until.is_some_and(|t| now >= t) {
            release(slot);
        }
        if slot.held_by.as_deref() == Some(id) {
            image.slot = slot.number;
            return if slot.image.as_ref() == Some(&image) {
                repeated(slot.clone())
            } else {
                refused(Refusal::Mismatch)
            };
        }
    }
    let Some(index) = pool
        .image_slots
        .iter()
        .position(|slot| !in_use(&pool, slot, now))
    else {
        return refused(Refusal::NoFreeSlot);
    };
    let Some(slot) = pool.image_slots.get_mut(index) else {
        return refused(Refusal::NoFreeSlot);
    };
    image.slot = slot.number;
    slot.image = Some(image);
    slot.ready = false;
    slot.held_by = Some(id.into());
    slot.held_until = Some(check!(after(now, s.image_hold_seconds)));
    done(slot.clone(), vec![pool.into()])
}
pub fn decide_image_is_in_slot(
    mut pool: Pool,
    id: &str,
    image: &PinnedImage,
    now: UtcTime,
) -> Decision<ImageSlot> {
    let Some(slot) = pool.image_slots.iter_mut().find(|s| s.number == image.slot) else {
        return refused(Refusal::NoImage);
    };
    if slot.ready && slot.image.as_ref() == Some(image) {
        return repeated(slot.clone());
    }
    if slot.held_by.as_deref() != Some(id) || slot.held_until.is_none_or(|t| t <= now) {
        return refused(Refusal::SlotNotHeld);
    }
    if slot.image.as_ref() != Some(image) {
        return refused(Refusal::Mismatch);
    }
    slot.ready = true;
    done(slot.clone(), vec![pool.into()])
}
pub fn decide_release_image_slot(mut pool: Pool, id: &str) -> Decision<Pool> {
    let Some(slot) = pool
        .image_slots
        .iter_mut()
        .find(|s| s.held_by.as_deref() == Some(id))
    else {
        return repeated(pool);
    };
    release(slot);
    write(pool)
}
pub fn decide_set_image(mut pool: Pool, id: &str, number: u8) -> Decision<Pool> {
    if pool.default_slot == Some(number) {
        return repeated(pool);
    }
    let Some(slot) = pool
        .image_slots
        .iter()
        .find(|s| s.number == number && s.held_by.as_deref() == Some(id))
    else {
        return refused(Refusal::SlotNotHeld);
    };
    let Some(image) = pool.image(number) else {
        return refused(Refusal::WrongState);
    };
    if pool
        .default_image()
        .is_none_or(|old| old.digest != image.digest)
    {
        pool.previous_slot = pool.default_slot;
    }
    let held = slot.held_until;
    for slot in &mut pool.image_slots {
        if slot.number == number || slot.held_until < held {
            release(slot);
        }
    }
    pool.default_slot = Some(number);
    write(pool)
}
pub fn decide_go_back_to_previous_image(mut pool: Pool, digest: &str) -> Decision<Pool> {
    if pool.default_image().is_some_and(|i| i.digest != digest) {
        return repeated(pool);
    }
    if pool.default_image().is_none() || pool.previous_slot.is_none() {
        return refused(Refusal::NoImage);
    }
    pool.default_slot = pool.previous_slot.take();
    write(pool)
}
pub fn decide_ask_to_yield(mut worker: Worker, mut pool: Pool, kept: KeptSlot) -> Decision<Pool> {
    if worker.worker_id != kept.worker_id || worker.pool_id != pool.pool_id {
        return refused(Refusal::Mismatch);
    }
    if worker.yield_asked || pool.kept_slots.iter().any(|k| k.waiter == kept.waiter) {
        return repeated(pool);
    }
    if worker.state != WorkerState::Active || worker.work.kind() != WorkerKind::Render {
        return refused(Refusal::WrongState);
    }
    pool.kept_slots.push(kept);
    worker.yield_asked = true;
    done(pool.clone(), vec![pool.into(), worker.into()])
}
pub fn decide_drop_kept_slot(mut pool: Pool, worker: Option<&Worker>, id: &str) -> Decision<Pool> {
    let before = pool.kept_slots.len();
    pool.kept_slots.retain(|k| k.worker_id != id);
    if before == pool.kept_slots.len() {
        return repeated(pool);
    }
    let mut d = write(pool);
    if let Some(w) = worker.filter(|w| w.worker_id == id && w.state == WorkerState::Active) {
        d.writes.push(
            Worker {
                yield_asked: false,
                ..w.clone()
            }
            .into(),
        );
    }
    d
}

pub fn decide_set_pool_ec2_vcpus(
    mut pool: Pool,
    turn: &crate::models::TickTurn,
    id: &str,
    shutting_down: u64,
    extra_active: u64,
    now: UtcTime,
) -> Decision<Pool> {
    if !super::tick::has_turn(turn, id, now) {
        return refused(Refusal::TurnLost);
    }
    if pool.shutting_down_vcpus == shutting_down && pool.extra_active_vcpus == extra_active {
        return repeated(pool);
    }
    pool.shutting_down_vcpus = shutting_down;
    pool.extra_active_vcpus = extra_active;
    write(pool)
}
pub fn ec2_usage(s: &Settings, snap: &Snapshot, region: &str) -> Checked<(u64, u64)> {
    let mut active = 0;
    let mut stopping = 0;
    for p in s
        .pools
        .iter()
        .filter(|p| p.backend == Backend::Ec2 && p.region == region)
    {
        let pool = snap.pool(&p.pool_id)?;
        let cpu = count(pool.open_workers.len())?
            .checked_mul(p.cpu)
            .ok_or(Refusal::Overflow)?;
        active = add(active, add(cpu, pool.extra_active_vcpus)?)?;
        stopping = add(stopping, pool.shutting_down_vcpus)?;
    }
    let overlap = snap.shutting_down_overlap.get(region).copied().unwrap_or(0);
    Ok((active, add(active, stopping.saturating_sub(overlap))?))
}
pub fn fits(
    s: &Settings,
    snap: &Snapshot,
    p: &PoolSettings,
    planned: u64,
    active_only: bool,
) -> Checked<bool> {
    if p.backend != Backend::Ec2 {
        return Ok(true);
    }
    let Some(limit) = s.aws_vcpus.get(&p.region) else {
        return Ok(true);
    };
    let (active, used) = ec2_usage(s, snap, &p.region)?;
    Ok(add(
        add(if active_only { active } else { used }, planned)?,
        p.cpu,
    )? <= *limit)
}
#[must_use]
pub fn host_digest(h: &HostState) -> Option<String> {
    Some(metal_image_digest(
        h.blender_version.as_deref()?,
        h.worker_protocol?,
    ))
}
pub fn pool_status(
    s: &Settings,
    snap: &Snapshot,
    p: &PoolSettings,
    now: UtcTime,
) -> Checked<PoolStatus> {
    if snap.unreadable.contains(&p.pool_id) {
        return Err(Refusal::ProviderProblem);
    }
    let pool = snap.pool(&p.pool_id)?;
    if !pool.enabled(p) {
        return Ok(PoolStatus::Disabled);
    }
    let host = if p.backend == Backend::Metal {
        Some(snap.host(&p.pool_id).ok_or(Refusal::IncompleteSnapshot)?)
    } else {
        None
    };
    let Some(image) = pool.default_image() else {
        return Ok(PoolStatus::NoImage);
    };
    if let Some(h) = host {
        if !is_host_fresh(h, now, s) {
            return Ok(PoolStatus::Offline);
        }
        if h.paused {
            return Ok(PoolStatus::Paused);
        }
        if host_digest(h).as_ref() != Some(&image.digest) {
            return Ok(PoolStatus::NoImage);
        }
    }
    if snap.controls.paused {
        return Ok(PoolStatus::Paused);
    }
    if pool.backoff(s, now) {
        return Ok(PoolStatus::Backoff);
    }
    let pins = pool.pins()?;
    if pins >= s.max_open_work_per_pool
        || pool.slot(p.max_workers, WorkerKind::Render, None) == Err(Refusal::PoolFull)
    {
        return Ok(PoolStatus::Full);
    }
    if !fits(s, snap, p, 0, false)? {
        return Ok(PoolStatus::VcpuBlocked);
    }
    if !pool.open_workers.is_empty() || !pool.kept_slots.is_empty() || single_slot_busy(pool, s) {
        return Ok(PoolStatus::Busy);
    }
    Ok(PoolStatus::Ready)
}
pub use super::fleet::fleet_snapshot;
