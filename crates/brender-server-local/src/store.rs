use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    sync::Arc,
    time::Duration,
};

use brender_cloud::{
    cloudrun::CloudRunCompute,
    ec2::Ec2Compute,
    firestore::{
        DueCleanup as FsDueCleanup, FirestoreError, FirestoreState, Page as FsPage, PoolsView,
    },
    gcs::GcsBlobs,
    google_auth::GoogleAuth,
    ports::{CloudBlobs, CloudError, Compute},
};
use brender_core::{
    models::{
        ApiKey, BillDay, BillLine, Chunk, Command, CommandResult, Controls, Correction,
        EndEvidence, HostOrder, HostOrderSummary, HostState, ImageSlot, Job, JobFailure, JobSpec,
        KeptSlot, LedgerEntry, NanoUsd, Outcome, PeriodTotals, Phases, PinnedImage, Pool, Project,
        Refusal, Save, Scene, Session, StoredObject, TickTurn, UtcTime, WaitingReason, Worker,
    },
    scheduler::Snapshot,
    settings::{Backend, PoolSettings, Settings},
    transitions::{
        chunks::{Claim, ClaimRequest, Commit, FrameCall, FrameCommitted, FrameFailed, LeaseId},
        host::{HostPollResult, LaunchOrder, Lookup, Poll},
        sessions::{Call, Next, Submission},
        workers::{End, Launch, LaunchResult, Registration},
    },
};
use brender_protocol::{
    types::{BlobKey, Md5, ProjectId, SecretHeaders, SecretUrl, Sha256, Url},
    wire::SignedUpload,
};

use crate::{
    error::{ApiError, ServerError, ServerResult},
    localfs::{AssembledScene, LocalBlobs},
    sqlite::{DueCleanup, Page, SqliteState, ops::HostCall},
};

const GCS_READ_TIMEOUT: Duration = Duration::from_secs(30);

fn run_async<F: Future>(fut: F) -> F::Output {
    tokio::runtime::Handle::current().block_on(fut)
}

fn map_fs_err(err: FirestoreError) -> ServerError {
    match err {
        FirestoreError::Config(msg) => ServerError::Config(msg),
        FirestoreError::BadPage => ServerError::BadPage,
        FirestoreError::Unavailable(msg) => ServerError::StoreUnavailable(msg),
    }
}

fn map_fs_page<T>(page: FsPage<T>) -> Page<T> {
    Page {
        items: page.items,
        next_page: page.next_page,
    }
}

fn map_fs_due(due: FsDueCleanup) -> DueCleanup {
    match due {
        FsDueCleanup::Job(j) => DueCleanup::Job(j),
        FsDueCleanup::Session(s) => DueCleanup::Session(s),
        FsDueCleanup::Scene(sc) => DueCleanup::Scene(sc),
    }
}

fn map_cloud_err(err: CloudError) -> ServerError {
    match err {
        CloudError::Config(msg) => ServerError::Config(msg),
        CloudError::ChunkMissing(_) => ApiError::refusal(
            Refusal::SceneMissing,
            "one or more scene chunks are missing",
        )
        .into(),
        CloudError::ChunkMismatch(msg) | CloudError::InvalidInput(msg) => {
            ApiError::invalid_request(msg).into()
        }
        CloudError::ChunkTooLarge(msg) => ApiError::too_large(msg).into(),
        CloudError::Auth(msg)
        | CloudError::BlobsUnavailable(msg)
        | CloudError::BillUnavailable(msg) => ServerError::BlobsUnavailable(msg),
    }
}

