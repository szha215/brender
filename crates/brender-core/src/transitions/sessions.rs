use super::{pools, scenes};
use crate::{
    models::{
        Checked, Command, CommandKind, CommandResult, CommandState, Decision, EndReason,
        FailureReason, Pool, PreviewSettings, Record, Refusal, Save, Scene, Seconds, Session,
        SessionState, StoredObject, UtcTime, Worker, WorkerReport, WorkerState, add, count, days,
        done, refused, repeated, write,
    },
    settings::Settings,
};
#[derive(Clone, Copy)]
pub struct SessionParts<'a> {
    pub session: &'a Session,
    pub commands: &'a [Command],
    pub scene: &'a Scene,
}
#[derive(Clone, Copy)]
pub struct Call<'a> {
    pub worker_id: &'a str,
    pub generation: u64,
}
#[derive(Clone)]
pub struct Submission {
    pub command_id: String,
    pub request_hash: String,
    pub generation: u64,
    pub kind: CommandKind,
    pub code: String,
    pub preview: Option<PreviewSettings>,
    pub timeout_seconds: Seconds,
}
#[derive(Clone, Debug, PartialEq)]
pub enum Next {
    Run(Box<Command>),
    StopAsked,
    Wait,
}

pub fn decide_create_session(
    old: Option<&Session>,
    session: Session,
    scene: Option<&Scene>,
    pool: Pool,
    s: &Settings,
    require_free: bool,
) -> Decision<Session> {
    if let Some(old) = old {
        return if old.request_hash == session.request_hash && old.session_id == session.session_id {
            repeated(old.clone())
        } else {
            refused(Refusal::Mismatch)
        };
    }
    if session.pool_id != pool.pool_id
        || session.minutes == 0
        || session.minutes > s.max_session_minutes
        || session.state != SessionState::Waiting
        || session.worker_id.is_some()
        || session.generation != 1
        || session.stop_asked
        || !session.pending.is_empty()
        || session.running.is_some()
    {
        return refused(Refusal::Mismatch);
    }
    if require_free && pools::single_slot_busy(&pool, s) {
        return refused(Refusal::PoolFull);
    }
    let scene = check!(scenes::use_scene(
        scene,
        &session.project_id,
        &session.scene_sha256
    ));
    let pool = check!(pools::pin(pool, &session.image, s, false));
    done(
        session.clone(),
        vec![session.into(), scene.into(), pool.into()],
    )
}
fn stop_commands(
    session: &Session,
    commands: &[Command],
    pending_only: bool,
    mut result: Option<CommandResult>,
    now: UtcTime,
) -> Checked<Vec<Record>> {
    let mut writes = vec![];
    for id in session
        .pending
        .iter()
        .chain(session.running.iter().filter(|_| !pending_only))
    {
        let mut cmd = commands
            .iter()
            .find(|c| {
                c.session_id == session.session_id
                    && c.command_id == *id
                    && c.generation == session.generation
            })
            .cloned()
            .ok_or(Refusal::IncompleteSnapshot)?;
        cmd.state = match cmd.state {
            CommandState::Running if session.running.as_ref() == Some(id) => {
                cmd.result = result.take();
                CommandState::Interrupted
            }
            CommandState::Pending => CommandState::Cancelled,
            _ => return Err(Refusal::WrongState),
        };
        cmd.ended_at = Some(now);
        writes.push(cmd.into());
    }
    Ok(writes)
}
fn end(
    parts: SessionParts<'_>,
    mut session: Session,
    pool: Pool,
    s: &Settings,
    now: UtcTime,
) -> Checked<(Session, Pool, Vec<Record>)> {
    if pool.pool_id != session.pool_id
        || parts.scene.project_id != session.project_id
        || parts.scene.sha256 != session.scene_sha256
    {
        return Err(Refusal::Mismatch);
    }
    let commands = stop_commands(&session, parts.commands, false, None, now)?;
    session.ended_at = Some(now);
    session.idle_since = None;
    session.pending.clear();
    session.running = None;
    let corrupt = session
        .failure
        .as_ref()
        .is_some_and(|f| f.reason == FailureReason::SceneCorrupt);
    let pool = pools::unpin(pool, session.image.slot)?;
    let scene = scenes::give_back(parts.scene.clone(), corrupt, s, now)?;
    let mut records = vec![session.clone().into(), scene.into()];
    records.extend(commands);
    Ok((session, pool, records))
}
pub(crate) fn worker_ended(
    parts: SessionParts<'_>,
    pool: Pool,
    w: &Worker,
    report: &WorkerReport,
    s: &Settings,
    now: UtcTime,
) -> Checked<(Pool, Vec<Record>)> {
    let mut session = parts.session.clone();
    if session.ended() || session.worker_id.as_ref() != Some(&w.worker_id) {
        return Ok((pool, vec![]));
    }
    let reason = w.end_reason.ok_or(Refusal::WrongState)?;
    if matches!(
        reason,
        EndReason::StartTimeout | EndReason::Abandoned | EndReason::LaunchRefused
    ) {
        session.state = SessionState::Waiting;
        session.worker_id = None;
        return Ok((pool, vec![session.into()]));
    }
    session.state = if matches!(
        reason,
        EndReason::Lost | EndReason::NeverRegistered | EndReason::Crashed
    ) {
        SessionState::Lost
    } else {
        SessionState::Ended
    };
    session.end_reason = Some(reason);
    session.message.clone_from(&report.message);
    session.failure.clone_from(&report.failure);
    session.cleanup_at = Some(days(now, s.saved_session_days)?);
    let (_, pool, records) = end(parts, session, pool, s, now)?;
    Ok((pool, records))
}
pub fn decide_refuse_session(
    parts: SessionParts<'_>,
    pool: Pool,
    minutes: u64,
    message: String,
    s: &Settings,
    now: UtcTime,
) -> Decision<Session> {
    let mut session = parts.session.clone();
    if session.state == SessionState::Refused {
        return repeated(session);
    }
    if session.state != SessionState::Waiting {
        return refused(Refusal::WrongState);
    }
    session.state = SessionState::Refused;
    session.possible_minutes = Some(minutes);
    session.message = message;
    let (session, pool, mut records) = check!(end(parts, session, pool, s, now));
    records.insert(0, pool.into());
    done(session, records)
}
pub fn decide_stop_session(
    parts: SessionParts<'_>,
    worker: Option<&Worker>,
    pool: Pool,
    s: &Settings,
    now: UtcTime,
) -> Decision<Session> {
    let mut session = parts.session.clone();
    if session.ended() || session.stop_asked {
        return repeated(session);
    }
    if session.open() {
        let mut records = check!(stop_commands(&session, parts.commands, true, None, now));
        session.stop_asked = true;
        session.pending.clear();
        records.insert(0, session.clone().into());
        return done(session, records);
    }
    if worker.map(|w| &w.worker_id) != session.worker_id.as_ref() {
        return refused(Refusal::Mismatch);
    }
    session.state = SessionState::Ended;
    session.end_reason = Some(EndReason::Stopped);
    if worker.is_some() {
        session.cleanup_at = Some(check!(days(now, s.saved_session_days)));
    }
    let (session, pool, mut records) = check!(end(parts, session, pool, s, now));
    records.insert(0, pool.into());
    if let Some(w) =
        worker.filter(|w| matches!(w.state, WorkerState::Starting | WorkerState::Active))
    {
        records.push(
            Worker {
                state: WorkerState::Ended,
                end_reason: Some(EndReason::Stopped),
                ended_at: Some(now),
                ..w.clone()
            }
            .into(),
        );
    }
    done(session, records)
}
fn validate(session: &Session, call: Call<'_>, starting: bool) -> Checked<()> {
    if session.ended() || session.worker_id.as_deref() != Some(call.worker_id) {
        return Err(Refusal::SessionEnded);
    }
    if session.generation != call.generation {
        return Err(Refusal::OldGeneration);
    }
    if !(session.open() || starting && session.state == SessionState::Starting) {
        return Err(Refusal::WrongState);
    }
    Ok(())
}
pub fn decide_session_ready(
    mut session: Session,
    call: Call<'_>,
    now: UtcTime,
) -> Decision<Session> {
    check!(validate(&session, call, true));
    if session.state == SessionState::Ready || session.running.is_some() {
        return repeated(session);
    }
    if session.limit_at.is_none() {
        return refused(Refusal::WrongState);
    }
    session.last_save.get_or_insert_with(|| Save {
        scene_sha256: session.scene_sha256.clone(),
        save_id: None,
        saved_at: now,
        last_sequence: 0,
    });
    session.state = SessionState::Ready;
    session.idle_since = Some(now);
    write(session)
}
pub fn decide_picture_upload(session: &Session, call: Call<'_>, command_id: &str) -> Decision<()> {
    check!(validate(session, call, false));
    if session.running.as_deref() != Some(command_id) {
        return refused(Refusal::WrongState);
    }
    done((), vec![])
}
pub fn decide_save_upload(session: &Session, call: Call<'_>) -> Decision<()> {
    check!(validate(session, call, false));
    done((), vec![])
}
pub fn decide_enqueue_command(
    mut session: Session,
    old: Option<&Command>,
    request: Submission,
    s: &Settings,
    now: UtcTime,
) -> Decision<Command> {
    if let Some(old) = old {
        return if old.session_id == session.session_id
            && old.command_id == request.command_id
            && old.request_hash == request.request_hash
        {
            repeated(old.clone())
        } else {
            refused(Refusal::Mismatch)
        };
    }
    if session.ended() || session.stop_asked || session.limit_at.is_some_and(|t| t <= now) {
        return refused(Refusal::SessionEnded);
    }
    if !session.open() || session.limit_at.is_none() {
        return refused(Refusal::WrongState);
    }
    if session.generation != request.generation {
        return refused(Refusal::OldGeneration);
    }
    if check!(count(session.pending.len())) >= s.max_pending_commands {
        return refused(Refusal::TooManyPending);
    }
    let empty = request.code.is_empty() && request.preview.is_none();
    if (request.kind == CommandKind::Save) != empty
        || request.code.len() > brender_protocol::MAX_CODE_BYTES
        || request.timeout_seconds == 0
        || request
            .preview
            .as_ref()
            .is_some_and(|p| p.validate().is_err())
        || session.pending.contains(&request.command_id)
        || session.running.as_ref() == Some(&request.command_id)
    {
        return refused(Refusal::Mismatch);
    }
    session.last_sequence = check!(add(session.last_sequence, 1));
    session.pending.push(request.command_id.clone());
    let command = Command {
        session_id: session.session_id.clone(),
        command_id: request.command_id,
        request_hash: request.request_hash,
        sequence: session.last_sequence,
        generation: request.generation,
        kind: request.kind,
        code: request.code,
        preview: request.preview,
        timeout_seconds: request.timeout_seconds,
        state: CommandState::Pending,
        submitted_at: now,
        started_at: None,
        ended_at: None,
        result: None,
        texts_deleted: false,
    };
    done(command.clone(), vec![command.into(), session.into()])
}
pub fn decide_next_command(
    mut session: Session,
    command: Option<Command>,
    call: Call<'_>,
    now: UtcTime,
) -> Decision<Next> {
    check!(validate(&session, call, false));
    if let Some(c) = &command
        && (c.session_id != session.session_id || c.generation != call.generation)
    {
        return refused(Refusal::OldGeneration);
    }
    if let Some(id) = session.running {
        return match command {
            Some(c) if c.command_id == id && c.state == CommandState::Running => {
                repeated(Next::Run(Box::new(c)))
            }
            _ => refused(Refusal::Mismatch),
        };
    }
    if session.stop_asked {
        return done(Next::StopAsked, vec![]);
    }
    if session.limit_at.is_none_or(|t| t <= now) || session.pending.is_empty() {
        return done(Next::Wait, vec![]);
    }
    let Some(mut cmd) = command else {
        return refused(Refusal::IncompleteSnapshot);
    };
    if session.pending.first() != Some(&cmd.command_id) || cmd.state != CommandState::Pending {
        return refused(Refusal::Mismatch);
    }
    cmd.state = CommandState::Running;
    cmd.started_at = Some(now);
    session.state = SessionState::Busy;
    session.idle_since = None;
    session.running = Some(session.pending.remove(0));
    session.last_started = cmd.sequence;
    done(
        Next::Run(Box::new(cmd.clone())),
        vec![cmd.into(), session.into()],
    )
}
pub fn decide_finish_command(
    mut session: Session,
    mut command: Command,
    call: Call<'_>,
    success: bool,
    result: CommandResult,
    now: UtcTime,
) -> Decision<Command> {
    check!(validate(&session, call, false));
    if command.generation != call.generation {
        return refused(Refusal::OldGeneration);
    }
    if command.session_id != session.session_id {
        return refused(Refusal::Mismatch);
    }
    if matches!(command.state, CommandState::Done | CommandState::Failed) {
        return repeated(command);
    }
    if session.running.as_ref() != Some(&command.command_id)
        || command.state != CommandState::Running
    {
        return refused(Refusal::WrongState);
    }
    command.state = if success {
        CommandState::Done
    } else {
        CommandState::Failed
    };
    command.ended_at = Some(now);
    command.result = Some(result);
    session.state = SessionState::Ready;
    session.idle_since = Some(now);
    session.running = None;
    done(command.clone(), vec![command.into(), session.into()])
}
pub fn decide_interrupt_command(
    mut session: Session,
    commands: &[Command],
    call: Call<'_>,
    id: Option<&str>,
    result: CommandResult,
    now: UtcTime,
) -> Decision<Session> {
    let next = check!(add(call.generation, 1));
    if session.worker_id.as_deref() == Some(call.worker_id) && session.generation == next {
        return repeated(session);
    }
    check!(validate(&session, call, false));
    if id.is_some() && session.running.as_deref() != id {
        return refused(Refusal::Mismatch);
    }
    let mut records = check!(stop_commands(&session, commands, false, Some(result), now));
    session.state = SessionState::Busy;
    session.idle_since = None;
    session.generation = next;
    session.running = None;
    session.pending.clear();
    records.insert(0, session.clone().into());
    done(session, records)
}
pub fn decide_commit_save(
    mut session: Session,
    scene: Scene,
    call: Call<'_>,
    save: Save,
    stored: Option<StoredObject>,
    s: &Settings,
    now: UtcTime,
) -> Decision<Session> {
    check!(validate(&session, call, false));
    if scene.project_id != session.project_id || scene.sha256 != save.scene_sha256 {
        return refused(Refusal::Mismatch);
    }
    if let Some(last) = &session.last_save
        && save.save_id.is_some()
        && last.save_id == save.save_id
    {
        return if last.scene_sha256 == save.scene_sha256 {
            repeated(session)
        } else {
            refused(Refusal::Mismatch)
        };
    }
    if save.last_sequence > session.last_started
        || session
            .last_save
            .as_ref()
            .is_some_and(|last| last.last_sequence > save.last_sequence)
    {
        return refused(Refusal::WrongState);
    }
    let scene = check!(scenes::saved(scene, stored, s, now));
    session.last_save = Some(save);
    done(session.clone(), vec![session.into(), scene.into()])
}
