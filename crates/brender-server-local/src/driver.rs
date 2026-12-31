use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::Ordering,
    time::Duration,
};

use brender_core::{
    limits::allowance_seconds,
    models::{
        Chunk, EndReason, FrameState, Job, JobSpec, JobState, Outcome, ProviderTimes, SceneState,
        StoredObject, TickTurn, UtcTime, Work, WorkerReport, WorkerState,
    },
    scheduler::{self, Action, Launch as PlannedLaunch, Snapshot},
    settings::Backend,
    tokens::{TokenKind, hash_secret, new_operation_id, new_secret, new_worker_id, token_text},
    transitions::{
        chunks::LeaseId,
        host::{LaunchOrder, Lookup},
        jobs::chunks_of,
        retention,
        workers::{End, Launch, LaunchResult},
    },
};
use serde::Serialize;

use crate::{
    driver_cloud::{
        LateCancel, MachineLook, defer_cloud_cancel, dispatch_cloud_launch, inspect_cloud_pools,
        run_late_cancels,
    },
    error::{ServerError, ServerResult, fill_random},
    services::Services,
    sqlite::DueCleanup,
    submission::CHUNKS_AT_ONCE,
};

const ROUNDS_IN_REQUEST: u64 = 2;
const CHUNK_PRUNE_INTERVAL_SECONDS: i64 = 300;

struct PassOutcome {
    replan: bool,
    mutated: bool,
    has_finalising: bool,
}

pub fn run_tick(services: &Services, in_request: bool) -> ServerResult<()> {
    let mut id_bytes = [0u8; 16];
    fill_random(&mut id_bytes)?;
    let tick_id = new_operation_id(id_bytes);
    let started = services.now();
    let initial = held_turn(services.state.begin_tick(&tick_id, started)?, &tick_id);
    let mut late_cancels: BTreeMap<String, LateCancel> = BTreeMap::new();
    let mut unreadable_pools: BTreeSet<String> = BTreeSet::new();
    let (turn_released, tick_err) = run_tick_rounds(
        services,
        &tick_id,
        started,
        in_request,
        initial,
        &mut late_cancels,
        &mut unreadable_pools,
    );
    if turn_released {
        if in_request {
            late_cancels.retain(|_, cancel| !unreadable_pools.contains(&cancel.pool_id));
        }
        run_late_cancels(services, started, late_cancels);
    }
    if let Some(err) = tick_err {
        return Err(err);
    }
    if !in_request {
        run_cleanups(services)?;
    }
    Ok(())
}

fn run_tick_rounds(
    services: &Services,
    tick_id: &str,
    started: UtcTime,
    in_request: bool,
    mut turn: Option<TickTurn>,
    late_cancels: &mut BTreeMap<String, LateCancel>,
    unreadable_pools: &mut BTreeSet<String>,
) -> (bool, Option<ServerError>) {
    let mut rounds: u64 = 0;
    let mut turn_released = true;
    while let Some(active) = turn {
        rounds = rounds.saturating_add(1);
        turn_released = false;
        if let Err(err) = run_round(services, tick_id, &active, late_cancels, unreadable_pools) {
            turn_released = services
                .state
                .end_tick(tick_id, active.round, false, services.now())
                .is_ok_and(|outcome| held_turn(outcome, tick_id).is_none());
            return (turn_released, Some(err));
        }
        let now = services.now();
        let may_again = if in_request {
            rounds < ROUNDS_IN_REQUEST
        } else {
            now.duration_since(started).as_secs()
                < i64::try_from(services.settings.tick_turn_seconds).unwrap_or(120)
        };
        match services
            .state
            .end_tick(tick_id, active.round, may_again, now)
        {
            Ok(outcome) => {
                turn = held_turn(outcome, tick_id);
                if turn.is_none() {
                    turn_released = true;
                }
            }
            Err(err) => return (false, Some(err)),
        }
    }
    (turn_released, None)
}