fn map_host_call(claim: HostCall<'_>) -> brender_cloud::firestore::ops::HostCall<'_> {
    brender_cloud::firestore::ops::HostCall {
        pool_id: claim.pool_id,
        key_id: claim.key_id,
        key_hash: claim.key_hash,
        session_id: claim.session_id,
    }
}

#[derive(Clone)]
pub enum StateStore {
    Sqlite(SqliteState),
    Firestore(Arc<FirestoreState>),
}

impl StateStore {
    #[must_use]
    pub fn as_sqlite(&self) -> Option<&SqliteState> {
        match self {
            Self::Sqlite(s) => Some(s),
            Self::Firestore(_) => None,
        }
    }

    pub async fn ensure_deployment_async(&self, now: UtcTime) -> ServerResult<()> {
        match self {
            Self::Sqlite(s) => {
                let s = s.clone();
                tokio::task::spawn_blocking(move || s.ensure_deployment(now))
                    .await
                    .map_err(|e| ServerError::StoreUnavailable(e.to_string()))?
            }
            Self::Firestore(fs) => fs.ensure_deployment(now).await.map_err(map_fs_err),
        }
    }

    pub fn ensure_deployment(&self, now: UtcTime) -> ServerResult<()> {
        match self {
            Self::Sqlite(s) => s.ensure_deployment(now),
            Self::Firestore(fs) => run_async(fs.ensure_deployment(now)).map_err(map_fs_err),
        }
    }

    pub fn list_projects(&self) -> ServerResult<Vec<Project>> {
        match self {
            Self::Sqlite(s) => s.list_projects(),
            Self::Firestore(fs) => run_async(fs.list_projects()).map_err(map_fs_err),
        }
    }

    pub fn list_keys(&self, project_id: Option<&str>) -> ServerResult<Vec<ApiKey>> {
        match self {
            Self::Sqlite(s) => s.list_keys(project_id),
            Self::Firestore(fs) => run_async(fs.list_keys(project_id)).map_err(map_fs_err),
        }
    }

    pub fn list_jobs(
        &self,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
    ) -> ServerResult<Page<Job>> {
        match self {
            Self::Sqlite(s) => s.list_jobs(project_id, page, limit),
            Self::Firestore(fs) => run_async(fs.list_jobs(project_id, page, limit))
                .map(map_fs_page)
                .map_err(map_fs_err),
        }
    }

    pub fn list_sessions(
        &self,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
    ) -> ServerResult<Page<Session>> {
        match self {
            Self::Sqlite(s) => s.list_sessions(project_id, page, limit),
            Self::Firestore(fs) => run_async(fs.list_sessions(project_id, page, limit))
                .map(map_fs_page)
                .map_err(map_fs_err),
        }
    }

    pub fn list_commands(
        &self,
        session_id: &str,
        after_sequence: u64,
        limit: usize,
        one_try: bool,
    ) -> ServerResult<Vec<Command>> {
        match self {
            Self::Sqlite(s) => s.list_commands(session_id, after_sequence, limit, one_try),
            Self::Firestore(fs) => {
                run_async(fs.list_commands(session_id, after_sequence, limit, one_try))
                    .map_err(map_fs_err)
            }
        }
    }

    pub fn read_costs(&self, owner_id: &str) -> ServerResult<(Vec<LedgerEntry>, Vec<Correction>)> {
        match self {
            Self::Sqlite(s) => s.read_costs(owner_id),
            Self::Firestore(fs) => run_async(fs.read_costs(owner_id)).map_err(map_fs_err),
        }
    }

    pub fn list_ledger(
        &self,
        first_day: &str,
        last_day: &str,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
    ) -> ServerResult<Page<LedgerEntry>> {
        match self {
            Self::Sqlite(s) => s.list_ledger(first_day, last_day, project_id, page, limit),
            Self::Firestore(fs) => {
                run_async(fs.list_ledger(first_day, last_day, project_id, page, limit))
                    .map(map_fs_page)
                    .map_err(map_fs_err)
            }
        }
    }

    pub fn list_corrections(
        &self,
        first_day: &str,
        last_day: &str,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
    ) -> ServerResult<Page<Correction>> {
        match self {
            Self::Sqlite(s) => s.list_corrections(first_day, last_day, project_id, page, limit),
            Self::Firestore(fs) => {
                run_async(fs.list_corrections(first_day, last_day, project_id, page, limit))
                    .map(map_fs_page)
                    .map_err(map_fs_err)
            }
        }
    }

    pub fn list_bill_lines(&self, first_day: &str, last_day: &str) -> ServerResult<Vec<BillLine>> {
        match self {
            Self::Sqlite(s) => s.list_bill_lines(first_day, last_day),
            Self::Firestore(fs) => {
                run_async(fs.list_bill_lines(first_day, last_day)).map_err(map_fs_err)
            }
        }
    }

    pub fn list_due_cleanups(&self, now: UtcTime, limit: usize) -> ServerResult<Vec<DueCleanup>> {
        match self {
            Self::Sqlite(s) => s.list_due_cleanups(now, limit),
            Self::Firestore(fs) => run_async(fs.list_due_cleanups(now, limit))
                .map(|items| items.into_iter().map(map_fs_due).collect())
                .map_err(map_fs_err),
        }
    }

    pub fn read_pools_view(
        &self,
        now: UtcTime,
        project_id: Option<&str>,
    ) -> ServerResult<PoolsView> {
        match self {
            Self::Sqlite(s) => s.read_pools_view(now, project_id),
            Self::Firestore(fs) => {
                run_async(fs.read_pools_view(now, project_id)).map_err(map_fs_err)
            }
        }
    }

    pub fn scheduler_snapshot(&self, now: UtcTime) -> ServerResult<Snapshot> {
        match self {
            Self::Sqlite(s) => s.scheduler_snapshot(now),
            Self::Firestore(fs) => run_async(fs.scheduler_snapshot(now)).map_err(map_fs_err),
        }
    }

    pub fn read_controls(&self) -> ServerResult<Controls> {
        match self {
            Self::Sqlite(s) => s.read_controls(),
            Self::Firestore(fs) => run_async(fs.read_controls()).map_err(map_fs_err),
        }
    }

    pub fn read_totals(
        &self,
        day: &str,
        month: &str,
    ) -> ServerResult<(PeriodTotals, PeriodTotals)> {
        match self {
            Self::Sqlite(s) => s.read_totals(day, month),
            Self::Firestore(fs) => run_async(fs.read_totals(day, month)).map_err(map_fs_err),
        }
    }

    pub fn read_pools(&self) -> ServerResult<Vec<Pool>> {
        match self {
            Self::Sqlite(s) => s.read_pools(),
            Self::Firestore(fs) => run_async(fs.read_pools()).map_err(map_fs_err),
        }
    }

    pub fn read_host(&self, pool_id: &str) -> ServerResult<Option<HostState>> {
        match self {
            Self::Sqlite(s) => s.read_host(pool_id),
            Self::Firestore(fs) => run_async(fs.read_host(pool_id)).map_err(map_fs_err),
        }
    }

    pub fn read_project(&self, project_id: &str) -> ServerResult<Option<Project>> {
        match self {
            Self::Sqlite(s) => s.read_project(project_id),
            Self::Firestore(fs) => run_async(fs.read_project(project_id)).map_err(map_fs_err),
        }
    }

    pub fn read_key(&self, key_id: &str) -> ServerResult<Option<ApiKey>> {
        match self {
            Self::Sqlite(s) => s.read_key(key_id),
            Self::Firestore(fs) => run_async(fs.read_key(key_id)).map_err(map_fs_err),
        }
    }

    pub fn read_scene(&self, project_id: &str, sha256: &str) -> ServerResult<Option<Scene>> {
        match self {
            Self::Sqlite(s) => s.read_scene(project_id, sha256),
            Self::Firestore(fs) => run_async(fs.read_scene(project_id, sha256)).map_err(map_fs_err),
        }
    }

    pub fn read_job(&self, job_id: &str) -> ServerResult<Option<Job>> {
        match self {
            Self::Sqlite(s) => s.read_job(job_id),
            Self::Firestore(fs) => run_async(fs.read_job(job_id)).map_err(map_fs_err),
        }
    }

    pub fn read_job_spec(&self, job_id: &str) -> ServerResult<Option<JobSpec>> {
        match self {
            Self::Sqlite(s) => s.read_job_spec(job_id),
            Self::Firestore(fs) => run_async(fs.read_job_spec(job_id)).map_err(map_fs_err),
        }
    }

    pub fn read_chunks(&self, job_id: &str, indexes: &[u64]) -> ServerResult<Vec<Chunk>> {
        match self {
            Self::Sqlite(s) => s.read_chunks(job_id, indexes),
            Self::Firestore(fs) => run_async(fs.read_chunks(job_id, indexes)).map_err(map_fs_err),
        }
    }

    pub fn read_session(&self, session_id: &str) -> ServerResult<Option<Session>> {
        match self {
            Self::Sqlite(s) => s.read_session(session_id),
            Self::Firestore(fs) => run_async(fs.read_session(session_id)).map_err(map_fs_err),
        }
    }

    pub fn read_command(
        &self,
        session_id: &str,
        command_id: &str,
    ) -> ServerResult<Option<Command>> {
        match self {
            Self::Sqlite(s) => s.read_command(session_id, command_id),
            Self::Firestore(fs) => {
                run_async(fs.read_command(session_id, command_id)).map_err(map_fs_err)
            }
        }
    }

    pub fn read_worker(&self, worker_id: &str) -> ServerResult<Option<Worker>> {
        match self {
            Self::Sqlite(s) => s.read_worker(worker_id),
            Self::Firestore(fs) => run_async(fs.read_worker(worker_id)).map_err(map_fs_err),
        }
    }

    pub fn create_project(&self, project: Project) -> ServerResult<Outcome<Project>> {
        match self {
            Self::Sqlite(s) => s.create_project(project),
            Self::Firestore(fs) => run_async(fs.create_project(project)).map_err(map_fs_err),
        }
    }

    pub fn set_pool_order(
        &self,
        project_id: &str,
        order: Vec<String>,
    ) -> ServerResult<Outcome<Project>> {
        match self {
            Self::Sqlite(s) => s.set_pool_order(project_id, order),
            Self::Firestore(fs) => {
                run_async(fs.set_pool_order(project_id, order)).map_err(map_fs_err)
            }
        }
    }

    pub fn create_key(&self, key: ApiKey) -> ServerResult<Outcome<ApiKey>> {
        match self {
            Self::Sqlite(s) => s.create_key(key),
            Self::Firestore(fs) => run_async(fs.create_key(key)).map_err(map_fs_err),
        }
    }

    pub fn revoke_key(&self, key_id: &str, now: UtcTime) -> ServerResult<Outcome<ApiKey>> {
        match self {
            Self::Sqlite(s) => s.revoke_key(key_id, now),
            Self::Firestore(fs) => run_async(fs.revoke_key(key_id, now)).map_err(map_fs_err),
        }
    }

    pub fn set_limits(&self, daily: NanoUsd, monthly: NanoUsd) -> ServerResult<Outcome<Controls>> {
        match self {
            Self::Sqlite(s) => s.set_limits(daily, monthly),
            Self::Firestore(fs) => run_async(fs.set_limits(daily, monthly)).map_err(map_fs_err),
        }
    }

    pub fn set_paused(&self, paused: bool, stop_workers: bool) -> ServerResult<Outcome<Controls>> {
        match self {
            Self::Sqlite(s) => s.set_paused(paused, stop_workers),
            Self::Firestore(fs) => {
                run_async(fs.set_paused(paused, stop_workers)).map_err(map_fs_err)
            }
        }
    }

    pub fn hold_image_slot(
        &self,
        pool_id: &str,
        deploy_id: &str,
        image: PinnedImage,
        now: UtcTime,
    ) -> ServerResult<Outcome<ImageSlot>> {
        match self {
            Self::Sqlite(s) => s.hold_image_slot(pool_id, deploy_id, image, now),
            Self::Firestore(fs) => {
                run_async(fs.hold_image_slot(pool_id, deploy_id, image, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn image_is_in_slot(
        &self,
        pool_id: &str,
        deploy_id: &str,
        image: &PinnedImage,
        now: UtcTime,
    ) -> ServerResult<Outcome<ImageSlot>> {
        match self {
            Self::Sqlite(s) => s.image_is_in_slot(pool_id, deploy_id, image, now),
            Self::Firestore(fs) => {
                run_async(fs.image_is_in_slot(pool_id, deploy_id, image, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn make_image_default(
        &self,
        pool_id: &str,
        deploy_id: &str,
        slot: u8,
    ) -> ServerResult<Outcome<Pool>> {
        match self {
            Self::Sqlite(s) => s.make_image_default(pool_id, deploy_id, slot),
            Self::Firestore(fs) => {
                run_async(fs.make_image_default(pool_id, deploy_id, slot)).map_err(map_fs_err)
            }
        }
    }

    pub fn release_image_slot(
        &self,
        pool_id: &str,
        deploy_id: &str,
    ) -> ServerResult<Outcome<Pool>> {
        match self {
            Self::Sqlite(s) => s.release_image_slot(pool_id, deploy_id),
            Self::Firestore(fs) => {
                run_async(fs.release_image_slot(pool_id, deploy_id)).map_err(map_fs_err)
            }
        }
    }

    pub fn go_back_image(&self, pool_id: &str, from_digest: &str) -> ServerResult<Outcome<Pool>> {
        match self {
            Self::Sqlite(s) => s.go_back_image(pool_id, from_digest),
            Self::Firestore(fs) => {
                run_async(fs.go_back_image(pool_id, from_digest)).map_err(map_fs_err)
            }
        }
    }

    pub fn set_pool_ec2_vcpus(
        &self,
        tick_id: &str,
        pool_id: &str,
        shutting_down: u64,
        extra_active: u64,
        now: UtcTime,
    ) -> ServerResult<Outcome<Pool>> {
        match self {
            Self::Sqlite(s) => {
                s.set_pool_ec2_vcpus(tick_id, pool_id, shutting_down, extra_active, now)
            }
            Self::Firestore(fs) => {
                run_async(fs.set_pool_ec2_vcpus(tick_id, pool_id, shutting_down, extra_active, now))
                    .map_err(map_fs_err)
            }
        }
    }

    pub fn start_scene_upload(&self, scene: Scene, now: UtcTime) -> ServerResult<Outcome<Scene>> {
        match self {
            Self::Sqlite(s) => s.start_scene_upload(scene, now),
            Self::Firestore(fs) => run_async(fs.start_scene_upload(scene, now)).map_err(map_fs_err),
        }
    }

    pub fn confirm_scene(
        &self,
        project_id: &str,
        sha256: &str,
        stored: StoredObject,
        now: UtcTime,
    ) -> ServerResult<Outcome<Scene>> {
        match self {
            Self::Sqlite(s) => s.confirm_scene(project_id, sha256, stored, now),
            Self::Firestore(fs) => {
                run_async(fs.confirm_scene(project_id, sha256, stored, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn create_job(&self, spec: JobSpec, require_free: bool) -> ServerResult<Outcome<Job>> {
        match self {
            Self::Sqlite(s) => s.create_job(spec, require_free),
            Self::Firestore(fs) => run_async(fs.create_job(spec, require_free)).map_err(map_fs_err),
        }
    }

    pub fn add_chunks(&self, job_id: &str, chunks: &[Chunk]) -> ServerResult<Outcome<()>> {
        match self {
            Self::Sqlite(s) => s.add_chunks(job_id, chunks),
            Self::Firestore(fs) => run_async(fs.add_chunks(job_id, chunks)).map_err(map_fs_err),
        }
    }

    pub fn queue_job(&self, job_id: &str) -> ServerResult<Outcome<Job>> {
        match self {
            Self::Sqlite(s) => s.queue_job(job_id),
            Self::Firestore(fs) => run_async(fs.queue_job(job_id)).map_err(map_fs_err),
        }
    }

    pub fn cancel_job(&self, job_id: &str) -> ServerResult<Outcome<Job>> {
        match self {
            Self::Sqlite(s) => s.cancel_job(job_id),
            Self::Firestore(fs) => run_async(fs.cancel_job(job_id)).map_err(map_fs_err),
        }
    }

    pub fn fail_job(
        &self,
        tick_id: &str,
        job_id: &str,
        failure: JobFailure,
        now: UtcTime,
    ) -> ServerResult<Outcome<Job>> {
        match self {
            Self::Sqlite(s) => s.fail_job(tick_id, job_id, failure, now),
            Self::Firestore(fs) => {
                run_async(fs.fail_job(tick_id, job_id, failure, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn set_job_waiting(
        &self,
        job_id: &str,
        reason: Option<WaitingReason>,
    ) -> ServerResult<Outcome<Job>> {
        match self {
            Self::Sqlite(s) => s.set_job_waiting(job_id, reason),
            Self::Firestore(fs) => {
                run_async(fs.set_job_waiting(job_id, reason)).map_err(map_fs_err)
            }
        }
    }

    pub fn finish_job(
        &self,
        job_id: &str,
        manifest: StoredObject,
        now: UtcTime,
    ) -> ServerResult<Outcome<Job>> {
        match self {
            Self::Sqlite(s) => s.finish_job(job_id, manifest, now),
            Self::Firestore(fs) => {
                run_async(fs.finish_job(job_id, manifest, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn create_session(
        &self,
        session: Session,
        require_free: bool,
    ) -> ServerResult<Outcome<Session>> {
        match self {
            Self::Sqlite(s) => s.create_session(session, require_free),
            Self::Firestore(fs) => {
                run_async(fs.create_session(session, require_free)).map_err(map_fs_err)
            }
        }
    }

    pub fn stop_session(&self, session_id: &str, now: UtcTime) -> ServerResult<Outcome<Session>> {
        match self {
            Self::Sqlite(s) => s.stop_session(session_id, now),
            Self::Firestore(fs) => run_async(fs.stop_session(session_id, now)).map_err(map_fs_err),
        }
    }

    pub fn refuse_session(
        &self,
        session_id: &str,
        minutes: u64,
        message: String,
        now: UtcTime,
    ) -> ServerResult<Outcome<Session>> {
        match self {
            Self::Sqlite(s) => s.refuse_session(session_id, minutes, message, now),
            Self::Firestore(fs) => {
                run_async(fs.refuse_session(session_id, minutes, message, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn submit_command(
        &self,
        session_id: &str,
        submission: Submission,
        now: UtcTime,
    ) -> ServerResult<Outcome<Command>> {
        match self {
            Self::Sqlite(s) => s.submit_command(session_id, submission, now),
            Self::Firestore(fs) => {
                run_async(fs.submit_command(session_id, submission, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn session_ready(
        &self,
        session_id: &str,
        call: Call<'_>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Session>> {
        match self {
            Self::Sqlite(s) => s.session_ready(session_id, call, now),
            Self::Firestore(fs) => {
                run_async(fs.session_ready(session_id, call, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn next_command(
        &self,
        session_id: &str,
        call: Call<'_>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Next>> {
        match self {
            Self::Sqlite(s) => s.next_command(session_id, call, now),
            Self::Firestore(fs) => {
                run_async(fs.next_command(session_id, call, now)).map_err(map_fs_err)
            }
        }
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
        match self {
            Self::Sqlite(s) => {
                s.finish_command(session_id, command_id, call, succeeded, result, now)
            }
            Self::Firestore(fs) => {
                run_async(fs.finish_command(session_id, command_id, call, succeeded, result, now))
                    .map_err(map_fs_err)
            }
        }
    }

    pub fn interrupt_command(
        &self,
        session_id: &str,
        call: Call<'_>,
        command_id: Option<&str>,
        result: CommandResult,
        now: UtcTime,
    ) -> ServerResult<Outcome<Session>> {
        match self {
            Self::Sqlite(s) => s.interrupt_command(session_id, call, command_id, result, now),
            Self::Firestore(fs) => {
                run_async(fs.interrupt_command(session_id, call, command_id, result, now))
                    .map_err(map_fs_err)
            }
        }
    }

    pub fn commit_save(
        &self,
        session_id: &str,
        call: Call<'_>,
        save: Save,
        stored: Option<StoredObject>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Session>> {
        match self {
            Self::Sqlite(s) => s.commit_save(session_id, call, save, stored, now),
            Self::Firestore(fs) => {
                run_async(fs.commit_save(session_id, call, save, stored, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn begin_tick(&self, tick_id: &str, now: UtcTime) -> ServerResult<Outcome<TickTurn>> {
        match self {
            Self::Sqlite(s) => s.begin_tick(tick_id, now),
            Self::Firestore(fs) => run_async(fs.begin_tick(tick_id, now)).map_err(map_fs_err),
        }
    }

    pub fn end_tick(
        &self,
        tick_id: &str,
        round: u64,
        may_run_again: bool,
        now: UtcTime,
    ) -> ServerResult<Outcome<TickTurn>> {
        match self {
            Self::Sqlite(s) => s.end_tick(tick_id, round, may_run_again, now),
            Self::Firestore(fs) => {
                run_async(fs.end_tick(tick_id, round, may_run_again, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn reserve_worker(
        &self,
        launch: Launch<'_>,
        shutting_down_overlap: &BTreeMap<String, u64>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        match self {
            Self::Sqlite(s) => s.reserve_worker(launch, shutting_down_overlap, now),
            Self::Firestore(fs) => {
                run_async(fs.reserve_worker(launch, shutting_down_overlap, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn read_ledger_entry(&self, worker_id: &str) -> ServerResult<Option<LedgerEntry>> {
        match self {
            Self::Sqlite(s) => s.get_record(worker_id),
            Self::Firestore(fs) => run_async(fs.get_record(worker_id)).map_err(map_fs_err),
        }
    }

    pub fn record_launch(
        &self,
        worker_id: &str,
        result: LaunchResult,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        match self {
            Self::Sqlite(s) => s.record_launch(worker_id, result, now),
            Self::Firestore(fs) => {
                run_async(fs.record_launch(worker_id, result, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn register_worker(
        &self,
        worker_id: &str,
        reg: Registration<'_>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        match self {
            Self::Sqlite(s) => s.register_worker(worker_id, reg, now),
            Self::Firestore(fs) => {
                run_async(fs.register_worker(worker_id, reg, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn heartbeat(
        &self,
        worker_id: &str,
        phases: &Phases,
        lease: Option<(LeaseId, Option<brender_core::models::FrameNumber>)>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        match self {
            Self::Sqlite(s) => s.heartbeat(worker_id, phases, lease, now),
            Self::Firestore(fs) => {
                run_async(fs.heartbeat(worker_id, phases, lease, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn claim_chunk(
        &self,
        worker_id: &str,
        request: ClaimRequest<'_>,
    ) -> ServerResult<Outcome<Claim>> {
        match self {
            Self::Sqlite(s) => s.claim_chunk(worker_id, request),
            Self::Firestore(fs) => {
                run_async(fs.claim_chunk(worker_id, request)).map_err(map_fs_err)
            }
        }
    }

    pub fn commit_frame(
        &self,
        job_id: &str,
        call: FrameCall<'_>,
        commit: Commit,
    ) -> ServerResult<Outcome<FrameCommitted>> {
        match self {
            Self::Sqlite(s) => s.commit_frame(job_id, call, commit),
            Self::Firestore(fs) => {
                run_async(fs.commit_frame(job_id, call, commit)).map_err(map_fs_err)
            }
        }
    }

    pub fn report_frame_failure(
        &self,
        job_id: &str,
        call: FrameCall<'_>,
        attempt_id: String,
        error: &str,
    ) -> ServerResult<Outcome<FrameFailed>> {
        match self {
            Self::Sqlite(s) => s.report_frame_failure(job_id, call, attempt_id, error),
            Self::Firestore(fs) => {
                run_async(fs.report_frame_failure(job_id, call, attempt_id, error))
                    .map_err(map_fs_err)
            }
        }
    }

    pub fn expire_lease(
        &self,
        job_id: &str,
        lease: LeaseId,
        now: UtcTime,
    ) -> ServerResult<Outcome<Chunk>> {
        match self {
            Self::Sqlite(s) => s.expire_lease(job_id, lease, now),
            Self::Firestore(fs) => {
                run_async(fs.expire_lease(job_id, lease, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn end_worker(
        &self,
        worker_id: &str,
        end: &End,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        match self {
            Self::Sqlite(s) => s.end_worker(worker_id, end, now),
            Self::Firestore(fs) => {
                run_async(fs.end_worker(worker_id, end, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn mark_worker_lost(
        &self,
        worker_id: &str,
        machine_ended: bool,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        match self {
            Self::Sqlite(s) => s.mark_worker_lost(worker_id, machine_ended, now),
            Self::Firestore(fs) => {
                run_async(fs.mark_worker_lost(worker_id, machine_ended, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn abandon_worker(
        &self,
        worker_id: &str,
        evidence: &EndEvidence,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        match self {
            Self::Sqlite(s) => s.abandon_worker(worker_id, evidence, now),
            Self::Firestore(fs) => {
                run_async(fs.abandon_worker(worker_id, evidence, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn note_look(
        &self,
        worker_id: &str,
        evidence: &EndEvidence,
        now: UtcTime,
    ) -> ServerResult<Outcome<Worker>> {
        match self {
            Self::Sqlite(s) => s.note_look(worker_id, evidence, now),
            Self::Firestore(fs) => {
                run_async(fs.note_look(worker_id, evidence, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn settle_worker(
        &self,
        worker_id: &str,
        evidence: &EndEvidence,
        now: UtcTime,
    ) -> ServerResult<Outcome<LedgerEntry>> {
        match self {
            Self::Sqlite(s) => s.settle_worker(worker_id, evidence, now),
            Self::Firestore(fs) => {
                run_async(fs.settle_worker(worker_id, evidence, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn expect_correction(
        &self,
        worker_id: &str,
        execution_id: &str,
        now: UtcTime,
    ) -> ServerResult<Outcome<Pool>> {
        match self {
            Self::Sqlite(s) => s.expect_correction(worker_id, execution_id, now),
            Self::Firestore(fs) => {
                run_async(fs.expect_correction(worker_id, execution_id, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn correct_settlement(
        &self,
        worker_id: &str,
        evidence: &EndEvidence,
        now: UtcTime,
    ) -> ServerResult<Outcome<Option<Correction>>> {
        match self {
            Self::Sqlite(s) => s.correct_settlement(worker_id, evidence, now),
            Self::Firestore(fs) => {
                run_async(fs.correct_settlement(worker_id, evidence, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn replace_bill_day(
        &self,
        day: String,
        lines: Vec<BillLine>,
    ) -> ServerResult<Outcome<BillDay>> {
        match self {
            Self::Sqlite(s) => s.replace_bill_day(day, lines),
            Self::Firestore(fs) => run_async(fs.replace_bill_day(day, lines)).map_err(map_fs_err),
        }
    }

    pub fn ask_to_yield(&self, kept: KeptSlot) -> ServerResult<Outcome<Pool>> {
        match self {
            Self::Sqlite(s) => s.ask_to_yield(kept),
            Self::Firestore(fs) => run_async(fs.ask_to_yield(kept)).map_err(map_fs_err),
        }
    }

    pub fn drop_kept_slot(&self, pool_id: &str, worker_id: &str) -> ServerResult<Outcome<Pool>> {
        match self {
            Self::Sqlite(s) => s.drop_kept_slot(pool_id, worker_id),
            Self::Firestore(fs) => {
                run_async(fs.drop_kept_slot(pool_id, worker_id)).map_err(map_fs_err)
            }
        }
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
        match self {
            Self::Sqlite(s) => s.host_poll(pool_id, key_id, key_hash, session_id, poll, now),
            Self::Firestore(fs) => {
                run_async(fs.host_poll(pool_id, key_id, key_hash, session_id, poll, now))
                    .map_err(map_fs_err)
            }
        }
    }

    pub fn host_take(
        &self,
        claim: HostCall<'_>,
        execution_id: &str,
        reported: Option<(&str, u64)>,
        now: UtcTime,
    ) -> ServerResult<Outcome<Option<HostOrder>>> {
        match self {
            Self::Sqlite(s) => s.host_take(claim, execution_id, reported, now),
            Self::Firestore(fs) => {
                run_async(fs.host_take(map_host_call(claim), execution_id, reported, now))
                    .map_err(map_fs_err)
            }
        }
    }

    pub fn host_ended(
        &self,
        claim: HostCall<'_>,
        execution_id: &str,
        started_at: Option<UtcTime>,
        ended_at: UtcTime,
        now: UtcTime,
    ) -> ServerResult<Outcome<HostOrderSummary>> {
        match self {
            Self::Sqlite(s) => s.host_ended(claim, execution_id, started_at, ended_at, now),
            Self::Firestore(fs) => run_async(fs.host_ended(
                map_host_call(claim),
                execution_id,
                started_at,
                ended_at,
                now,
            ))
            .map_err(map_fs_err),
        }
    }

    pub fn host_disconnect(
        &self,
        pool_id: &str,
        key_id: &str,
        key_hash: &str,
        session_id: &str,
        now: UtcTime,
    ) -> ServerResult<Outcome<HostState>> {
        match self {
            Self::Sqlite(s) => s.host_disconnect(pool_id, key_id, key_hash, session_id, now),
            Self::Firestore(fs) => {
                run_async(fs.host_disconnect(pool_id, key_id, key_hash, session_id, now))
                    .map_err(map_fs_err)
            }
        }
    }

    pub fn host_launch(
        &self,
        pool_id: &str,
        request: LaunchOrder,
        execution_id: String,
        now: UtcTime,
    ) -> ServerResult<Outcome<String>> {
        match self {
            Self::Sqlite(s) => s.host_launch(pool_id, request, execution_id, now),
            Self::Firestore(fs) => {
                run_async(fs.host_launch(pool_id, request, execution_id, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn host_cancel(
        &self,
        pool_id: &str,
        execution_id: &str,
        now: UtcTime,
    ) -> ServerResult<Outcome<()>> {
        match self {
            Self::Sqlite(s) => s.host_cancel(pool_id, execution_id, now),
            Self::Firestore(fs) => {
                run_async(fs.host_cancel(pool_id, execution_id, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn host_lookup_worker(
        &self,
        pool_id: &str,
        worker_id: &str,
        now: UtcTime,
    ) -> ServerResult<Outcome<Lookup>> {
        match self {
            Self::Sqlite(s) => s.host_lookup_worker(pool_id, worker_id, now),
            Self::Firestore(fs) => {
                run_async(fs.host_lookup_worker(pool_id, worker_id, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn host_list_active(&self, pool_id: &str, now: UtcTime) -> ServerResult<Outcome<Lookup>> {
        match self {
            Self::Sqlite(s) => s.host_list_active(pool_id, now),
            Self::Firestore(fs) => run_async(fs.host_list_active(pool_id, now)).map_err(map_fs_err),
        }
    }

    pub fn job_files_deleted(
        &self,
        job_id: &str,
        all: bool,
        now: UtcTime,
    ) -> ServerResult<Outcome<Job>> {
        match self {
            Self::Sqlite(s) => s.job_files_deleted(job_id, all, now),
            Self::Firestore(fs) => {
                run_async(fs.job_files_deleted(job_id, all, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn clear_frame_errors(
        &self,
        job_id: &str,
        indexes: &[u64],
        now: UtcTime,
    ) -> ServerResult<Outcome<()>> {
        match self {
            Self::Sqlite(s) => s.clear_frame_errors(job_id, indexes, now),
            Self::Firestore(fs) => {
                run_async(fs.clear_frame_errors(job_id, indexes, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn clear_command_texts(
        &self,
        session_id: &str,
        command_ids: &[String],
        now: UtcTime,
    ) -> ServerResult<Outcome<()>> {
        match self {
            Self::Sqlite(s) => s.clear_command_texts(session_id, command_ids, now),
            Self::Firestore(fs) => {
                run_async(fs.clear_command_texts(session_id, command_ids, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn session_files_deleted(
        &self,
        session_id: &str,
        now: UtcTime,
    ) -> ServerResult<Outcome<Session>> {
        match self {
            Self::Sqlite(s) => s.session_files_deleted(session_id, now),
            Self::Firestore(fs) => {
                run_async(fs.session_files_deleted(session_id, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn mark_or_delete_scene(
        &self,
        project_id: &str,
        sha256: &str,
        now: UtcTime,
    ) -> ServerResult<Outcome<Scene>> {
        match self {
            Self::Sqlite(s) => s.mark_or_delete_scene(project_id, sha256, now),
            Self::Firestore(fs) => {
                run_async(fs.mark_or_delete_scene(project_id, sha256, now)).map_err(map_fs_err)
            }
        }
    }

    pub fn scene_object_deleted(
        &self,
        project_id: &str,
        sha256: &str,
        upload_key: &str,
    ) -> ServerResult<Outcome<Scene>> {
        match self {
            Self::Sqlite(s) => s.scene_object_deleted(project_id, sha256, upload_key),
            Self::Firestore(fs) => {
                run_async(fs.scene_object_deleted(project_id, sha256, upload_key))
                    .map_err(map_fs_err)
            }
        }
    }
}

#[derive(Clone)]
pub enum BlobStore {
    Local(LocalBlobs),
    Gcs(Arc<GcsBlobs>),
}

impl BlobStore {
    #[must_use]
    pub fn is_gcs(&self) -> bool {
        matches!(self, Self::Gcs(_))
    }

    #[must_use]
    pub fn as_local(&self) -> Option<&LocalBlobs> {
        match self {
            Self::Local(local) => Some(local),
            Self::Gcs(_) => None,
        }
    }

    pub fn sign_put(
        &self,
        key: &str,
        size: u64,
        md5: &str,
        valid_seconds: u64,
        now: UtcTime,
    ) -> ServerResult<SignedUpload> {
        match self {
            Self::Local(local) => local.sign_put(key, size, md5, valid_seconds, now),
            Self::Gcs(gcs) => {
                let blob_key = BlobKey::try_from(key)
                    .map_err(|_| ServerError::Config("invalid blob key".into()))?;
                let md5_val =
                    Md5::try_from(md5).map_err(|_| ServerError::Config("invalid md5".into()))?;
                let signed = run_async(gcs.sign_put(&blob_key, size, &md5_val, valid_seconds))
                    .map_err(map_cloud_err)?;
                let url = Url::try_from(signed.url().to_owned())
                    .map_err(|e| ServerError::BlobsUnavailable(e.into()))?;
                Ok(SignedUpload {
                    url: SecretUrl::new(url),
                    headers: SecretHeaders::new(signed.headers().clone()),
                })
            }
        }
    }

    pub fn sign_get(
        &self,
        stored: &StoredObject,
        valid_seconds: u64,
        now: UtcTime,
    ) -> ServerResult<String> {
        match self {
            Self::Local(local) => local.sign_get(stored, valid_seconds, now),
            Self::Gcs(gcs) => run_async(gcs.sign_get(stored, valid_seconds))
                .map(|url| url.expose().clone())
                .map_err(map_cloud_err),
        }
    }

    pub fn stat(&self, key: &str) -> ServerResult<Option<StoredObject>> {
        match self {
            Self::Local(local) => local.stat(key),
            Self::Gcs(gcs) => {
                let blob_key = BlobKey::try_from(key)
                    .map_err(|_| ServerError::Config("invalid blob key".into()))?;
                run_async(gcs.stat(&blob_key)).map_err(map_cloud_err)
            }
        }
    }

    pub fn read(&self, stored: &StoredObject) -> ServerResult<Vec<u8>> {
        match self {
            Self::Local(local) => local.read(stored),
            Self::Gcs(gcs) => run_async(gcs.read(stored, GCS_READ_TIMEOUT)).map_err(map_cloud_err),
        }
    }

    pub fn write(&self, key: &str, bytes: &[u8]) -> ServerResult<StoredObject> {
        match self {
            Self::Local(local) => local.write(key, bytes),
            Self::Gcs(gcs) => {
                let blob_key = BlobKey::try_from(key)
                    .map_err(|_| ServerError::Config("invalid blob key".into()))?;
                run_async(gcs.write(&blob_key, bytes)).map_err(map_cloud_err)
            }
        }
    }

    pub fn list_keys(&self, prefix: &str) -> ServerResult<Vec<String>> {
        match self {
            Self::Local(local) => local.list_keys(prefix),
            Self::Gcs(gcs) => run_async(gcs.list_keys(prefix))
                .map(|keys| keys.into_iter().map(|k| k.to_string()).collect())
                .map_err(map_cloud_err),
        }
    }

    pub fn delete(&self, key: &str) -> ServerResult<()> {
        match self {
            Self::Local(local) => local.delete(key),
            Self::Gcs(gcs) => {
                let blob_key = BlobKey::try_from(key)
                    .map_err(|_| ServerError::Config("invalid blob key".into()))?;
                run_async(gcs.delete(&blob_key)).map_err(map_cloud_err)
            }
        }
    }

    pub fn has_chunk(&self, project_id: &str, chunk_sha256: &str) -> ServerResult<bool> {
        match self {
            Self::Local(local) => local.has_chunk(project_id, chunk_sha256),
            Self::Gcs(gcs) => {
                let pid = ProjectId::try_from(project_id)
                    .map_err(|_| ApiError::invalid_request("invalid project_id"))?;
                let sha = Sha256::try_from(chunk_sha256)
                    .map_err(|_| ApiError::invalid_request("invalid chunk sha256"))?;
                run_async(gcs.has_chunk(&pid, &sha)).map_err(map_cloud_err)
            }
        }
    }

    pub fn write_chunk(
        &self,
        project_id: &str,
        chunk_sha256: &str,
        bytes: &[u8],
    ) -> ServerResult<()> {
        match self {
            Self::Local(local) => local.write_chunk(project_id, chunk_sha256, bytes),
            Self::Gcs(gcs) => {
                let pid = ProjectId::try_from(project_id)
                    .map_err(|_| ApiError::invalid_request("invalid project_id"))?;
                let sha = Sha256::try_from(chunk_sha256)
                    .map_err(|_| ApiError::invalid_request("invalid chunk sha256"))?;
                run_async(gcs.write_chunk(&pid, &sha, bytes, false)).map_err(map_cloud_err)
            }
        }
    }

    pub fn assemble_local_chunks(
        &self,
        project_id: &str,
        chunks: &[String],
        expected_sha256: &str,
        expected_size: u64,
    ) -> ServerResult<AssembledScene> {
        match self {
            Self::Local(local) => {
                local.assemble_chunks(project_id, chunks, expected_sha256, expected_size)
            }
            Self::Gcs(_) => Err(ServerError::BlobsUnavailable(
                "local assembly unavailable in GCS mode".into(),
            )),
        }
    }

    pub fn publish_local_assembled(
        &self,
        assembled: AssembledScene,
        key: &str,
    ) -> ServerResult<StoredObject> {
        match self {
            Self::Local(local) => local.publish_assembled(assembled, key),
            Self::Gcs(_) => Err(ServerError::BlobsUnavailable(
                "local publish unavailable in GCS mode".into(),
            )),
        }
    }

    pub async fn has_chunk_async(
        &self,
        project_id: &str,
        chunk_sha256: &str,
    ) -> ServerResult<bool> {
        let Self::Gcs(gcs) = self else {
            return Err(ServerError::BlobsUnavailable(
                "async chunk lookup unavailable in local mode".into(),
            ));
        };
        let pid = ProjectId::try_from(project_id)
            .map_err(|_| ApiError::invalid_request("invalid project_id"))?;
        let sha = Sha256::try_from(chunk_sha256)
            .map_err(|_| ApiError::invalid_request("invalid chunk sha256"))?;
        gcs.has_chunk(&pid, &sha).await.map_err(map_cloud_err)
    }

    pub async fn write_chunk_async(
        &self,
        project_id: &str,
        chunk_sha256: &str,
        bytes: &[u8],
    ) -> ServerResult<()> {
        let Self::Gcs(gcs) = self else {
            return Err(ServerError::BlobsUnavailable(
                "async chunk write unavailable in local mode".into(),
            ));
        };
        let pid = ProjectId::try_from(project_id)
            .map_err(|_| ApiError::invalid_request("invalid project_id"))?;
        let sha = Sha256::try_from(chunk_sha256)
            .map_err(|_| ApiError::invalid_request("invalid chunk sha256"))?;
        gcs.write_chunk(&pid, &sha, bytes, false)
            .await
            .map_err(map_cloud_err)
    }

    pub async fn assemble_gcs_chunks_async(
        &self,
        project_id: &str,
        chunks: &[String],
        expected_sha256: &str,
        expected_size: u64,
        target_key: &str,
    ) -> ServerResult<StoredObject> {
        let Self::Gcs(gcs) = self else {
            return Err(ServerError::BlobsUnavailable(
                "GCS assembly unavailable in local mode".into(),
            ));
        };
        let pid = ProjectId::try_from(project_id)
            .map_err(|_| ApiError::invalid_request("invalid project_id"))?;
        let sha = Sha256::try_from(expected_sha256)
            .map_err(|_| ApiError::invalid_request("invalid scene sha256"))?;
        let chunk_shas: Vec<Sha256> = chunks
            .iter()
            .map(|c| Sha256::try_from(c.as_str()))
            .collect::<Result<_, _>>()
            .map_err(|_| ApiError::invalid_request("invalid chunk sha256"))?;
        let key = BlobKey::try_from(target_key)
            .map_err(|_| ServerError::Config("invalid blob key".into()))?;
        gcs.assemble_chunks(&pid, &chunk_shas, &sha, expected_size, &key)
            .await
            .map_err(map_cloud_err)
    }

    pub async fn delete_gcs_async(&self, key: &str) -> ServerResult<()> {
        let Self::Gcs(gcs) = self else {
            return Err(ServerError::BlobsUnavailable(
                "async GCS delete unavailable in local mode".into(),
            ));
        };
        let blob_key =
            BlobKey::try_from(key).map_err(|_| ServerError::Config("invalid blob key".into()))?;
        gcs.delete(&blob_key).await.map_err(map_cloud_err)
    }

    pub fn prune_expired_chunks(&self, max_age: Duration) -> ServerResult<usize> {
        match self {
            Self::Local(local) => local.prune_expired_chunks(max_age),
            Self::Gcs(gcs) => run_async(gcs.prune_expired_chunks(max_age)).map_err(map_cloud_err),
        }
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ComputeKey {
    CloudRun(String),
    Ec2(String),
}

impl ComputeKey {
    #[must_use]
    pub fn for_pool(pool: &PoolSettings) -> Option<Self> {
        match pool.backend {
            Backend::CloudRun => Some(Self::CloudRun(pool.region.clone())),
            Backend::Ec2 => Some(Self::Ec2(pool.region.clone())),
            _ => None,
        }
    }

    #[must_use]
    pub fn region(&self) -> &str {
        match self {
            Self::CloudRun(r) | Self::Ec2(r) => r,
        }
    }
}

#[derive(Clone, Default)]
pub struct ComputeRegistry {
    backends: BTreeMap<ComputeKey, Arc<dyn Compute>>,
}

impl ComputeRegistry {
    pub fn from_settings(settings: &Settings, auth: Option<&GoogleAuth>) -> ServerResult<Self> {
        let mut reg = Self::default();
        let mut cloudrun_regions = BTreeSet::new();
        let mut ec2_regions = BTreeSet::new();
        for pool in &settings.pools {
            match pool.backend {
                Backend::CloudRun => {
                    cloudrun_regions.insert(pool.region.clone());
                }
                Backend::Ec2 => {
                    ec2_regions.insert(pool.region.clone());
                }
                _ => {}
            }
        }
        for region in cloudrun_regions {
            let google = auth.ok_or_else(|| {
                ServerError::Config("Google auth is required for Cloud Run pools".into())
            })?;
            let mut region_settings = settings.clone();
            region_settings
                .pools
                .retain(|p| p.backend == Backend::CloudRun && p.region == region);
            let adapter = CloudRunCompute::new(&region_settings, google.clone())
                .map_err(|e| ServerError::Config(e.to_string()))?;
            reg.insert(ComputeKey::CloudRun(region), Arc::new(adapter));
        }
        for region in ec2_regions {
            let adapter = Ec2Compute::new(settings, &region)
                .map_err(|e| ServerError::Config(e.to_string()))?;
            reg.insert(ComputeKey::Ec2(region), Arc::new(adapter));
        }
        Ok(reg)
    }

    pub fn insert(&mut self, key: ComputeKey, compute: Arc<dyn Compute>) {
        self.backends.insert(key, compute);
    }

    #[must_use]
    pub fn get(&self, key: &ComputeKey) -> Option<&Arc<dyn Compute>> {
        self.backends.get(key)
    }

    #[must_use]
    pub fn for_pool(&self, pool: &PoolSettings) -> Option<&Arc<dyn Compute>> {
        let key = ComputeKey::for_pool(pool)?;
        self.backends.get(&key)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&ComputeKey, &Arc<dyn Compute>)> {
        self.backends.iter()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.backends.is_empty()
    }
}
