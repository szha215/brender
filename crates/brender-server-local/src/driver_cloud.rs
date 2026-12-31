use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use brender_cloud::ports::{
    Compute, ComputeLookup, LaunchOutcome, LaunchRequest, ListError, Listing, Machine, MachineState,
};
use brender_core::{
    limits::allowance_seconds,
    models::{EndEvidence, Ended, Outcome, ProviderTimes, UtcTime, Worker, WorkerState},
    scheduler::Snapshot,
    settings::PoolSettings,
    tokens::{TokenKind, token_text},
    transitions::workers::LaunchResult,
};
use brender_protocol::types::{ImageDigest, WorkerId};
use futures_util::{
    future::join_all,
    stream::{self, StreamExt as _},
};

use crate::{error::ServerResult, services::Services, store::ComputeKey};

const FIND_CONCURRENCY: usize = 12;

#[derive(Clone)]
pub struct LateCancel {
    pub pool_id: String,
    pub compute: Arc<dyn Compute>,
}

#[derive(Clone, Debug)]
pub enum MachineLook {
    Active {
        execution_id: String,
    },
    Ended {
        execution_id: String,
        started_at: Option<UtcTime>,
        ended_at: UtcTime,
        provider_times: ProviderTimes,
    },
    NotThere {
        looked_at: UtcTime,
        may_be_forgotten: bool,
    },
    CouldNotLook {
        reason: String,
        saw_a_machine: bool,
    },
}

impl MachineLook {
    #[must_use]
    pub fn execution_id(&self) -> Option<&str> {
        match self {
            Self::Active { execution_id } | Self::Ended { execution_id, .. } => {
                Some(execution_id.as_str())
            }
            Self::NotThere { .. } | Self::CouldNotLook { .. } => None,
        }
    }

    #[must_use]
    pub fn to_evidence(&self) -> Option<EndEvidence> {
        match self {
            Self::Active { .. } => None,
            Self::Ended {
                started_at: Some(started_at),
                ended_at,
                provider_times,
                ..
            } => Some(EndEvidence::Ended(Ended {
                started_at: *started_at,
                ended_at: *ended_at,
                provider_times: provider_times.clone(),
            })),
            Self::Ended {
                started_at: None, ..
            } => Some(EndEvidence::EndedWithoutStart),
            Self::NotThere {
                looked_at,
                may_be_forgotten,
            } => Some(EndEvidence::NotThere {
                looked_at: *looked_at,
                may_be_forgotten: *may_be_forgotten,
            }),
            Self::CouldNotLook {
                reason,
                saw_a_machine,
            } => Some(EndEvidence::CouldNotLook {
                reason: reason.clone(),
                saw_a_machine: *saw_a_machine,
            }),
        }
    }
}

fn run_async<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Handle::current().block_on(fut)
}

struct ProviderPlan<'a> {
    key: &'a ComputeKey,
    compute: &'a Arc<dyn Compute>,
    pools: Vec<&'a PoolSettings>,
    pool_ids: Vec<String>,
}

struct InspectedProvider<'a> {
    plan: ProviderPlan<'a>,
    list_complete: bool,
    active: BTreeMap<String, Machine>,
}

enum PendingLook {
    Ready(MachineLook),
    Find {
        compute: Arc<dyn Compute>,
        wid: WorkerId,
        launched_at: UtcTime,
    },
}

