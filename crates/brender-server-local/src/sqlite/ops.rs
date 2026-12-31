use std::collections::BTreeMap;

use brender_core::{
    ledger::{self, Account},
    limits,
    models::{
        ApiKey, BillDay, BillLine, Chunk, Command, CommandResult, Controls, Correction, Decision,
        EndEvidence, HostOrder, HostOrderSummary, HostState, ImageSlot, Job, JobFailure, JobSpec,
        KeptSlot, KeyRole, LedgerEntry, NanoUsd, Outcome, PeriodTotals, Phases, PinnedImage, Pool,
        Project, Refusal, RefusalDetail, Save, Scene, Seconds, Session, StoredObject, TickTurn,
        UtcTime, WaitingReason, Work, Worker,
    },
    settings::{Backend, Settings},
    transitions::{
        chunks::{
            self, Claim, ClaimRequest, Commit, FrameCall, FrameCommitted, FrameFailed, LeaseId,
        },
        host::{self, Auth, HostPollResult, LaunchOrder, Lookup, Poll},
        jobs, pools, retention, scenes,
        sessions::{self, Call, Next, SessionParts, Submission},
        setup, tick,
        workers::{self, End, Launch, LaunchResult, Owner, Registration},
    },
};

use super::{SqliteState, Tx, records::ONLY};
use crate::error::{ServerError, ServerResult};

fn load_reserve_pools(
    tx: &Tx<'_>,
    settings: &Settings,
    pool_id: &str,
    shutting_down_overlap: &BTreeMap<String, u64>,
    snap: &mut brender_core::scheduler::Snapshot,
) -> ServerResult<()> {
    if let Some(cfg) = settings.pool(pool_id)
        && cfg.backend == Backend::Ec2
    {
        let mut open_vcpus = 0u64;
        for p_cfg in settings
            .pools
            .iter()
            .filter(|p| p.backend == Backend::Ec2 && p.region == cfg.region)
        {
            let pool = need(tx.get::<Pool>(&p_cfg.pool_id)?, "Pool")?;
            let count = u64::try_from(pool.open_workers.len()).unwrap_or(u64::MAX);
            open_vcpus = open_vcpus.saturating_add(count.saturating_mul(p_cfg.cpu));
            snap.pools.push(pool);
        }
        if let Some(&overlap) = shutting_down_overlap.get(&cfg.region) {
            let clamped = overlap.min(open_vcpus);
            if clamped > 0 {
                snap.shutting_down_overlap
                    .insert(cfg.region.clone(), clamped);
            }
        }
        return Ok(());
    }
    let pool = need(tx.get::<Pool>(pool_id)?, "Pool")?;
    snap.pools.push(pool);
    Ok(())
}

fn not_found_decision<T>(kind: &str) -> Decision<T> {
    Decision {
        outcome: Outcome::Refused(RefusalDetail {
            reason: Refusal::NotFound,
            message: format!("there is no such {kind}"),
            possible_seconds: None,
            needed_nano_usd: None,
        }),
        writes: Vec::new(),
    }
}

fn need<T>(found: Option<T>, kind: &str) -> ServerResult<T> {
    found.ok_or_else(|| ServerError::StoreUnavailable(format!("missing {kind}")))
}

fn scene_key(project_id: &str, sha256: &str) -> String {
    format!("{project_id}/{sha256}")
}

fn chunk_key(job_id: &str, index: u64) -> String {
    format!("{job_id}/{index}")
}

fn command_key(session_id: &str, command_id: &str) -> String {
    format!("{session_id}/{command_id}")
}

fn load_open_commands(tx: &Tx<'_>, session: &Session) -> ServerResult<Vec<Command>> {
    let mut cmds = Vec::new();
    for id in session.running.iter().chain(session.pending.iter()) {
        cmds.push(need(
            tx.get(&command_key(&session.session_id, id))?,
            "Command",
        )?);
    }
    Ok(cmds)
}

struct OwnedWork {
    job: Option<(Job, Option<Chunk>)>,
    session: Option<(Session, Vec<Command>, Scene)>,
}

impl OwnedWork {
    fn load(tx: &Tx<'_>, worker: &Worker) -> ServerResult<Self> {
        match &worker.work {
            Work::Job(job_id) => {
                let job: Job = need(tx.get(job_id)?, "Job")?;
                let chunk = match worker.chunk_index {
                    Some(idx) => Some(need(tx.get(&chunk_key(job_id, idx))?, "Chunk")?),
                    None => None,
                };
                Ok(Self {
                    job: Some((job, chunk)),
                    session: None,
                })
            }
            Work::Session(session_id) => {
                let session: Session = need(tx.get(session_id)?, "Session")?;
                let scene: Scene = need(
                    tx.get(&scene_key(&session.project_id, &session.scene_sha256))?,
                    "Scene",
                )?;
                let cmds = load_open_commands(tx, &session)?;
                Ok(Self {
                    job: None,
                    session: Some((session, cmds, scene)),
                })
            }
        }
    }

    fn as_owner(&self) -> ServerResult<Owner<'_>> {
        if let Some((job, chunk)) = &self.job {
            Ok(Owner::Job(job, chunk.as_ref()))
        } else if let Some((session, commands, scene)) = &self.session {
            Ok(Owner::Session(SessionParts {
                session,
                commands,
                scene,
            }))
        } else {
            Err(ServerError::StoreUnavailable("missing owner".into()))
        }
    }
}

