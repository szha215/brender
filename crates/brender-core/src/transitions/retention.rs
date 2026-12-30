use crate::{
    models::{
        Checked, Chunk, Command, Decision, Job, JobFailure, Refusal, Session, UtcTime, add, count,
        days, done, refused, repeated, write,
    },
    settings::Settings,
};
use std::collections::BTreeSet;
pub fn frames_are_kept(job: &Job, s: &Settings, now: UtcTime) -> Checked<bool> {
    Ok(match job.ended_at {
        None => true,
        Some(end) => now < days(end, s.frames_days)?,
    })
}
pub fn leftovers(job: &Job, chunks: &[Chunk], keys: &[String]) -> Checked<Vec<String>> {
    let mut named = BTreeSet::new();
    named.insert(&job.manifest.as_ref().ok_or(Refusal::WrongState)?.key);
    for c in chunks {
        if c.job_id != job.job_id {
            return Err(Refusal::Mismatch);
        }
        for result in c.frames.iter().filter_map(|f| f.result.as_ref()) {
            named.insert(&result.object.key);
        }
    }
    if count(named.len())? != add(job.frames_done, 1)? {
        return Err(Refusal::IncompleteSnapshot);
    }
    let prefix = format!("jobs/{}/", job.job_id);
    Ok(keys
        .iter()
        .filter(|k| k.starts_with(&prefix) && !named.contains(k))
        .cloned()
        .collect())
}
fn clear(failure: &mut Option<JobFailure>) {
    if let Some(f) = failure {
        f.message.clear();
        f.output_tail.clear();
    }
}
pub fn decide_job_files_deleted(
    mut job: Job,
    all: bool,
    s: &Settings,
    now: UtcTime,
) -> Decision<Job> {
    let Some(end) = job.ended_at else {
        return refused(Refusal::WrongState);
    };
    let keep = check!(days(end, s.frames_days));
    let next = (!all).then_some(keep);
    let Some(due) = job.cleanup_at else {
        return repeated(job);
    };
    if job.cleanup_at == next {
        return repeated(job);
    }
    if now < if all { keep } else { due } {
        return refused(Refusal::TooEarly);
    }
    job.cleanup_at = next;
    if all {
        clear(&mut job.failure);
        clear(&mut job.failed_frame);
    }
    write(job)
}
pub fn decide_clear_frame_errors(
    job: &Job,
    chunks: &[Chunk],
    s: &Settings,
    now: UtcTime,
) -> Decision<()> {
    if job.ended_at.is_none() {
        return refused(Refusal::WrongState);
    }
    if check!(frames_are_kept(job, s, now)) {
        return refused(Refusal::TooEarly);
    }
    let mut writes = vec![];
    for c in chunks {
        if c.job_id != job.job_id {
            return refused(Refusal::Mismatch);
        }
        if c.frames.iter().any(|f| !f.last_error.is_empty()) {
            let mut chunk = c.clone();
            for f in &mut chunk.frames {
                f.last_error.clear();
            }
            writes.push(chunk.into());
        }
    }
    if writes.is_empty() {
        repeated(())
    } else {
        done((), writes)
    }
}
fn cleanup(session: &Session, now: UtcTime) -> Checked<()> {
    if !session.ended() {
        return Err(Refusal::WrongState);
    }
    if session.cleanup_at.is_some_and(|t| now < t) {
        return Err(Refusal::TooEarly);
    }
    Ok(())
}
pub fn decide_clear_command_texts(
    session: &Session,
    commands: &[Command],
    now: UtcTime,
) -> Decision<()> {
    check!(cleanup(session, now));
    let mut writes = vec![];
    for c in commands.iter().filter(|c| !c.texts_deleted) {
        if c.session_id != session.session_id {
            return refused(Refusal::Mismatch);
        }
        let mut cmd = c.clone();
        cmd.code.clear();
        cmd.texts_deleted = true;
        if let Some(result) = &mut cmd.result {
            result.output.clear();
            result.error.clear();
        }
        writes.push(cmd.into());
    }
    if writes.is_empty() {
        repeated(())
    } else {
        done((), writes)
    }
}
pub fn decide_session_files_deleted(mut session: Session, now: UtcTime) -> Decision<Session> {
    check!(cleanup(&session, now));
    if session.cleanup_at.take().is_none() {
        return repeated(session);
    }
    session.message.clear();
    clear(&mut session.failure);
    write(session)
}
