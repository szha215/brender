use std::{fmt::Write, io, path::PathBuf};

use brender_client::{Overwrite, PictureDelivery, WaitOutcome, command_ended};
use brender_protocol::{
    client::{CommandAnswer, CommandRequest, CommandState},
    types::{Camera, Dimension, FrameNumber, OperationId, Positive, SessionId},
    wire::{CommandKind, PreviewSettingsIn, RenderSettingsIn},
};
use rmcp::model::ProgressNotificationParam;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::time::Instant;

use super::{Answer, Context, Server, TOOL_BUDGET, random_id, sessions::is_blend_path};
use crate::{format, pictures};

const INITIAL_GENERATION: i64 = 1;
const DEFAULT_FRAME: i64 = 1;
const PREVIEW_WIDTH: i64 = 960;
const PREVIEW_HEIGHT: i64 = 540;
const PREVIEW_SAMPLES: i64 = 8;
const SUBMIT_WAIT_SECONDS: i64 = 10;
const MAX_SAMPLES: i64 = 65_536;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Run {
    session_id: SessionId,
    generation: Option<Positive>,
    command_id: Option<OperationId>,
    #[serde(default)]
    code: String,
    picture: Option<bool>,
    frame: Option<FrameNumber>,
    frames: Option<Vec<FrameNumber>>,
    width: Option<Dimension>,
    height: Option<Dimension>,
    #[schemars(range(min = 0, max = MAX_SAMPLES))]
    samples: Option<i64>,
    camera: Option<Camera>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Save {
    session_id: SessionId,
    generation: Option<Positive>,
    command_id: Option<OperationId>,
    download_to: Option<PathBuf>,
    #[serde(default)]
    overwrite: bool,
}

struct Destination {
    path: PathBuf,
    overwrite: Overwrite,
}

enum Purpose {
    Submit(Option<Destination>),
    Inspect,
}

impl Save {
    async fn destination(&mut self) -> Result<Option<Destination>, String> {
        let Some(path) = self.download_to.take() else {
            if self.overwrite {
                return Err("overwrite requires download_to".into());
            }
            return Ok(None);
        };
        if !path.is_absolute() || !is_blend_path(&path) {
            return Err("download_to requires an absolute .blend path".into());
        }
        match tokio::fs::symlink_metadata(&path).await {
            Ok(m) if !m.is_file() => return Err("Destination must be a regular file".into()),
            Ok(_) if !self.overwrite && self.command_id.is_none() => {
                return Err("Destination exists. Choose another or pass overwrite=true".into());
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err("Cannot inspect destination".into());
            }
            _ => {}
        }
        Ok(Some(Destination {
            path,
            overwrite: if self.overwrite {
                Overwrite::Replace
            } else {
                Overwrite::Refuse
            },
        }))
    }
}

impl Run {
    fn preview(&mut self) -> Result<Option<PreviewSettingsIn>, &'static str> {
        if self.picture == Some(false) {
            if self.frame.is_some()
                || self.frames.is_some()
                || self.width.is_some()
                || self.height.is_some()
                || self.samples.is_some()
                || self.camera.is_some()
            {
                return Err("These settings are for a picture. Omit them or pass picture=true");
            }
            return Ok(None);
        }
        let frames = match (self.frame, self.frames.take()) {
            (Some(_), Some(_)) => return Err("Give frame or frames, not both"),
            (_, Some(frames)) => frames,
            (frame, None) => vec![frame.unwrap_or(DEFAULT_FRAME.try_into()?)],
        };
        let (width, height) = match (self.width, self.height) {
            (None, None) => (
                Some(PREVIEW_WIDTH.try_into()?),
                Some(PREVIEW_HEIGHT.try_into()?),
            ),
            pair => pair,
        };
        let samples = match self.samples.unwrap_or(PREVIEW_SAMPLES) {
            0 => None,
            n => Some(n.try_into()?),
        };
        Ok(Some(PreviewSettingsIn {
            frames,
            render: RenderSettingsIn {
                width,
                height,
                samples,
                camera: self.camera.take(),
                format: None,
            },
        }))
    }
}

fn command_id(id: Option<OperationId>) -> Result<OperationId, &'static str> {
    id.map_or_else(random_id, Ok)
}

impl Server {
    pub(super) async fn run(&self, mut args: Run, ctx: &Context) -> Answer {
        let request = CommandRequest {
            preview: args.preview()?,
            command_id: command_id(args.command_id)?,
            generation: args.generation.unwrap_or(INITIAL_GENERATION.try_into()?),
            code: args.code,
            kind: CommandKind::Run,
            timeout_seconds: None,
        };
        self.submit(&args.session_id, request, None, ctx).await
    }