impl SqliteState {
    pub fn ensure_deployment(&self, now: UtcTime) -> ServerResult<()> {
        let outcome = self.transact(|tx| {
            let controls = tx.get::<Controls>(ONLY)?;
            let mut pool_list = Vec::new();
            let mut host_list = Vec::new();
            for p in &self.settings().pools {
                if let Some(pool) = tx.get::<Pool>(&p.pool_id)? {
                    pool_list.push(pool);
                }
                if let Some(host) = tx.get::<HostState>(&p.pool_id)? {
                    host_list.push(host);
                }
            }
            let mut keys = Vec::new();
            if let Some(id) = self.settings().first_admin_key_id.as_deref()
                && let Some(key) = tx.get::<ApiKey>(id)?
            {
                keys.push(key);
            }
            for host in &host_list {
                for kid in host.key_hashes.keys() {
                    if let Some(key) = tx.get::<ApiKey>(kid)? {
                        keys.push(key);
                    }
                }
            }
            Ok(setup::decide_ensure_deployment(
                self.settings(),
                controls.as_ref(),
                &pool_list,
                &host_list,
                &keys,
                now,
            ))
        })?;
        if let Outcome::Refused(detail) = outcome {
            return Err(ServerError::Config(detail.message));
        }
        Ok(())
    }

    pub fn read_controls(&self) -> ServerResult<Controls> {
        need(self.get_record(ONLY)?, "Controls")
    }

    pub fn read_totals(
        &self,
        day: &str,
        month: &str,
    ) -> ServerResult<(PeriodTotals, PeriodTotals)> {
        self.reading(|tx| tx.periods(day, month))
    }

    pub fn read_pools(&self) -> ServerResult<Vec<Pool>> {
        self.reading(|tx| {
            let mut out = Vec::new();
            for p in &self.settings().pools {
                if let Some(pool) = tx.get::<Pool>(&p.pool_id)? {
                    out.push(pool);
                }
            }
            Ok(out)
        })
    }

    pub fn read_host(&self, pool_id: &str) -> ServerResult<Option<HostState>> {
        self.get_record(pool_id)
    }

    pub fn read_project(&self, project_id: &str) -> ServerResult<Option<Project>> {
        self.get_record(project_id)
    }

    pub fn read_key(&self, key_id: &str) -> ServerResult<Option<ApiKey>> {
        self.get_record(key_id)
    }

    pub fn read_scene(&self, project_id: &str, sha256: &str) -> ServerResult<Option<Scene>> {
        self.get_record(&scene_key(project_id, sha256))
    }

    pub fn read_job(&self, job_id: &str) -> ServerResult<Option<Job>> {
        self.get_record(job_id)
    }

    pub fn read_job_spec(&self, job_id: &str) -> ServerResult<Option<JobSpec>> {
        self.get_record(job_id)
    }

    pub fn read_chunks(&self, job_id: &str, indexes: &[u64]) -> ServerResult<Vec<Chunk>> {
        self.reading(|tx| {
            let mut out = Vec::new();
            for &idx in indexes {
                if let Some(chunk) = tx.get::<Chunk>(&chunk_key(job_id, idx))? {
                    out.push(chunk);
                }
            }
            Ok(out)
        })
    }

    pub fn read_session(&self, session_id: &str) -> ServerResult<Option<Session>> {
        self.get_record(session_id)
    }

    pub fn read_command(
        &self,
        session_id: &str,
        command_id: &str,
    ) -> ServerResult<Option<Command>> {
        self.get_record(&command_key(session_id, command_id))
    }

    pub fn read_worker(&self, worker_id: &str) -> ServerResult<Option<Worker>> {
        self.get_record(worker_id)
    }

    pub fn create_project(&self, project: Project) -> ServerResult<Outcome<Project>> {
        self.transact(|tx| {
            let old = tx.get::<Project>(&project.project_id)?;
            Ok(setup::decide_create_project(old.as_ref(), project))
        })
    }

    pub fn set_pool_order(
        &self,
        project_id: &str,
        order: Vec<String>,
    ) -> ServerResult<Outcome<Project>> {
        self.transact(|tx| {
            let Some(project) = tx.get::<Project>(project_id)? else {
                return Ok(not_found_decision("project"));
            };
            Ok(setup::decide_set_pool_order(project, order))
        })
    }

    pub fn create_key(&self, key: ApiKey) -> ServerResult<Outcome<ApiKey>> {
        self.transact(|tx| {
            if let KeyRole::Project { project_id, .. } = &key.role
                && tx.get::<Project>(project_id)?.is_none()
            {
                return Ok(not_found_decision("project"));
            }
            let host = match &key.role {
                KeyRole::Host(pool_id) => tx.get::<HostState>(pool_id)?,
                _ => None,
            };
            let old = tx.get::<ApiKey>(&key.key_id)?;
            Ok(setup::decide_create_key(old.as_ref(), key, host.as_ref()))
        })
    }

    pub fn revoke_key(&self, key_id: &str, now: UtcTime) -> ServerResult<Outcome<ApiKey>> {
        self.transact(|tx| {
            let Some(key) = tx.get::<ApiKey>(key_id)? else {
                return Ok(not_found_decision("key"));
            };
            let host = match &key.role {
                KeyRole::Host(pool_id) => tx.get::<HostState>(pool_id)?,
                _ => None,
            };
            Ok(setup::decide_revoke_key(key, host.as_ref(), now))
        })
    }

    pub fn set_limits(&self, daily: NanoUsd, monthly: NanoUsd) -> ServerResult<Outcome<Controls>> {
        self.transact(|tx| {
            let controls = need(tx.get::<Controls>(ONLY)?, "Controls")?;
            Ok(limits::decide_set_limits(controls, daily, monthly))
        })
    }

    pub fn set_paused(&self, paused: bool, stop_workers: bool) -> ServerResult<Outcome<Controls>> {
        self.transact(|tx| {
            let controls = need(tx.get::<Controls>(ONLY)?, "Controls")?;
            Ok(limits::decide_set_paused(controls, paused, stop_workers))
        })
    }

    pub fn hold_image_slot(
        &self,
        pool_id: &str,
        deploy_id: &str,
        image: PinnedImage,
        now: UtcTime,
    ) -> ServerResult<Outcome<ImageSlot>> {
        self.transact(|tx| {
            let Some(pool) = tx.get::<Pool>(pool_id)? else {
                return Ok(not_found_decision("pool"));
            };
            Ok(pools::decide_hold_image_slot(
                pool,
                deploy_id,
                image,
                self.settings(),
                now,
            ))
        })
    }