fn held_turn(outcome: Outcome<TickTurn>, tick_id: &str) -> Option<TickTurn> {
    match outcome {
        Outcome::Done { value, .. } if value.tick_id.as_deref() == Some(tick_id) => Some(value),
        _ => None,
    }
}

fn run_round(
    services: &Services,
    tick_id: &str,
    turn: &TickTurn,
    late_cancels: &mut BTreeMap<String, LateCancel>,
    unreadable_pools: &mut BTreeSet<String>,
) -> ServerResult<()> {
    let pass1 = run_plan_pass(services, tick_id, turn, late_cancels, unreadable_pools)?;
    let last = if pass1.replan {
        run_plan_pass(services, tick_id, turn, late_cancels, unreadable_pools)?
    } else {
        pass1
    };
    if !last.mutated && !last.has_finalising {
        return Ok(());
    }
    let after_snap = services.state.scheduler_snapshot(services.now())?;
    for job in &after_snap.jobs {
        if job.state == JobState::Finalising && job.leased_chunks.is_empty() {
            finish_job(services, job)?;
        }
    }
    Ok(())
}

fn run_plan_pass(
    services: &Services,
    tick_id: &str,
    turn: &TickTurn,
    late_cancels: &mut BTreeMap<String, LateCancel>,
    unreadable_pools: &mut BTreeSet<String>,
) -> ServerResult<PassOutcome> {
    let mut snap = services.state.scheduler_snapshot(services.now())?;
    let mut lookups = inspect_metal_pools(services, &mut snap, unreadable_pools)?;
    inspect_cloud_pools(
        services,
        tick_id,
        &mut snap,
        &mut lookups,
        late_cancels,
        unreadable_pools,
    )?;
    let has_finalising = snap.jobs.iter().any(|j| j.state == JobState::Finalising);
    let now = services.now();
    let plan = scheduler::plan_tick(&services.settings, &snap, now)?;
    let mut replan = false;
    let mut mutated = false;
    for action in plan.actions {
        if !matches!(
            action,
            Action::CleanJob(_) | Action::CleanSession(_) | Action::CleanScene { .. }
        ) {
            mutated = true;
        }
        if execute_action(
            services,
            tick_id,
            turn,
            &snap,
            &lookups,
            action,
            late_cancels,
        )? {
            replan = true;
        }
    }
    Ok(PassOutcome {
        replan,
        mutated,
        has_finalising,
    })
}

fn inspect_metal_pools(
    services: &Services,
    snap: &mut Snapshot,
    unreadable_pools: &mut BTreeSet<String>,
) -> ServerResult<BTreeMap<String, MachineLook>> {
    let mut lookups = BTreeMap::new();
    let now = services.now();
    for pool_cfg in &services.settings.pools {
        if pool_cfg.backend != Backend::Metal {
            continue;
        }
        if matches!(
            services.state.host_list_active(&pool_cfg.pool_id, now)?,
            Outcome::Done {
                value: Lookup::CouldNotLook { .. },
                ..
            }
        ) {
            snap.unreadable.insert(pool_cfg.pool_id.clone());
            unreadable_pools.insert(pool_cfg.pool_id.clone());
        }
    }
    let mut to_inspect: BTreeSet<(String, String)> = snap
        .workers
        .iter()
        .map(|w| (w.pool_id.clone(), w.worker_id.clone()))
        .collect();
    for pool in &snap.pools {
        for wid in &pool.to_confirm {
            to_inspect.insert((pool.pool_id.clone(), wid.clone()));
        }
    }
    for (pool_id, worker_id) in to_inspect {
        if services
            .settings
            .pool(&pool_id)
            .is_none_or(|cfg| cfg.backend != Backend::Metal)
        {
            continue;
        }
        inspect_one_metal_worker(services, &pool_id, &worker_id, now, snap, &mut lookups)?;
    }
    Ok(lookups)
}