pub fn inspect_cloud_pools(
    services: &Services,
    tick_id: &str,
    snap: &mut Snapshot,
    lookups: &mut BTreeMap<String, MachineLook>,
    late_cancels: &mut BTreeMap<String, LateCancel>,
    unreadable_pools: &mut BTreeSet<String>,
) -> ServerResult<()> {
    let plans: Vec<ProviderPlan<'_>> = services
        .compute
        .iter()
        .filter_map(|(key, compute)| {
            let pools: Vec<&PoolSettings> = services
                .settings
                .pools
                .iter()
                .filter(|p| ComputeKey::for_pool(p).as_ref() == Some(key))
                .collect();
            if pools.is_empty() || !watch_is_needed(&pools, snap) {
                return None;
            }
            let pool_ids = pools.iter().map(|p| p.pool_id.clone()).collect();
            Some(ProviderPlan {
                key,
                compute,
                pools,
                pool_ids,
            })
        })
        .collect();
    if plans.is_empty() {
        return Ok(());
    }
    let listings = run_async(join_all(plans.iter().map(|p| p.compute.list_active())));
    for (plan, listing) in plans.iter().zip(listings.iter()) {
        if matches!(
            listing,
            Err(ListError::Partial { .. } | ListError::CouldNotLook(_))
        ) {
            for id in &plan.pool_ids {
                snap.unreadable.insert(id.clone());
                unreadable_pools.insert(id.clone());
            }
        }
    }
    let mut inspected = Vec::with_capacity(plans.len());
    for (plan, listing) in plans.into_iter().zip(listings) {
        inspected.push(process_provider_listing(
            services,
            tick_id,
            plan,
            listing,
            snap,
            late_cancels,
        )?);
    }
    inspect_all_provider_workers(services, &inspected, snap, lookups)?;
    inspect_all_to_confirm_workers(services, &inspected, snap, lookups)
}

fn process_provider_listing<'a>(
    services: &Services,
    tick_id: &str,
    plan: ProviderPlan<'a>,
    listing: Result<Listing, ListError>,
    snap: &mut Snapshot,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) -> ServerResult<InspectedProvider<'a>> {
    let (list_complete, seen, shutting_down) = match listing {
        Ok(Listing {
            machines,
            shutting_down,
            ..
        }) => (true, machines, shutting_down),
        Err(ListError::Partial { machines, .. }) => (false, machines, Vec::new()),
        Err(ListError::CouldNotLook(_)) => (false, Vec::new(), Vec::new()),
    };
    let watch = ProviderWatch {
        services,
        pool_ids: &plan.pool_ids,
        compute: plan.compute,
        now: services.now(),
    };
    let mut active = BTreeMap::new();
    sort_seen_machines(&watch, &seen, snap, &mut active, late_cancels)?;
    if list_complete && let ComputeKey::Ec2(region) = plan.key {
        record_ec2_vcpus(
            services,
            tick_id,
            region,
            &plan.pools,
            &seen,
            &shutting_down,
            snap,
        )?;
    }
    Ok(InspectedProvider {
        plan,
        list_complete,
        active,
    })
}

fn watch_is_needed(pools: &[&PoolSettings], snap: &Snapshot) -> bool {
    if pools.iter().any(|p| p.enabled) {
        return true;
    }
    let ids: Vec<&str> = pools.iter().map(|p| p.pool_id.as_str()).collect();
    snap.workers
        .iter()
        .any(|w| ids.contains(&w.pool_id.as_str()))
        || snap.pools.iter().any(|p| {
            ids.contains(&p.pool_id.as_str())
                && (!p.to_confirm.is_empty()
                    || p.shutting_down_vcpus > 0
                    || p.extra_active_vcpus > 0)
        })
}

struct ProviderWatch<'a> {
    services: &'a Services,
    pool_ids: &'a [String],
    compute: &'a Arc<dyn Compute>,
    now: UtcTime,
}

fn sort_seen_machines(
    watch: &ProviderWatch<'_>,
    seen: &[Machine],
    snap: &mut Snapshot,
    active: &mut BTreeMap<String, Machine>,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) -> ServerResult<()> {
    let workers_by_id: BTreeMap<String, Worker> = snap
        .workers
        .iter()
        .filter(|w| w.state != WorkerState::Settled && watch.pool_ids.contains(&w.pool_id))
        .map(|w| (w.worker_id.clone(), w.clone()))
        .collect();
    let to_confirm: Vec<String> = snap
        .pools
        .iter()
        .filter(|p| watch.pool_ids.contains(&p.pool_id))
        .flat_map(|p| p.to_confirm.iter().cloned())
        .collect();
    for machine in seen {
        let owner = resolve_owner(watch.services, machine, &workers_by_id, &to_confirm)?;
        if machine.state() == MachineState::Ended {
            adopt_ended_seen_machine(
                watch,
                machine,
                owner.as_deref(),
                &workers_by_id,
                &to_confirm,
                snap,
            )?;
            continue;
        }
        handle_active_machine(
            watch,
            machine,
            owner.as_deref(),
            &workers_by_id,
            active,
            late_cancels,
        )?;
    }
    Ok(())
}