    pub fn image_is_in_slot(
        &self,
        pool_id: &str,
        deploy_id: &str,
        image: &PinnedImage,
        now: UtcTime,
    ) -> ServerResult<Outcome<ImageSlot>> {
        self.transact(|tx| {
            let Some(pool) = tx.get::<Pool>(pool_id)? else {
                return Ok(not_found_decision("pool"));
            };
            Ok(pools::decide_image_is_in_slot(pool, deploy_id, image, now))
        })
    }

    pub fn make_image_default(
        &self,
        pool_id: &str,
        deploy_id: &str,
        slot: u8,
    ) -> ServerResult<Outcome<Pool>> {
        self.transact(|tx| {
            let Some(pool) = tx.get::<Pool>(pool_id)? else {
                return Ok(not_found_decision("pool"));
            };
            Ok(pools::decide_set_image(pool, deploy_id, slot))
        })
    }

    pub fn release_image_slot(
        &self,
        pool_id: &str,
        deploy_id: &str,
    ) -> ServerResult<Outcome<Pool>> {
        self.transact(|tx| {
            let Some(pool) = tx.get::<Pool>(pool_id)? else {
                return Ok(not_found_decision("pool"));
            };
            Ok(pools::decide_release_image_slot(pool, deploy_id))
        })
    }

    pub fn go_back_image(&self, pool_id: &str, from_digest: &str) -> ServerResult<Outcome<Pool>> {
        self.transact(|tx| {
            let Some(pool) = tx.get::<Pool>(pool_id)? else {
                return Ok(not_found_decision("pool"));
            };
            Ok(pools::decide_go_back_to_previous_image(pool, from_digest))
        })
    }

    pub fn set_pool_ec2_vcpus(
        &self,
        tick_id: &str,
        pool_id: &str,
        shutting_down: u64,
        extra_active: u64,
        now: UtcTime,
    ) -> ServerResult<Outcome<Pool>> {
        self.transact(|tx| {
            let Some(pool) = tx.get::<Pool>(pool_id)? else {
                return Ok(not_found_decision("pool"));
            };
            let turn = tx.get::<TickTurn>(ONLY)?.unwrap_or_default();
            Ok(pools::decide_set_pool_ec2_vcpus(
                pool,
                &turn,
                tick_id,
                shutting_down,
                extra_active,
                now,
            ))
        })
    }

    pub fn start_scene_upload(&self, scene: Scene, now: UtcTime) -> ServerResult<Outcome<Scene>> {
        self.transact(|tx| {
            let old = tx.get::<Scene>(&scene_key(&scene.project_id, &scene.sha256))?;
            Ok(scenes::decide_start_scene_upload(
                old.as_ref(),
                scene,
                self.settings(),
                now,
            ))
        })
    }

    pub fn confirm_scene(
        &self,
        project_id: &str,
        sha256: &str,
        stored: StoredObject,
        now: UtcTime,
    ) -> ServerResult<Outcome<Scene>> {
        self.transact(|tx| {
            let Some(scene) = tx.get::<Scene>(&scene_key(project_id, sha256))? else {
                return Ok(not_found_decision("scene"));
            };
            Ok(scenes::decide_confirm_scene(
                scene,
                stored,
                self.settings(),
                now,
            ))
        })
    }

    pub fn create_job(&self, spec: JobSpec, require_free: bool) -> ServerResult<Outcome<Job>> {
        self.transact(|tx| {
            let old_job = tx.get::<Job>(&spec.job_id)?;
            let old_spec = tx.get::<JobSpec>(&spec.job_id)?;
            let old = old_job.as_ref().zip(old_spec.as_ref());
            let scene = tx.get::<Scene>(&scene_key(&spec.project_id, &spec.scene_sha256))?;
            let Some(pool) = tx.get::<Pool>(&spec.pool_id)? else {
                return Ok(not_found_decision("pool"));
            };
            Ok(jobs::decide_create_job(
                old,
                spec,
                scene.as_ref(),
                pool,
                self.settings(),
                require_free,
            ))
        })
    }

    pub fn add_chunks(&self, job_id: &str, chunks: &[Chunk]) -> ServerResult<Outcome<()>> {
        self.transact(|tx| {
            let Some(job) = tx.get::<Job>(job_id)? else {
                return Ok(not_found_decision("job"));
            };
            let spec = need(tx.get::<JobSpec>(job_id)?, "JobSpec")?;
            let batch_indexes: std::collections::BTreeSet<u64> =
                chunks.iter().map(|c| c.index).collect();
            let mut existing = Vec::new();
            for c in chunks {
                if let Some(found) = tx.get::<Chunk>(&chunk_key(job_id, c.index))? {
                    existing.push(found);
                }
            }
            let mut decision = jobs::decide_add_chunks(&job, &spec, &existing);
            if matches!(decision.outcome, Outcome::Done { .. }) {
                decision.writes.retain(|record| {
                    matches!(record, brender_core::models::Record::Chunk(c) if batch_indexes.contains(&c.index))
                });
                if decision.writes.is_empty() {
                    decision.outcome = Outcome::Done {
                        value: (),
                        repeated: true,
                    };
                }
            }
            Ok(decision)
        })
    }

    pub fn queue_job(&self, job_id: &str) -> ServerResult<Outcome<Job>> {
        self.transact(|tx| {
            let Some(job) = tx.get::<Job>(job_id)? else {
                return Ok(not_found_decision("job"));
            };
            let spec = need(tx.get::<JobSpec>(job_id)?, "JobSpec")?;
            Ok(jobs::decide_queue_job(job, &spec))
        })
    }

