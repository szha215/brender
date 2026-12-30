use brender_client::{
    BrenderApi, ClientConfig, ClientError, Placed, PlacementDefault, SettleMode, WaitOutcome,
    session_ended,
};
use brender_protocol::client::{SessionAnswer, SessionRequest, SessionState};
use serde_json::json;
use std::collections::HashSet;

use super::{WAIT_BUDGET, mutation_api};
use crate::{
    Result,
    args::{Output, Session, Start},
    output::{Exit, Recovery, Report, cost, diagnostic},
};

mod command;
mod stop;

pub async fn run(
    api: &BrenderApi,
    config: &ClientConfig,
    flags: &Output,
    session: Session,
) -> Result {
    match session {
        Session::Start(args) => start(api, config, flags, args).await,
        Session::Run(args) => command::execute(api, args).await,
        Session::Save {
            session_id,
            generation,
            id,
        } => command::save(api, &session_id, generation, id).await,
        Session::Result {
            session_id,
            command,
            to,
        } => command::outcome(api, &session_id, (&command).into(), to).await,
        Session::List | Session::Status { session_id: None } => list(api).await,
        Session::Status {
            session_id: Some(id),
        } => Ok(describe(&api.session_status(&id).await?)),
        Session::Stop {
            session_id,
            download_to,
            overwrite,
        } => stop::run(api, &session_id, download_to.as_deref(), overwrite).await,
    }
}

async fn list(api: &BrenderApi) -> Result {
    let mut sessions = Vec::new();
    let mut lines = Vec::new();
    let mut seen = HashSet::new();
    let mut page = None;
    loop {
        let list = api.list_sessions(None, page.as_deref()).await?;
        for mut item in list.sessions {
            if session_ended(item.state) {
                continue;
            }
            if item.cost.is_none() {
                match api.session_status(&item.session_id).await {
                    Ok(current) if current.session_id != item.session_id => {
                        return Err(ClientError::Json);
                    }
                    Ok(current) if session_ended(current.state) => continue,
                    Ok(current) => {
                        item.state = current.state;
                        item.pool = current.pool;
                        item.cost = Some(current.cost);
                    }
                    Err(ClientError::NotFound) => {}
                    Err(error) => return Err(error),
                }
            }
            let charges = item
                .cost
                .as_ref()
                .map_or_else(|| "cost unavailable".to_owned(), |value| cost(value, true));
            lines.push(format!(
                "{}  {}  pool {}  {charges}",
                item.session_id, item.state, item.pool
            ));
            sessions.push(item);
        }
        let Some(next) = list.next_page else { break };
        if !seen.insert(next.clone()) {
            return Err(ClientError::Json);
        }
        page = Some(next);
    }
    if lines.is_empty() {
        lines.push("No open sessions".into());
    }
    Ok(Report::new(json!({"sessions":sessions}), lines.join("\n")))
}

fn describe(answer: &SessionAnswer) -> Report {
    let mut text = format!(
        "{}  {}  pool {}  generation {}  {}",
        answer.session_id,
        answer.state,
        answer.pool,
        answer.generation,
        cost(&answer.cost, !session_ended(answer.state))
    );
    if let Some(save) = &answer.last_save {
        text.push_str("\nLast save: ");
        text.push_str(save.scene_sha256.as_ref());
    }
    let mut report = Report::new(json!(answer), text);
    if matches!(answer.state, SessionState::Lost | SessionState::Refused) {
        report.exit = Exit::Failed;
    }
    report
}

async fn start(api: &BrenderApi, config: &ClientConfig, flags: &Output, args: Start) -> Result {
    let (placement, key) = args
        .create
        .resolve(api, config, PlacementDefault::UseConfig, flags)
        .await?;
    let scene_sha256 = if args.blank {
        super::scenes::resolve_blank(api, flags).await?
    } else {
        let scene = args.scene.as_deref().ok_or(ClientError::InvalidRequest)?;
        super::scenes::resolve(api, scene, flags).await?
    };
    let mut request = SessionRequest {
        scene_sha256,
        pool: None,
        provider: None,
        region: None,
        gpu: None,
        minutes: args.minutes,
        allow_scripts: args.allow_scripts,
        label: args.label,
    };
    if let Some(place) = placement {
        request
            .set_placement(place)
            .map_err(|_| ClientError::InvalidRequest)?;
    }
    let opened = match mutation_api(api).start_session(&request, &key).await {
        Ok(answer) => answer,
        Err(error) => return Ok(Report::mutation_error(&error, Recovery::Creation(&key))),
    };
    diagnostic(opened.session_id.as_ref());
    if args.no_wait
        || session_ended(opened.state)
        || (!opened.stop_asked && matches!(opened.state, SessionState::Ready | SessionState::Busy))
    {
        return opened_report(WaitOutcome::Finished(opened));
    }
    let id = &opened.session_id;
    let result = api
        .wait_for_session(id, SettleMode::UntilOpen, WAIT_BUDGET, |s| {
            flags.progress(&format!("Session {} is {}", s.session_id, s.state));
        })
        .await;
    match result {
        Ok(settled) => opened_report(settled),
        Err(error) => Ok(Report::resume(
            &error,
            &format!("brender session status {id}"),
            &[("session_id", id.as_ref())],
        )),
    }
}

fn opened_report(result: WaitOutcome<SessionAnswer>) -> Result {
    match result {
        WaitOutcome::Finished(answer) => {
            let mut report = describe(&answer);
            if session_ended(answer.state) {
                report.exit = Exit::Failed;
            }
            Ok(report)
        }
        WaitOutcome::StillRunning(answer) => {
            let mut report = describe(&answer);
            report.exit = Exit::Unavailable;
            report.insert(
                "recovery",
                json!(format!("brender session status {}", answer.session_id)),
            )?;
            report.diagnostics.push(format!(
                "brender: session still opening. Check brender session status {}",
                answer.session_id
            ));
            Ok(report)
        }
    }
}