fn adopt_ended_seen_machine(
    watch: &ProviderWatch<'_>,
    machine: &Machine,
    owner: Option<&str>,
    workers_by_id: &BTreeMap<String, Worker>,
    to_confirm: &[String],
    snap: &mut Snapshot,
) -> ServerResult<()> {
    let Some(wid) = owner else {
        return Ok(());
    };
    let needs_adoption = workers_by_id
        .get(wid)
        .is_some_and(|w| w.execution_id.is_none())
        || to_confirm.iter().any(|id| id == wid);
    if !needs_adoption {
        return Ok(());
    }
    if let Outcome::Done { value: updated, .. } = watch.services.state.record_launch(
        wid,
        LaunchResult::Accepted(machine.execution_id().to_owned()),
        watch.now,
    )? {
        replace_snap_worker(snap, &updated);
    }
    Ok(())
}

fn replace_snap_worker(snap: &mut Snapshot, updated: &Worker) {
    if let Some(slot) = snap
        .workers
        .iter_mut()
        .find(|w| w.worker_id == updated.worker_id)
    {
        *slot = updated.clone();
    }
}

fn handle_active_machine(
    watch: &ProviderWatch<'_>,
    machine: &Machine,
    owner: Option<&str>,
    workers_by_id: &BTreeMap<String, Worker>,
    active: &mut BTreeMap<String, Machine>,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) -> ServerResult<()> {
    if let Some(wid) = owner
        && let Some(worker) = workers_by_id.get(wid)
        && worker
            .execution_id
            .as_deref()
            .is_none_or(|id| id == machine.execution_id())
    {
        active
            .entry(wid.to_owned())
            .or_insert_with(|| machine.clone());
        return Ok(());
    }
    let cancel_pool = if watch.pool_ids.iter().any(|p| p == machine.pool_id()) {
        machine.pool_id().to_owned()
    } else {
        watch
            .pool_ids
            .first()
            .cloned()
            .unwrap_or_else(|| machine.pool_id().to_owned())
    };
    if let Some(wid) = owner
        && !workers_by_id.contains_key(wid)
        && let Some(worker) = watch.services.state.read_worker(wid)?
    {
        if worker.state == WorkerState::Settled
            && worker
                .execution_id
                .as_deref()
                .is_none_or(|known| known == machine.execution_id())
        {
            let _ =
                watch
                    .services
                    .state
                    .expect_correction(wid, machine.execution_id(), watch.now)?;
            late_cancels.insert(
                machine.execution_id().to_owned(),
                LateCancel {
                    pool_id: worker.pool_id,
                    compute: Arc::clone(watch.compute),
                },
            );
        }
        return Ok(());
    }
    let age_secs = watch.now.duration_since(machine.created_at()).as_secs();
    let patience = i64::try_from(watch.services.settings.unknown_machine_seconds).unwrap_or(180);
    if age_secs >= patience {
        late_cancels.insert(
            machine.execution_id().to_owned(),
            LateCancel {
                pool_id: cancel_pool,
                compute: Arc::clone(watch.compute),
            },
        );
    }
    Ok(())
}

fn resolve_owner(
    services: &Services,
    machine: &Machine,
    workers_by_id: &BTreeMap<String, Worker>,
    to_confirm: &[String],
) -> ServerResult<Option<String>> {
    if let Some(wid) = machine.worker_id() {
        return Ok(Some(wid.to_string()));
    }
    for (wid, worker) in workers_by_id {
        if worker.execution_id.as_deref() == Some(machine.execution_id()) {
            return Ok(Some(wid.clone()));
        }
    }
    for worker in workers_by_id.values().filter(|w| w.execution_id.is_none()) {
        if let Some(fresh) = services.state.read_worker(&worker.worker_id)?
            && fresh.execution_id.as_deref() == Some(machine.execution_id())
        {
            return Ok(Some(fresh.worker_id));
        }
    }
    for wid in to_confirm {
        if let Some(fresh) = services.state.read_worker(wid)?
            && fresh.execution_id.as_deref() == Some(machine.execution_id())
        {
            return Ok(Some(fresh.worker_id));
        }
    }
    Ok(None)
}