fn inspect_one_metal_worker(
    services: &Services,
    pool_id: &str,
    worker_id: &str,
    now: UtcTime,
    snap: &mut Snapshot,
    lookups: &mut BTreeMap<String, MachineLook>,
) -> ServerResult<()> {
    let Outcome::Done { value: lookup, .. } =
        services.state.host_lookup_worker(pool_id, worker_id, now)?
    else {
        return Ok(());
    };
    let mut look = metal_lookup_to_look(lookup);
    if let Some(exec_id) = look.execution_id().map(str::to_owned)
        && let Some(pos) = snap
            .workers
            .iter()
            .position(|w| w.worker_id == worker_id && w.state != WorkerState::Settled)
    {
        if snap
            .workers
            .get(pos)
            .is_some_and(|w| w.execution_id.is_none())
        {
            match services.state.record_launch(
                worker_id,
                LaunchResult::Accepted(exec_id.clone()),
                now,
            )? {
                Outcome::Done { value: updated, .. } => {
                    if let Some(slot) = snap.workers.get_mut(pos) {
                        *slot = updated;
                    }
                }
                Outcome::Refused(_) => return Ok(()),
            }
        }
        if snap
            .workers
            .get(pos)
            .is_some_and(|w| w.execution_id.as_deref() != Some(exec_id.as_str()))
        {
            look = MachineLook::CouldNotLook {
                reason: "the host shows another order under this worker ID".into(),
                saw_a_machine: true,
            };
        }
    }
    if let Some(evidence) = look.to_evidence() {
        snap.evidence.insert(worker_id.to_owned(), evidence);
    }
    lookups.insert(worker_id.to_owned(), look);
    Ok(())
}

fn metal_lookup_to_look(lookup: Lookup) -> MachineLook {
    match lookup {
        Lookup::Active { execution_id, .. } => MachineLook::Active { execution_id },
        Lookup::Ended(summary) => MachineLook::Ended {
            execution_id: summary.execution_id,
            started_at: summary.started_at,
            ended_at: summary.ended_at,
            provider_times: ProviderTimes::new(),
        },
        Lookup::NotThere { looked_at } => MachineLook::NotThere {
            looked_at,
            may_be_forgotten: false,
        },
        Lookup::CouldNotLook {
            reason,
            saw_a_machine,
        } => MachineLook::CouldNotLook {
            reason,
            saw_a_machine,
        },
    }
}

fn execute_action(
    services: &Services,
    tick_id: &str,
    turn: &TickTurn,
    snap: &Snapshot,
    lookups: &BTreeMap<String, MachineLook>,
    action: Action,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) -> ServerResult<bool> {
    let now = services.now();
    match action {
        Action::Launch(launch) => {
            launch_worker(services, tick_id, turn, snap, &launch, late_cancels)
        }
        Action::AskToYield(kept) => {
            let _ = services.state.ask_to_yield(kept)?;
            Ok(true)
        }
        Action::DropKeptSlot { pool_id, worker_id } => {
            let _ = services.state.drop_kept_slot(&pool_id, &worker_id)?;
            Ok(true)
        }
        Action::RefuseSession {
            session_id,
            possible_minutes,
            message,
        } => {
            let _ = services
                .state
                .refuse_session(&session_id, possible_minutes, message, now)?;
            services.bell.ring(&session_id);
            Ok(true)
        }
        Action::FailJob { job_id, failure } => {
            let _ = services.state.fail_job(tick_id, &job_id, failure, now)?;
            Ok(true)
        }
        Action::SetWaiting { job_id, reason } => {
            let _ = services.state.set_job_waiting(&job_id, reason)?;
            Ok(false)
        }
        Action::ExpireLease {
            job_id,
            index,
            epoch,
        } => {
            let _ = services
                .state
                .expire_lease(&job_id, LeaseId { index, epoch }, now)?;
            Ok(true)
        }
        Action::FinishJob(job_id) => {
            if let Some(job) = services.state.read_job(&job_id)? {
                finish_job(services, &job)?;
            }
            Ok(false)
        }
        Action::ResumeCreation(job_id) => {
            resume_creation(services, &job_id)?;
            Ok(true)
        }
        Action::CleanJob(_) | Action::CleanSession(_) | Action::CleanScene { .. } => Ok(false),
        other => execute_worker_action(services, snap, lookups, other, now, late_cancels),
    }
}

