use std::{
    fmt::Write,
    io,
    path::{Path, PathBuf},
};

use brender_client::{
    BrenderApi, ClientError, Overwrite, PictureDelivery, WaitOutcome, command_ended,
    workflow::CommandWatch,
};
use brender_protocol::{
    MAX_CODE_BYTES,
    client::{CommandAnswer, CommandRequest, CommandState, PictureAnswer},
    types::{OperationId, PictureName, Positive, SessionId},
    wire::{CommandKind, PreviewSettingsIn, RenderSettingsIn},
};
use serde_json::json;
use tokio::{fs, io::AsyncReadExt};

use crate::{
    Result,
    args::{Run, render},
    commands::{WAIT_BUDGET, mutation_api, operation_id},
    output::{Exit, Recovery, Report, diagnostic},
};

pub async fn execute(api: &BrenderApi, args: Run) -> Result {
    let mut code = args.code.unwrap_or_default().into_bytes();
    if let Some(path) = args.code_file {
        fs::File::open(path)
            .await?
            .take(MAX_CODE_BYTES as u64 + 1)
            .read_to_end(&mut code)
            .await?;
    }
    if code.len() > MAX_CODE_BYTES {
        return Ok(Report::problem(
            Exit::Usage,
            "invalid_code",
            "code exceeds 256 KiB",
        ));
    }
    let Ok(code) = String::from_utf8(code) else {
        return Ok(Report::problem(
            Exit::Usage,
            "invalid_code",
            "code must be UTF-8",
        ));
    };
    let request = CommandRequest {
        command_id: operation_id(args.id)?,
        generation: args.generation,
        kind: CommandKind::Run,
        code,
        preview: args.render.map(|frames| PreviewSettingsIn {
            frames: frames.0,
            render: RenderSettingsIn {
                camera: args.camera,
                format: args.format,
                ..render(args.resolution, args.samples)
            },
        }),
        timeout_seconds: None,
    };
    let result = mutation_api(api)
        .submit_command(&args.session_id, &request, None)
        .await;
    submitted(api, &args.session_id, &request.command_id, result, args.to).await
}

pub async fn save(
    api: &BrenderApi,
    session: &SessionId,
    generation: Positive,
    id: Option<OperationId>,
) -> Result {
    let id = operation_id(id)?;
    let result = mutation_api(api)
        .save_session(session, id.clone(), generation)
        .await;
    submitted(api, session, &id, result, None).await
}

async fn submitted(
    api: &BrenderApi,
    session: &SessionId,
    id: &OperationId,
    result: Result<CommandAnswer>,
    to: Option<PathBuf>,
) -> Result {
    let answer = match result {
        Ok(answer) => answer,
        Err(error) => {
            return Ok(Report::mutation_error(
                &error,
                Recovery::Command(id.as_ref()),
            ));
        }
    };
    diagnostic(id.as_ref());
    match outcome(api, session, (&answer).into(), to).await {
        Ok(report) => Ok(report),
        Err(error) => Ok(Report::resume(
            &error,
            &format!("brender session result {session} {id}"),
            &[
                ("session_id", session.as_ref()),
                ("command_id", id.as_ref()),
            ],
        )),
    }
}

pub async fn outcome(
    api: &BrenderApi,
    session: &SessionId,
    watch: CommandWatch<'_>,
    to: Option<PathBuf>,
) -> Result {
    let result = api
        .wait_for_command_until(session, watch, WAIT_BUDGET, PictureDelivery::Inline)
        .await?;
    let (mut answer, exit) = match result {
        WaitOutcome::StillRunning(answer) => (answer, Exit::Unavailable),
        WaitOutcome::Finished(answer) if answer.state == CommandState::Done => (answer, Exit::Done),
        WaitOutcome::Finished(answer) => (answer, Exit::Failed),
    };
    let mut text = format!(
        "{}  {}  sequence {}  generation {}",
        answer.command_id, answer.state, answer.sequence, answer.generation
    );
    for line in answer.output.lines().chain(answer.error.lines()) {
        let _ = write!(text, "\n  | {line}");
    }
    if let Some(hash) = &answer.scene_sha256 {
        let _ = write!(text, "\nSaved scene: {hash}");
    }
    let pictures = std::mem::take(&mut answer.pictures);
    answer.code.clear();
    let mut data = json!(answer);
    let fields = data.as_object_mut().ok_or(ClientError::Json)?;
    fields.remove("pictures");
    fields.remove("code");
    let mut report = Report::new(data, text);
    report.exit = exit;
    let folder = to.unwrap_or_else(|| PathBuf::from(session.as_ref()));
    let mut files = Vec::new();
    let mut errors = Vec::new();
    for picture in pictures {
        match download(api, &folder, answer.sequence, picture).await {
            Ok(file) => {
                let _ = write!(report.text, "\nPicture: {}", file.display());
                files.push(file);
            }
            Err(error) => {
                report.exit = Exit::Failed;
                errors.push(error.to_string());
                report
                    .diagnostics
                    .push(format!("brender: picture download failed ({error})"));
            }
        }
    }
    if !errors.is_empty() {
        report.insert("pictures_not_fetched", json!(errors.join(", ")))?;
    }
    report.insert("files", json!(files))?;
    if !command_ended(answer.state) || !errors.is_empty() {
        let hint = format!("brender session result {session} {}", answer.command_id);
        report.insert("recovery", json!(hint))?;
        report
            .diagnostics
            .push(format!("brender: recover with {hint}"));
    }
    Ok(report)
}

async fn download(
    api: &BrenderApi,
    folder: &Path,
    sequence: Positive,
    picture: PictureAnswer,
) -> Result<PathBuf> {
    let name = PictureName::try_from(picture.name).map_err(|_| ClientError::Json)?;
    let path = folder.join(format!("{sequence}-{name}"));
    if let Some(data) = picture.data {
        picture
            .download
            .verify(data.expose().as_ref())
            .map_err(|_| ClientError::IntegrityMismatch)?;
        return tokio::task::spawn_blocking(move || {
            prepare_folder(path.parent().ok_or(ClientError::InvalidRequest)?)?;
            crate::commands::write_file(&path, data.expose().as_ref(), Overwrite::Refuse)?;
            Ok(path)
        })
        .await
        .map_err(io::Error::other)?;
    }
    let folder = folder.to_owned();
    tokio::task::spawn_blocking(move || prepare_folder(&folder))
        .await
        .map_err(io::Error::other)??;
    api.download(&picture.download, &path, Overwrite::Refuse)
        .await?;
    Ok(path)
}

fn prepare_folder(folder: &Path) -> Result<()> {
    let folder = folder.components().as_path();
    if let Err(error) = std::fs::create_dir_all(folder)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error.into());
    }
    if !std::fs::symlink_metadata(folder)?.is_dir() {
        return Err(ClientError::DestinationExists);
    }
    Ok(())
}
