use crate::{
    ANSWER_TIMEOUT, BrenderApi, ClientError, Result,
    api::{RequestKind, bounded, wait_query, wait_seconds},
};
use brender_protocol::{
    client::{CommandAnswer, CommandState, CommandSummary, SessionAnswer, SessionState},
    redact::redact_text,
    types::{OperationId, SessionId},
    wire::CommandKind,
};
use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettleMode {
    UntilOpen,
    UntilEnded,
}

#[derive(Debug)]
pub enum WaitOutcome<T> {
    Finished(T),
    StillRunning(T),
}

impl<T> WaitOutcome<T> {
    pub(crate) fn expired(latest: Option<T>) -> Result<Self> {
        latest
            .map(Self::StillRunning)
            .ok_or(ClientError::DeadlineExceeded)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PictureDelivery {
    Inline,
    Omit,
}

#[derive(Debug, Eq, PartialEq)]
pub enum StopWarning {
    Trusted(String),
    FinalSaveMessage(String),
    PackingOutput(String),
}

impl From<StopWarning> for String {
    fn from(warning: StopWarning) -> Self {
        match warning {
            StopWarning::Trusted(message)
            | StopWarning::FinalSaveMessage(message)
            | StopWarning::PackingOutput(message) => message,
        }
    }
}

#[derive(Debug)]
pub enum StopOutcome {
    Stopping {
        session: SessionAnswer,
        error: Option<ClientError>,
    },
    Ended {
        session: SessionAnswer,
        commands_since_save: Vec<CommandSummary>,
        lost_changes: Vec<CommandSummary>,
        warnings: Vec<StopWarning>,
    },
    EndedUnverified {
        session: SessionAnswer,
        error: ClientError,
    },
}

#[must_use]
pub fn session_ended(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Ended | SessionState::Lost | SessionState::Refused
    )
}

#[must_use]
pub fn command_ended(state: CommandState) -> bool {
    !matches!(state, CommandState::Pending | CommandState::Running)
}

pub enum CommandWatch<'a> {
    Id(&'a OperationId),
    Submitted(&'a CommandAnswer),
}

impl<'a> From<&'a OperationId> for CommandWatch<'a> {
    fn from(id: &'a OperationId) -> Self {
        Self::Id(id)
    }
}

impl<'a> From<&'a CommandAnswer> for CommandWatch<'a> {
    fn from(answer: &'a CommandAnswer) -> Self {
        Self::Submitted(answer)
    }
}

impl BrenderApi {
    pub async fn session_status_wait(
        &self,
        id: &SessionId,
        cursor: Option<&str>,
        wait: Duration,
    ) -> Result<SessionAnswer> {
        let request = self
            .get(&format!("sessions/{id}"))
            .query(&[("cursor", cursor)])
            .query(&[("wait_seconds", wait_seconds(wait))]);
        let answer: SessionAnswer = self.call(request, RequestKind::Idempotent).await?;
        if answer.session_id != *id {
            return Err(ClientError::Json);
        }
        Ok(answer)
    }

    pub async fn wait_for_session(
        &self,
        id: &SessionId,
        mode: SettleMode,
        budget: Duration,
        on_change: impl FnMut(&SessionAnswer) + Send,
    ) -> Result<WaitOutcome<SessionAnswer>> {
        self.settle(id, mode, budget, None, on_change).await
    }

