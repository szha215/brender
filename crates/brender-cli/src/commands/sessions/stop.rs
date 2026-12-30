use std::{fmt::Write, io, path::Path};

use brender_client::{BrenderApi, ClientError, Overwrite, StopOutcome};
use brender_protocol::{
    client::{SessionAnswer, SessionState},
    types::SessionId,
};
use serde_json::json;

use super::describe;
use crate::{
    Result,
    commands::WAIT_BUDGET,
    output::{Exit, Report},
};

pub async fn run(
    api: &BrenderApi,
    id: &SessionId,
    to: Option<&Path>,
    overwrite: Overwrite,
) -> Result {
    if let Some(file) = to {
        match tokio::fs::symlink_metadata(file).await {
            Ok(meta) if !meta.is_file() || overwrite == Overwrite::Refuse => {
                return Err(ClientError::DestinationExists);
            }
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }
    let outcome = api.stop_and_reconcile(id, WAIT_BUDGET).await?;
    let (session, mut report) = reconcile(outcome)?;
    if let Some(file) = to {
        if brender_client::session_ended(session.state) {
            download(api, &session, &mut report, file, overwrite).await?;
        } else {
            report.insert("download_error", json!("Session is still stopping"))?;
        }
    }
    Ok(report)
}

fn reconcile(outcome: StopOutcome) -> Result<(SessionAnswer, Report)> {
    let (session, mut report, warnings) = match outcome {
        StopOutcome::Stopping { session, error } => {
            let mut report = describe(&session);
            let id = &session.session_id;
            report.exit = error
                .as_ref()
                .map_or(Exit::Unavailable, |e| e.class().into());
            if let Some(error) = error {
                report.diagnostics.push(format!("brender: {error}"));
            }
            report.diagnostics.push(format!(
                "brender: still stopping. Check brender session status {id}"
            ));
            return Ok((session, report));
        }
        StopOutcome::EndedUnverified { session, error } => {
            let mut report = describe(&session);
            report.exit = Exit::Failed;
            let mut warnings = vec![format!(
                "Could not verify changes after the last save ({error})"
            )];
            if !session.message.is_empty() {
                warnings.push(session.message.clone());
            }
            if session.state == SessionState::Lost {
                warnings.push("Session lost.".into());
            }
            (session, report, warnings)
        }
        StopOutcome::Ended {
            session,
            commands_since_save,
            lost_changes,
            warnings,
        } => {
            let mut report = describe(&session);
            if !lost_changes.is_empty() {
                report.exit = Exit::Failed;
            }
            for command in &commands_since_save {
                let _ = write!(
                    report.text,
                    "\n#{} {} {}",
                    command.sequence, command.kind, command.state
                );
            }
            report.insert("commands", json!(commands_since_save))?;
            report.insert("lost_changes", json!(lost_changes))?;
            let warnings = warnings.into_iter().map(String::from).collect();
            (session, report, warnings)
        }
    };
    for warning in &warnings {
        report
            .diagnostics
            .push(format!("brender: warning: {warning}"));
    }
    report.insert("warnings", json!(warnings))?;
    Ok((session, report))
}

async fn download(
    api: &BrenderApi,
    session: &SessionAnswer,
    report: &mut Report,
    file: &Path,
    overwrite: Overwrite,
) -> Result<()> {
    let Some(save) = &session.last_save else {
        report.exit = Exit::Failed;
        let message = "No confirmed save is available to download";
        report.insert("download_error", json!(message))?;
        let hint = "brender scene download <sha256> --to <FILE>";
        report.insert("recovery", json!(hint))?;
        report.diagnostics.push(format!(
            "brender: {message}. If you have a previous save hash, use {hint}"
        ));
        return Ok(());
    };
    let hash = &save.scene_sha256;
    let reason = if report.exit == Exit::Done {
        match api.download_scene(hash, file, overwrite).await {
            Ok(_) => {
                let _ = write!(report.text, "\nDownloaded {}", file.display());
                report.insert("downloaded_to", json!(file))?;
                return Ok(());
            }
            Err(error) => error.to_string(),
        }
    } else {
        "Final changes could not be confirmed".to_owned()
    };
    report.exit = Exit::Failed;
    let hint = format!("brender scene download {hash} --to <FILE>");
    report.insert("download_error", json!(reason))?;
    report.insert("recovery", json!(hint))?;
    report.diagnostics.push(format!(
        "brender: {reason}. Recover the last confirmed save with {hint}"
    ));
    Ok(())
}
