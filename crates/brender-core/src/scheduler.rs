use crate::{
    ledger,
    limits::{Grant, grant_time},
    models::{
        Checked, Chunk, Controls, EndEvidence, FailureReason, FrameState, HostState, Job,
        JobFailure, JobSpec, JobState, JobTiming, KeptSlot, OpenWorker, PeriodTotals, Pool,
        PoolStatus, Refusal, RefusalDetail, Scene, Seconds, Session, SessionState, UtcTime, Waiter,
        WaitingReason, Work, Worker, WorkerKind, WorkerState, add, after, count,
    },
    settings::{Backend, PoolSettings, Settings},
    transitions::{host::is_host_fresh, pools, workers::startup},
};
use std::collections::{BTreeMap, BTreeSet};
pub const FRAMES_FOR_A_KNOWN_SPEED: u64 = 2;
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub controls: Controls,
    pub day: PeriodTotals,
    pub month: PeriodTotals,
    pub pools: Vec<Pool>,
    pub hosts: Vec<HostState>,
    pub workers: Vec<Worker>,
    pub jobs: Vec<Job>,
    pub specs: Vec<JobSpec>,
    pub chunks: Vec<Chunk>,
    pub sessions: Vec<Session>,
    pub scenes: Vec<Scene>,
    pub unreadable: BTreeSet<String>,
    pub shutting_down_overlap: BTreeMap<String, u64>,
    pub evidence: BTreeMap<String, EndEvidence>,
}
impl Snapshot {
    pub fn pool(&self, id: &str) -> Checked<&Pool> {
        self.pools
            .iter()
            .find(|p| p.pool_id == id)
            .ok_or(Refusal::IncompleteSnapshot)
    }
    #[must_use]
    pub fn host(&self, id: &str) -> Option<&HostState> {
        self.hosts.iter().find(|h| h.pool_id == id)
    }
    pub fn job(&self, id: &str) -> Checked<&Job> {
        self.jobs
            .iter()
            .find(|j| j.job_id == id)
            .ok_or(Refusal::IncompleteSnapshot)
    }
    pub fn session(&self, id: &str) -> Checked<&Session> {
        self.sessions
            .iter()
            .find(|j| j.session_id == id)
            .ok_or(Refusal::IncompleteSnapshot)
    }
    pub fn leased(&self, job: &Job) -> impl Iterator<Item = &Chunk> {
        self.chunks
            .iter()
            .filter(move |c| c.job_id == job.job_id && c.lease.is_some())
    }
    pub(crate) fn stopping(&self, w: &Worker) -> Checked<bool> {
        Ok(self.controls.paused && self.controls.stop_workers
            || match &w.work {
                Work::Job(id) => !self.job(id)?.runnable(),
                Work::Session(id) => {
                    let session = self.session(id)?;
                    session.ended() || session.stop_asked
                }
            })
    }
    fn must_stop(&self, w: &Worker) -> Checked<bool> {
        Ok(self.controls.paused && self.controls.stop_workers
            || match &w.work {
                Work::Job(id) => !self.job(id)?.runnable(),
                Work::Session(id) => {
                    let session = self.session(id)?;
                    session.ended() || !session.open() && session.stop_asked
                }
            })
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub pool_id: String,
    pub work: Work,
    pub minimum_seconds: Seconds,
    pub grant: Grant,
}
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Launch(Launch),
    AskToYield(KeptSlot),
    DropKeptSlot {
        pool_id: String,
        worker_id: String,
    },
    RefuseSession {
        session_id: String,
        possible_minutes: u64,
        message: String,
    },
    FailJob {
        job_id: String,
        failure: JobFailure,
    },
    SetWaiting {
        job_id: String,
        reason: Option<WaitingReason>,
    },
    ExpireLease {
        job_id: String,
        index: u64,
        epoch: u64,
    },
    MarkLost(String),
    Abandon(String),
    StartTimeout(String),
    NeverRegistered(String),
    Settle(String),
    Stop(String),
    LookUp(String),
    Correct(String),
    FinishJob(String),
    ResumeCreation(String),
    CleanJob(String),
    CleanSession(String),
    CleanScene {
        project_id: String,
        sha256: String,
    },
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TickPlan {
    pub actions: Vec<Action>,
}

fn maintenance(
    s: &Settings,
    snap: &Snapshot,
    now: UtcTime,
    actions: &mut Vec<Action>,
) -> Checked<()> {
    let mut stops = vec![];
    for w in &snap.workers {
        let id = &w.worker_id;
        let evidence = snap.evidence.get(id);
        let ended = matches!(evidence, Some(EndEvidence::Ended(_)));
        let action = match w.state {
            WorkerState::Settled if snap.pool(&w.pool_id)?.to_confirm.contains(id) => {
                Action::Correct(id.clone())
            }
            WorkerState::Ended | WorkerState::Lost | WorkerState::Abandoned => {
                Action::Settle(id.clone())
            }
            WorkerState::Active
                if ended
                    || after(
                        w.last_seen_at.ok_or(Refusal::IncompleteSnapshot)?,
                        s.lease_seconds,
                    )? <= now =>
            {
                Action::MarkLost(id.clone())
            }
            WorkerState::Active if now >= w.latest_end_at || snap.must_stop(w)? => {
                stops.push(Action::Stop(id.clone()));
                continue;
            }
            WorkerState::Starting if ended => Action::NeverRegistered(id.clone()),
            WorkerState::Starting
                if matches!(evidence, Some(EndEvidence::EndedWithoutStart))
                    && s.pool(&w.pool_id)
                        .is_some_and(|p| p.backend == Backend::Metal) =>
            {
                Action::StartTimeout(id.clone())
            }
            WorkerState::Launching if can_abandon(s, snap, w, now)? => Action::Abandon(id.clone()),
            WorkerState::Launching | WorkerState::Starting if now >= w.start_deadline_at => {
                Action::StartTimeout(id.clone())
            }
            WorkerState::Starting if snap.must_stop(w)? => {
                stops.push(Action::Stop(id.clone()));
                continue;
            }
            WorkerState::Launching if after(w.launched_at, s.lost_launch_seconds)? <= now => {
                Action::LookUp(id.clone())
            }
            WorkerState::Active
            | WorkerState::Settled
            | WorkerState::Launching
            | WorkerState::Starting => continue,
        };
        actions.push(action);
    }
    expire_leases(snap, now, actions);
    actions.extend(stops);
    cleanup(s, snap, now, actions)
}
fn expire_leases(snap: &Snapshot, now: UtcTime, actions: &mut Vec<Action>) {
    for c in &snap.chunks {
        if let Some(l) = &c.lease
            && now >= l.expires_at
            && !actions
                .iter()
                .any(|a| matches!(a, Action::MarkLost(id) if id == &l.worker_id))
        {
            actions.push(Action::ExpireLease {
                job_id: c.job_id.clone(),
                index: c.index,
                epoch: c.epoch,
            });
        }
    }
}
fn can_abandon(s: &Settings, snap: &Snapshot, w: &Worker, now: UtcTime) -> Checked<bool> {
    let Some(EndEvidence::NotThere {
        looked_at,
        may_be_forgotten: false,
    }) = snap.evidence.get(&w.worker_id)
    else {
        return Ok(false);
    };
    Ok(w.expected_at.is_none()
        && w.execution_id.is_none()
        && *looked_at <= now
        && *looked_at >= after(w.launched_at, s.lost_launch_seconds)?
        && count(snap.pool(&w.pool_id)?.abandoned.len())? < s.max_abandoned_launches)
}
fn cleanup(s: &Settings, snap: &Snapshot, now: UtcTime, actions: &mut Vec<Action>) -> Checked<()> {
    for j in &snap.jobs {
        if j.state == JobState::Creating && after(j.created_at, s.creating_grace_seconds)? <= now {
            actions.push(Action::ResumeCreation(j.job_id.clone()));
        }
        if j.state == JobState::Finalising && j.leased_chunks.is_empty() {
            actions.push(Action::FinishJob(j.job_id.clone()));
        }
        if j.cleanup_at.is_some_and(|t| t <= now) {
            actions.push(Action::CleanJob(j.job_id.clone()));
        }
    }
    for session in &snap.sessions {
        if session.cleanup_at.is_some_and(|t| t <= now) {
            actions.push(Action::CleanSession(session.session_id.clone()));
        }
    }
    for scene in &snap.scenes {
        if scene.open_uses == 0 && scene.cleanup_at.is_some_and(|t| t <= now) {
            actions.push(Action::CleanScene {
                project_id: scene.project_id.clone(),
                sha256: scene.sha256.clone(),
            });
        }
    }
    Ok(())
}
#[derive(Clone, Copy)]
struct Progress {
    left: u64,
    unclaimed: u64,
    timing: JobTiming,
}
impl Progress {
    fn minimum(self, s: &Settings) -> Checked<Seconds> {
        let t = self.timing;
        if t.frames_timed == 0 && t.unfinished_frame_ms == 0 {
            return Ok(s.minimum_time_limit_seconds);
        }
        let avg = t.render_ms.div_ceil(t.frames_timed.max(1));
        let ms = add(t.startup_ms, avg.max(add(t.unfinished_frame_ms, 1000)?))?;
        Ok(ms
            .div_ceil(1000)
            .max(s.minimum_time_limit_seconds)
            .min(s.render_time_limit_seconds))
    }
    fn wants(self, workers: u64, without: u64, s: &Settings) -> Checked<bool> {
        if workers <= 1 {
            return Ok(true);
        }
        let t = self.timing;
        if t.frames_timed < FRAMES_FOR_A_KNOWN_SPEED {
            return Ok(false);
        }
        let threshold = u128::from(s.minimum_work_for_another_worker_seconds)
            .checked_mul(1000)
            .and_then(|n| n.checked_mul(t.frames_timed.into()))
            .ok_or(Refusal::Overflow)?;
        let enough = |frames: u64, n: u64| -> Checked<bool> {
            Ok(u128::from(frames) * u128::from(t.render_ms)
                >= threshold.checked_mul(n.into()).ok_or(Refusal::Overflow)?)
        };
        Ok(enough(self.left, workers)? && enough(self.unclaimed, without)?)
    }
}
fn progress(job: &Job, snap: &Snapshot) -> Checked<Progress> {
    let mut timing = job.timing;
    let mut left = job
        .frames_total
        .checked_sub(add(job.frames_done, job.frames_failed)?)
        .ok_or(Refusal::Overflow)?;
    let mut unclaimed = left;
    if snap.leased(job).count() != job.leased_chunks.len() {
        return Err(Refusal::IncompleteSnapshot);
    }
    for chunk in snap.leased(job) {
        let l = chunk.lease.as_ref().ok_or(Refusal::IncompleteSnapshot)?;
        for frame in chunk.frames.iter().filter(|f| l.order.contains(&f.number)) {
            unclaimed = unclaimed.checked_sub(1).ok_or(Refusal::Overflow)?;
            if frame.state != FrameState::Missing {
                left = left.checked_sub(1).ok_or(Refusal::Overflow)?;
            }
            if let Some(r) = &frame.result {
                timing.frames_timed = add(timing.frames_timed, 1)?;
                timing.render_ms = add(timing.render_ms, i64::from(r.render_ms).unsigned_abs())?;
            }
        }
    }
    for w in snap.workers.iter().filter(|w| w.work.id() == job.job_id) {
        timing.startup_ms = timing.startup_ms.max(startup(w)?);
    }
    Ok(Progress {
        left,
        unclaimed,
        timing,
    })
}

fn status_refusal(status: PoolStatus) -> Refusal {
    match status {
        PoolStatus::Disabled => Refusal::PoolDisabled,
        PoolStatus::NoImage => Refusal::NoImage,
        PoolStatus::Offline => Refusal::HostOffline,
        PoolStatus::Paused => Refusal::HostPaused,
        PoolStatus::Backoff => Refusal::ProviderProblem,
        PoolStatus::Full | PoolStatus::VcpuBlocked | PoolStatus::Ready | PoolStatus::Busy => {
            Refusal::PoolFull
        }
    }
}
fn refusal_rank(reason: Refusal) -> u8 {
    match reason {
        Refusal::PoolDisabled => 1,
        Refusal::NoImage => 2,
        Refusal::HostOffline | Refusal::HostPaused => 3,
        Refusal::ProviderProblem => 4,
        Refusal::PoolFull | Refusal::SessionShareFull => 5,
        Refusal::DailyLimit | Refusal::MonthlyLimit | Refusal::LimitTooSmall => 6,
        _ => 0,
    }
}
pub fn select_pool<'a>(
    s: &'a Settings,
    snap: &Snapshot,
    order: &[String],
    kind: WorkerKind,
    minimum: Seconds,
    now: UtcTime,
) -> Result<&'a PoolSettings, RefusalDetail> {
    if snap.controls.paused {
        return Err(Refusal::Paused.into());
    }
    let mut options: Vec<_> = s
        .pools
        .iter()
        .filter(|p| {
            if order.is_empty() {
                p.allow_auto
            } else {
                order.contains(&p.pool_id)
            }
        })
        .collect();
    options.sort_by_key(|p| (order.iter().position(|id| id == &p.pool_id), p.priority));
    let mut failure: Option<RefusalDetail> = None;
    let mut note = |detail: RefusalDetail| {
        if failure
            .as_ref()
            .is_none_or(|prev| refusal_rank(detail.reason) > refusal_rank(prev.reason))
        {
            failure = Some(detail);
        }
    };
    let mut fallback = None;
    for p in options {
        let status = match pools::pool_status(s, snap, p, now) {
            Ok(status) => status,
            Err(Refusal::ProviderProblem) => {
                note(Refusal::ProviderProblem.into());
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if !matches!(status, PoolStatus::Ready | PoolStatus::Busy) {
            note(status_refusal(status).into());
            continue;
        }
        let pool = snap.pool(&p.pool_id)?;
        if let Err(e) = pool.slot(p.max_workers, kind, None) {
            note(e.into());
            continue;
        }
        match grant_time(s, &snap.controls, &snap.day, &snap.month, p, kind, minimum) {
            Ok(_) if pools::single_slot_busy(pool, s) => {
                fallback.get_or_insert(p);
            }
            Ok(_) => return Ok(p),
            Err(e) if matches!(e.reason, Refusal::Overflow | Refusal::InvalidSettings) => {
                return Err(e);
            }
            Err(e) => note(e),
        }
    }
    fallback.ok_or_else(|| failure.unwrap_or_else(|| Refusal::PoolDisabled.into()))
}
struct Budget {
    day: PeriodTotals,
    month: PeriodTotals,
    cpu: BTreeMap<String, u64>,
}
struct Candidate {
    launch: Launch,
    project: String,
    since: UtcTime,
    waiter: Waiter,
    workers: usize,
    slot: u8,
}
struct Turn<'a> {
    s: &'a Settings,
    snap: &'a Snapshot,
    now: UtcTime,
    p: &'a PoolSettings,
    pool: Pool,
    budget: &'a mut Budget,
    actions: &'a mut Vec<Action>,
    jobs: Vec<(&'a Job, Progress)>,
    sessions: Vec<&'a Session>,
    workers: Vec<&'a Worker>,
    launched: Vec<Work>,
}
pub fn plan_tick(s: &Settings, snap: &Snapshot, now: UtcTime) -> Checked<TickPlan> {
    let mut actions = vec![];
    maintenance(s, snap, now, &mut actions)?;
    let mut budget = Budget {
        day: snap.day.clone(),
        month: snap.month.clone(),
        cpu: BTreeMap::new(),
    };
    let mut configured: Vec<_> = s.pools.iter().collect();
    configured.sort_by_key(|p| {
        (
            p.priority,
            snap.pool(&p.pool_id)
                .ok()
                .and_then(|r| r.last_served.values().max().copied()),
        )
    });
    for p in configured {
        let mut pool = snap.pool(&p.pool_id)?.clone();
        let mut jobs = vec![];
        for j in snap
            .jobs
            .iter()
            .filter(|j| j.pool_id == p.pool_id && j.runnable())
        {
            jobs.push((j, progress(j, snap)?));
        }
        jobs.sort_by_key(|(j, _)| (j.created_at, &j.job_id));
        let mut sessions: Vec<_> = snap
            .sessions
            .iter()
            .filter(|v| v.pool_id == p.pool_id && !v.ended())
            .collect();
        sessions.sort_by_key(|v| (v.created_at, &v.session_id));
        let mut workers = vec![];
        for w in snap.workers.iter().filter(|w| w.pool_id == p.pool_id) {
            if w.at_work() {
                workers.push(w);
            } else if matches!(w.state, WorkerState::Ended | WorkerState::Lost)
                && w.work.kind() == WorkerKind::Render
            {
                pool.serve(&w.project_id, w.ended_at.unwrap_or(w.launched_at));
            }
        }
        Turn {
            s,
            snap,
            now,
            p,
            pool,
            budget: &mut budget,
            actions: &mut actions,
            jobs,
            sessions,
            workers,
            launched: vec![],
        }
        .run()?;
    }
    Ok(TickPlan { actions })
}

impl Turn<'_> {
    fn waiting(&self, v: &Session) -> bool {
        v.state == SessionState::Waiting
            && !v.stop_asked
            && !self.launched.iter().any(|w| w.id() == v.session_id)
    }
    fn renderers(&self, project: &str) -> usize {
        self.pool
            .open_workers
            .iter()
            .filter(|w| w.kind == WorkerKind::Render && w.project_id == project)
            .count()
    }
    fn fits(&self, active: bool) -> Checked<bool> {
        pools::fits(
            self.s,
            self.snap,
            self.p,
            self.budget.cpu.get(&self.p.region).copied().unwrap_or(0),
            active,
        )
    }
    fn ask(&self, kind: WorkerKind, minimum: Seconds) -> Checked<Result<Grant, RefusalDetail>> {
        let answer = grant_time(
            self.s,
            &self.snap.controls,
            &self.budget.day,
            &self.budget.month,
            self.p,
            kind,
            minimum,
        );
        if let Err(e) = &answer
            && !matches!(
                e.reason,
                Refusal::DailyLimit | Refusal::MonthlyLimit | Refusal::LimitTooSmall
            )
        {
            return Err(e.reason);
        }
        Ok(answer)
    }
    fn room(&self) -> u64 {
        self.p
            .max_workers
            .saturating_sub(1)
            .max(1)
            .saturating_sub(self.pool.session_count())
    }
    fn valid_image(&self, slot: u8) -> bool {
        self.pool.image(slot).is_some_and(|image| {
            self.p.backend != Backend::Metal
                || self
                    .snap
                    .host(&self.p.pool_id)
                    .and_then(pools::host_digest)
                    .as_ref()
                    == Some(&image.digest)
        })
    }
    fn session_image_matches(&self, session: &Session) -> bool {
        self.pool.image(session.image.slot) == Some(&session.image)
            && (self.p.backend != Backend::Metal
                || self
                    .snap
                    .host(&self.p.pool_id)
                    .and_then(pools::host_digest)
                    .as_ref()
                    == Some(&session.image.digest))
    }
    fn waiting_sessions(&self) -> Checked<Vec<Candidate>> {
        let mut line = vec![];
        let mut seen = BTreeSet::new();
        if self.room() > 0 {
            for session in self.sessions.iter().filter(|v| self.waiting(v)) {
                if !self.session_image_matches(session) || seen.contains(&session.project_id) {
                    continue;
                }
                let minimum_seconds = session.minutes.checked_mul(60).ok_or(Refusal::Overflow)?;
                let Ok(grant) = self.ask(WorkerKind::Session, minimum_seconds)? else {
                    continue;
                };
                seen.insert(&session.project_id);
                let workers = self
                    .sessions
                    .iter()
                    .filter(|v| v.project_id == session.project_id && !self.waiting(v))
                    .count();
                let launch = Launch {
                    pool_id: self.p.pool_id.clone(),
                    work: Work::Session(session.session_id.clone()),
                    minimum_seconds,
                    grant,
                };
                line.push(Candidate {
                    launch,
                    project: session.project_id.clone(),
                    since: session.created_at,
                    waiter: Waiter::Session(session.session_id.clone()),
                    workers,
                    slot: session.image.slot,
                });
            }
        }
        Ok(line)
    }
    fn candidates(&self) -> Checked<Vec<Candidate>> {
        let mut line = self.waiting_sessions()?;
        let mut seen = BTreeSet::new();
        let mut projects = vec![];
        for (j, progress) in &self.jobs {
            if !self.valid_image(j.image_slot) || seen.contains(&j.project_id) {
                continue;
            }
            let workers = self.workers.iter().filter(|w| w.work.id() == j.job_id);
            let launched = count(self.launched.iter().filter(|w| w.id() == j.job_id).count())?;
            let without = add(
                launched,
                count(workers.clone().filter(|w| w.chunk_index.is_none()).count())?,
            )?;
            if count(j.pending_chunks.len())? <= without
                || !progress.wants(
                    add(add(count(workers.count())?, launched)?, 1)?,
                    add(without, 1)?,
                    self.s,
                )?
            {
                continue;
            }
            let minimum_seconds = progress.minimum(self.s)?;
            let Ok(grant) = self.ask(WorkerKind::Render, minimum_seconds)? else {
                continue;
            };
            seen.insert(&j.project_id);
            let since = j.created_at.max(
                self.pool
                    .last_served
                    .get(&j.project_id)
                    .copied()
                    .unwrap_or(j.created_at),
            );
            let launch = Launch {
                pool_id: self.p.pool_id.clone(),
                work: Work::Job(j.job_id.clone()),
                minimum_seconds,
                grant,
            };
            projects.push(Candidate {
                launch,
                project: j.project_id.clone(),
                since,
                waiter: Waiter::Project(j.project_id.clone()),
                workers: self.renderers(&j.project_id),
                slot: j.image_slot,
            });
        }
        projects.sort_by(|a, b| {
            (a.workers, a.since, a.launch.work.id()).cmp(&(b.workers, b.since, b.launch.work.id()))
        });
        line.extend(projects);
        Ok(line)
    }
    fn has_slot(&self, c: &Candidate) -> bool {
        self.pool
            .slot(self.p.max_workers, c.launch.work.kind(), Some(&c.waiter))
            .is_ok()
    }
    fn launch(&mut self, c: Candidate) -> Checked<()> {
        let launch = c.launch;
        self.budget.day = ledger::reserve(&self.budget.day, launch.grant.reserved)?;
        self.budget.month = ledger::reserve(&self.budget.month, launch.grant.reserved)?;
        if self.p.backend == Backend::Ec2 {
            let cpu = self.budget.cpu.entry(self.p.region.clone()).or_default();
            *cpu = add(*cpu, self.p.cpu)?;
        }
        let planned = OpenWorker {
            worker_id: format!("planned-{}", self.launched.len()),
            kind: launch.work.kind(),
            project_id: c.project,
            image_slot: c.slot,
        };
        self.pool.occupy(planned, &c.waiter, self.now);
        self.launched.push(launch.work.clone());
        self.actions.push(Action::Launch(launch));
        Ok(())
    }
    fn next(&self, line: Vec<Candidate>) -> Option<Candidate> {
        let render_first =
            self.p.max_workers == 1 && self.pool.last_kind == Some(WorkerKind::Session);
        line.into_iter()
            .filter(|c| self.has_slot(c))
            .min_by_key(|c| {
                let kept = self
                    .pool
                    .kept_slots
                    .iter()
                    .position(|k| k.waiter == c.waiter)
                    .unwrap_or(usize::MAX);
                (
                    kept,
                    render_first && c.launch.work.kind() == WorkerKind::Session,
                    c.workers > 0,
                )
            })
    }
    fn deny_sessions(&mut self, host_problem: Option<&str>) -> Checked<()> {
        for session in &self.sessions {
            if !self.waiting(session) {
                continue;
            }
            let message = host_problem.or_else(|| {
                (self.p.backend == Backend::Metal && !self.session_image_matches(session))
                    .then_some("this Mac image changed")
            });
            let possible_minutes = if message.is_some() {
                0
            } else {
                let minimum = session.minutes.checked_mul(60).ok_or(Refusal::Overflow)?;
                let Err(answer) = self.ask(WorkerKind::Session, minimum)? else {
                    continue;
                };
                if answer.reason != Refusal::LimitTooSmall
                    && (!self.fits(false)?
                        || self
                            .pool
                            .slot(
                                self.p.max_workers,
                                WorkerKind::Session,
                                Some(&Waiter::Session(session.session_id.clone())),
                            )
                            .is_err())
                {
                    continue;
                }
                answer.possible_seconds.unwrap_or(0) / 60
            };
            self.actions.push(Action::RefuseSession {
                session_id: session.session_id.clone(),
                possible_minutes,
                message: message.unwrap_or("").into(),
            });
        }
        Ok(())
    }
    fn explain(&mut self, blocked: Option<WaitingReason>) -> Checked<()> {
        for (job, progress) in &self.jobs {
            if self.launched.iter().any(|w| w.id() == job.job_id) {
                continue;
            }
            let workers: Vec<_> = self
                .workers
                .iter()
                .filter(|w| w.work.id() == job.job_id)
                .collect();
            let mut reason = None;
            if workers.is_empty() {
                reason = blocked.or(Some(WaitingReason::WaitingForCapacity));
                if blocked.is_none()
                    && let Err(e) = self.ask(WorkerKind::Render, progress.minimum(self.s)?)?
                {
                    if e.reason == Refusal::LimitTooSmall {
                        let failure = limit_failure(&e);
                        self.actions.push(Action::FailJob {
                            job_id: job.job_id.clone(),
                            failure,
                        });
                        continue;
                    }
                    if self.fits(false)?
                        && self
                            .pool
                            .slot(
                                self.p.max_workers,
                                WorkerKind::Render,
                                Some(&Waiter::Project(job.project_id.clone())),
                            )
                            .is_ok()
                    {
                        reason = Some(if e.reason == Refusal::MonthlyLimit {
                            WaitingReason::MonthlyLimit
                        } else {
                            WaitingReason::DailyLimit
                        });
                    }
                }
            } else if workers.iter().all(|w| w.state != WorkerState::Active)
                && workers.iter().any(|w| {
                    self.now.duration_since(w.launched_at).as_nanos()
                        > i128::from(self.s.lost_launch_seconds) * 1_000_000_000
                })
            {
                reason = Some(WaitingReason::WaitingForCapacity);
            }
            if reason != job.waiting {
                self.actions.push(Action::SetWaiting {
                    job_id: job.job_id.clone(),
                    reason,
                });
            }
        }
        Ok(())
    }
    fn willing(&self) -> Vec<&Worker> {
        let more = |w: &Worker| {
            self.jobs
                .iter()
                .any(|(j, _)| j.job_id == w.work.id() && !j.pending_chunks.is_empty())
        };
        let mut willing: Vec<_> = self
            .workers
            .iter()
            .copied()
            .filter(|w| {
                w.work.kind() == WorkerKind::Render
                    && !w.yield_asked
                    && w.registered_at.is_some_and(|t| {
                        !more(w)
                            || i128::from(self.now.duration_since(t).as_secs())
                                >= i128::from(self.s.yield_after_seconds)
                    })
            })
            .collect();
        willing.sort_by_key(|w| {
            (
                more(w),
                std::cmp::Reverse(self.renderers(&w.project_id)),
                w.registered_at,
                &w.worker_id,
            )
        });
        willing
    }
    fn leaving(&self, w: &Worker) -> bool {
        w.ended_at.is_some_and(|t| {
            self.now.duration_since(t).as_nanos()
                <= i128::from(self.s.lost_launch_seconds) * 1_000_000_000
        })
    }
    fn drop_slots(&mut self, line: &[Candidate], may_yield: bool) -> Checked<()> {
        let mut room = self
            .p
            .max_workers
            .saturating_sub(count(self.pool.open_workers.len())?);
        let willing = may_yield && !self.willing().is_empty();
        for k in self.pool.kept_slots.clone() {
            let free = !self.pool.open(&k.worker_id);
            let stuck = willing
                && self.snap.workers.iter().any(|w| {
                    w.worker_id == k.worker_id
                        && matches!(w.state, WorkerState::Ended | WorkerState::Lost)
                        && !self.leaving(w)
                });
            if line.iter().any(|c| {
                c.waiter == k.waiter && (c.workers == 0 || matches!(k.waiter, Waiter::Session(_)))
            }) && !stuck
                && (!free || room > 0)
            {
                if free {
                    room = room.checked_sub(1).ok_or(Refusal::Overflow)?;
                }
            } else {
                self.pool.kept_slots.retain(|v| *v != k);
                self.actions.push(Action::DropKeptSlot {
                    pool_id: self.p.pool_id.clone(),
                    worker_id: k.worker_id,
                });
            }
        }
        Ok(())
    }
    fn coming(&self, kind: WorkerKind) -> usize {
        self.snap
            .workers
            .iter()
            .filter(|w| {
                w.pool_id == self.p.pool_id
                    && matches!(w.state, WorkerState::Lost | WorkerState::Ended)
                    && w.work.kind() == kind
                    && self.leaving(w)
                    && !self
                        .pool
                        .kept_slots
                        .iter()
                        .any(|k| k.worker_id == w.worker_id)
            })
            .count()
    }
    fn ask_to_yield(&mut self, mut line: Vec<Candidate>) -> Checked<()> {
        let full = !self.fits(true)?;
        let mut room = self.room().saturating_sub(count(
            self.pool
                .kept_slots
                .iter()
                .filter(|k| matches!(k.waiter, Waiter::Session(_)))
                .count(),
        )?);
        line.retain(|c| {
            if c.workers != 0
                || self.pool.kept_slots.iter().any(|k| k.waiter == c.waiter)
                || !full && self.has_slot(c)
            {
                return false;
            }
            if matches!(c.waiter, Waiter::Session(_)) {
                if room == 0 {
                    return false;
                }
                room = room.saturating_sub(1);
            }
            true
        });
        line.sort_by_key(|c| c.since);
        for _ in 0..self.coming(WorkerKind::Session) {
            if let Some(i) = line
                .iter()
                .rposition(|c| matches!(c.waiter, Waiter::Session(_)))
            {
                line.remove(i);
            }
        }
        line.truncate(line.len().saturating_sub(self.coming(WorkerKind::Render)));
        let asks: Vec<_> = line
            .into_iter()
            .zip(self.willing())
            .map(|(c, w)| {
                Action::AskToYield(KeptSlot {
                    worker_id: w.worker_id.clone(),
                    waiter: c.waiter,
                })
            })
            .collect();
        self.actions.extend(asks);
        Ok(())
    }
    fn run(mut self) -> Checked<()> {
        let problem = if self.p.backend == Backend::Metal {
            if self.snap.unreadable.contains(&self.p.pool_id) {
                None
            } else {
                let h = self
                    .snap
                    .host(&self.p.pool_id)
                    .ok_or(Refusal::IncompleteSnapshot)?;
                if !is_host_fresh(h, self.now, self.s) {
                    Some("this Mac is offline")
                } else if h.paused {
                    Some("this Mac is paused")
                } else {
                    None
                }
            }
        } else {
            None
        };
        let blocked = if self.snap.controls.paused {
            Some(WaitingReason::Paused)
        } else if problem.is_some()
            || self.snap.unreadable.contains(&self.p.pool_id)
            || !self.pool.enabled(self.p)
            || self.pool.backoff(self.s, self.now)
        {
            Some(WaitingReason::WaitingForCapacity)
        } else {
            None
        };
        let mut line = self.candidates()?;
        self.drop_slots(&line, blocked.is_none())?;
        if !self.snap.controls.paused && (problem.is_some() || blocked.is_none()) {
            self.deny_sessions(problem)?;
        }
        if blocked.is_none() {
            while self.fits(false)? {
                let Some(candidate) = self.next(line) else {
                    line = self.candidates()?;
                    break;
                };
                self.launch(candidate)?;
                line = self.candidates()?;
                self.drop_slots(&line, true)?;
            }
            self.ask_to_yield(line)?;
        }
        self.explain(blocked)
    }
}

fn limit_failure(e: &RefusalDetail) -> JobFailure {
    JobFailure {
        reason: FailureReason::LimitTooSmall,
        message: "Even an empty day and month cannot pay for the next frame.".into(),
        needed_nano_usd: e.needed_nano_usd,
        frame: None,
        output_tail: String::new(),
    }
}