    async fn settle(
        &self,
        id: &SessionId,
        mode: SettleMode,
        budget: Duration,
        initial: Option<SessionAnswer>,
        mut on_change: impl FnMut(&SessionAnswer) + Send,
    ) -> Result<WaitOutcome<SessionAnswer>> {
        let start = Instant::now();
        let mut latest = initial;
        loop {
            if let Some(session) = latest.take() {
                let open = !session.stop_asked
                    && matches!(session.state, SessionState::Ready | SessionState::Busy);
                if session_ended(session.state) || (mode == SettleMode::UntilOpen && open) {
                    return Ok(WaitOutcome::Finished(session));
                }
                latest = Some(session);
            }
            let remaining = budget.saturating_sub(start.elapsed());
            let cursor = latest.as_ref().map(|s| s.cursor.as_str());
            match self
                .for_wait(remaining)
                .session_status_wait(id, cursor, remaining)
                .await
            {
                Ok(answer) => {
                    if cursor != Some(&answer.cursor) {
                        on_change(&answer);
                    }
                    latest = Some(answer);
                }
                Err(ClientError::DeadlineExceeded) => {
                    return WaitOutcome::expired(latest);
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub async fn read_command(
        &self,
        id: &SessionId,
        command: &OperationId,
        pictures: PictureDelivery,
    ) -> Result<CommandAnswer> {
        self.command_answer(id, command, pictures, None).await
    }

    async fn command_answer(
        &self,
        id: &SessionId,
        command: &OperationId,
        pictures: PictureDelivery,
        poll: Option<(Duration, Option<&str>)>,
    ) -> Result<CommandAnswer> {
        let mut request = self.get(&format!("sessions/{id}/commands/{command}"));
        if let Some((wait, cursor)) = poll {
            request = request.query(&wait_query(wait, cursor));
        }
        if pictures == PictureDelivery::Inline {
            request = request.query(&[("pictures", "inline")]);
        }
        let answer: CommandAnswer = self.call(request, RequestKind::Idempotent).await?;
        if answer.command_id != *command {
            return Err(ClientError::Json);
        }
        Ok(answer)
    }

    pub async fn wait_for_command_until<'a>(
        &self,
        id: &SessionId,
        command: impl Into<CommandWatch<'a>> + Send,
        budget: Duration,
        pictures: PictureDelivery,
    ) -> Result<WaitOutcome<CommandAnswer>> {
        let start = Instant::now();
        let (command, mut latest) = match command.into() {
            CommandWatch::Id(id) => (id, None),
            CommandWatch::Submitted(answer) => (&answer.command_id, Some(answer.clone())),
        };
        loop {
            if let Some(answer) = latest.take() {
                if command_ended(answer.state) {
                    return Ok(WaitOutcome::Finished(answer));
                }
                latest = Some(answer);
            }
            let remaining = budget.saturating_sub(start.elapsed());
            let cursor = latest.as_ref().map(|a| a.cursor.as_str());
            let result = self
                .for_wait(remaining)
                .command_answer(id, command, pictures, Some((remaining, cursor)))
                .await;
            let answer = match result {
                Ok(answer) => answer,
                Err(ClientError::DeadlineExceeded) => return WaitOutcome::expired(latest),
                Err(error) => return Err(error),
            };
            if latest.as_ref().is_some_and(|a| {
                a.generation != answer.generation
                    || a.kind != answer.kind
                    || a.sequence != answer.sequence
            }) {
                return Err(ClientError::Json);
            }
            latest = Some(answer);
        }
    }

    pub async fn stop_and_reconcile(
        &self,
        id: &SessionId,
        budget: Duration,
    ) -> Result<StopOutcome> {
        let start = Instant::now();
        let remaining = || budget.saturating_sub(start.elapsed());
        let accepted = self.for_wait(ANSWER_TIMEOUT).stop_session(id).await?;
        let session = match self
            .settle(
                id,
                SettleMode::UntilEnded,
                remaining(),
                Some(accepted.clone()),
                |_| {},
            )
            .await
        {
            Ok(WaitOutcome::Finished(session)) => session,
            Ok(WaitOutcome::StillRunning(session)) => {
                return Ok(StopOutcome::Stopping {
                    session,
                    error: None,
                });
            }
            Err(error) => {
                return Ok(StopOutcome::Stopping {
                    session: accepted,
                    error: Some(error),
                });
            }
        };
        let window = remaining().max(ANSWER_TIMEOUT);
        let api = self.for_wait(window);
        let history = bounded(window, api.history_after_save(&session)).await;
        Ok(match history {
            Ok((commands, warnings)) => StopOutcome::reconciled(session, commands, warnings),
            Err(error) => StopOutcome::EndedUnverified { session, error },
        })
    }

    async fn history_after_save(
        &self,
        session: &SessionAnswer,
    ) -> Result<(Vec<CommandSummary>, Vec<StopWarning>)> {
        let mut warnings = Vec::new();
        let save = session.last_save.as_ref();
        let saved = save.map_or(0, |s| i64::from(s.last_sequence));
        let save_id = save.and_then(|s| s.save_id.as_ref());
        let after = if session.message.is_empty() && saved > 0 && save_id.is_some() {
            saved - 1
        } else {
            saved
        };
        let id = &session.session_id;
        let mut commands = self
            .list_commands(id, after.try_into().map_err(|_| ClientError::Json)?)
            .await?;
        if let Some(summary) = commands
            .first()
            .filter(|s| i64::from(s.sequence) == saved && s.kind == CommandKind::Save)
        {
            let answer = self
                .read_command(id, &summary.command_id, PictureDelivery::Omit)
                .await?;
            if answer.sequence != summary.sequence
                || answer.kind != summary.kind
                || answer.generation != summary.generation
            {
                return Err(ClientError::Json);
            }
            if !answer.output.is_empty() {
                warnings.push(StopWarning::PackingOutput(redact_text(&answer.output)));
            }
        }
        commands.retain(|s| i64::from(s.sequence) > saved);
        Ok((commands, warnings))
    }
}

impl StopOutcome {
    fn reconciled(
        session: SessionAnswer,
        commands_since_save: Vec<CommandSummary>,
        mut warnings: Vec<StopWarning>,
    ) -> Self {
        let mut lost_changes = Vec::new();
        if !session.message.is_empty() {
            warnings.push(StopWarning::FinalSaveMessage(redact_text(&session.message)));
        }
        if session.state == SessionState::Lost {
            warnings.push(StopWarning::Trusted(
                "Session lost. Verify the last confirmed save.".into(),
            ));
        }
        for command in &commands_since_save {
            match command.kind {
                CommandKind::Run if command.started_at.is_some() => {
                    lost_changes.push(command.clone());
                }
                CommandKind::Save if command.state != CommandState::Done => {
                    warnings.push(StopWarning::Trusted(format!(
                        "Save {} has status {}.",
                        command.command_id, command.state
                    )));
                }
                _ => {}
            }
        }
        if !lost_changes.is_empty() {
            warnings.push(StopWarning::Trusted(
                "Commands ran after the last confirmed save.".into(),
            ));
        }
        Self::Ended {
            session,
            commands_since_save,
            lost_changes,
            warnings,
        }
    }
}