fn record_ec2_vcpus(
    services: &Services,
    tick_id: &str,
    region: &str,
    pools: &[&PoolSettings],
    active_machines: &[Machine],
    shutting_down_machines: &[Machine],
    snap: &mut Snapshot,
) -> ServerResult<()> {
    let mut shutting_down: BTreeMap<String, u64> =
        pools.iter().map(|p| (p.pool_id.clone(), 0)).collect();
    let mut extra_active: BTreeMap<String, u64> =
        pools.iter().map(|p| (p.pool_id.clone(), 0)).collect();
    let mut overlap_vcpus = 0u64;
    if services.settings.aws_vcpus.contains_key(region)
        && let Some(fallback) = shutting_down.keys().next().cloned()
    {
        let mut remaining_open = open_worker_counts(pools, snap);
        for machine in active_machines {
            let owner = machine_worker_owner(machine, snap);
            if let Some(wid) = owner
                && decrement_counter(&mut remaining_open, &wid)
            {
                continue;
            }
            let target = target_pool_id(machine, &shutting_down, &fallback);
            if let Some(slot) = extra_active.get_mut(target) {
                *slot = slot.saturating_add(vcpus_of(machine, pools));
            }
        }
        for machine in shutting_down_machines {
            let vcpus = vcpus_of(machine, pools);
            let target = target_pool_id(machine, &shutting_down, &fallback);
            if let Some(slot) = shutting_down.get_mut(target) {
                *slot = slot.saturating_add(vcpus);
            }
            let owner = machine_worker_owner(machine, snap);
            if let Some(wid) = owner
                && decrement_counter(&mut remaining_open, &wid)
            {
                overlap_vcpus = overlap_vcpus.saturating_add(vcpus);
            }
        }
    }
    if overlap_vcpus > 0 {
        snap.shutting_down_overlap
            .insert(region.to_owned(), overlap_vcpus);
    }
    persist_ec2_vcpus(services, tick_id, &shutting_down, &extra_active, snap)
}

fn open_worker_counts(pools: &[&PoolSettings], snap: &Snapshot) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for pool_cfg in pools {
        if let Some(pool) = snap.pools.iter().find(|p| p.pool_id == pool_cfg.pool_id) {
            for open in &pool.open_workers {
                *counts.entry(open.worker_id.clone()).or_insert(0) += 1;
            }
        }
    }
    counts
}

fn decrement_counter(counts: &mut BTreeMap<String, usize>, key: &str) -> bool {
    if let Some(val) = counts.get_mut(key)
        && *val > 0
    {
        *val -= 1;
        return true;
    }
    false
}

fn machine_worker_owner(machine: &Machine, snap: &Snapshot) -> Option<String> {
    if let Some(wid) = machine.worker_id() {
        return Some(wid.to_string());
    }
    snap.workers
        .iter()
        .find(|w| w.execution_id.as_deref() == Some(machine.execution_id()))
        .map(|w| w.worker_id.clone())
}

fn target_pool_id<'a>(
    machine: &'a Machine,
    known: &BTreeMap<String, u64>,
    fallback: &'a str,
) -> &'a str {
    if known.contains_key(machine.pool_id()) {
        machine.pool_id()
    } else {
        fallback
    }
}

fn vcpus_of(machine: &Machine, pools: &[&PoolSettings]) -> u64 {
    pools
        .iter()
        .find(|p| p.pool_id == machine.pool_id())
        .map_or_else(|| pools.iter().map(|p| p.cpu).max().unwrap_or(0), |p| p.cpu)
}