fn execute_worker_action(
    services: &Services,
    snap: &Snapshot,
    lookups: &BTreeMap<String, MachineLook>,
    action: Action,
    now: UtcTime,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) -> ServerResult<bool> {
    match action {
        Action::MarkLost(worker_id) => {
            let ended = matches!(lookups.get(&worker_id), Some(MachineLook::Ended { .. }));
            if let Outcome::Done { value: worker, .. } =
                services.state.mark_worker_lost(&worker_id, ended, now)?
                && let Work::Session(sid) = &worker.work
            {
                services.bell.ring(sid);
            }
            Ok(true)
        }
        Action::Abandon(worker_id) => {
            if let Some(evidence) = snap.evidence.get(&worker_id)
                && let Outcome::Done { value: worker, .. } =
                    services.state.abandon_worker(&worker_id, evidence, now)?
                && let Work::Session(sid) = &worker.work
            {
                services.bell.ring(sid);
            }
            Ok(true)
        }
        Action::StartTimeout(wid) => {
            end_worker_action(services, lookups, &wid, EndReason::StartTimeout, now)?;
            Ok(true)
        }
        Action::NeverRegistered(wid) => {
            end_worker_action(services, lookups, &wid, EndReason::NeverRegistered, now)?;
            Ok(true)
        }
        Action::Stop(wid) => {
            stop_worker_action(services, snap, lookups, &wid, now, late_cancels)?;
            Ok(true)
        }
        Action::LookUp(wid) => {
            if let Some(evidence) = snap.evidence.get(&wid) {
                let _ = services.state.note_look(&wid, evidence, now)?;
            }
            Ok(false)
        }
        Action::Settle(wid) => {
            settle_worker_action(services, snap, lookups, &wid, now, late_cancels)?;
            Ok(true)
        }
        Action::Correct(wid) => {
            correct_worker_action(services, snap, lookups, &wid, now, late_cancels)?;
            Ok(false)
        }
        _ => Ok(false),
    }
}

fn cancel_execution(
    services: &Services,
    pool_id: &str,
    execution_id: &str,
    now: UtcTime,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) -> ServerResult<()> {
    let Some(pool_cfg) = services.settings.pool(pool_id) else {
        return Ok(());
    };
    if pool_cfg.backend == Backend::Metal {
        let _ = services.state.host_cancel(pool_id, execution_id, now)?;
    } else {
        defer_cloud_cancel(services, pool_id, execution_id, late_cancels);
    }
    Ok(())
}

fn end_worker_action(
    services: &Services,
    lookups: &BTreeMap<String, MachineLook>,
    worker_id: &str,
    reason: EndReason,
    now: UtcTime,
) -> ServerResult<()> {
    let machine_ended = matches!(lookups.get(worker_id), Some(MachineLook::Ended { .. }));
    let end = End {
        reason,
        report: WorkerReport::default(),
        machine_ended,
    };
    if let Outcome::Done { value: worker, .. } = services.state.end_worker(worker_id, &end, now)?
        && let Work::Session(sid) = &worker.work
    {
        services.bell.ring(sid);
    }
    Ok(())
}

