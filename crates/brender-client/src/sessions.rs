use brender_protocol::{
    client::{
        CommandAnswer, CommandList, CommandRequest, CommandSummary, SessionAnswer, SessionList,
        SessionRequest,
    },
    types::{Count, OperationId, Positive, SessionId, WaitSeconds},
    wire::{CommandKind, ImageFormat},
};

use crate::{BrenderApi, ClientError, Result, api::RequestKind, error::with_webp_hint};

const COMMAND_PAGE_SIZE: usize = 20;

impl BrenderApi {
    pub async fn start_session(
        &self,
        request: &SessionRequest,
        key: &str,
    ) -> Result<SessionAnswer> {
        request
            .validate()
            .map_err(|_| ClientError::InvalidRequest)?;
        self.call(
            self.keyed("sessions", key)?.json(request),
            RequestKind::Reconcile,
        )
        .await
    }

    pub async fn list_sessions(
        &self,
        limit: Option<Positive>,
        page: Option<&str>,
    ) -> Result<SessionList> {
        self.call(
            self.get("sessions")
                .query(&[("limit", limit)])
                .query(&[("page", page)]),
            RequestKind::Idempotent,
        )
        .await
    }

    pub async fn session_status(&self, id: &SessionId) -> Result<SessionAnswer> {
        self.call(self.get(&format!("sessions/{id}")), RequestKind::Idempotent)
            .await
    }

    pub async fn stop_session(&self, id: &SessionId) -> Result<SessionAnswer> {
        let answer: SessionAnswer = self
            .call(
                self.post(&format!("sessions/{id}/stop")),
                RequestKind::Reconcile,
            )
            .await?;
        if answer.session_id != *id {
            return Err(ClientError::OutcomeUnknown);
        }
        Ok(answer)
    }

    pub async fn submit_command(
        &self,
        id: &SessionId,
        request: &CommandRequest,
        wait: Option<WaitSeconds>,
    ) -> Result<CommandAnswer> {
        request
            .validate()
            .map_err(|_| ClientError::InvalidRequest)?;
        let post = self
            .post(&format!("sessions/{id}/commands"))
            .query(&[("wait_seconds", wait)])
            .query(&[("pictures", "inline")])
            .json(request);
        let requested_webp = request
            .preview
            .as_ref()
            .is_some_and(|preview| preview.render.format == Some(ImageFormat::Webp));
        let answer: CommandAnswer = self
            .call(post, RequestKind::Reconcile)
            .await
            .map_err(|error| with_webp_hint(error, requested_webp))?;
        if answer.command_id != request.command_id
            || answer.generation != request.generation
            || answer.kind != request.kind
        {
            return Err(ClientError::OutcomeUnknown);
        }
        Ok(answer)
    }

    pub async fn save_session(
        &self,
        id: &SessionId,
        command_id: OperationId,
        generation: Positive,
    ) -> Result<CommandAnswer> {
        let save = CommandRequest {
            command_id,
            generation,
            kind: CommandKind::Save,
            code: String::new(),
            preview: None,
            timeout_seconds: None,
        };
        self.submit_command(id, &save, None).await
    }

    pub async fn list_commands(&self, id: &SessionId, after: Count) -> Result<Vec<CommandSummary>> {
        let mut commands = Vec::new();
        let mut sequence = i64::from(after);
        loop {
            let request = self
                .get(&format!("sessions/{id}/commands"))
                .query(&[("after_sequence", sequence)])
                .query(&[("limit", COMMAND_PAGE_SIZE)]);
            let page: CommandList = self.call(request, RequestKind::Idempotent).await?;
            let finished = page.commands.len() < COMMAND_PAGE_SIZE;
            for command in page.commands {
                if i64::from(command.sequence) <= sequence {
                    return Err(ClientError::Json);
                }
                sequence = i64::from(command.sequence);
                commands.push(command);
            }
            if finished {
                return Ok(commands);
            }
        }
    }
}
