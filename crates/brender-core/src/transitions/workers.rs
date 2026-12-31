use super::{
    chunks::{self, LeaseId},
    host::is_host_fresh,
    jobs, pools,
    sessions::{self, SessionParts},
    tick,
};
use crate::{
    ledger::{self, Account},
    limits::{self, Grant},
    scheduler::Snapshot,
    settings::{Backend, PoolSettings},
    tokens::same_hash,
};
use crate::{
    models::{
        AbandonedLaunch, Checked, Chunk, Cost, Decision, EndEvidence, EndReason, FailureReason,
        FrameNumber, HostOrderState, HostState, Job, JobFailure, JobState, LedgerEntry,
        Milliseconds, MoneyState, OpenWorker, Phases, PinnedImage, Pool, ProviderTimes, Record,
        Refusal, Seconds, SecretString, Session, SessionState, StoredHash, TickTurn, UtcTime,
        Waiter, Work, Worker, WorkerReport, WorkerState, add, after, count, done, refused,
        repeated, write,
    },
    settings::Settings,
};

pub struct Launch<'a> {
    pub tick_id: &'a str,
    pub worker_id: &'a str,
    pub start_token_hash: SecretString,
    pub minimum_seconds: Seconds,
    pub work: Work,
}
struct Request<'a> {
    project: &'a str,
    key: &'a str,
    label: &'a Option<String>,
    image: &'a PinnedImage,
    pool: &'a str,
    minimum: Seconds,
    served: Record,
    waiter: Waiter,
}
fn request<'a>(snap: &'a Snapshot, launch: &Launch<'_>) -> Checked<Request<'a>> {
    match &launch.work {
        Work::Job(id) => {
            let job = snap.job(id)?;
            let spec = snap
                .specs
                .iter()
                .find(|s| s.job_id == *id)
                .ok_or(Refusal::IncompleteSnapshot)?;
            if !job.runnable() || job.pending_chunks.is_empty() {
                return Err(Refusal::WrongState);
            }
            if spec.project_id != job.project_id
                || spec.pool_id != job.pool_id
                || spec.image.slot != job.image_slot
            {
                return Err(Refusal::Mismatch);
            }
            Ok(Request {
                project: &job.project_id,
                key: &spec.key_id,
                label: &spec.label,
                image: &spec.image,
                pool: &job.pool_id,
                minimum: launch.minimum_seconds,
                served: Job {
                    waiting: None,
                    ..job.clone()
                }
                .into(),
                waiter: Waiter::Project(job.project_id.clone()),
            })
        }
        Work::Session(id) => {
            let session = snap.session(id)?;
            if session.state != SessionState::Waiting || session.stop_asked {
                return Err(Refusal::WrongState);
            }
            let served = Session {
                state: SessionState::Starting,
                worker_id: Some(launch.worker_id.into()),
                ..session.clone()
            };
            Ok(Request {
                project: &session.project_id,
                key: &session.key_id,
                label: &session.label,
                image: &session.image,
                pool: &session.pool_id,
                minimum: session.minutes.checked_mul(60).ok_or(Refusal::Overflow)?,
                served: served.into(),
                waiter: Waiter::Session(id.clone()),
            })
        }
    }
}
fn check_pool(
    s: &Settings,
    snap: &Snapshot,
    pool: &Pool,
    p: &PoolSettings,
    r: &Request<'_>,
    now: UtcTime,
) -> Checked<()> {
    if !pool.enabled(p) {
        return Err(Refusal::PoolDisabled);
    }
    if pool.backoff(s, now) || snap.unreadable.contains(&p.pool_id) {
        return Err(Refusal::ProviderProblem);
    }
    if pool.image(r.image.slot) != Some(r.image) {
        return Err(Refusal::NoImage);
    }
    if p.backend == Backend::Metal {
        let h = snap.host(&p.pool_id).ok_or(Refusal::IncompleteSnapshot)?;
        if !is_host_fresh(h, now, s) {
            return Err(Refusal::HostOffline);
        }
        if h.paused {
            return Err(Refusal::HostPaused);
        }
        if pools::host_digest(h).as_ref() != Some(&r.image.digest) {
            return Err(Refusal::NoImage);
        }
    }
    if !pools::fits(s, snap, p, 0, false)? {
        return Err(Refusal::PoolFull);
    }
    Ok(())
}
fn new_worker(
    s: &Settings,
    p: &PoolSettings,
    r: &Request<'_>,
    launch: Launch<'_>,
    grant: Grant,
    now: UtcTime,
) -> Checked<Worker> {
    let longest = add(
        add(limits::start_window_seconds(s, p), grant.time_limit_seconds)?,
        add(
            limits::allowance_seconds(s, launch.work.kind()),
            s.forced_stop_seconds,
        )?,
    )?;
    Ok(Worker {
        worker_id: launch.worker_id.into(),
        work: launch.work,
        project_id: r.project.into(),
        pool_id: p.pool_id.clone(),
        image_slot: r.image.slot,
        state: WorkerState::Launching,
        start_token_hash: StoredHash::from(launch.start_token_hash),
        worker_token_hash: None,
        launched_at: now,
        not_found_at: None,
        start_deadline_at: after(now, s.start_deadline_seconds)?,
        latest_end_at: after(now, longest)?,
        time_limit_seconds: grant.time_limit_seconds,
        execution_id: None,
        registered_at: None,
        last_seen_at: None,
        chunk_index: None,
        yield_asked: false,
        phases: Phases::default(),
        frames_done: 0,
        frames_lost: 0,
        end_reason: None,
        ended_at: None,
        corrections: 0,
        expected_at: None,
    })
}
fn new_entry(
    s: &Settings,
    snap: &Snapshot,
    w: &Worker,
    r: &Request<'_>,
    p: &PoolSettings,
    reserved: Cost,
) -> Checked<LedgerEntry> {
    let (day, month) = ledger::periods_of(w.launched_at, &s.time_zone)?;
    if snap.day.period != day || snap.month.period != month {
        return Err(Refusal::Mismatch);
    }
    Ok(LedgerEntry {
        worker_id: w.worker_id.clone(),
        project_id: w.project_id.clone(),
        work: w.work.clone(),
        label: r.label.clone(),
        key_id: r.key.into(),
        pool_id: w.pool_id.clone(),
        gpu: p.gpu.clone(),
        cpu: p.cpu,
        memory_gib: p.memory_gib,
        region: p.region.clone(),
        image_digest: r.image.digest.clone(),
        execution_id: None,
        launched_at: w.launched_at,
        process_started_at: None,
        day,
        month,
        started_at: None,
        ended_at: None,
        provider_times: ProviderTimes::new(),
        phases: Phases::default(),
        frames_done: 0,
        frames_lost: 0,
        end_reason: None,
        money: MoneyState::Reserved,
        reserved,
        price_version: s
            .price_tables
            .last()
            .ok_or(Refusal::InvalidSettings)?
            .version,
        prices: s.unit_prices(&p.pool_id)?,
        cost: None,
        settled_at: None,
    })
}
pub fn decide_reserve_worker(
    s: &Settings,
    snap: &Snapshot,
    turn: &TickTurn,
    launch: Launch<'_>,
    now: UtcTime,
) -> Decision<Worker> {
    if let Some(old) = snap
        .workers
        .iter()
        .find(|w| w.worker_id == launch.worker_id)
    {
        return replay(old, &launch);
    }
    if !tick::has_turn(turn, launch.tick_id, now) {
        return refused(Refusal::TurnLost);
    }
    if snap.controls.paused {
        return refused(Refusal::Paused);
    }
    let r = check!(request(snap, &launch));
    let mut pool = check!(snap.pool(r.pool)).clone();
    let p = check!(s.pool(r.pool).ok_or(Refusal::PoolDisabled));
    check!(check_pool(s, snap, &pool, p, &r, now));
    let kind = launch.work.kind();
    check!(pool.slot(p.max_workers, kind, Some(&r.waiter)));
    let grant = check!(limits::grant_time(
        s,
        &snap.controls,
        &snap.day,
        &snap.month,
        p,
        kind,
        r.minimum
    ));
    let w = check!(new_worker(s, p, &r, launch, grant, now));
    let entry = check!(new_entry(s, snap, &w, &r, p, grant.reserved));
    let day = check!(ledger::reserve(&snap.day, grant.reserved));
    let month = check!(ledger::reserve(&snap.month, grant.reserved));
    pool.occupy(
        OpenWorker {
            worker_id: w.worker_id.clone(),
            kind,
            project_id: w.project_id.clone(),
            image_slot: w.image_slot,
        },
        &r.waiter,
        now,
    );
    done(
        w.clone(),
        vec![
            w.into(),
            entry.into(),
            day.into(),
            month.into(),
            pool.into(),
            r.served,
        ],
    )
}
#[derive(Clone)]
pub enum LaunchResult {
    Unclear,
    Accepted(String),
    NotAccepted {
        message: String,
        allowance_full: bool,
    },
}
pub fn decide_worker_launched(
    a: &Account<'_>,
    owner: Owner<'_>,
    result: LaunchResult,
    s: &Settings,
    now: UtcTime,
) -> Decision<Worker> {
    if !a.valid() || !owner.matches(a.worker) {
        return refused(Refusal::Mismatch);
    }
    let mut w = a.worker.clone();
    match result {
        LaunchResult::Unclear => done(w, vec![]),
        LaunchResult::Accepted(id) => accepted(w, a.pool, id, now),
        LaunchResult::NotAccepted {
            message,
            allowance_full,
        } => {
            if w.end_reason == Some(EndReason::LaunchRefused) {
                return repeated(w);
            }
            if w.state != WorkerState::Launching || a.entry.money != MoneyState::Reserved {
                return refused(Refusal::WrongState);
            }
            w.state = WorkerState::Ended;
            w.end_reason = Some(EndReason::LaunchRefused);
            w.ended_at = Some(now);
            let pool = pools::without_worker(a.pool.clone(), &w);
            let pool = check!(pools::launch_failed(
                pool,
                &message,
                s,
                now,
                !allowance_full
            ));
            let (pool, mut records) = check!(owner.no_work(pool, &w, s, now));
            w.state = WorkerState::Settled;
            let entry = LedgerEntry {
                money: MoneyState::NeverStarted,
                cost: Some(Cost::default()),
                settled_at: Some(now),
                end_reason: w.end_reason,
                ..a.entry.clone()
            };
            let mut writes = vec![
                w.clone().into(),
                entry.into(),
                check!(ledger::settle(a.day, a.entry, Cost::default())).into(),
                check!(ledger::settle(a.month, a.entry, Cost::default())).into(),
                pool.into(),
            ];
            writes.append(&mut records);
            done(w, writes)
        }
    }
}
#[derive(Clone, Copy)]
pub enum Owner<'a> {
    Job(&'a Job, Option<&'a Chunk>),
    Session(SessionParts<'a>),
}
impl Owner<'_> {
    fn matches(self, w: &Worker) -> bool {
        match (self, &w.work) {
            (Self::Job(job, _), Work::Job(id)) => {
                &job.job_id == id && job.pool_id == w.pool_id && job.project_id == w.project_id
            }
            (Self::Session(p), Work::Session(id)) => {
                &p.session.session_id == id
                    && p.session.pool_id == w.pool_id
                    && p.session.project_id == w.project_id
            }
            _ => false,
        }
    }
    fn active(self, w: &Worker) -> Checked<()> {
        if !self.matches(w) {
            return Err(Refusal::Mismatch);
        }
        match self {
            Self::Job(job, _) if !job.runnable() => Err(Refusal::JobEnded),
            Self::Session(p)
                if p.session.ended() || p.session.worker_id.as_ref() != Some(&w.worker_id) =>
            {
                Err(Refusal::SessionEnded)
            }
            _ => Ok(()),
        }
    }
    fn no_work(
        self,
        pool: Pool,
        w: &Worker,
        s: &Settings,
        now: UtcTime,
    ) -> Checked<(Pool, Vec<Record>)> {
        match self {
            Self::Job(..) => Ok((pool, vec![])),
            Self::Session(p) => {
                sessions::worker_ended(p, pool, w, &WorkerReport::default(), s, now)
            }
        }
    }
}
pub struct Registration<'a> {
    pub start_token_hash: &'a str,
    pub worker_token_hash: SecretString,
    pub uptime_ms: Milliseconds,
}
pub fn decide_register_worker(
    mut w: Worker,
    owner: Owner<'_>,
    mut entry: LedgerEntry,
    reg: Registration<'_>,
    host: Option<&HostState>,
    now: UtcTime,
) -> Decision<Worker> {
    if !same_hash(w.start_token_hash.expose(), reg.start_token_hash) {
        return refused(Refusal::TokenInvalid);
    }
    if let Some(hash) = &w.worker_token_hash {
        if !same_hash(hash.expose(), reg.worker_token_hash.expose()) {
            return refused(Refusal::TokenInvalid);
        }
        return if w.state == WorkerState::Active {
            repeated(w)
        } else {
            refused(Refusal::WorkerEnded)
        };
    }
    if !matches!(w.state, WorkerState::Launching | WorkerState::Starting)
        || now >= w.start_deadline_at
    {
        return refused(Refusal::TokenInvalid);
    }
    if entry.worker_id != w.worker_id || entry.money != MoneyState::Reserved || entry.work != w.work
    {
        return refused(Refusal::Mismatch);
    }
    check!(owner.active(&w));
    let mut writes = vec![];
    if let Some(mut h) = host.cloned() {
        check!(consume_token(&mut h, &w, now));
        writes.push(h.into());
    }
    let started = check!(
        now.checked_sub(std::time::Duration::from_millis(
            i64::from(reg.uptime_ms).unsigned_abs()
        ))
        .map_err(|_| Refusal::Overflow)
    );
    entry.process_started_at = Some(started);
    w.state = WorkerState::Active;
    w.worker_token_hash = Some(StoredHash::from(reg.worker_token_hash));
    w.registered_at = Some(now);
    w.last_seen_at = Some(now);
    if let Owner::Session(p) = owner {
        let seconds = check!(p.session.minutes.checked_mul(60).ok_or(Refusal::Overflow));
        writes.insert(
            0,
            Session {
                limit_at: Some(check!(after(started, seconds))),
                ..p.session.clone()
            }
            .into(),
        );
    }
    writes.insert(0, entry.into());
    writes.insert(0, w.clone().into());
    done(w, writes)
}
fn grow(p: &mut Phases, q: &Phases) {
    p.starting_ms = p.starting_ms.max(q.starting_ms);
    p.loading_ms = p.loading_ms.max(q.loading_ms);
    p.rendering_ms = p.rendering_ms.max(q.rendering_ms);
    p.uploading_ms = p.uploading_ms.max(q.uploading_ms);
    p.idle_ms = p.idle_ms.max(q.idle_ms);
}
pub fn decide_heartbeat(
    mut w: Worker,
    owner: Owner<'_>,
    phases: &Phases,
    lease: Option<(LeaseId, Option<FrameNumber>)>,
    s: &Settings,
    now: UtcTime,
) -> Decision<Worker> {
    if w.state != WorkerState::Active {
        return refused(Refusal::WorkerEnded);
    }
    check!(owner.active(&w));
    let mut writes = vec![];
    if let Some((id, frame)) = lease {
        let Owner::Job(job, Some(c)) = owner else {
            return refused(Refusal::LeaseLost);
        };
        if w.chunk_index != Some(id.index) || c.job_id != job.job_id {
            return refused(Refusal::LeaseLost);
        }
        writes.push(
            check!(chunks::renew_lease(
                c.clone(),
                &w.worker_id,
                id,
                frame,
                s,
                now
            ))
            .into(),
        );
    }
    w.last_seen_at = w.last_seen_at.max(Some(now));
    grow(&mut w.phases, phases);
    writes.insert(0, w.clone().into());
    done(w, writes)
}
pub fn decide_note_look(
    mut w: Worker,
    evidence: &EndEvidence,
    s: &Settings,
    now: UtcTime,
) -> Decision<Worker> {
    if w.execution_id.is_some() || w.registered_at.is_some() {
        return refused(Refusal::WrongState);
    }
    match evidence {
        EndEvidence::CouldNotLook {
            saw_a_machine: true,
            ..
        } => {
            if w.expected_at.is_some() {
                return repeated(w);
            }
            w.expected_at = Some(now);
        }
        EndEvidence::NotThere {
            looked_at,
            may_be_forgotten,
        } => {
            if w.state == WorkerState::Settled {
                return refused(Refusal::WrongState);
            }
            if w.not_found_at.is_some() {
                return repeated(w);
            }
            if *may_be_forgotten || *looked_at < check!(after(w.launched_at, s.lost_launch_seconds))
            {
                return refused(Refusal::TooEarly);
            }
            w.not_found_at = Some(*looked_at);
        }
        _ => return refused(Refusal::TooEarly),
    }
    write(w)
}
pub fn decide_abandon_worker(
    mut w: Worker,
    pool: Pool,
    owner: Owner<'_>,
    look: &EndEvidence,
    s: &Settings,
    now: UtcTime,
) -> Decision<Worker> {
    if w.end_reason == Some(EndReason::Abandoned) {
        return repeated(w);
    }
    if w.state != WorkerState::Launching || w.expected_at.is_some() {
        return refused(Refusal::WrongState);
    }
    if !owner.matches(&w) || w.pool_id != pool.pool_id {
        return refused(Refusal::Mismatch);
    }
    let EndEvidence::NotThere {
        looked_at,
        may_be_forgotten: false,
    } = look
    else {
        return refused(Refusal::ProviderProblem);
    };
    if *looked_at < check!(after(w.launched_at, s.lost_launch_seconds)) {
        return refused(Refusal::TooEarly);
    }
    if check!(count(pool.abandoned.len())) >= s.max_abandoned_launches {
        return refused(Refusal::ProviderProblem);
    }
    w.state = WorkerState::Abandoned;
    w.end_reason = Some(EndReason::Abandoned);
    w.ended_at = Some(now);
    let mut pool = pools::without_worker(pool, &w);
    pool.abandoned.push(AbandonedLaunch {
        worker_id: w.worker_id.clone(),
        image_slot: w.image_slot,
    });
    let pool = check!(pools::launch_failed(
        pool,
        "the provider does not show a launch",
        s,
        now,
        true
    ));
    let (pool, mut records) = check!(owner.no_work(pool, &w, s, now));
    records.insert(0, pool.into());
    records.insert(0, w.clone().into());
    done(w, records)
}
fn allowed(state: WorkerState, reason: EndReason) -> bool {
    use EndReason::{
        Crashed, Idle, JobEnded, Maintenance, NeverRegistered, NoWork, Paused, SceneFailed,
        StartTimeout, Stopped, TimeLimit, Yielded,
    };
    match state {
        WorkerState::Launching => reason == StartTimeout,
        WorkerState::Starting => matches!(
            reason,
            StartTimeout | NeverRegistered | JobEnded | Stopped | Paused
        ),
        WorkerState::Active => matches!(
            reason,
            NoWork
                | JobEnded
                | Yielded
                | TimeLimit
                | Maintenance
                | SceneFailed
                | Crashed
                | Idle
                | Stopped
                | Paused
        ),
        _ => false,
    }
}
pub struct End {
    pub reason: EndReason,
    pub report: WorkerReport,
    pub machine_ended: bool,
}
pub fn decide_end_worker(
    w: Worker,
    owner: Owner<'_>,
    pool: Pool,
    end: &End,
    s: &Settings,
    now: UtcTime,
) -> Decision<Worker> {
    if matches!(
        w.state,
        WorkerState::Ended | WorkerState::Lost | WorkerState::Settled
    ) {
        return repeated(w);
    }
    if !allowed(w.state, end.reason)
        || (end.reason == EndReason::SceneFailed) != end.report.failure.is_some()
    {
        return refused(Refusal::WrongState);
    }
    let early = end.machine_ended
        && s.pool(&w.pool_id)
            .is_some_and(|p| p.backend == Backend::Metal);
    if end.reason == EndReason::StartTimeout && !early && now < w.start_deadline_at {
        return refused(Refusal::TooEarly);
    }
    finish(w, owner, pool, end, s, now)
}
pub fn decide_mark_worker_lost(
    w: Worker,
    owner: Owner<'_>,
    pool: Pool,
    machine_ended: bool,
    s: &Settings,
    now: UtcTime,
) -> Decision<Worker> {
    if w.state != WorkerState::Active {
        return refused(Refusal::WrongState);
    }
    let seen = check!(w.last_seen_at.ok_or(Refusal::WrongState));
    if !machine_ended && now < check!(after(seen, s.lease_seconds)) {
        return refused(Refusal::TooEarly);
    }
    finish(
        w,
        owner,
        pool,
        &End {
            reason: EndReason::Lost,
            report: WorkerReport::default(),
            machine_ended,
        },
        s,
        now,
    )
}
fn finish(
    mut w: Worker,
    owner: Owner<'_>,
    mut pool: Pool,
    end: &End,
    s: &Settings,
    now: UtcTime,
) -> Decision<Worker> {
    if !owner.matches(&w) || pool.pool_id != w.pool_id {
        return refused(Refusal::Mismatch);
    }
    let old = pool.clone();
    let reason = end.reason;
    grow(&mut w.phases, &end.report.phases);
    let default = pool
        .image(w.image_slot)
        .zip(pool.default_image())
        .is_some_and(|(a, b)| a.digest == b.digest);
    if reason == EndReason::StartTimeout
        || reason == EndReason::NeverRegistered && default && owner.active(&w).is_ok()
    {
        let problem = if reason == EndReason::StartTimeout {
            "the provider did not start a launch in time"
        } else {
            "a machine ran but its worker never registered"
        };
        pool = check!(pools::launch_failed(pool, problem, s, now, true));
    }
    w.state = if reason == EndReason::Lost {
        WorkerState::Lost
    } else {
        WorkerState::Ended
    };
    w.end_reason = Some(reason);
    w.ended_at = Some(now);
    let mut records = match owner {
        Owner::Session(parts) => {
            let (updated, records) =
                check!(sessions::worker_ended(parts, pool, &w, &end.report, s, now));
            pool = updated;
            records
        }
        Owner::Job(job, chunk) => check!(end_job(&mut w, job, chunk, end, s)),
    };
    w.chunk_index = None;
    if pool != old {
        records.push(pool.into());
    }
    records.insert(0, w.clone().into());
    done(w, records)
}
fn end_job(
    w: &mut Worker,
    old: &Job,
    chunk: Option<&Chunk>,
    end: &End,
    s: &Settings,
) -> Checked<Vec<Record>> {
    let mut job = old.clone();
    let mut records = vec![];
    if job.ended_at.is_some() {
        return Ok(records);
    }
    if chunk.map(|c| c.index) != w.chunk_index {
        return Err(Refusal::IncompleteSnapshot);
    }
    if let Some(mut c) = chunk.cloned() {
        chunks::end_lease(
            w,
            &mut job,
            &mut c,
            matches!(end.reason, EndReason::Lost | EndReason::Crashed),
            s,
        )?;
        records.push(c.into());
    }
    job.timing.startup_ms = job.timing.startup_ms.max(startup(w)?);
    job.timing.unfinished_frame_ms = job
        .timing
        .unfinished_frame_ms
        .max(i64::from(end.report.unfinished_frame_ms).unsigned_abs());
    if w.frames_done > 0 {
        job.workers_without_frame = 0;
    } else if matches!(
        end.reason,
        EndReason::TimeLimit | EndReason::Crashed | EndReason::Lost | EndReason::NeverRegistered
    ) {
        job.workers_without_frame = add(job.workers_without_frame, 1)?;
    }
    if job.runnable() {
        let failure = end.report.failure.clone().or_else(|| {
            (job.workers_without_frame >= s.max_workers_without_frame).then(|| JobFailure {
                reason: FailureReason::NoProgress,
                message: format!(
                    "{} workers in a row finished no frame",
                    job.workers_without_frame
                ),
                frame: None,
                output_tail: String::new(),
                needed_nano_usd: None,
            })
        });
        if failure.is_some() {
            jobs::finalise(&mut job, JobState::Failed, failure);
        }
    }
    if job != *old {
        records.push(job.into());
    }
    Ok(records)
}
pub(crate) fn startup(w: &Worker) -> Checked<u64> {
    add(
        i64::from(w.phases.starting_ms).unsigned_abs(),
        i64::from(w.phases.loading_ms).unsigned_abs(),
    )
}