fn stop_worker_action(
    services: &Services,
    snap: &Snapshot,
    lookups: &BTreeMap<String, MachineLook>,
    worker_id: &str,
    now: UtcTime,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) -> ServerResult<()> {
    let Some(worker) = snap.workers.iter().find(|w| w.worker_id == worker_id) else {
        return Ok(());
    };
    if let Some(exec_id) = &worker.execution_id {
        cancel_execution(services, &worker.pool_id, exec_id, now, late_cancels)?;
    }
    let reason = if snap.controls.paused && snap.controls.stop_workers {
        EndReason::Paused
    } else if now >= worker.latest_end_at {
        EndReason::TimeLimit
    } else {
        match &worker.work {
            Work::Job(_) => EndReason::JobEnded,
            Work::Session(_) => EndReason::Stopped,
        }
    };
    end_worker_action(services, lookups, worker_id, reason, now)
}

fn settle_worker_action(
    services: &Services,
    snap: &Snapshot,
    lookups: &BTreeMap<String, MachineLook>,
    worker_id: &str,
    now: UtcTime,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) -> ServerResult<()> {
    let Some(worker) = snap.workers.iter().find(|w| w.worker_id == worker_id) else {
        return Ok(());
    };
    if let Some(MachineLook::Active { execution_id }) = lookups.get(worker_id) {
        cancel_execution(services, &worker.pool_id, execution_id, now, late_cancels)?;
        return Ok(());
    }
    if matches!(
        lookups.get(worker_id),
        Some(MachineLook::CouldNotLook { .. } | MachineLook::NotThere { .. })
    ) && let Some(exec_id) = &worker.execution_id
    {
        cancel_execution(services, &worker.pool_id, exec_id, now, late_cancels)?;
    }
    if let Some(evidence) = snap.evidence.get(worker_id) {
        let _ = services.state.settle_worker(worker_id, evidence, now)?;
    }
    Ok(())
}

fn correct_worker_action(
    services: &Services,
    snap: &Snapshot,
    lookups: &BTreeMap<String, MachineLook>,
    worker_id: &str,
    now: UtcTime,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) -> ServerResult<()> {
    if let Some(MachineLook::Active { execution_id }) = lookups.get(worker_id) {
        if let Some(worker) = services.state.read_worker(worker_id)?
            && worker
                .execution_id
                .as_deref()
                .is_none_or(|known| known == execution_id.as_str())
        {
            let _ = services
                .state
                .expect_correction(worker_id, execution_id, now)?;
            cancel_execution(services, &worker.pool_id, execution_id, now, late_cancels)?;
        }
        return Ok(());
    }
    if matches!(
        lookups.get(worker_id),
        Some(MachineLook::CouldNotLook { .. })
    ) {
        if let Some(worker) = services.state.read_worker(worker_id)?
            && let Some(exec_id) = &worker.execution_id
        {
            cancel_execution(services, &worker.pool_id, exec_id, now, late_cancels)?;
        }
        return Ok(());
    }
    if let Some(MachineLook::Ended { execution_id, .. }) = lookups.get(worker_id) {
        let Some(worker) = services.state.read_worker(worker_id)? else {
            return Ok(());
        };
        if worker
            .execution_id
            .as_deref()
            .is_some_and(|known| known != execution_id.as_str())
        {
            return Ok(());
        }
    }
    if let Some(evidence) = snap.evidence.get(worker_id) {
        let _ = services
            .state
            .correct_settlement(worker_id, evidence, now)?;
    }
    Ok(())
}

fn launch_target(
    services: &Services,
    snap: &Snapshot,
    work: &Work,
) -> ServerResult<Option<(u8, String, String)>> {
    match work {
        Work::Job(job_id) => Ok(services
            .state
            .read_job_spec(job_id)?
            .map(|spec| (spec.image.slot, spec.image.digest, spec.api_url))),
        Work::Session(session_id) => Ok(snap
            .sessions
            .iter()
            .find(|s| s.session_id == *session_id)
            .map(|s| (s.image.slot, s.image.digest.clone(), s.api_url.clone()))),
    }
}

