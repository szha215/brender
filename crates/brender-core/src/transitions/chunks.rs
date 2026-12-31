use super::jobs::finalise;
use crate::{
    models::{
        Checked, Chunk, ChunkState, Decision, EndReason, FailureReason, Frame, FrameNumber,
        FrameParts, FrameResult, FrameState, Job, JobFailure, JobState, Lease, LeasedChunk,
        Milliseconds, Record, Refusal, StoredObject, UtcTime, Work, Worker, WorkerState, add,
        after, count, done, refused, repeated,
    },
    settings::Settings,
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseId {
    pub index: u64,
    pub epoch: u64,
}
#[derive(Clone, Copy, Debug)]
pub struct FrameCall<'a> {
    pub worker_id: &'a str,
    pub lease: LeaseId,
    pub frame: FrameNumber,
    pub now: UtcTime,
}
#[derive(Clone)]
pub struct Commit {
    pub attempt_id: String,
    pub stored: StoredObject,
    pub render_ms: Milliseconds,
    pub next_frame: Option<FrameNumber>,
    pub parts: Option<FrameParts>,
}
#[derive(Clone, Debug, PartialEq)]
pub enum Claim {
    Chunk(Chunk),
    End(EndReason),
}
fn charge(frame: &mut Frame, s: &Settings) -> Checked<()> {
    frame.charged = add(frame.charged, 1)?;
    if frame.charged >= s.max_charges_per_frame {
        frame.state = FrameState::Failed;
    }
    Ok(())
}
fn account_frame(job: &mut Job, w: &mut Worker, frame: &Frame) -> Checked<()> {
    if let Some(result) = &frame.result {
        w.frames_done = add(w.frames_done, 1)?;
        job.frames_done = add(job.frames_done, 1)?;
        job.timing.frames_timed = add(job.timing.frames_timed, 1)?;
        job.timing.render_ms = add(
            job.timing.render_ms,
            i64::from(result.render_ms).unsigned_abs(),
        )?;
    } else if frame.state == FrameState::Failed {
        job.frames_failed = add(job.frames_failed, 1)?;
        job.failed_frame.get_or_insert_with(|| JobFailure {
            reason: FailureReason::FramesFailed,
            message: format!("frame {} failed {} times", frame.number, frame.charged),
            frame: Some(frame.number),
            output_tail: frame.last_error.clone(),
            needed_nano_usd: None,
        });
    }
    Ok(())
}
pub(crate) fn end_lease(
    worker: &mut Worker,
    job: &mut Job,
    chunk: &mut Chunk,
    penalty: bool,
    s: &Settings,
) -> Checked<()> {
    let lease = chunk.lease.take().ok_or(Refusal::LeaseLost)?;
    if lease.worker_id != worker.worker_id
        || worker.chunk_index != Some(chunk.index)
        || chunk.job_id != job.job_id
        || !job
            .leased_chunks
            .iter()
            .any(|l| l.worker_id == worker.worker_id && l.index == chunk.index)
    {
        return Err(Refusal::LeaseLost);
    }
    for f in &mut chunk.frames {
        if f.state == FrameState::Missing && Some(f.number) == lease.current_frame {
            worker.frames_lost = add(worker.frames_lost, 1)?;
            if penalty {
                charge(f, s)?;
            }
        }
        if lease.order.contains(&f.number) {
            account_frame(job, worker, f)?;
        }
    }
    chunk.state = if chunk.frames.iter().any(|f| f.state == FrameState::Missing) {
        if chunk
            .frames
            .iter()
            .any(|f| f.state == FrameState::Missing && f.charged > 0)
        {
            job.pending_chunks.push(chunk.index);
        } else {
            job.pending_chunks.insert(0, chunk.index);
        }
        ChunkState::Pending
    } else if chunk.frames.iter().any(|f| f.state == FrameState::Failed) {
        ChunkState::Failed
    } else {
        ChunkState::Done
    };
    worker.chunk_index = None;
    job.leased_chunks.retain(|l| l.index != chunk.index);
    if job.state == JobState::Running
        && job.pending_chunks.is_empty()
        && job.leased_chunks.is_empty()
    {
        let outcome = if job.failed_frame.is_some() {
            JobState::Failed
        } else {
            JobState::Succeeded
        };
        finalise(job, outcome, job.failed_frame.clone());
    }
    Ok(())
}
pub fn decide_expire_lease(
    mut worker: Worker,
    mut job: Job,
    mut chunk: Chunk,
    id: LeaseId,
    s: &Settings,
    now: UtcTime,
) -> Decision<Chunk> {
    let l = check!(holds(&chunk, &worker.worker_id, id));
    if l.expires_at > now {
        return refused(Refusal::TooEarly);
    }
    check!(end_lease(&mut worker, &mut job, &mut chunk, true, s));
    done(chunk.clone(), vec![worker.into(), job.into(), chunk.into()])
}
#[derive(Clone, Copy)]
pub struct ClaimRequest<'a> {
    pub claim_id: &'a str,
    pub previous: Option<LeaseId>,
    pub now: UtcTime,
}
pub fn decide_claim_chunk(
    mut worker: Worker,
    mut job: Job,
    mut held: Option<Chunk>,
    pending: Option<Chunk>,
    request: ClaimRequest<'_>,
    s: &Settings,
) -> Decision<Claim> {
    if worker.state != WorkerState::Active || worker.work != Work::Job(job.job_id.clone()) {
        return refused(Refusal::WorkerEnded);
    }
    if worker.chunk_index != held.as_ref().map(|c| c.index) {
        return refused(Refusal::LeaseLost);
    }
    if let Some(c) = &mut held {
        if c.lease
            .as_ref()
            .is_some_and(|l| l.claim_id == request.claim_id && l.worker_id == worker.worker_id)
        {
            return repeated(Claim::Chunk(c.clone()));
        }
        if request.previous
            != Some(LeaseId {
                index: c.index,
                epoch: c.epoch,
            })
        {
            return refused(Refusal::LeaseLost);
        }
        check!(end_lease(&mut worker, &mut job, c, false, s));
    }
    let reason = stop_reason(&job, &worker);
    if let Some(reason) = reason {
        let writes = if let Some(c) = held {
            vec![worker.into(), job.into(), c.into()]
        } else {
            vec![]
        };
        return done(Claim::End(reason), writes);
    }
    let index = job.pending_chunks.remove(0);
    let next = if held.as_ref().is_some_and(|c| c.index == index) {
        held.take()
    } else {
        pending
    };
    let Some(mut chunk) = next.filter(|c| {
        c.index == index
            && c.job_id == job.job_id
            && c.state == ChunkState::Pending
            && c.lease.is_none()
    }) else {
        return refused(Refusal::IncompleteSnapshot);
    };
    check!(lease_chunk(&mut chunk, &worker, request, s));
    job.state = JobState::Running;
    job.waiting = None;
    job.leased_chunks.push(LeasedChunk {
        index,
        worker_id: worker.worker_id.clone(),
    });
    worker.chunk_index = Some(index);
    worker.last_seen_at = worker.last_seen_at.max(Some(request.now));
    let mut writes = vec![worker.into(), job.into(), chunk.clone().into()];
    writes.extend(held.map(Record::from));
    done(Claim::Chunk(chunk), writes)
}
fn holds<'a>(chunk: &'a Chunk, worker: &str, id: LeaseId) -> Checked<&'a Lease> {
    chunk
        .lease
        .as_ref()
        .filter(|l| chunk.index == id.index && chunk.epoch == id.epoch && l.worker_id == worker)
        .ok_or(Refusal::LeaseLost)
}
fn missing(chunk: &Chunk, n: FrameNumber) -> bool {
    chunk
        .frames
        .iter()
        .any(|f| f.number == n && f.state == FrameState::Missing)
}
pub fn renew_lease(
    mut chunk: Chunk,
    worker: &str,
    id: LeaseId,
    frame: Option<FrameNumber>,
    s: &Settings,
    now: UtcTime,
) -> Checked<Chunk> {
    let mut lease = holds(&chunk, worker, id)?.clone();
    let position = |n| {
        lease
            .order
            .iter()
            .position(|&v| v == n && missing(&chunk, n))
    };
    if frame.and_then(position) > lease.current_frame.and_then(position) {
        lease.current_frame = frame;
    }
    lease.expires_at = lease.expires_at.max(after(now, s.lease_seconds)?);
    chunk.lease = Some(lease);
    Ok(chunk)
}
fn frame_index(job: &Job, chunk: &Chunk, call: FrameCall<'_>) -> Checked<usize> {
    if job.job_id != chunk.job_id {
        return Err(Refusal::Mismatch);
    }
    if chunk.index != call.lease.index {
        return Err(Refusal::LeaseLost);
    }
    chunk
        .frames
        .iter()
        .position(|f| f.number == call.frame)
        .ok_or(Refusal::FrameNotInChunk)
}
fn fence_lease(job: &Job, chunk: &Chunk, call: FrameCall<'_>) -> Checked<()> {
    let lease = holds(chunk, call.worker_id, call.lease)?;
    if lease.expires_at <= call.now {
        return Err(Refusal::LeaseExpired);
    }
    if job.state != JobState::Running {
        return Err(Refusal::JobEnded);
    }
    Ok(())
}
pub fn decide_frame_upload(job: &Job, chunk: &Chunk, call: FrameCall<'_>) -> Decision<()> {
    check!(frame_index(job, chunk, call));
    check!(fence_lease(job, chunk, call));
    if !missing(chunk, call.frame) {
        return refused(Refusal::FrameClosed);
    }
    done((), vec![])
}
pub fn crossed_speed_threshold(job: &Job, chunk: &Chunk, s: &Settings) -> Checked<bool> {
    let Some(lease) = &chunk.lease else {
        return Ok(false);
    };
    let done = count(
        chunk
            .frames
            .iter()
            .filter(|f| lease.order.contains(&f.number) && f.result.is_some())
            .count(),
    )?;
    Ok(s.pool(&job.pool_id).is_some_and(|p| p.max_workers > 1)
        && !job.pending_chunks.is_empty()
        && job.leased_chunks.len() == 1
        && add(job.timing.frames_timed, done)? == crate::scheduler::FRAMES_FOR_A_KNOWN_SPEED)
}
#[derive(Clone, Debug, PartialEq)]
pub struct FrameCommitted {
    pub chunk: Chunk,
    pub scale_out: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct FrameFailed {
    pub chunk: Chunk,
    pub may_try_again: bool,
}
pub fn decide_commit_frame(
    job: &Job,
    mut chunk: Chunk,
    call: FrameCall<'_>,
    commit: Commit,
    s: &Settings,
) -> Decision<FrameCommitted> {
    let i = check!(frame_index(job, &chunk, call));
    let found = check!(chunk.frames.get(i).ok_or(Refusal::FrameNotInChunk));
    if let Some(r) = &found.result
        && r.attempt_id == commit.attempt_id
    {
        if r.worker_id != call.worker_id || r.object != commit.stored {
            return refused(Refusal::Mismatch);
        }
        return repeated(FrameCommitted {
            chunk,
            scale_out: false,
        });
    }
    if found.failure_ids.contains(&commit.attempt_id) {
        return refused(Refusal::Mismatch);
    }
    check!(fence_lease(job, &chunk, call));
    if found.state != FrameState::Missing {
        return refused(Refusal::FrameClosed);
    }
    if let Some(n) = commit.next_frame
        && (n == call.frame
            || !missing(&chunk, n)
            || chunk.lease.as_ref().is_none_or(|l| !l.order.contains(&n)))
    {
        return refused(Refusal::FrameNotInChunk);
    }
    let frame = check!(chunk.frames.get_mut(i).ok_or(Refusal::FrameNotInChunk));
    frame.result = Some(FrameResult {
        attempt_id: commit.attempt_id,
        worker_id: call.worker_id.into(),
        object: commit.stored,
        render_ms: commit.render_ms,
        parts: commit.parts,
        committed_at: call.now,
    });
    frame.state = FrameState::Done;
    check!(chunk.lease.as_mut().ok_or(Refusal::LeaseLost)).current_frame = commit.next_frame;
    let mut writes = vec![chunk.clone().into()];
    if job.workers_without_frame != 0 {
        writes.push(
            Job {
                workers_without_frame: 0,
                ..job.clone()
            }
            .into(),
        );
    }
    let scale_out = check!(crossed_speed_threshold(job, &chunk, s));
    done(FrameCommitted { chunk, scale_out }, writes)
}
pub fn decide_report_frame_failure(
    job: &Job,
    mut chunk: Chunk,
    call: FrameCall<'_>,
    attempt: String,
    error: &str,
    s: &Settings,
) -> Decision<FrameFailed> {
    let i = check!(frame_index(job, &chunk, call));
    let found = check!(chunk.frames.get(i).ok_or(Refusal::FrameNotInChunk));
    if found.failure_ids.contains(&attempt) {
        let may_try_again = found.state == FrameState::Missing;
        return repeated(FrameFailed {
            chunk,
            may_try_again,
        });
    }
    if found
        .result
        .as_ref()
        .is_some_and(|r| r.attempt_id == attempt)
    {
        return refused(Refusal::Mismatch);
    }
    check!(fence_lease(job, &chunk, call));
    let f = check!(chunk.frames.get_mut(i).ok_or(Refusal::FrameNotInChunk));
    if f.state != FrameState::Missing {
        return refused(Refusal::FrameClosed);
    }
    check!(charge(f, s));
    let may_try_again = f.state == FrameState::Missing;
    f.failure_ids.push(attempt);
    f.last_error = error
        .chars()
        .skip(error.chars().count().saturating_sub(1000))
        .collect();
    check!(chunk.lease.as_mut().ok_or(Refusal::LeaseLost)).current_frame = None;
    done(
        FrameFailed {
            chunk: chunk.clone(),
            may_try_again,
        },
        vec![chunk.into()],
    )
}

fn lease_chunk(
    chunk: &mut Chunk,
    worker: &Worker,
    request: ClaimRequest<'_>,
    s: &Settings,
) -> Checked<()> {
    let mut missing: Vec<_> = chunk
        .frames
        .iter()
        .filter(|f| f.state == FrameState::Missing)
        .collect();
    if missing.is_empty() {
        return Err(Refusal::WrongState);
    }
    missing.sort_by_key(|f| (f.charged > 0, f.number));
    chunk.epoch = add(chunk.epoch, 1)?;
    chunk.state = ChunkState::Leased;
    chunk.lease = Some(Lease {
        worker_id: worker.worker_id.clone(),
        claim_id: request.claim_id.into(),
        expires_at: after(request.now, s.lease_seconds)?,
        order: missing.iter().map(|f| f.number).collect(),
        current_frame: None,
    });
    Ok(())
}

fn stop_reason(job: &Job, worker: &Worker) -> Option<EndReason> {
    if !job.runnable() {
        Some(EndReason::JobEnded)
    } else if worker.yield_asked {
        Some(EndReason::Yielded)
    } else if job.pending_chunks.is_empty() {
        Some(EndReason::NoWork)
    } else {
        None
    }
}
