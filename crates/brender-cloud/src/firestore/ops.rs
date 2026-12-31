use std::collections::{BTreeMap, BTreeSet};

use brender_core::{
    ledger::{self, Account},
    limits,
    models::{
        ApiKey, BillDay, BillLine, Chunk, Command, CommandResult, Controls, Correction, Decision,
        EndEvidence, HostOrder, HostOrderSummary, HostState, ImageSlot, Job, JobFailure, JobSpec,
        KeptSlot, KeyRole, LedgerEntry, NanoUsd, Outcome, PeriodTotals, Phases, PinnedImage, Pool,
        Project, Record, Refusal, RefusalDetail, Save, Scene, Session, StoredObject, TickTurn,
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

use super::{CommitPolicy, FirestoreError, FirestoreState, FsTx, records::ONLY};

#[derive(Clone, Copy)]
pub struct HostCall<'a> {
    pub pool_id: &'a str,
    pub key_id: &'a str,
    pub key_hash: &'a str,
    pub session_id: &'a str,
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

fn need<T>(found: Option<T>, kind: &str) -> Result<T, FirestoreError> {
    found.ok_or_else(|| FirestoreError::Unavailable(format!("missing {kind}")))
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

async fn load_reserve_snapshot(
    tx: &FsTx,
    settings: &Settings,
    day_key: &str,
    month_key: &str,
    launch: &Launch<'_>,
    shutting_down_overlap: &BTreeMap<String, u64>,
) -> Result<Option<brender_core::scheduler::Snapshot>, FirestoreError> {
    let controls = need(tx.get::<Controls>(ONLY).await?, "Controls")?;
    let (day, month) = tx.periods(day_key, month_key).await?;
    let mut snap = brender_core::scheduler::Snapshot {
        controls,
        day,
        month,
        ..Default::default()
    };
    if let Some(existing) = tx.get::<Worker>(launch.worker_id).await? {
        snap.workers.push(existing);
    }
    let pool_id = match &launch.work {
        Work::Job(id) => {
            let Some(job) = tx.get::<Job>(id).await? else {
                return Ok(None);
            };
            let spec = need(tx.get::<JobSpec>(id).await?, "JobSpec")?;
            let pool_id = job.pool_id.clone();
            snap.jobs.push(job);
            snap.specs.push(spec);
            pool_id
        }
        Work::Session(id) => {
            let Some(session) = tx.get::<Session>(id).await? else {
                return Ok(None);
            };
            let pool_id = session.pool_id.clone();
            snap.sessions.push(session);
            pool_id
        }
    };
    load_reserve_pools(tx, settings, &pool_id, shutting_down_overlap, &mut snap).await?;
    if let Some(host) = tx.get::<HostState>(&pool_id).await? {
        snap.hosts.push(host);
    }
    Ok(Some(snap))
}

async fn load_reserve_pools(
    tx: &FsTx,
    settings: &Settings,
    pool_id: &str,
    shutting_down_overlap: &BTreeMap<String, u64>,
    snap: &mut brender_core::scheduler::Snapshot,
) -> Result<(), FirestoreError> {
    if let Some(cfg) = settings.pool(pool_id)
        && cfg.backend == Backend::Ec2
    {
        let region_pools: Vec<_> = settings
            .pools
            .iter()
            .filter(|p| p.backend == Backend::Ec2 && p.region == cfg.region)
            .collect();
        let ids: Vec<&str> = region_pools.iter().map(|p| p.pool_id.as_str()).collect();
        let loaded = tx.get_many::<Pool>(&ids).await?;
        let mut open_vcpus = 0u64;
        for (p_cfg, maybe_pool) in region_pools.iter().zip(loaded) {
            let pool = need(maybe_pool, "Pool")?;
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
    let pool = need(tx.get::<Pool>(pool_id).await?, "Pool")?;
    snap.pools.push(pool);
    Ok(())
}

async fn load_open_commands(tx: &FsTx, session: &Session) -> Result<Vec<Command>, FirestoreError> {
    let keys: Vec<String> = session
        .running
        .iter()
        .chain(session.pending.iter())
        .map(|id| command_key(&session.session_id, id))
        .collect();
    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let loaded = tx.get_many::<Command>(&key_refs).await?;
    loaded.into_iter().map(|cmd| need(cmd, "Command")).collect()
}

struct OwnedWork {
    job: Option<(Job, Option<Chunk>)>,
    session: Option<(Session, Vec<Command>, Scene)>,
}

impl OwnedWork {
    async fn load(tx: &FsTx, worker: &Worker) -> Result<Self, FirestoreError> {
        match &worker.work {
            Work::Job(job_id) => {
                let job: Job = need(tx.get(job_id).await?, "Job")?;
                let chunk = match worker.chunk_index {
                    Some(idx) => Some(need(tx.get(&chunk_key(job_id, idx)).await?, "Chunk")?),
                    None => None,
                };
                Ok(Self {
                    job: Some((job, chunk)),
                    session: None,
                })
            }
            Work::Session(session_id) => {
                let session: Session = need(tx.get(session_id).await?, "Session")?;
                let scene: Scene = need(
                    tx.get(&scene_key(&session.project_id, &session.scene_sha256))
                        .await?,
                    "Scene",
                )?;
                let cmds = load_open_commands(tx, &session).await?;
                Ok(Self {
                    job: None,
                    session: Some((session, cmds, scene)),
                })
            }
        }
    }

    fn as_owner(&self) -> Result<Owner<'_>, FirestoreError> {
        if let Some((job, chunk)) = &self.job {
            Ok(Owner::Job(job, chunk.as_ref()))
        } else if let Some((session, commands, scene)) = &self.session {
            Ok(Owner::Session(SessionParts {
                session,
                commands,
                scene,
            }))
        } else {
            Err(FirestoreError::Unavailable("missing owner".into()))
        }
    }
}

impl FirestoreState {
    pub async fn ensure_deployment(&self, now: UtcTime) -> Result<(), FirestoreError> {
        let outcome = self
            .transact(CommitPolicy::Idempotent, |tx| async move {
                let controls = tx.get::<Controls>(ONLY).await?;
                let pool_ids: Vec<&str> = self
                    .settings()
                    .pools
                    .iter()
                    .map(|p| p.pool_id.as_str())
                    .collect();
                let pool_list: Vec<Pool> = tx
                    .get_many::<Pool>(&pool_ids)
                    .await?
                    .into_iter()
                    .flatten()
                    .collect();
                let host_list: Vec<HostState> = tx
                    .get_many::<HostState>(&pool_ids)
                    .await?
                    .into_iter()
                    .flatten()
                    .collect();
                let mut key_ids: Vec<String> = Vec::new();
                if let Some(id) = self.settings().first_admin_key_id.as_deref() {
                    key_ids.push(id.to_owned());
                }
                for host in &host_list {
                    for kid in host.key_hashes.keys() {
                        if !key_ids.contains(kid) {
                            key_ids.push(kid.clone());
                        }
                    }
                }
                let key_refs: Vec<&str> = key_ids.iter().map(String::as_str).collect();
                let keys: Vec<ApiKey> = tx
                    .get_many::<ApiKey>(&key_refs)
                    .await?
                    .into_iter()
                    .flatten()
                    .collect();
                Ok(setup::decide_ensure_deployment(
                    self.settings(),
                    controls.as_ref(),
                    &pool_list,
                    &host_list,
                    &keys,
                    now,
                ))
            })
            .await?;
        if let Outcome::Refused(detail) = outcome {
            return Err(FirestoreError::Config(detail.message));
        }
        Ok(())
    }

    pub async fn read_controls(&self) -> Result<Controls, FirestoreError> {
        need(self.get_record(ONLY).await?, "Controls")
    }

    pub async fn read_totals(
        &self,
        day: &str,
        month: &str,
    ) -> Result<(PeriodTotals, PeriodTotals), FirestoreError> {
        let mut found = self.get_records::<PeriodTotals>(&[day, month]).await?;
        let second = found
            .pop()
            .flatten()
            .unwrap_or_else(|| PeriodTotals::new(month.to_owned()));
        let first = found
            .pop()
            .flatten()
            .unwrap_or_else(|| PeriodTotals::new(day.to_owned()));
        Ok((first, second))
    }

    pub async fn read_pools(&self) -> Result<Vec<Pool>, FirestoreError> {
        let ids: Vec<&str> = self
            .settings()
            .pools
            .iter()
            .map(|p| p.pool_id.as_str())
            .collect();
        Ok(self
            .get_records::<Pool>(&ids)
            .await?
            .into_iter()
            .flatten()
            .collect())
    }

    pub async fn read_host(&self, pool_id: &str) -> Result<Option<HostState>, FirestoreError> {
        self.get_record(pool_id).await
    }

    pub async fn read_project(&self, project_id: &str) -> Result<Option<Project>, FirestoreError> {
        self.get_record(project_id).await
    }

    pub async fn read_key(&self, key_id: &str) -> Result<Option<ApiKey>, FirestoreError> {
        self.get_record(key_id).await
    }

    pub async fn read_scene(
        &self,
        project_id: &str,
        sha256: &str,
    ) -> Result<Option<Scene>, FirestoreError> {
        self.get_record(&scene_key(project_id, sha256)).await
    }

    pub async fn read_job(&self, job_id: &str) -> Result<Option<Job>, FirestoreError> {
        self.get_record(job_id).await
    }

    pub async fn read_job_spec(&self, job_id: &str) -> Result<Option<JobSpec>, FirestoreError> {
        self.get_record(job_id).await
    }

    pub async fn read_chunks(
        &self,
        job_id: &str,
        indexes: &[u64],
    ) -> Result<Vec<Chunk>, FirestoreError> {
        let keys: Vec<String> = indexes.iter().map(|idx| chunk_key(job_id, *idx)).collect();
        let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        Ok(self
            .get_records::<Chunk>(&refs)
            .await?
            .into_iter()
            .flatten()
            .collect())
    }

    pub async fn read_session(&self, session_id: &str) -> Result<Option<Session>, FirestoreError> {
        self.get_record(session_id).await
    }

    pub async fn read_command(
        &self,
        session_id: &str,
        command_id: &str,
    ) -> Result<Option<Command>, FirestoreError> {
        self.get_record(&command_key(session_id, command_id)).await
    }

    pub async fn read_worker(&self, worker_id: &str) -> Result<Option<Worker>, FirestoreError> {
        self.get_record(worker_id).await
    }

    pub async fn create_project(
        &self,
        project: Project,
    ) -> Result<Outcome<Project>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let project = project.clone();
            async move {
                let old = tx.get::<Project>(&project.project_id).await?;
                Ok(setup::decide_create_project(old.as_ref(), project))
            }
        })
        .await
    }

    pub async fn set_pool_order(
        &self,
        project_id: &str,
        order: Vec<String>,
    ) -> Result<Outcome<Project>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let order = order.clone();
            async move {
                let Some(project) = tx.get::<Project>(project_id).await? else {
                    return Ok(not_found_decision("project"));
                };
                Ok(setup::decide_set_pool_order(project, order))
            }
        })
        .await
    }

    pub async fn create_key(&self, key: ApiKey) -> Result<Outcome<ApiKey>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let key = key.clone();
            async move {
                if let KeyRole::Project { project_id, .. } = &key.role
                    && tx.get::<Project>(project_id).await?.is_none()
                {
                    return Ok(not_found_decision("project"));
                }
                let host = match &key.role {
                    KeyRole::Host(pool_id) => tx.get::<HostState>(pool_id).await?,
                    _ => None,
                };
                let old = tx.get::<ApiKey>(&key.key_id).await?;
                Ok(setup::decide_create_key(old.as_ref(), key, host.as_ref()))
            }
        })
        .await
    }

    pub async fn revoke_key(
        &self,
        key_id: &str,
        now: UtcTime,
    ) -> Result<Outcome<ApiKey>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(key) = tx.get::<ApiKey>(key_id).await? else {
                return Ok(not_found_decision("key"));
            };
            let host = match &key.role {
                KeyRole::Host(pool_id) => tx.get::<HostState>(pool_id).await?,
                _ => None,
            };
            Ok(setup::decide_revoke_key(key, host.as_ref(), now))
        })
        .await
    }

    pub async fn set_limits(
        &self,
        daily: NanoUsd,
        monthly: NanoUsd,
    ) -> Result<Outcome<Controls>, FirestoreError> {
        self.transact(CommitPolicy::NoRetryAfterCommit, |tx| async move {
            let controls = need(tx.get::<Controls>(ONLY).await?, "Controls")?;
            Ok(limits::decide_set_limits(controls, daily, monthly))
        })
        .await
    }

    pub async fn set_paused(
        &self,
        paused: bool,
        stop_workers: bool,
    ) -> Result<Outcome<Controls>, FirestoreError> {
        self.transact(CommitPolicy::NoRetryAfterCommit, |tx| async move {
            let controls = need(tx.get::<Controls>(ONLY).await?, "Controls")?;
            Ok(limits::decide_set_paused(controls, paused, stop_workers))
        })
        .await
    }

    pub async fn hold_image_slot(
        &self,
        pool_id: &str,
        deploy_id: &str,
        image: PinnedImage,
        now: UtcTime,
    ) -> Result<Outcome<ImageSlot>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let image = image.clone();
            async move {
                let Some(pool) = tx.get::<Pool>(pool_id).await? else {
                    return Ok(not_found_decision("pool"));
                };
                Ok(pools::decide_hold_image_slot(
                    pool,
                    deploy_id,
                    image,
                    self.settings(),
                    now,
                ))
            }
        })
        .await
    }

    pub async fn image_is_in_slot(
        &self,
        pool_id: &str,
        deploy_id: &str,
        image: &PinnedImage,
        now: UtcTime,
    ) -> Result<Outcome<ImageSlot>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(pool) = tx.get::<Pool>(pool_id).await? else {
                return Ok(not_found_decision("pool"));
            };
            Ok(pools::decide_image_is_in_slot(pool, deploy_id, image, now))
        })
        .await
    }

    pub async fn make_image_default(
        &self,
        pool_id: &str,
        deploy_id: &str,
        slot: u8,
    ) -> Result<Outcome<Pool>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(pool) = tx.get::<Pool>(pool_id).await? else {
                return Ok(not_found_decision("pool"));
            };
            Ok(pools::decide_set_image(pool, deploy_id, slot))
        })
        .await
    }

    pub async fn release_image_slot(
        &self,
        pool_id: &str,
        deploy_id: &str,
    ) -> Result<Outcome<Pool>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(pool) = tx.get::<Pool>(pool_id).await? else {
                return Ok(not_found_decision("pool"));
            };
            Ok(pools::decide_release_image_slot(pool, deploy_id))
        })
        .await
    }

    pub async fn go_back_image(
        &self,
        pool_id: &str,
        from_digest: &str,
    ) -> Result<Outcome<Pool>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(pool) = tx.get::<Pool>(pool_id).await? else {
                return Ok(not_found_decision("pool"));
            };
            Ok(pools::decide_go_back_to_previous_image(pool, from_digest))
        })
        .await
    }

    pub async fn set_pool_ec2_vcpus(
        &self,
        tick_id: &str,
        pool_id: &str,
        shutting_down: u64,
        extra_active: u64,
        now: UtcTime,
    ) -> Result<Outcome<Pool>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(pool) = tx.get::<Pool>(pool_id).await? else {
                return Ok(not_found_decision("pool"));
            };
            let turn = tx.get::<TickTurn>(ONLY).await?.unwrap_or_default();
            Ok(pools::decide_set_pool_ec2_vcpus(
                pool,
                &turn,
                tick_id,
                shutting_down,
                extra_active,
                now,
            ))
        })
        .await
    }

    pub async fn start_scene_upload(
        &self,
        scene: Scene,
        now: UtcTime,
    ) -> Result<Outcome<Scene>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let scene = scene.clone();
            async move {
                let old = tx
                    .get::<Scene>(&scene_key(&scene.project_id, &scene.sha256))
                    .await?;
                Ok(scenes::decide_start_scene_upload(
                    old.as_ref(),
                    scene,
                    self.settings(),
                    now,
                ))
            }
        })
        .await
    }

    pub async fn confirm_scene(
        &self,
        project_id: &str,
        sha256: &str,
        stored: StoredObject,
        now: UtcTime,
    ) -> Result<Outcome<Scene>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let stored = stored.clone();
            async move {
                let Some(scene) = tx.get::<Scene>(&scene_key(project_id, sha256)).await? else {
                    return Ok(not_found_decision("scene"));
                };
                Ok(scenes::decide_confirm_scene(
                    scene,
                    stored,
                    self.settings(),
                    now,
                ))
            }
        })
        .await
    }

    pub async fn create_job(
        &self,
        spec: JobSpec,
        require_free: bool,
    ) -> Result<Outcome<Job>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let spec = spec.clone();
            async move {
                let old_job = tx.get::<Job>(&spec.job_id).await?;
                let old_spec = tx.get::<JobSpec>(&spec.job_id).await?;
                let old = old_job.as_ref().zip(old_spec.as_ref());
                let scene = tx
                    .get::<Scene>(&scene_key(&spec.project_id, &spec.scene_sha256))
                    .await?;
                let Some(pool) = tx.get::<Pool>(&spec.pool_id).await? else {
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
            }
        })
        .await
    }

    pub async fn add_chunks(
        &self,
        job_id: &str,
        chunks: &[Chunk],
    ) -> Result<Outcome<()>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(job) = tx.get::<Job>(job_id).await? else {
                return Ok(not_found_decision("job"));
            };
            let spec = need(tx.get::<JobSpec>(job_id).await?, "JobSpec")?;
            let batch_indexes: BTreeSet<u64> = chunks.iter().map(|c| c.index).collect();
            let keys: Vec<String> = chunks.iter().map(|c| chunk_key(job_id, c.index)).collect();
            let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            let existing: Vec<Chunk> = tx
                .get_many::<Chunk>(&refs)
                .await?
                .into_iter()
                .flatten()
                .collect();
            let mut decision = jobs::decide_add_chunks(&job, &spec, &existing);
            if matches!(decision.outcome, Outcome::Done { .. }) {
                decision.writes.retain(
                    |record| matches!(record, Record::Chunk(c) if batch_indexes.contains(&c.index)),
                );
                if decision.writes.is_empty() {
                    decision.outcome = Outcome::Done {
                        value: (),
                        repeated: true,
                    };
                }
            }
            Ok(decision)
        })
        .await
    }

    pub async fn queue_job(&self, job_id: &str) -> Result<Outcome<Job>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(job) = tx.get::<Job>(job_id).await? else {
                return Ok(not_found_decision("job"));
            };
            let spec = need(tx.get::<JobSpec>(job_id).await?, "JobSpec")?;
            Ok(jobs::decide_queue_job(job, &spec))
        })
        .await
    }

    pub async fn cancel_job(&self, job_id: &str) -> Result<Outcome<Job>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(job) = tx.get::<Job>(job_id).await? else {
                return Ok(not_found_decision("job"));
            };
            Ok(jobs::decide_cancel_job(job))
        })
        .await
    }

    pub async fn fail_job(
        &self,
        tick_id: &str,
        job_id: &str,
        failure: JobFailure,
        now: UtcTime,
    ) -> Result<Outcome<Job>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let failure = failure.clone();
            async move {
                let Some(job) = tx.get::<Job>(job_id).await? else {
                    return Ok(not_found_decision("job"));
                };
                let turn = tx.get::<TickTurn>(ONLY).await?.unwrap_or_default();
                Ok(jobs::decide_fail_job(job, &turn, tick_id, failure, now))
            }
        })
        .await
    }

    pub async fn set_job_waiting(
        &self,
        job_id: &str,
        reason: Option<WaitingReason>,
    ) -> Result<Outcome<Job>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(job) = tx.get::<Job>(job_id).await? else {
                return Ok(not_found_decision("job"));
            };
            Ok(jobs::decide_set_job_waiting(job, reason))
        })
        .await
    }

    pub async fn finish_job(
        &self,
        job_id: &str,
        manifest: StoredObject,
        now: UtcTime,
    ) -> Result<Outcome<Job>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let manifest = manifest.clone();
            async move {
                let Some(job) = tx.get::<Job>(job_id).await? else {
                    return Ok(not_found_decision("job"));
                };
                let pool = need(tx.get::<Pool>(&job.pool_id).await?, "Pool")?;
                let scene = need(
                    tx.get::<Scene>(&scene_key(&job.project_id, &job.scene_sha256))
                        .await?,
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
            }
        })
        .await
    }

    pub async fn create_session(
        &self,
        session: Session,
        require_free: bool,
    ) -> Result<Outcome<Session>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let session = session.clone();
            async move {
                let old = tx.get::<Session>(&session.session_id).await?;
                let scene = tx
                    .get::<Scene>(&scene_key(&session.project_id, &session.scene_sha256))
                    .await?;
                let Some(pool) = tx.get::<Pool>(&session.pool_id).await? else {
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
            }
        })
        .await
    }

    pub async fn stop_session(
        &self,
        session_id: &str,
        now: UtcTime,
    ) -> Result<Outcome<Session>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(session) = tx.get::<Session>(session_id).await? else {
                return Ok(not_found_decision("session"));
            };
            let scene = need(
                tx.get::<Scene>(&scene_key(&session.project_id, &session.scene_sha256))
                    .await?,
                "Scene",
            )?;
            let cmds = load_open_commands(&tx, &session).await?;
            let worker = match &session.worker_id {
                Some(wid) => tx.get::<Worker>(wid).await?,
                None => None,
            };
            let pool = need(tx.get::<Pool>(&session.pool_id).await?, "Pool")?;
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
        .await
    }

    pub async fn refuse_session(
        &self,
        session_id: &str,
        minutes: u64,
        message: String,
        now: UtcTime,
    ) -> Result<Outcome<Session>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let message = message.clone();
            async move {
                let Some(session) = tx.get::<Session>(session_id).await? else {
                    return Ok(not_found_decision("session"));
                };
                let scene = need(
                    tx.get::<Scene>(&scene_key(&session.project_id, &session.scene_sha256))
                        .await?,
                    "Scene",
                )?;
                let cmds = load_open_commands(&tx, &session).await?;
                let pool = need(tx.get::<Pool>(&session.pool_id).await?, "Pool")?;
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
            }
        })
        .await
    }

    pub async fn submit_command(
        &self,
        session_id: &str,
        submission: Submission,
        now: UtcTime,
    ) -> Result<Outcome<Command>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let submission = submission.clone();
            async move {
                let Some(session) = tx.get::<Session>(session_id).await? else {
                    return Ok(not_found_decision("session"));
                };
                let old = tx
                    .get::<Command>(&command_key(session_id, &submission.command_id))
                    .await?;
                Ok(sessions::decide_enqueue_command(
                    session,
                    old.as_ref(),
                    submission,
                    self.settings(),
                    now,
                ))
            }
        })
        .await
    }

    pub async fn session_ready(
        &self,
        session_id: &str,
        call: Call<'_>,
        now: UtcTime,
    ) -> Result<Outcome<Session>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(session) = tx.get::<Session>(session_id).await? else {
                return Ok(not_found_decision("session"));
            };
            Ok(sessions::decide_session_ready(session, call, now))
        })
        .await
    }

    pub async fn next_command(
        &self,
        session_id: &str,
        call: Call<'_>,
        now: UtcTime,
    ) -> Result<Outcome<Next>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(session) = tx.get::<Session>(session_id).await? else {
                return Ok(not_found_decision("session"));
            };
            let next_id = session
                .running
                .as_deref()
                .or_else(|| session.pending.first().map(String::as_str));
            let cmd = match next_id {
                Some(id) => tx.get::<Command>(&command_key(session_id, id)).await?,
                None => None,
            };
            Ok(sessions::decide_next_command(session, cmd, call, now))
        })
        .await
    }

    pub async fn finish_command(
        &self,
        session_id: &str,
        command_id: &str,
        call: Call<'_>,
        succeeded: bool,
        result: CommandResult,
        now: UtcTime,
    ) -> Result<Outcome<Command>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let result = result.clone();
            async move {
                let Some(session) = tx.get::<Session>(session_id).await? else {
                    return Ok(not_found_decision("session"));
                };
                let Some(command) = tx
                    .get::<Command>(&command_key(session_id, command_id))
                    .await?
                else {
                    return Ok(not_found_decision("command"));
                };
                Ok(sessions::decide_finish_command(
                    session, command, call, succeeded, result, now,
                ))
            }
        })
        .await
    }

    pub async fn interrupt_command(
        &self,
        session_id: &str,
        call: Call<'_>,
        command_id: Option<&str>,
        result: CommandResult,
        now: UtcTime,
    ) -> Result<Outcome<Session>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let result = result.clone();
            async move {
                let Some(session) = tx.get::<Session>(session_id).await? else {
                    return Ok(not_found_decision("session"));
                };
                let cmds = load_open_commands(&tx, &session).await?;
                Ok(sessions::decide_interrupt_command(
                    session, &cmds, call, command_id, result, now,
                ))
            }
        })
        .await
    }

    pub async fn commit_save(
        &self,
        session_id: &str,
        call: Call<'_>,
        save: Save,
        stored: Option<StoredObject>,
        now: UtcTime,
    ) -> Result<Outcome<Session>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let save = save.clone();
            let stored = stored.clone();
            async move {
                let Some(session) = tx.get::<Session>(session_id).await? else {
                    return Ok(not_found_decision("session"));
                };
                let Some(scene) = tx
                    .get::<Scene>(&scene_key(&session.project_id, &save.scene_sha256))
                    .await?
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
            }
        })
        .await
    }

    pub async fn begin_tick(
        &self,
        tick_id: &str,
        now: UtcTime,
    ) -> Result<Outcome<TickTurn>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let turn = tx.get::<TickTurn>(ONLY).await?.unwrap_or_default();
            Ok(tick::decide_begin_tick(turn, tick_id, self.settings(), now))
        })
        .await
    }

    pub async fn end_tick(
        &self,
        tick_id: &str,
        round: u64,
        may_run_again: bool,
        now: UtcTime,
    ) -> Result<Outcome<TickTurn>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let turn = tx.get::<TickTurn>(ONLY).await?.unwrap_or_default();
            Ok(tick::decide_end_tick(
                turn,
                tick_id,
                round,
                may_run_again,
                self.settings(),
                now,
            ))
        })
        .await
    }

    pub async fn reserve_worker(
        &self,
        launch: Launch<'_>,
        shutting_down_overlap: &BTreeMap<String, u64>,
        now: UtcTime,
    ) -> Result<Outcome<Worker>, FirestoreError> {
        let (day_key, month_key) = ledger::periods_of(now, &self.settings().time_zone)
            .map_err(|_| FirestoreError::Config("invalid time_zone".into()))?;
        self.transact(CommitPolicy::Idempotent, |tx| {
            let day_key = day_key.clone();
            let month_key = month_key.clone();
            let launch = Launch {
                tick_id: launch.tick_id,
                worker_id: launch.worker_id,
                start_token_hash: launch.start_token_hash.clone(),
                minimum_seconds: launch.minimum_seconds,
                work: launch.work.clone(),
            };
            async move {
                let turn = tx.get::<TickTurn>(ONLY).await?.unwrap_or_default();
                let Some(snap) = load_reserve_snapshot(
                    &tx,
                    self.settings(),
                    &day_key,
                    &month_key,
                    &launch,
                    shutting_down_overlap,
                )
                .await?
                else {
                    let kind = match &launch.work {
                        Work::Job(_) => "job",
                        Work::Session(_) => "session",
                    };
                    return Ok(not_found_decision(kind));
                };
                Ok(workers::decide_reserve_worker(
                    self.settings(),
                    &snap,
                    &turn,
                    launch,
                    now,
                ))
            }
        })
        .await
    }

    pub async fn record_launch(
        &self,
        worker_id: &str,
        result: LaunchResult,
        now: UtcTime,
    ) -> Result<Outcome<Worker>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let result = result.clone();
            async move {
                let Some(worker) = tx.get::<Worker>(worker_id).await? else {
                    return Ok(not_found_decision("worker"));
                };
                let entry = need(tx.get::<LedgerEntry>(worker_id).await?, "LedgerEntry")?;
                let (day, month) = tx.periods(&entry.day, &entry.month).await?;
                let pool = need(tx.get::<Pool>(&worker.pool_id).await?, "Pool")?;
                let owned = OwnedWork::load(&tx, &worker).await?;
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
            }
        })
        .await
    }

    pub async fn register_worker(
        &self,
        worker_id: &str,
        reg: Registration<'_>,
        now: UtcTime,
    ) -> Result<Outcome<Worker>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let reg = Registration {
                start_token_hash: reg.start_token_hash,
                worker_token_hash: reg.worker_token_hash.clone(),
                uptime_ms: reg.uptime_ms,
            };
            async move {
                let Some(worker) = tx.get::<Worker>(worker_id).await? else {
                    return Ok(not_found_decision("worker"));
                };
                let entry = need(tx.get::<LedgerEntry>(worker_id).await?, "LedgerEntry")?;
                let owned = OwnedWork::load(&tx, &worker).await?;
                let host = tx.get::<HostState>(&worker.pool_id).await?;
                Ok(workers::decide_register_worker(
                    worker,
                    owned.as_owner()?,
                    entry,
                    reg,
                    host.as_ref(),
                    now,
                ))
            }
        })
        .await
    }

    pub async fn heartbeat(
        &self,
        worker_id: &str,
        phases: &Phases,
        lease: Option<(LeaseId, Option<brender_core::models::FrameNumber>)>,
        now: UtcTime,
    ) -> Result<Outcome<Worker>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(worker) = tx.get::<Worker>(worker_id).await? else {
                return Ok(not_found_decision("worker"));
            };
            let owned = OwnedWork::load(&tx, &worker).await?;
            Ok(workers::decide_heartbeat(
                worker,
                owned.as_owner()?,
                phases,
                lease,
                self.settings(),
                now,
            ))
        })
        .await
    }

    pub async fn claim_chunk(
        &self,
        worker_id: &str,
        request: ClaimRequest<'_>,
    ) -> Result<Outcome<Claim>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let request = ClaimRequest {
                claim_id: request.claim_id,
                previous: request.previous,
                now: request.now,
            };
            async move {
                let Some(worker) = tx.get::<Worker>(worker_id).await? else {
                    return Ok(not_found_decision("worker"));
                };
                let Work::Job(job_id) = &worker.work else {
                    return Ok(Decision {
                        outcome: Outcome::Refused(Refusal::WrongState.into()),
                        writes: Vec::new(),
                    });
                };
                let job = need(tx.get::<Job>(job_id).await?, "Job")?;
                let held = match worker.chunk_index {
                    Some(idx) => Some(need(
                        tx.get::<Chunk>(&chunk_key(job_id, idx)).await?,
                        "Chunk",
                    )?),
                    None => None,
                };
                let pending = match job.pending_chunks.first() {
                    Some(&idx) => tx.get::<Chunk>(&chunk_key(job_id, idx)).await?,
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
            }
        })
        .await
    }

    pub async fn commit_frame(
        &self,
        job_id: &str,
        call: FrameCall<'_>,
        commit: Commit,
    ) -> Result<Outcome<FrameCommitted>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let commit = commit.clone();
            async move {
                let Some(job) = tx.get::<Job>(job_id).await? else {
                    return Ok(not_found_decision("job"));
                };
                let Some(chunk) = tx
                    .get::<Chunk>(&chunk_key(job_id, call.lease.index))
                    .await?
                else {
                    return Ok(not_found_decision("chunk"));
                };
                Ok(chunks::decide_commit_frame(
                    &job,
                    chunk,
                    call,
                    commit,
                    self.settings(),
                ))
            }
        })
        .await
    }

    pub async fn report_frame_failure(
        &self,
        job_id: &str,
        call: FrameCall<'_>,
        attempt_id: String,
        error: &str,
    ) -> Result<Outcome<FrameFailed>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let attempt_id = attempt_id.clone();
            async move {
                let Some(job) = tx.get::<Job>(job_id).await? else {
                    return Ok(not_found_decision("job"));
                };
                let Some(chunk) = tx
                    .get::<Chunk>(&chunk_key(job_id, call.lease.index))
                    .await?
                else {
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
            }
        })
        .await
    }

    pub async fn expire_lease(
        &self,
        job_id: &str,
        lease: LeaseId,
        now: UtcTime,
    ) -> Result<Outcome<Chunk>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(chunk) = tx.get::<Chunk>(&chunk_key(job_id, lease.index)).await? else {
                return Ok(not_found_decision("chunk"));
            };
            let Some(wid) = chunk.lease.as_ref().map(|l| l.worker_id.clone()) else {
                return Ok(Decision {
                    outcome: Outcome::Refused(Refusal::LeaseLost.into()),
                    writes: Vec::new(),
                });
            };
            let worker = need(tx.get::<Worker>(&wid).await?, "Worker")?;
            let job = need(tx.get::<Job>(job_id).await?, "Job")?;
            Ok(chunks::decide_expire_lease(
                worker,
                job,
                chunk,
                lease,
                self.settings(),
                now,
            ))
        })
        .await
    }

    pub async fn end_worker(
        &self,
        worker_id: &str,
        end: &End,
        now: UtcTime,
    ) -> Result<Outcome<Worker>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(worker) = tx.get::<Worker>(worker_id).await? else {
                return Ok(not_found_decision("worker"));
            };
            let pool = need(tx.get::<Pool>(&worker.pool_id).await?, "Pool")?;
            let owned = OwnedWork::load(&tx, &worker).await?;
            Ok(workers::decide_end_worker(
                worker,
                owned.as_owner()?,
                pool,
                end,
                self.settings(),
                now,
            ))
        })
        .await
    }

    pub async fn mark_worker_lost(
        &self,
        worker_id: &str,
        machine_ended: bool,
        now: UtcTime,
    ) -> Result<Outcome<Worker>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(worker) = tx.get::<Worker>(worker_id).await? else {
                return Ok(not_found_decision("worker"));
            };
            let pool = need(tx.get::<Pool>(&worker.pool_id).await?, "Pool")?;
            let owned = OwnedWork::load(&tx, &worker).await?;
            Ok(workers::decide_mark_worker_lost(
                worker,
                owned.as_owner()?,
                pool,
                machine_ended,
                self.settings(),
                now,
            ))
        })
        .await
    }

    pub async fn abandon_worker(
        &self,
        worker_id: &str,
        evidence: &EndEvidence,
        now: UtcTime,
    ) -> Result<Outcome<Worker>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(worker) = tx.get::<Worker>(worker_id).await? else {
                return Ok(not_found_decision("worker"));
            };
            let pool = need(tx.get::<Pool>(&worker.pool_id).await?, "Pool")?;
            let owned = OwnedWork::load(&tx, &worker).await?;
            Ok(workers::decide_abandon_worker(
                worker,
                pool,
                owned.as_owner()?,
                evidence,
                self.settings(),
                now,
            ))
        })
        .await
    }

    pub async fn note_look(
        &self,
        worker_id: &str,
        evidence: &EndEvidence,
        now: UtcTime,
    ) -> Result<Outcome<Worker>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(worker) = tx.get::<Worker>(worker_id).await? else {
                return Ok(not_found_decision("worker"));
            };
            Ok(workers::decide_note_look(
                worker,
                evidence,
                self.settings(),
                now,
            ))
        })
        .await
    }

    pub async fn settle_worker(
        &self,
        worker_id: &str,
        evidence: &EndEvidence,
        now: UtcTime,
    ) -> Result<Outcome<LedgerEntry>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(worker) = tx.get::<Worker>(worker_id).await? else {
                return Ok(not_found_decision("worker"));
            };
            let entry = need(tx.get::<LedgerEntry>(worker_id).await?, "LedgerEntry")?;
            let (day, month) = tx.periods(&entry.day, &entry.month).await?;
            let pool = need(tx.get::<Pool>(&worker.pool_id).await?, "Pool")?;
            let account = Account {
                worker: &worker,
                entry: &entry,
                day: &day,
                month: &month,
                pool: &pool,
            };
            Ok(ledger::decide_settle_worker(&account, evidence, now))
        })
        .await
    }

    pub async fn expect_correction(
        &self,
        worker_id: &str,
        execution_id: &str,
        now: UtcTime,
    ) -> Result<Outcome<Pool>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(worker) = tx.get::<Worker>(worker_id).await? else {
                return Ok(not_found_decision("worker"));
            };
            let pool = need(tx.get::<Pool>(&worker.pool_id).await?, "Pool")?;
            Ok(ledger::decide_expect_correction(
                &worker,
                &pool,
                execution_id,
                now,
            ))
        })
        .await
    }

    pub async fn correct_settlement(
        &self,
        worker_id: &str,
        evidence: &EndEvidence,
        now: UtcTime,
    ) -> Result<Outcome<Option<Correction>>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(worker) = tx.get::<Worker>(worker_id).await? else {
                return Ok(not_found_decision("worker"));
            };
            let entry = need(tx.get::<LedgerEntry>(worker_id).await?, "LedgerEntry")?;
            let keys: Vec<String> = (1..=worker.corrections)
                .map(|number| format!("{worker_id}/{number}"))
                .collect();
            let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            let earlier: Vec<Correction> = tx
                .get_many::<Correction>(&refs)
                .await?
                .into_iter()
                .map(|c| need(c, "Correction"))
                .collect::<Result<_, _>>()?;
            let (day, month) = tx.periods(&entry.day, &entry.month).await?;
            let pool = need(tx.get::<Pool>(&worker.pool_id).await?, "Pool")?;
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
        .await
    }

    pub async fn replace_bill_day(
        &self,
        day: String,
        lines: Vec<BillLine>,
    ) -> Result<Outcome<BillDay>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |_tx| {
            let record = BillDay {
                day: day.clone(),
                lines: lines.clone(),
            };
            async move {
                Ok(Decision {
                    outcome: Outcome::Done {
                        value: record.clone(),
                        repeated: false,
                    },
                    writes: vec![record.into()],
                })
            }
        })
        .await
    }

    pub async fn ask_to_yield(&self, kept: KeptSlot) -> Result<Outcome<Pool>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let kept = kept.clone();
            async move {
                let Some(worker) = tx.get::<Worker>(&kept.worker_id).await? else {
                    return Ok(not_found_decision("worker"));
                };
                let pool = need(tx.get::<Pool>(&worker.pool_id).await?, "Pool")?;
                Ok(pools::decide_ask_to_yield(worker, pool, kept))
            }
        })
        .await
    }

    pub async fn drop_kept_slot(
        &self,
        pool_id: &str,
        worker_id: &str,
    ) -> Result<Outcome<Pool>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(pool) = tx.get::<Pool>(pool_id).await? else {
                return Ok(not_found_decision("pool"));
            };
            let worker = tx.get::<Worker>(worker_id).await?;
            Ok(pools::decide_drop_kept_slot(
                pool,
                worker.as_ref(),
                worker_id,
            ))
        })
        .await
    }

    pub async fn host_poll(
        &self,
        pool_id: &str,
        key_id: &str,
        key_hash: &str,
        session_id: &str,
        poll: Poll<'_>,
        now: UtcTime,
    ) -> Result<Outcome<HostPollResult>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(host) = tx.get::<HostState>(pool_id).await? else {
                return Ok(not_found_decision("host"));
            };
            let api_key = tx.get::<ApiKey>(key_id).await?;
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
        .await
    }

    pub async fn host_take(
        &self,
        claim: HostCall<'_>,
        execution_id: &str,
        reported: Option<(&str, u64)>,
        now: UtcTime,
    ) -> Result<Outcome<Option<HostOrder>>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(host) = tx.get::<HostState>(claim.pool_id).await? else {
                return Ok(not_found_decision("host"));
            };
            let api_key = tx.get::<ApiKey>(claim.key_id).await?;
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
        .await
    }

    pub async fn host_ended(
        &self,
        claim: HostCall<'_>,
        execution_id: &str,
        started_at: Option<UtcTime>,
        ended_at: UtcTime,
        now: UtcTime,
    ) -> Result<Outcome<HostOrderSummary>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(host) = tx.get::<HostState>(claim.pool_id).await? else {
                return Ok(not_found_decision("host"));
            };
            let api_key = tx.get::<ApiKey>(claim.key_id).await?;
            let worker = match host.order.as_ref() {
                Some(order) => tx.get::<Worker>(&order.worker_id).await?,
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
        .await
    }

    pub async fn host_disconnect(
        &self,
        pool_id: &str,
        key_id: &str,
        key_hash: &str,
        session_id: &str,
        now: UtcTime,
    ) -> Result<Outcome<HostState>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(host) = tx.get::<HostState>(pool_id).await? else {
                return Ok(not_found_decision("host"));
            };
            let api_key = tx.get::<ApiKey>(key_id).await?;
            let auth = Auth {
                key_id,
                key_hash,
                session_id,
                api_key: api_key.as_ref(),
            };
            Ok(host::decide_host_disconnect(host, auth, now))
        })
        .await
    }

    pub async fn host_launch(
        &self,
        pool_id: &str,
        request: LaunchOrder,
        execution_id: String,
        now: UtcTime,
    ) -> Result<Outcome<String>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| {
            let request = LaunchOrder {
                worker_id: request.worker_id.clone(),
                pool_id: request.pool_id.clone(),
                image_slot: request.image_slot,
                image_digest: request.image_digest.clone(),
                timeout_seconds: request.timeout_seconds,
                api_url: request.api_url.clone(),
                start_token: request.start_token.clone(),
            };
            let execution_id = execution_id.clone();
            async move {
                let Some(host) = tx.get::<HostState>(pool_id).await? else {
                    return Ok(not_found_decision("host"));
                };
                let worker = tx.get::<Worker>(&request.worker_id).await?;
                Ok(host::decide_host_launch_order(
                    host,
                    request,
                    execution_id,
                    worker.as_ref(),
                    self.settings(),
                    now,
                ))
            }
        })
        .await
    }

    pub async fn host_cancel(
        &self,
        pool_id: &str,
        execution_id: &str,
        now: UtcTime,
    ) -> Result<Outcome<()>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(host) = tx.get::<HostState>(pool_id).await? else {
                return Ok(not_found_decision("host"));
            };
            Ok(host::decide_host_cancel(host, execution_id, now))
        })
        .await
    }

    pub async fn host_lookup_worker(
        &self,
        pool_id: &str,
        worker_id: &str,
        now: UtcTime,
    ) -> Result<Outcome<Lookup>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(host) = tx.get::<HostState>(pool_id).await? else {
                return Ok(not_found_decision("host"));
            };
            let Some(worker) = tx.get::<Worker>(worker_id).await? else {
                return Ok(not_found_decision("worker"));
            };
            Ok(host::decide_host_lookup_worker(
                &host,
                &worker,
                self.settings(),
                now,
            ))
        })
        .await
    }

    pub async fn host_list_active(
        &self,
        pool_id: &str,
        now: UtcTime,
    ) -> Result<Outcome<Lookup>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(host) = tx.get::<HostState>(pool_id).await? else {
                return Ok(not_found_decision("host"));
            };
            let worker = match host.order.as_ref() {
                Some(order) => tx.get::<Worker>(&order.worker_id).await?,
                None => None,
            };
            Ok(host::decide_host_list_active(
                &host,
                worker.as_ref(),
                self.settings(),
                now,
            ))
        })
        .await
    }

    pub async fn job_files_deleted(
        &self,
        job_id: &str,
        all: bool,
        now: UtcTime,
    ) -> Result<Outcome<Job>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(job) = tx.get::<Job>(job_id).await? else {
                return Ok(not_found_decision("job"));
            };
            Ok(retention::decide_job_files_deleted(
                job,
                all,
                self.settings(),
                now,
            ))
        })
        .await
    }

    pub async fn clear_frame_errors(
        &self,
        job_id: &str,
        indexes: &[u64],
        now: UtcTime,
    ) -> Result<Outcome<()>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(job) = tx.get::<Job>(job_id).await? else {
                return Ok(not_found_decision("job"));
            };
            let keys: Vec<String> = indexes.iter().map(|idx| chunk_key(job_id, *idx)).collect();
            let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            let chunks: Vec<Chunk> = tx
                .get_many::<Chunk>(&refs)
                .await?
                .into_iter()
                .flatten()
                .collect();
            Ok(retention::decide_clear_frame_errors(
                &job,
                &chunks,
                self.settings(),
                now,
            ))
        })
        .await
    }

    pub async fn clear_command_texts(
        &self,
        session_id: &str,
        command_ids: &[String],
        now: UtcTime,
    ) -> Result<Outcome<()>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(session) = tx.get::<Session>(session_id).await? else {
                return Ok(not_found_decision("session"));
            };
            let keys: Vec<String> = command_ids
                .iter()
                .map(|id| command_key(session_id, id))
                .collect();
            let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            let commands: Vec<Command> = tx
                .get_many::<Command>(&refs)
                .await?
                .into_iter()
                .flatten()
                .collect();
            Ok(retention::decide_clear_command_texts(
                &session, &commands, now,
            ))
        })
        .await
    }

    pub async fn session_files_deleted(
        &self,
        session_id: &str,
        now: UtcTime,
    ) -> Result<Outcome<Session>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(session) = tx.get::<Session>(session_id).await? else {
                return Ok(not_found_decision("session"));
            };
            Ok(retention::decide_session_files_deleted(session, now))
        })
        .await
    }

    pub async fn mark_or_delete_scene(
        &self,
        project_id: &str,
        sha256: &str,
        now: UtcTime,
    ) -> Result<Outcome<Scene>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(scene) = tx.get::<Scene>(&scene_key(project_id, sha256)).await? else {
                return Ok(not_found_decision("scene"));
            };
            Ok(match scene.state {
                brender_core::models::SceneState::Ready => {
                    scenes::decide_mark_scene(scene, self.settings(), now)
                }
                _ => scenes::decide_delete_scene(scene, now),
            })
        })
        .await
    }

    pub async fn scene_object_deleted(
        &self,
        project_id: &str,
        sha256: &str,
        upload_key: &str,
    ) -> Result<Outcome<Scene>, FirestoreError> {
        self.transact(CommitPolicy::Idempotent, |tx| async move {
            let Some(scene) = tx.get::<Scene>(&scene_key(project_id, sha256)).await? else {
                return Ok(not_found_decision("scene"));
            };
            Ok(scenes::decide_scene_object_deleted(scene, upload_key))
        })
        .await
    }
}