fn launch_worker(
    services: &Services,
    tick_id: &str,
    turn: &TickTurn,
    snap: &Snapshot,
    action: &PlannedLaunch,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) -> ServerResult<bool> {
    let Some((image_slot, image_digest, api_url)) = launch_target(services, snap, &action.work)?
    else {
        return Ok(false);
    };
    let (mut wid_bytes, mut sec_bytes) = ([0u8; 13], [0u8; 32]);
    fill_random(&mut wid_bytes)?;
    fill_random(&mut sec_bytes)?;
    let worker_id = new_worker_id(wid_bytes);
    let secret = new_secret(sec_bytes);
    let launch = Launch {
        tick_id,
        worker_id: &worker_id,
        start_token_hash: brender_core::models::SecretString::new(hash_secret(secret.expose())),
        minimum_seconds: action.minimum_seconds,
        work: action.work.clone(),
    };
    let Outcome::Done { value: worker, .. } =
        services
            .state
            .reserve_worker(launch, &snap.shutting_down_overlap, services.now())?
    else {
        return Ok(true);
    };
    if worker.state != WorkerState::Launching
        || turn.expires_at.is_none_or(|end| services.now() >= end)
    {
        return Ok(false);
    }
    let accepted = dispatch_worker_launch(
        services,
        &worker,
        image_slot,
        image_digest,
        api_url,
        &secret,
        late_cancels,
    )?;
    if let Work::Session(sid) = &action.work {
        services.bell.ring(sid);
    }
    Ok(!accepted)
}

fn dispatch_worker_launch(
    services: &Services,
    worker: &brender_core::models::Worker,
    image_slot: u8,
    image_digest: String,
    api_url: String,
    secret: &brender_core::models::SecretString,
    late_cancels: &mut BTreeMap<String, LateCancel>,
) -> ServerResult<bool> {
    let Some(pool_cfg) = services.settings.pool(&worker.pool_id) else {
        return Ok(false);
    };
    match pool_cfg.backend {
        Backend::Metal => {
            dispatch_metal_order(services, worker, image_slot, image_digest, api_url, secret)
        }
        Backend::CloudRun | Backend::Ec2 => dispatch_cloud_launch(
            services,
            worker,
            image_slot,
            &image_digest,
            api_url,
            secret,
            late_cancels,
        ),
        _ => Ok(false),
    }
}

fn dispatch_metal_order(
    services: &Services,
    worker: &brender_core::models::Worker,
    image_slot: u8,
    image_digest: String,
    api_url: String,
    secret: &brender_core::models::SecretString,
) -> ServerResult<bool> {
    let Some(pool_cfg) = services.settings.pool(&worker.pool_id) else {
        return Ok(false);
    };
    if pool_cfg.backend != Backend::Metal {
        return Ok(false);
    }
    let mut exec_bytes = [0u8; 16];
    fill_random(&mut exec_bytes)?;
    let timeout = worker
        .time_limit_seconds
        .saturating_add(allowance_seconds(&services.settings, worker.work.kind()));
    let exec_id = format!("hst-{}", new_operation_id(exec_bytes));
    let order = LaunchOrder {
        worker_id: worker.worker_id.clone(),
        pool_id: worker.pool_id.clone(),
        image_slot,
        image_digest,
        timeout_seconds: timeout,
        api_url,
        start_token: token_text(TokenKind::Start, &worker.worker_id, secret),
    };
    let result =
        match services
            .state
            .host_launch(&worker.pool_id, order, exec_id, services.now())?
        {
            Outcome::Done { value: id, .. } => LaunchResult::Accepted(id),
            Outcome::Refused(detail) => LaunchResult::NotAccepted {
                message: detail.message,
                allowance_full: false,
            },
        };
    let cancel_id = match &result {
        LaunchResult::Accepted(id) => Some(id.clone()),
        _ => None,
    };
    let accepted = cancel_id.is_some();
    let recorded = services
        .state
        .record_launch(&worker.worker_id, result, services.now())?;
    if matches!(recorded, Outcome::Refused(_))
        && let Some(id) = cancel_id
    {
        let _ = services
            .state
            .host_cancel(&worker.pool_id, &id, services.now())?;
        return Ok(false);
    }
    Ok(accepted)
}