    pub(super) async fn save(&self, mut args: Save, ctx: &Context) -> Answer {
        let target = args.destination().await?;
        let request = CommandRequest {
            command_id: command_id(args.command_id)?,
            generation: args.generation.unwrap_or(INITIAL_GENERATION.try_into()?),
            kind: CommandKind::Save,
            code: String::new(),
            preview: None,
            timeout_seconds: None,
        };
        self.submit(&args.session_id, request, target, ctx).await
    }

    async fn submit(
        &self,
        id: &SessionId,
        request: CommandRequest,
        target: Option<Destination>,
        ctx: &Context,
    ) -> Answer {
        request.validate()?;
        let until = Instant::now() + TOOL_BUDGET;
        let cid = &request.command_id;
        let submit = self
            .api
            .submit_command(id, &request, Some(SUBMIT_WAIT_SECONDS.try_into()?));
        let answer = submit.await.map_err(|error| {
            if error.is_outcome_unknown() {
                let again = format::lookup(id, cid);
                format!("Command outcome unknown. Check {again} before retrying with the same command_id.")
            } else {
                format::error(error)
            }
        })?;
        let outcome = if command_ended(answer.state) {
            WaitOutcome::Finished(answer)
        } else {
            if let Some(token) = ctx.meta.get_progress_token() {
                let message = format!("command {cid} {}", answer.state);
                let progress = ProgressNotificationParam::new(token, 0.0).with_message(message);
                let _ = ctx.peer.notify_progress(progress).await;
            }
            let remaining = until.saturating_duration_since(Instant::now());
            self.api
                .wait_for_command_until(id, &answer, remaining, PictureDelivery::Inline)
                .await
                .map_err(|e| format!("{}. Check {}", format::error(e), format::lookup(id, cid)))?
        };
        self.command_result(id, outcome, Purpose::Submit(target), until)
            .await
    }

    pub(super) async fn command_status(&self, id: &SessionId, cid: &OperationId) -> Answer {
        let until = Instant::now() + TOOL_BUDGET;
        let outcome = self
            .api
            .wait_for_command_until(id, cid, TOOL_BUDGET, PictureDelivery::Inline)
            .await
            .map_err(format::error)?;
        self.command_result(id, outcome, Purpose::Inspect, until)
            .await
    }

    async fn download_save(
        &self,
        target: &Destination,
        command: &CommandAnswer,
    ) -> Result<(), String> {
        let hash = command
            .scene_sha256
            .as_ref()
            .filter(|_| command.state == CommandState::Done)
            .ok_or("No saved scene available")?;
        self.transfers
            .download_scene(hash, &target.path, target.overwrite)
            .await
            .map_err(format::error)?;
        Ok(())
    }

    async fn command_result(
        &self,
        id: &SessionId,
        outcome: WaitOutcome<CommandAnswer>,
        purpose: Purpose,
        until: Instant,
    ) -> Answer {
        let command = match outcome {
            WaitOutcome::StillRunning(latest) => {
                let cid = &latest.command_id;
                let again = format::lookup(id, cid);
                let mut message = format!("command {cid} still pending or running. Check {again}");
                if let Purpose::Submit(Some(_)) = purpose {
                    message.push_str(&resume_save(&latest));
                }
                return Ok(format::text(message));
            }
            WaitOutcome::Finished(command) => command,
        };
        let mut message = format::command(id, &command);
        let mut failed =
            matches!(purpose, Purpose::Submit(_)) && command.state != CommandState::Done;
        if let Purpose::Submit(Some(target)) = purpose {
            match self.download_save(&target, &command).await {
                Ok(()) => {
                    let _ = write!(message, "\ndownloaded to {}", target.path.display());
                }
                Err(error) => {
                    failed = true;
                    let _ = write!(
                        message,
                        "\nNot downloaded: {error}.{}",
                        resume_save(&command)
                    );
                }
            }
        }
        let images = pictures::collect(&self.api, &command, id, until, &mut message).await;
        let mut result = format::text(message);
        result.content.extend(images);
        result.is_error = Some(failed);
        Ok(result)
    }
}

fn resume_save(command: &CommandAnswer) -> String {
    format!(
        "\nTo resume the download, retry save_session with the same download_to, command_id='{}' and generation={}",
        command.command_id, command.generation
    )
}