fn replay(old: &Worker, launch: &Launch<'_>) -> Decision<Worker> {
    if old.work != launch.work
        || !same_hash(
            old.start_token_hash.expose(),
            launch.start_token_hash.expose(),
        )
    {
        return refused(Refusal::Mismatch);
    }
    repeated(old.clone())
}
fn accepted(mut w: Worker, pool: &Pool, id: String, now: UtcTime) -> Decision<Worker> {
    if w.execution_id.as_ref() == Some(&id) {
        return repeated(w);
    }
    if w.execution_id.is_some() {
        return refused(Refusal::Mismatch);
    }
    if w.state == WorkerState::Settled {
        let d = ledger::decide_expect_correction(&w, pool, &id, now);
        w.expected_at = w.expected_at.max(Some(now));
        w.execution_id = Some(id);
        return done(w, d.writes);
    }
    if w.state == WorkerState::Launching {
        w.state = WorkerState::Starting;
    }
    w.execution_id = Some(id);
    write(w)
}
fn consume_token(h: &mut HostState, w: &Worker, now: UtcTime) -> Checked<()> {
    let Some(order) = h.order.as_mut() else {
        return Err(Refusal::TokenInvalid);
    };
    if h.pool_id != w.pool_id
        || order.worker_id != w.worker_id
        || order.state != HostOrderState::Running
        || order.start_token.take().is_none()
        || order.cancel_requested
        || now >= order.expires_at
    {
        return Err(Refusal::TokenInvalid);
    }
    Ok(())
}