fn resume_creation(services: &Services, job_id: &str) -> ServerResult<()> {
    let Some(spec) = services.state.read_job_spec(job_id)? else {
        return Ok(());
    };
    let chunks = chunks_of(&spec)?;
    for batch in chunks.chunks(CHUNKS_AT_ONCE) {
        let _ = services.state.add_chunks(job_id, batch)?;
    }
    let _ = services.state.queue_job(job_id)?;
    Ok(())
}

#[derive(Serialize)]
struct ManifestFile<'a> {
    version: u64,
    job_id: &'a str,
    outcome: JobState,
    failure: &'a Option<brender_core::models::JobFailure>,
    scene_sha256: &'a str,
    pool_id: &'a str,
    image: &'a brender_core::models::PinnedImage,
    render: &'a brender_core::models::RenderSettings,
    frames: Vec<ManifestFrameRow<'a>>,
}

#[derive(Serialize)]
struct ManifestFrameRow<'a> {
    number: brender_core::models::FrameNumber,
    state: FrameState,
    #[serde(skip_serializing_if = "Option::is_none")]
    object: Option<&'a StoredObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parts: Option<&'a brender_core::models::FrameParts>,
    #[serde(skip_serializing_if = "str::is_empty")]
    error: &'a str,
}

pub fn finish_job(services: &Services, job: &Job) -> ServerResult<()> {
    let Some(outcome) = job.outcome else {
        return Ok(());
    };
    let Some(spec) = services.state.read_job_spec(&job.job_id)? else {
        return Ok(());
    };
    let chunks = read_all_chunks(services, &spec)?;
    let frame_map: BTreeMap<_, _> = chunks
        .iter()
        .flat_map(|c| c.frames.iter())
        .map(|f| (f.number, f))
        .collect();
    let frames = spec
        .frames
        .iter()
        .map(|&number| manifest_frame_row(number, frame_map.get(&number).copied()))
        .collect();
    let manifest = ManifestFile {
        version: 1,
        job_id: &job.job_id,
        outcome,
        failure: &job.failure,
        scene_sha256: &spec.scene_sha256,
        pool_id: &spec.pool_id,
        image: &spec.image,
        render: &spec.render,
        frames,
    };
    let bytes =
        serde_json::to_vec(&manifest).map_err(|e| ServerError::StoreUnavailable(e.to_string()))?;
    let stored = services
        .blobs
        .write(&format!("jobs/{}/manifest.json", job.job_id), &bytes)?;
    let _ = services
        .state
        .finish_job(&job.job_id, stored, services.now())?;
    Ok(())
}

fn manifest_frame_row(
    number: brender_core::models::FrameNumber,
    frame: Option<&brender_core::models::Frame>,
) -> ManifestFrameRow<'_> {
    match frame {
        None => ManifestFrameRow {
            number,
            state: FrameState::Skipped,
            object: None,
            parts: None,
            error: "",
        },
        Some(f) if f.state == FrameState::Missing => ManifestFrameRow {
            number,
            state: FrameState::Skipped,
            object: None,
            parts: None,
            error: "",
        },
        Some(f) if f.result.is_some() => ManifestFrameRow {
            number,
            state: f.state,
            object: f.result.as_ref().map(|r| &r.object),
            parts: f.result.as_ref().and_then(|r| r.parts.as_ref()),
            error: "",
        },
        Some(f) => ManifestFrameRow {
            number,
            state: f.state,
            object: None,
            parts: None,
            error: &f.last_error,
        },
    }
}

pub fn read_all_chunks(services: &Services, spec: &JobSpec) -> ServerResult<Vec<Chunk>> {
    let count = spec.frames.len().div_ceil(spec.chunk_frames);
    let indexes: Vec<u64> = (0..count).filter_map(|i| u64::try_from(i).ok()).collect();
    let mut out = Vec::new();
    for batch in indexes.chunks(CHUNKS_AT_ONCE) {
        out.extend(services.state.read_chunks(&spec.job_id, batch)?);
    }
    Ok(out)
}