    pub fn cancel_job(&self, job_id: &str) -> ServerResult<Outcome<Job>> {
        self.transact(|tx| {
            let Some(job) = tx.get::<Job>(job_id)? else {
                return Ok(not_found_decision("job"));
            };
            Ok(jobs::decide_cancel_job(job))
        })
    }

    pub fn fail_job(
        &self,
        tick_id: &str,
        job_id: &str,
        failure: JobFailure,
        now: UtcTime,
    ) -> ServerResult<Outcome<Job>> {
        self.transact(|tx| {
            let Some(job) = tx.get::<Job>(job_id)? else {
                return Ok(not_found_decision("job"));
            };
            let turn = tx.get::<TickTurn>(ONLY)?.unwrap_or_default();
            Ok(jobs::decide_fail_job(job, &turn, tick_id, failure, now))
        })
    }

    pub fn set_job_waiting(
        &self,
        job_id: &str,
        reason: Option<WaitingReason>,
    ) -> ServerResult<Outcome<Job>> {
        self.transact(|tx| {
            let Some(job) = tx.get::<Job>(job_id)? else {
                return Ok(not_found_decision("job"));
            };
            Ok(jobs::decide_set_job_waiting(job, reason))
        })
    }

    pub fn finish_job(
        &self,
        job_id: &str,
        manifest: StoredObject,
        now: UtcTime,
    ) -> ServerResult<Outcome<Job>> {
        self.transact(|tx| {
            let Some(job) = tx.get::<Job>(job_id)? else {
                return Ok(not_found_decision("job"));
            };
            let pool = need(tx.get::<Pool>(&job.pool_id)?, "Pool")?;
            let scene = need(
                tx.get::<Scene>(&scene_key(&job.project_id, &job.scene_sha256))?,
                "Scene",
            )?;
            Ok(jobs::decide_finish_job(
                job,
                pool,
                scene,
                manifest,
                self.settings(),
                now,
            ))
        })
    }

    pub fn create_session(
        &self,
        session: Session,
        require_free: bool,
    ) -> ServerResult<Outcome<Session>> {
        self.transact(|tx| {
            let old = tx.get::<Session>(&session.session_id)?;
            let scene = tx.get::<Scene>(&scene_key(&session.project_id, &session.scene_sha256))?;
            let Some(pool) = tx.get::<Pool>(&session.pool_id)? else {
                return Ok(not_found_decision("pool"));
            };
            Ok(sessions::decide_create_session(
                old.as_ref(),
                session,
                scene.as_ref(),
                pool,
                self.settings(),
                require_free,
            ))
        })
    }

    pub fn stop_session(&self, session_id: &str, now: UtcTime) -> ServerResult<Outcome<Session>> {
        self.transact(|tx| {
            let Some(session) = tx.get::<Session>(session_id)? else {
                return Ok(not_found_decision("session"));
            };
            let scene = need(
                tx.get::<Scene>(&scene_key(&session.project_id, &session.scene_sha256))?,
                "Scene",
            )?;
            let cmds = load_open_commands(tx, &session)?;
            let worker = match &session.worker_id {
                Some(wid) => tx.get::<Worker>(wid)?,
                None => None,
            };
            let pool = need(tx.get::<Pool>(&session.pool_id)?, "Pool")?;
            let parts = SessionParts {
                session: &session,
                commands: &cmds,
                scene: &scene,
            };
            Ok(sessions::decide_stop_session(
                parts,
                worker.as_ref(),
                pool,
                self.settings(),
                now,
            ))
        })
    }

    pub fn refuse_session(
        &self,
        session_id: &str,
        minutes: u64,
        message: String,
        now: UtcTime,
    ) -> ServerResult<Outcome<Session>> {
        self.transact(|tx| {
            let Some(session) = tx.get::<Session>(session_id)? else {
                return Ok(not_found_decision("session"));
            };
            let scene = need(
                tx.get::<Scene>(&scene_key(&session.project_id, &session.scene_sha256))?,
                "Scene",
            )?;
            let cmds = load_open_commands(tx, &session)?;
            let pool = need(tx.get::<Pool>(&session.pool_id)?, "Pool")?;
            let parts = SessionParts {
                session: &session,
                commands: &cmds,
                scene: &scene,
            };
            Ok(sessions::decide_refuse_session(
                parts,
                pool,
                minutes,
                message,
                self.settings(),
                now,
            ))
        })
    }

    pub fn submit_command(
        &self,
        session_id: &str,
        submission: Submission,
        now: UtcTime,
    ) -> ServerResult<Outcome<Command>> {
        self.transact(|tx| {
            let Some(session) = tx.get::<Session>(session_id)? else {
                return Ok(not_found_decision("session"));
            };
            let old = tx.get::<Command>(&command_key(session_id, &submission.command_id))?;
            Ok(sessions::decide_enqueue_command(
                session,
                old.as_ref(),
                submission,
                self.settings(),
                now,
            ))
        })
    }

    pub fn session_ready(
        &self,
        session_id: &str,
        call: Call<'_>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Session>> {
        self.transact(|tx| {
            let Some(session) = tx.get::<Session>(session_id)? else {
                return Ok(not_found_decision("session"));
            };
            Ok(sessions::decide_session_ready(session, call, now))
        })
    }

    pub fn next_command(
        &self,
        session_id: &str,
        call: Call<'_>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Next>> {
        self.transact(|tx| {
            let Some(session) = tx.get::<Session>(session_id)? else {
                return Ok(not_found_decision("session"));
            };
            let next_id = session
                .running
                .as_deref()
                .or_else(|| session.pending.first().map(String::as_str));
            let cmd = match next_id {
                Some(id) => tx.get::<Command>(&command_key(session_id, id))?,
                None => None,
            };
            Ok(sessions::decide_next_command(session, cmd, call, now))
        })
    }

