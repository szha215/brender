use super::{pools, scenes, tick};
use crate::{
    models::{
        Checked, Chunk, ChunkState, Decision, FailureReason, Frame, FrameState, Job, JobFailure,
        JobSpec, JobState, JobTiming, Pool, Record, Refusal, Scene, StoredObject, TickTurn,
        UtcTime, WaitingReason, count, days, done, refused, repeated, write,
    },
    settings::Settings,
};
pub fn choose_chunk_frames(frames: usize, max_workers: usize, default: usize) -> Checked<usize> {
    if default == 0 {
        return Err(Refusal::InvalidSettings);
    }
    if frames == 0 || max_workers <= 1 {
        return Ok(default);
    }
    Ok(default.min(
        frames
            .div_ceil(max_workers.checked_mul(3).ok_or(Refusal::Overflow)?)
            .max(2),
    ))
}
pub fn chunks_of(spec: &JobSpec) -> Checked<Vec<Chunk>> {
    if spec.chunk_frames == 0 || spec.frames.is_empty() || !spec.frames.is_sorted_by(|a, b| a < b) {
        return Err(Refusal::Mismatch);
    }
    spec.frames
        .chunks(spec.chunk_frames)
        .enumerate()
        .map(|(i, frames)| {
            Ok(Chunk {
                job_id: spec.job_id.clone(),
                index: count(i)?,
                state: ChunkState::Pending,
                epoch: 0,
                lease: None,
                frames: frames
                    .iter()
                    .map(|&number| Frame {
                        number,
                        state: FrameState::Missing,
                        charged: 0,
                        failure_ids: vec![],
                        last_error: String::new(),
                        result: None,
                    })
                    .collect(),
            })
        })
        .collect()
}
pub(crate) fn finalise(job: &mut Job, outcome: JobState, failure: Option<JobFailure>) {
    job.state = JobState::Finalising;
    job.outcome = Some(outcome);
    job.failure = failure;
    job.waiting = None;
}
pub fn decide_create_job(
    old: Option<(&Job, &JobSpec)>,
    spec: JobSpec,
    scene: Option<&Scene>,
    pool: Pool,
    s: &Settings,
    require_free: bool,
) -> Decision<Job> {
    if let Some((job, original)) = old {
        return if original.request_hash == spec.request_hash && original.job_id == spec.job_id {
            repeated(job.clone())
        } else {
            refused(Refusal::Mismatch)
        };
    }
    if require_free && pools::single_slot_busy(&pool, s) {
        return refused(Refusal::PoolFull);
    }
    let frames_total = check!(count(spec.frames.len()));
    if spec.pool_id != pool.pool_id
        || frames_total == 0
        || frames_total > s.max_frames_per_job
        || !spec.frames.is_sorted_by(|a, b| a < b)
        || spec.chunk_frames == 0
        || spec.frame_timeout_seconds == 0
        || spec.frame_timeout_seconds > s.max_frame_timeout_seconds
        || spec.render.validate().is_err()
    {
        return refused(Refusal::Mismatch);
    }
    let scene = check!(scenes::use_scene(
        scene,
        &spec.project_id,
        &spec.scene_sha256
    ));
    let pool = check!(pools::pin(pool, &spec.image, s, spec.test));
    let job = Job {
        job_id: spec.job_id.clone(),
        project_id: spec.project_id.clone(),
        pool_id: spec.pool_id.clone(),
        image_slot: spec.image.slot,
        scene_sha256: spec.scene_sha256.clone(),
        label: spec.label.clone(),
        state: JobState::Creating,
        created_at: spec.created_at,
        frames_total,
        frames_done: 0,
        frames_failed: 0,
        frames_skipped: 0,
        waiting: None,
        pending_chunks: vec![],
        leased_chunks: vec![],
        timing: JobTiming::default(),
        workers_without_frame: 0,
        failed_frame: None,
        outcome: None,
        failure: None,
        manifest: None,
        ended_at: None,
        cleanup_at: None,
    };
    done(
        job.clone(),
        vec![job.into(), spec.into(), scene.into(), pool.into()],
    )
}
pub fn decide_retry_job(
    previous: &Job,
    chunks: &[Chunk],
    old: Option<(&Job, &JobSpec)>,
    mut spec: JobSpec,
    scene: Option<&Scene>,
    pool: Pool,
    s: &Settings,
) -> Decision<Job> {
    if !matches!(previous.state, JobState::Cancelled | JobState::Failed) {
        return refused(Refusal::WrongState);
    }
    if previous.project_id != spec.project_id
        || previous.scene_sha256 != spec.scene_sha256
        || spec.retry_of.as_ref() != Some(&previous.job_id)
        || spec.job_id == previous.job_id
    {
        return refused(Refusal::Mismatch);
    }
    if old.is_none() {
        if previous.frames_done == previous.frames_total {
            return refused(Refusal::WrongState);
        }
        let mut done = std::collections::BTreeSet::new();
        for chunk in chunks {
            if chunk.job_id != previous.job_id {
                return refused(Refusal::Mismatch);
            }
            for frame in &chunk.frames {
                if frame.state == FrameState::Done {
                    done.insert(frame.number);
                }
            }
        }
        if check!(count(done.len())) != previous.frames_done
            || check!(count(spec.frames.len())) != previous.frames_total
        {
            return refused(Refusal::IncompleteSnapshot);
        }
        spec.frames.retain(|number| !done.remove(number));
        if !done.is_empty() {
            return refused(Refusal::Mismatch);
        }
        let configured = check!(s.pool(&spec.pool_id).ok_or(Refusal::PoolDisabled));
        let max = check!(usize::try_from(configured.max_workers).map_err(|_| Refusal::Overflow));
        let default = check!(usize::try_from(s.chunk_frames).map_err(|_| Refusal::Overflow));
        spec.chunk_frames = check!(choose_chunk_frames(spec.frames.len(), max, default));
        spec.test = false;
    }
    decide_create_job(old, spec, scene, pool, s, false)
}
pub fn decide_add_chunks(job: &Job, spec: &JobSpec, existing: &[Chunk]) -> Decision<()> {
    if job.state != JobState::Creating {
        return refused(Refusal::WrongState);
    }
    if job.job_id != spec.job_id {
        return refused(Refusal::Mismatch);
    }
    let chunks = check!(chunks_of(spec));
    if existing.iter().any(|c| !chunks.contains(c)) {
        return refused(Refusal::Mismatch);
    }
    let writes: Vec<Record> = chunks
        .into_iter()
        .filter(|c| !existing.contains(c))
        .map(Into::into)
        .collect();
    if writes.is_empty() {
        repeated(())
    } else {
        done((), writes)
    }
}
pub fn decide_queue_job(mut job: Job, spec: &JobSpec) -> Decision<Job> {
    if job.state != JobState::Creating {
        return repeated(job);
    }
    if job.job_id != spec.job_id
        || spec.chunk_frames == 0
        || job.frames_total != check!(count(spec.frames.len()))
    {
        return refused(Refusal::Mismatch);
    }
    job.pending_chunks =
        (0..check!(count(spec.frames.len().div_ceil(spec.chunk_frames)))).collect();
    job.state = JobState::Queued;
    write(job)
}
pub fn decide_cancel_job(mut job: Job) -> Decision<Job> {
    if job.outcome.is_some() {
        return repeated(job);
    }
    finalise(&mut job, JobState::Cancelled, None);
    write(job)
}
pub fn decide_fail_job(
    mut job: Job,
    turn: &TickTurn,
    id: &str,
    failure: JobFailure,
    now: UtcTime,
) -> Decision<Job> {
    if job.outcome.is_some() {
        return repeated(job);
    }
    if !tick::has_turn(turn, id, now) {
        return refused(Refusal::TurnLost);
    }
    if !job.runnable() {
        return refused(Refusal::WrongState);
    }
    finalise(&mut job, JobState::Failed, Some(failure));
    write(job)
}
pub fn decide_set_job_waiting(mut job: Job, reason: Option<WaitingReason>) -> Decision<Job> {
    if !job.runnable() {
        return refused(Refusal::WrongState);
    }
    if job.waiting == reason {
        return repeated(job);
    }
    job.waiting = reason;
    write(job)
}
pub fn decide_finish_job(
    mut job: Job,
    pool: Pool,
    scene: Scene,
    manifest: StoredObject,
    s: &Settings,
    now: UtcTime,
) -> Decision<Job> {
    if job.ended_at.is_some() {
        return repeated(job);
    }
    if job.state != JobState::Finalising || !job.leased_chunks.is_empty() {
        return refused(Refusal::WrongState);
    }
    if scene.project_id != job.project_id
        || scene.sha256 != job.scene_sha256
        || pool.pool_id != job.pool_id
    {
        return refused(Refusal::Mismatch);
    }
    job.state = check!(job.outcome.ok_or(Refusal::WrongState));
    job.ended_at = Some(now);
    job.manifest = Some(manifest);
    job.pending_chunks.clear();
    job.frames_skipped = check!(
        job.frames_total
            .checked_sub(job.frames_done)
            .and_then(|n| n.checked_sub(job.frames_failed))
            .ok_or(Refusal::Overflow)
    );
    job.cleanup_at = Some(check!(days(now, s.leftovers_days)));
    let corrupt = job
        .failure
        .as_ref()
        .is_some_and(|f| f.reason == FailureReason::SceneCorrupt);
    let pool = check!(pools::unpin(pool, job.image_slot));
    let scene = check!(scenes::give_back(scene, corrupt, s, now));
    done(job.clone(), vec![job.into(), pool.into(), scene.into()])
}