fn run_cleanups(services: &Services) -> ServerResult<()> {
    let items = services.state.list_due_cleanups(services.now(), 50)?;
    for due in items {
        match due {
            DueCleanup::Job(job) => clean_job(services, &job)?,
            DueCleanup::Session(session) => clean_session(services, &session.session_id)?,
            DueCleanup::Scene(scene) => clean_scene(services, &scene)?,
        }
    }
    let now_sec = services.now().as_second();
    let prev = services.last_chunk_prune_sec.load(Ordering::Relaxed);
    if now_sec.saturating_sub(prev) >= CHUNK_PRUNE_INTERVAL_SECONDS
        && services
            .last_chunk_prune_sec
            .compare_exchange(prev, now_sec, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        let chunk_ttl = Duration::from_secs(services.settings.scene_days.saturating_mul(86_400));
        let _ = services.blobs.prune_expired_chunks(chunk_ttl)?;
    }
    Ok(())
}

fn clean_job(services: &Services, job: &Job) -> ServerResult<()> {
    let Some(spec) = services.state.read_job_spec(&job.job_id)? else {
        return Ok(());
    };
    let now = services.now();
    let prefix = format!("jobs/{}/", job.job_id);
    if retention::frames_are_kept(job, &services.settings, now)? {
        let keys = services.blobs.list_keys(&prefix)?;
        let chunks = read_all_chunks(services, &spec)?;
        for key in retention::leftovers(job, &chunks, &keys)? {
            services.blobs.delete(&key)?;
        }
        let _ = services.state.job_files_deleted(&job.job_id, false, now)?;
    } else {
        let chunks = read_all_chunks(services, &spec)?;
        let indexes: Vec<u64> = chunks
            .iter()
            .filter(|c| c.frames.iter().any(|f| !f.last_error.is_empty()))
            .map(|c| c.index)
            .collect();
        for batch in indexes.chunks(20) {
            let _ = services.state.clear_frame_errors(&job.job_id, batch, now)?;
        }
        for key in services.blobs.list_keys(&prefix)? {
            services.blobs.delete(&key)?;
        }
        let _ = services.state.job_files_deleted(&job.job_id, true, now)?;
    }
    Ok(())
}

fn clean_session(services: &Services, session_id: &str) -> ServerResult<()> {
    let mut after = 0;
    loop {
        let cmds = services.state.list_commands(session_id, after, 20, false)?;
        if cmds.is_empty() {
            break;
        }
        if let Some(last) = cmds.last() {
            after = last.sequence;
        }
        let ids: Vec<String> = cmds.into_iter().map(|c| c.command_id).collect();
        let _ = services
            .state
            .clear_command_texts(session_id, &ids, services.now())?;
    }
    let prefix = format!("sessions/{session_id}/");
    for key in services.blobs.list_keys(&prefix)? {
        services.blobs.delete(&key)?;
    }
    let _ = services
        .state
        .session_files_deleted(session_id, services.now())?;
    Ok(())
}

fn clean_scene(services: &Services, scene: &brender_core::models::Scene) -> ServerResult<()> {
    let now = services.now();
    let current = if scene.state == SceneState::Deleted {
        scene.clone()
    } else {
        match services
            .state
            .mark_or_delete_scene(&scene.project_id, &scene.sha256, now)?
        {
            Outcome::Done { value, .. } => value,
            Outcome::Refused(_) => return Ok(()),
        }
    };
    if current.state == SceneState::Deleted {
        services.blobs.delete(&current.upload_key)?;
        let _ = services.state.scene_object_deleted(
            &current.project_id,
            &current.sha256,
            &current.upload_key,
        )?;
    }
    Ok(())
}