fn persist_ec2_vcpus(
    services: &Services,
    tick_id: &str,
    shutting_down: &BTreeMap<String, u64>,
    extra_active: &BTreeMap<String, u64>,
    snap: &mut Snapshot,
) -> ServerResult<()> {
    let now = services.now();
    for (pool_id, &sd) in shutting_down {
        let extra = extra_active.get(pool_id).copied().unwrap_or(0);
        if let Some(record) = snap.pools.iter_mut().find(|p| p.pool_id == *pool_id)
            && (record.shutting_down_vcpus != sd || record.extra_active_vcpus != extra)
        {
            let _ = services
                .state
                .set_pool_ec2_vcpus(tick_id, pool_id, sd, extra, now)?;
            record.shutting_down_vcpus = sd;
            record.extra_active_vcpus = extra;
        }
    }
    Ok(())
}

fn resolve_pending_looks(pending: Vec<PendingLook>) -> Vec<MachineLook> {
    let mut find_tasks = Vec::new();
    let mut ready_slots: Vec<Option<MachineLook>> = Vec::with_capacity(pending.len());
    for (idx, item) in pending.into_iter().enumerate() {
        match item {
            PendingLook::Ready(look) => ready_slots.push(Some(look)),
            PendingLook::Find {
                compute,
                wid,
                launched_at,
            } => {
                ready_slots.push(None);
                find_tasks.push((idx, compute, wid, launched_at));
            }
        }
    }
    if !find_tasks.is_empty() {
        let fetched = run_async(
            stream::iter(find_tasks)
                .map(|(idx, compute, wid, launched_at)| async move {
                    let found = compute.find(&wid).await;
                    let look = weigh_lookup(launched_at, compute.forgets_after(), found);
                    (idx, look)
                })
                .buffered(FIND_CONCURRENCY)
                .collect::<Vec<_>>(),
        );
        for (idx, look) in fetched {
            if let Some(slot) = ready_slots.get_mut(idx) {
                *slot = Some(look);
            }
        }
    }
    ready_slots.into_iter().flatten().collect()
}