    pub fn finish_command(
        &self,
        session_id: &str,
        command_id: &str,
        call: Call<'_>,
        succeeded: bool,
        result: CommandResult,
        now: UtcTime,
    ) -> ServerResult<Outcome<Command>> {
        self.transact(|tx| {
            let Some(session) = tx.get::<Session>(session_id)? else {
                return Ok(not_found_decision("session"));
            };
            let Some(command) = tx.get::<Command>(&command_key(session_id, command_id))? else {
                return Ok(not_found_decision("command"));
            };
            Ok(sessions::decide_finish_command(
                session, command, call, succeeded, result, now,
            ))
        })
    }

    pub fn interrupt_command(
        &self,
        session_id: &str,
        call: Call<'_>,
        command_id: Option<&str>,
        result: CommandResult,
        now: UtcTime,
    ) -> ServerResult<Outcome<Session>> {
        self.transact(|tx| {
            let Some(session) = tx.get::<Session>(session_id)? else {
                return Ok(not_found_decision("session"));
            };
            let cmds = load_open_commands(tx, &session)?;
            Ok(sessions::decide_interrupt_command(
                session, &cmds, call, command_id, result, now,
            ))
        })
    }

    pub fn commit_save(
        &self,
        session_id: &str,
        call: Call<'_>,
        save: Save,
        stored: Option<StoredObject>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Session>> {
        self.transact(|tx| {
            let Some(session) = tx.get::<Session>(session_id)? else {
                return Ok(not_found_decision("session"));
            };
            let Some(scene) =
                tx.get::<Scene>(&scene_key(&session.project_id, &save.scene_sha256))?
            else {
                return Ok(not_found_decision("scene"));
            };
            Ok(sessions::decide_commit_save(
                session,
                scene,
                call,
                save,
                stored,
                self.settings(),
                now,
            ))
        })
    }

    pub fn begin_tick(&self, tick_id: &str, now: UtcTime) -> ServerResult<Outcome<TickTurn>> {
        self.transact(|tx| {
            let turn = tx.get::<TickTurn>(ONLY)?.unwrap_or_default();
            Ok(tick::decide_begin_tick(turn, tick_id, self.settings(), now))
        })
    }

    pub fn end_tick(
        &self,
        tick_id: &str,
        round: u64,
        may_run_again: bool,
        now: UtcTime,
    ) -> ServerResult<Outcome<TickTurn>> {
        self.transact(|tx| {
            let turn = tx.get::<TickTurn>(ONLY)?.unwrap_or_default();
            Ok(tick::decide_end_tick(
                turn,
                tick_id,
                round,
                may_run_again,
                self.settings(),
                now,
            ))
        })
    }

    pub fn reserve_worker(
        &self,
        launch: Launch<'_>,
        shutting_down_overlap: &BTreeMap<String, u64>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        let (day_key, month_key) = ledger::periods_of(now, &self.settings().time_zone)?;
        self.transact(|tx| {
            let turn = tx.get::<TickTurn>(ONLY)?.unwrap_or_default();
            let controls = need(tx.get::<Controls>(ONLY)?, "Controls")?;
            let (day, month) = tx.periods(&day_key, &month_key)?;
            let mut snap = brender_core::scheduler::Snapshot {
                controls,
                day,
                month,
                ..Default::default()
            };
            if let Some(existing) = tx.get::<Worker>(launch.worker_id)? {
                snap.workers.push(existing);
            }
            let pool_id = match &launch.work {
                Work::Job(id) => {
                    let Some(job) = tx.get::<Job>(id)? else {
                        return Ok(not_found_decision("job"));
                    };
                    let spec = need(tx.get::<JobSpec>(id)?, "JobSpec")?;
                    let pool_id = job.pool_id.clone();
                    snap.jobs.push(job);
                    snap.specs.push(spec);
                    pool_id
                }
                Work::Session(id) => {
                    let Some(session) = tx.get::<Session>(id)? else {
                        return Ok(not_found_decision("session"));
                    };
                    let pool_id = session.pool_id.clone();
                    snap.sessions.push(session);
                    pool_id
                }
            };
            load_reserve_pools(
                tx,
                self.settings(),
                &pool_id,
                shutting_down_overlap,
                &mut snap,
            )?;
            if let Some(host) = tx.get::<HostState>(&pool_id)? {
                snap.hosts.push(host);
            }
            Ok(workers::decide_reserve_worker(
                self.settings(),
                &snap,
                &turn,
                launch,
                now,
            ))
        })
    }

    pub fn record_launch(
        &self,
        worker_id: &str,
        result: LaunchResult,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        self.transact(|tx| {
            let Some(worker) = tx.get::<Worker>(worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            let entry = need(tx.get::<LedgerEntry>(worker_id)?, "LedgerEntry")?;
            let (day, month) = tx.periods(&entry.day, &entry.month)?;
            let pool = need(tx.get::<Pool>(&worker.pool_id)?, "Pool")?;
            let owned = OwnedWork::load(tx, &worker)?;
            let account = Account {
                worker: &worker,
                entry: &entry,
                day: &day,
                month: &month,
                pool: &pool,
            };
            Ok(workers::decide_worker_launched(
                &account,
                owned.as_owner()?,
                result,
                self.settings(),
                now,
            ))
        })
    }

    pub fn register_worker(
        &self,
        worker_id: &str,
        reg: Registration<'_>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        self.transact(|tx| {
            let Some(worker) = tx.get::<Worker>(worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            let entry = need(tx.get::<LedgerEntry>(worker_id)?, "LedgerEntry")?;
            let owned = OwnedWork::load(tx, &worker)?;
            let host = tx.get::<HostState>(&worker.pool_id)?;
            Ok(workers::decide_register_worker(
                worker,
                owned.as_owner()?,
                entry,
                reg,
                host.as_ref(),
                now,
            ))
        })
    }

    pub fn heartbeat(
        &self,
        worker_id: &str,
        phases: &Phases,
        lease: Option<(LeaseId, Option<brender_core::models::FrameNumber>)>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        self.transact(|tx| {
            let Some(worker) = tx.get::<Worker>(worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            let owned = OwnedWork::load(tx, &worker)?;
            Ok(workers::decide_heartbeat(
                worker,
                owned.as_owner()?,
                phases,
                lease,
                self.settings(),
                now,
            ))
        })
    }

    pub fn claim_chunk(
        &self,
        worker_id: &str,
        request: ClaimRequest<'_>,
    ) -> ServerResult<Outcome<Claim>> {
        self.transact(|tx| {
            let Some(worker) = tx.get::<Worker>(worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            let Work::Job(job_id) = &worker.work else {
                return Ok(Decision {
                    outcome: Outcome::Refused(Refusal::WrongState.into()),
                    writes: Vec::new(),
                });
            };
            let job = need(tx.get::<Job>(job_id)?, "Job")?;
            let held = match worker.chunk_index {
                Some(idx) => Some(need(tx.get::<Chunk>(&chunk_key(job_id, idx))?, "Chunk")?),
                None => None,
            };
            let pending = match job.pending_chunks.first() {
                Some(&idx) => tx.get::<Chunk>(&chunk_key(job_id, idx))?,
                None => None,
            };
            Ok(chunks::decide_claim_chunk(
                worker,
                job,
                held,
                pending,
                request,
                self.settings(),
            ))
        })
    }

    pub fn commit_frame(
        &self,
        job_id: &str,
        call: FrameCall<'_>,
        commit: Commit,
    ) -> ServerResult<Outcome<FrameCommitted>> {
        self.transact(|tx| {
            let Some(job) = tx.get::<Job>(job_id)? else {
                return Ok(not_found_decision("job"));
            };
            let Some(chunk) = tx.get::<Chunk>(&chunk_key(job_id, call.lease.index))? else {
                return Ok(not_found_decision("chunk"));
            };
            Ok(chunks::decide_commit_frame(
                &job,
                chunk,
                call,
                commit,
                self.settings(),
            ))
        })
    }

    pub fn report_frame_failure(
        &self,
        job_id: &str,
        call: FrameCall<'_>,
        attempt_id: String,
        error: &str,
    ) -> ServerResult<Outcome<FrameFailed>> {
        self.transact(|tx| {
            let Some(job) = tx.get::<Job>(job_id)? else {
                return Ok(not_found_decision("job"));
            };
            let Some(chunk) = tx.get::<Chunk>(&chunk_key(job_id, call.lease.index))? else {
                return Ok(not_found_decision("chunk"));
            };
            Ok(chunks::decide_report_frame_failure(
                &job,
                chunk,
                call,
                attempt_id,
                error,
                self.settings(),
            ))
        })
    }

    pub fn expire_lease(
        &self,
        job_id: &str,
        lease: LeaseId,
        now: UtcTime,
    ) -> ServerResult<Outcome<Chunk>> {
        self.transact(|tx| {
            let Some(chunk) = tx.get::<Chunk>(&chunk_key(job_id, lease.index))? else {
                return Ok(not_found_decision("chunk"));
            };
            let Some(wid) = chunk.lease.as_ref().map(|l| l.worker_id.clone()) else {
                return Ok(Decision {
                    outcome: Outcome::Refused(Refusal::LeaseLost.into()),
                    writes: Vec::new(),
                });
            };
            let worker = need(tx.get::<Worker>(&wid)?, "Worker")?;
            let job = need(tx.get::<Job>(job_id)?, "Job")?;
            Ok(chunks::decide_expire_lease(
                worker,
                job,
                chunk,
                lease,
                self.settings(),
                now,
            ))
        })
    }

    pub fn end_worker(
        &self,
        worker_id: &str,
        end: &End,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        self.transact(|tx| {
            let Some(worker) = tx.get::<Worker>(worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            let pool = need(tx.get::<Pool>(&worker.pool_id)?, "Pool")?;
            let owned = OwnedWork::load(tx, &worker)?;
            Ok(workers::decide_end_worker(
                worker,
                owned.as_owner()?,
                pool,
                end,
                self.settings(),
                now,
            ))
        })
    }

    pub fn mark_worker_lost(
        &self,
        worker_id: &str,
        machine_ended: bool,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        self.transact(|tx| {
            let Some(worker) = tx.get::<Worker>(worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            let pool = need(tx.get::<Pool>(&worker.pool_id)?, "Pool")?;
            let owned = OwnedWork::load(tx, &worker)?;
            Ok(workers::decide_mark_worker_lost(
                worker,
                owned.as_owner()?,
                pool,
                machine_ended,
                self.settings(),
                now,
            ))
        })
    }

    pub fn abandon_worker(
        &self,
        worker_id: &str,
        evidence: &EndEvidence,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        self.transact(|tx| {
            let Some(worker) = tx.get::<Worker>(worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            let pool = need(tx.get::<Pool>(&worker.pool_id)?, "Pool")?;
            let owned = OwnedWork::load(tx, &worker)?;
            Ok(workers::decide_abandon_worker(
                worker,
                pool,
                owned.as_owner()?,
                evidence,
                self.settings(),
                now,
            ))
        })
    }

    pub fn note_look(
        &self,
        worker_id: &str,
        evidence: &EndEvidence,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        self.transact(|tx| {
            let Some(worker) = tx.get::<Worker>(worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            Ok(workers::decide_note_look(
                worker,
                evidence,
                self.settings(),
                now,
            ))
        })
    }

    pub fn settle_worker(
        &self,
        worker_id: &str,
        evidence: &EndEvidence,
        now: UtcTime,
    ) -> ServerResult<Outcome<LedgerEntry>> {
        self.transact(|tx| {
            let Some(worker) = tx.get::<Worker>(worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            let entry = need(tx.get::<LedgerEntry>(worker_id)?, "LedgerEntry")?;
            let (day, month) = tx.periods(&entry.day, &entry.month)?;
            let pool = need(tx.get::<Pool>(&worker.pool_id)?, "Pool")?;
            let account = Account {
                worker: &worker,
                entry: &entry,
                day: &day,
                month: &month,
                pool: &pool,
            };
            Ok(ledger::decide_settle_worker(&account, evidence, now))
        })
    }

    pub fn correct_settlement(
        &self,
        worker_id: &str,
        evidence: &EndEvidence,
        now: UtcTime,
    ) -> ServerResult<Outcome<Option<Correction>>> {
        self.transact(|tx| {
            let Some(worker) = tx.get::<Worker>(worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            let entry = need(tx.get::<LedgerEntry>(worker_id)?, "LedgerEntry")?;
            let mut earlier = Vec::new();
            for number in 1..=worker.corrections {
                earlier.push(need(
                    tx.get::<Correction>(&format!("{worker_id}/{number}"))?,
                    "Correction",
                )?);
            }
            let (day, month) = tx.periods(&entry.day, &entry.month)?;
            let pool = need(tx.get::<Pool>(&worker.pool_id)?, "Pool")?;
            let account = Account {
                worker: &worker,
                entry: &entry,
                day: &day,
                month: &month,
                pool: &pool,
            };
            Ok(ledger::decide_correct_settlement(
                &account, &earlier, evidence, now,
            ))
        })
    }

    pub fn expect_correction(
        &self,
        worker_id: &str,
        execution_id: &str,
        now: UtcTime,
    ) -> ServerResult<Outcome<Pool>> {
        self.transact(|tx| {
            let Some(worker) = tx.get::<Worker>(worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            let pool = need(tx.get::<Pool>(&worker.pool_id)?, "Pool")?;
            Ok(ledger::decide_expect_correction(
                &worker,
                &pool,
                execution_id,
                now,
            ))
        })
    }

    pub fn replace_bill_day(
        &self,
        day: String,
        lines: Vec<BillLine>,
    ) -> ServerResult<Outcome<BillDay>> {
        self.transact(|_tx| {
            let record = BillDay { day, lines };
            Ok(Decision {
                outcome: Outcome::Done {
                    value: record.clone(),
                    repeated: false,
                },
                writes: vec![record.into()],
            })
        })
    }

    pub fn ask_to_yield(&self, kept: KeptSlot) -> ServerResult<Outcome<Pool>> {
        self.transact(|tx| {
            let Some(worker) = tx.get::<Worker>(&kept.worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            let pool = need(tx.get::<Pool>(&worker.pool_id)?, "Pool")?;
            Ok(pools::decide_ask_to_yield(worker, pool, kept))
        })
    }

    pub fn drop_kept_slot(&self, pool_id: &str, worker_id: &str) -> ServerResult<Outcome<Pool>> {
        self.transact(|tx| {
            let Some(pool) = tx.get::<Pool>(pool_id)? else {
                return Ok(not_found_decision("pool"));
            };
            let worker = tx.get::<Worker>(worker_id)?;
            Ok(pools::decide_drop_kept_slot(
                pool,
                worker.as_ref(),
                worker_id,
            ))
        })
    }

    pub fn host_poll(
        &self,
        pool_id: &str,
        key_id: &str,
        key_hash: &str,
        session_id: &str,
        poll: Poll<'_>,
        now: UtcTime,
    ) -> ServerResult<Outcome<HostPollResult>> {
        self.transact(|tx| {
            let Some(host) = tx.get::<HostState>(pool_id)? else {
                return Ok(not_found_decision("host"));
            };
            let api_key = tx.get::<ApiKey>(key_id)?;
            let auth = Auth {
                key_id,
                key_hash,
                session_id,
                api_key: api_key.as_ref(),
            };
            Ok(host::decide_host_poll(
                &host,
                auth,
                poll,
                self.settings(),
                now,
            ))
        })
    }

    pub fn host_take(
        &self,
        claim: HostCall<'_>,
        execution_id: &str,
        reported: Option<(&str, u64)>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Option<HostOrder>>> {
        self.transact(|tx| {
            let Some(host) = tx.get::<HostState>(claim.pool_id)? else {
                return Ok(not_found_decision("host"));
            };
            let api_key = tx.get::<ApiKey>(claim.key_id)?;
            let auth = Auth {
                key_id: claim.key_id,
                key_hash: claim.key_hash,
                session_id: claim.session_id,
                api_key: api_key.as_ref(),
            };
            Ok(host::decide_host_take(
                host,
                auth,
                execution_id,
                reported,
                self.settings(),
                now,
            ))
        })
    }

    pub fn host_ended(
        &self,
        claim: HostCall<'_>,
        execution_id: &str,
        started_at: Option<UtcTime>,
        ended_at: UtcTime,
        now: UtcTime,
    ) -> ServerResult<Outcome<HostOrderSummary>> {
        self.transact(|tx| {
            let Some(host) = tx.get::<HostState>(claim.pool_id)? else {
                return Ok(not_found_decision("host"));
            };
            let api_key = tx.get::<ApiKey>(claim.key_id)?;
            let worker = match host.order.as_ref() {
                Some(order) => tx.get::<Worker>(&order.worker_id)?,
                None => None,
            };
            let auth = Auth {
                key_id: claim.key_id,
                key_hash: claim.key_hash,
                session_id: claim.session_id,
                api_key: api_key.as_ref(),
            };
            Ok(host::decide_host_ended(
                host,
                auth,
                execution_id,
                started_at,
                ended_at,
                worker.as_ref(),
                now,
            ))
        })
    }

    pub fn host_disconnect(
        &self,
        pool_id: &str,
        key_id: &str,
        key_hash: &str,
        session_id: &str,
        now: UtcTime,
    ) -> ServerResult<Outcome<HostState>> {
        self.transact(|tx| {
            let Some(host) = tx.get::<HostState>(pool_id)? else {
                return Ok(not_found_decision("host"));
            };
            let api_key = tx.get::<ApiKey>(key_id)?;
            let auth = Auth {
                key_id,
                key_hash,
                session_id,
                api_key: api_key.as_ref(),
            };
            Ok(host::decide_host_disconnect(host, auth, now))
        })
    }

    pub fn host_launch(
        &self,
        pool_id: &str,
        request: LaunchOrder,
        execution_id: String,
        now: UtcTime,
    ) -> ServerResult<Outcome<String>> {
        self.transact(|tx| {
            let Some(host) = tx.get::<HostState>(pool_id)? else {
                return Ok(not_found_decision("host"));
            };
            let worker = tx.get::<Worker>(&request.worker_id)?;
            Ok(host::decide_host_launch_order(
                host,
                request,
                execution_id,
                worker.as_ref(),
                self.settings(),
                now,
            ))
        })
    }

    pub fn host_cancel(
        &self,
        pool_id: &str,
        execution_id: &str,
        now: UtcTime,
    ) -> ServerResult<Outcome<()>> {
        self.transact(|tx| {
            let Some(host) = tx.get::<HostState>(pool_id)? else {
                return Ok(not_found_decision("host"));
            };
            Ok(host::decide_host_cancel(host, execution_id, now))
        })
    }

    pub fn host_lookup_worker(
        &self,
        pool_id: &str,
        worker_id: &str,
        now: UtcTime,
    ) -> ServerResult<Outcome<Lookup>> {
        self.transact(|tx| {
            let Some(host) = tx.get::<HostState>(pool_id)? else {
                return Ok(not_found_decision("host"));
            };
            let Some(worker) = tx.get::<Worker>(worker_id)? else {
                return Ok(not_found_decision("worker"));
            };
            Ok(host::decide_host_lookup_worker(
                &host,
                &worker,
                self.settings(),
                now,
            ))
        })
    }

    pub fn host_list_active(&self, pool_id: &str, now: UtcTime) -> ServerResult<Outcome<Lookup>> {
        self.transact(|tx| {
            let Some(host) = tx.get::<HostState>(pool_id)? else {
                return Ok(not_found_decision("host"));
            };
            let worker = match host.order.as_ref() {
                Some(order) => tx.get::<Worker>(&order.worker_id)?,
                None => None,
            };
            Ok(host::decide_host_list_active(
                &host,
                worker.as_ref(),
                self.settings(),
                now,
            ))
        })
    }

    pub fn job_files_deleted(
        &self,
        job_id: &str,
        all: bool,
        now: UtcTime,
    ) -> ServerResult<Outcome<Job>> {
        self.transact(|tx| {
            let Some(job) = tx.get::<Job>(job_id)? else {
                return Ok(not_found_decision("job"));
            };
            Ok(retention::decide_job_files_deleted(
                job,
                all,
                self.settings(),
                now,
            ))
        })
    }

    pub fn clear_frame_errors(
        &self,
        job_id: &str,
        indexes: &[u64],
        now: UtcTime,
    ) -> ServerResult<Outcome<()>> {
        self.transact(|tx| {
            let Some(job) = tx.get::<Job>(job_id)? else {
                return Ok(not_found_decision("job"));
            };
            let mut chunks = Vec::new();
            for &idx in indexes {
                if let Some(chunk) = tx.get::<Chunk>(&chunk_key(job_id, idx))? {
                    chunks.push(chunk);
                }
            }
            Ok(retention::decide_clear_frame_errors(
                &job,
                &chunks,
                self.settings(),
                now,
            ))
        })
    }

    pub fn clear_command_texts(
        &self,
        session_id: &str,
        command_ids: &[String],
        now: UtcTime,
    ) -> ServerResult<Outcome<()>> {
        self.transact(|tx| {
            let Some(session) = tx.get::<Session>(session_id)? else {
                return Ok(not_found_decision("session"));
            };
            let mut commands = Vec::new();
            for id in command_ids {
                if let Some(cmd) = tx.get::<Command>(&command_key(session_id, id))? {
                    commands.push(cmd);
                }
            }
            Ok(retention::decide_clear_command_texts(
                &session, &commands, now,
            ))
        })
    }

    pub fn session_files_deleted(
        &self,
        session_id: &str,
        now: UtcTime,
    ) -> ServerResult<Outcome<Session>> {
        self.transact(|tx| {
            let Some(session) = tx.get::<Session>(session_id)? else {
                return Ok(not_found_decision("session"));
            };
            Ok(retention::decide_session_files_deleted(session, now))
        })
    }

    pub fn mark_or_delete_scene(
        &self,
        project_id: &str,
        sha256: &str,
        now: UtcTime,
    ) -> ServerResult<Outcome<Scene>> {
        self.transact(|tx| {
            let Some(scene) = tx.get::<Scene>(&scene_key(project_id, sha256))? else {
                return Ok(not_found_decision("scene"));
            };
            Ok(match scene.state {
                brender_core::models::SceneState::Ready => {
                    scenes::decide_mark_scene(scene, self.settings(), now)
                }
                _ => scenes::decide_delete_scene(scene, now),
            })
        })
    }

    pub fn scene_object_deleted(
        &self,
        project_id: &str,
        sha256: &str,
        upload_key: &str,
    ) -> ServerResult<Outcome<Scene>> {
        self.transact(|tx| {
            let Some(scene) = tx.get::<Scene>(&scene_key(project_id, sha256))? else {
                return Ok(not_found_decision("scene"));
            };
            Ok(scenes::decide_scene_object_deleted(scene, upload_key))
        })
    }
}

#[derive(Clone, Copy)]
pub struct HostCall<'a> {
    pub pool_id: &'a str,
    pub key_id: &'a str,
    pub key_hash: &'a str,
    pub session_id: &'a str,
}

#[must_use]
pub fn seconds_from_minutes(minutes: u64) -> Option<Seconds> {
    minutes.checked_mul(60)
}