fn inspect_all_provider_workers(
    services: &Services,
    inspected: &[InspectedProvider<'_>],
    snap: &mut Snapshot,
    lookups: &mut BTreeMap<String, MachineLook>,
) -> ServerResult<()> {
    let now = services.now();
    let mut workers = Vec::new();
    let mut pending = Vec::new();
    for prov in inspected {
        for worker in snap
            .workers
            .iter()
            .filter(|w| w.state != WorkerState::Settled && prov.plan.pool_ids.contains(&w.pool_id))
        {
            pending.push(classify_worker_look(
                services,
                worker,
                prov.plan.compute,
                prov.list_complete,
                &prov.active,
                now,
            ));
            workers.push(worker.clone());
        }
    }
    let resolved = resolve_pending_looks(pending);
    for (mut worker, mut look) in workers.into_iter().zip(resolved) {
        if let Some(exec_id) = look.execution_id().map(str::to_owned) {
            if worker.execution_id.is_none() {
                match services.state.record_launch(
                    &worker.worker_id,
                    LaunchResult::Accepted(exec_id.clone()),
                    now,
                )? {
                    Outcome::Done { value: updated, .. } => {
                        replace_snap_worker(snap, &updated);
                        worker = updated;
                    }
                    Outcome::Refused(_) => continue,
                }
            }
            if worker.execution_id.as_deref() != Some(exec_id.as_str()) {
                look = MachineLook::CouldNotLook {
                    reason: "the provider shows another machine under this worker ID".into(),
                    saw_a_machine: true,
                };
            }
        }
        if let Some(evidence) = look.to_evidence() {
            snap.evidence.insert(worker.worker_id.clone(), evidence);
        }
        lookups.insert(worker.worker_id, look);
    }
    Ok(())
}

fn inspect_all_to_confirm_workers(
    services: &Services,
    inspected: &[InspectedProvider<'_>],
    snap: &mut Snapshot,
    lookups: &mut BTreeMap<String, MachineLook>,
) -> ServerResult<()> {
    let mut entries = Vec::new();
    let mut pending = Vec::new();
    for prov in inspected {
        let to_confirm: Vec<String> = snap
            .pools
            .iter()
            .filter(|p| prov.plan.pool_ids.contains(&p.pool_id))
            .flat_map(|p| p.to_confirm.iter().cloned())
            .collect();
        for wid in to_confirm {
            if lookups.contains_key(&wid) {
                continue;
            }
            let worker = match snap.workers.iter().find(|w| w.worker_id == wid) {
                Some(w) => Some(w.clone()),
                None => services.state.read_worker(&wid)?,
            };
            pending.push(classify_to_confirm_look(
                services,
                &wid,
                worker.as_ref(),
                prov.plan.compute,
                prov.list_complete,
            ));
            entries.push((wid, worker));
        }
    }
    let resolved = resolve_pending_looks(pending);
    for ((wid, worker), look) in entries.into_iter().zip(resolved) {
        if let Some(execution_id) = look.execution_id() {
            let matches_worker = worker.as_ref().is_some_and(|w| {
                w.execution_id
                    .as_deref()
                    .is_none_or(|known| known == execution_id)
            });
            if !matches_worker {
                continue;
            }
        }
        if let Some(evidence) = look.to_evidence() {
            snap.evidence.insert(wid.clone(), evidence);
        }
        lookups.insert(wid, look);
    }
    Ok(())
}

fn classify_worker_look(
    services: &Services,
    worker: &Worker,
    compute: &Arc<dyn Compute>,
    list_complete: bool,
    active: &BTreeMap<String, Machine>,
    now: UtcTime,
) -> PendingLook {
    if let Some(machine) = active.get(&worker.worker_id) {
        return PendingLook::Ready(machine_to_look(machine));
    }
    let lost_sec = i64::try_from(services.settings.lost_launch_seconds).unwrap_or(180);
    if worker.state == WorkerState::Launching
        && now.duration_since(worker.launched_at).as_secs() < lost_sec
    {
        return PendingLook::Ready(MachineLook::CouldNotLook {
            reason: "the provider may not show this launch yet".into(),
            saw_a_machine: false,
        });
    }
    if !list_complete {
        return PendingLook::Ready(MachineLook::CouldNotLook {
            reason: "the list could not be read".into(),
            saw_a_machine: false,
        });
    }
    let Ok(wid) = WorkerId::try_from(worker.worker_id.as_str()) else {
        return PendingLook::Ready(MachineLook::CouldNotLook {
            reason: "invalid worker id".into(),
            saw_a_machine: false,
        });
    };
    PendingLook::Find {
        compute: Arc::clone(compute),
        wid,
        launched_at: worker.launched_at,
    }
}

fn classify_to_confirm_look(
    services: &Services,
    worker_id: &str,
    worker: Option<&Worker>,
    compute: &Arc<dyn Compute>,
    list_complete: bool,
) -> PendingLook {
    if !list_complete {
        return PendingLook::Ready(MachineLook::CouldNotLook {
            reason: "the list could not be read".into(),
            saw_a_machine: false,
        });
    }
    let Ok(wid) = WorkerId::try_from(worker_id) else {
        return PendingLook::Ready(MachineLook::CouldNotLook {
            reason: "invalid worker id".into(),
            saw_a_machine: false,
        });
    };
    let launched_at = worker.map_or_else(|| services.now(), |w| w.launched_at);
    PendingLook::Find {
        compute: Arc::clone(compute),
        wid,
        launched_at,
    }
}

fn weigh_lookup(
    launched_at: UtcTime,
    forgets_after: Option<Duration>,
    found: ComputeLookup,
) -> MachineLook {
    match found {
        ComputeLookup::Found(machine) => machine_to_look(&machine),
        ComputeLookup::NotThere { looked_at } => {
            let forgotten = forgets_after.is_some_and(|after| {
                let elapsed = looked_at.duration_since(launched_at).as_secs();
                let limit = i64::try_from(after.as_secs()).unwrap_or(i64::MAX);
                elapsed > limit
            });
            MachineLook::NotThere {
                looked_at,
                may_be_forgotten: forgotten,
            }
        }
        ComputeLookup::CouldNotLook {
            reason,
            saw_a_machine,
        } => MachineLook::CouldNotLook {
            reason,
            saw_a_machine,
        },
    }
}

fn machine_to_look(machine: &Machine) -> MachineLook {
    match machine.state() {
        MachineState::Pending | MachineState::Running => MachineLook::Active {
            execution_id: machine.execution_id().to_owned(),
        },
        MachineState::Ended => MachineLook::Ended {
            execution_id: machine.execution_id().to_owned(),
            started_at: machine.started_at(),
            ended_at: machine.ended_at().unwrap_or_else(UtcTime::now),
            provider_times: machine.provider_times().clone(),
        },
    }
}

pub fn dispatch_cloud_launch(
    services: &Services,
    worker: &Worker,
    image_slot: u8,
    image_digest: &str,
    api_url: String,
    secret: &brender_core::models::SecretString,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) -> ServerResult<bool> {
    let Some(pool_cfg) = services.settings.pool(&worker.pool_id) else {
        return Ok(false);
    };
    let Some(compute) = services.compute.for_pool(pool_cfg) else {
        return Ok(false);
    };
    let Ok(worker_id) = WorkerId::try_from(worker.worker_id.as_str()) else {
        return Ok(false);
    };
    let Ok(digest) = ImageDigest::try_from(image_digest) else {
        return Ok(false);
    };
    let timeout = worker
        .time_limit_seconds
        .saturating_add(allowance_seconds(&services.settings, worker.work.kind()));
    let request = LaunchRequest {
        worker_id,
        pool_id: worker.pool_id.clone(),
        image_slot,
        image_digest: digest,
        timeout_seconds: timeout,
        api_url,
        start_token: token_text(TokenKind::Start, &worker.worker_id, secret),
    };
    let result = match run_async(compute.launch(&request)) {
        LaunchOutcome::Accepted(id) => LaunchResult::Accepted(id),
        LaunchOutcome::NotAccepted {
            message,
            allowance_full,
        } => LaunchResult::NotAccepted {
            message,
            allowance_full,
        },
        LaunchOutcome::Unclear(_) => LaunchResult::Unclear,
    };
    let cancel_id = match &result {
        LaunchResult::Accepted(id) => Some(id.clone()),
        _ => None,
    };
    let not_accepted = matches!(result, LaunchResult::NotAccepted { .. });
    let recorded = services
        .state
        .record_launch(&worker.worker_id, result, services.now())?;
    if matches!(recorded, Outcome::Refused(_))
        && let Some(id) = cancel_id
    {
        late_cancels.insert(
            id,
            LateCancel {
                pool_id: worker.pool_id.clone(),
                compute: Arc::clone(compute),
            },
        );
        return Ok(false);
    }
    Ok(!not_accepted)
}

pub fn defer_cloud_cancel(
    services: &Services,
    pool_id: &str,
    execution_id: &str,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) {
    if let Some(pool_cfg) = services.settings.pool(pool_id)
        && let Some(compute) = services.compute.for_pool(pool_cfg)
    {
        late_cancels.insert(
            execution_id.to_owned(),
            LateCancel {
                pool_id: pool_id.to_owned(),
                compute: Arc::clone(compute),
            },
        );
    }
}

pub fn run_late_cancels(
    services: &Services,
    started: UtcTime,
    late_cancels: BTreeMap<String, LateCancel>,
) {
    let list: Vec<(String, LateCancel)> = late_cancels.into_iter().collect();
    if list.is_empty() {
        return;
    }
    let first = usize::try_from(started.as_second().div_euclid(60)).unwrap_or(0) % list.len();
    let deadline_sec = services.now().as_second().saturating_add(60);
    for (exec_id, cancel) in list.iter().skip(first).chain(list.iter().take(first)) {
        if services.now().as_second() >= deadline_sec {
            break;
        }
        run_async(cancel.compute.cancel(exec_id));
    }
}
