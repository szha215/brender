use std::fmt::Write;

use brender_client::{BrenderApi, Check, ClientError, ConfigProblem, DoctorMode, DoctorReport};
use serde_json::json;

use crate::{
    Result,
    output::{Exit, Report},
};

pub async fn run(api: Result<BrenderApi>, mode: DoctorMode) -> Result {
    let doctor = match api {
        Ok(api) => api.doctor(mode).await,
        Err(ClientError::InvalidConfig(problem)) => DoctorReport::from_config_problem(&problem),
        Err(ClientError::InsecureUrl) => {
            let mut report = DoctorReport::from_config_problem(&ConfigProblem::InvalidUrl);
            if let Some(config) = report.checks.first_mut() {
                config.hint = Some(ClientError::InsecureUrl.to_string());
            }
            report
        }
        Err(error) => return Err(error),
    };
    let mut text = String::new();
    let mut exit = Exit::Done;
    for check in &doctor.checks {
        let (label, result) = describe(&check.status);
        if result != Exit::Done {
            exit = result;
        }
        let _ = writeln!(text, "{:<10} {label}", check.id);
        if let Some(hint) = &check.hint {
            for line in hint.lines() {
                let _ = writeln!(text, "  {line}");
            }
        }
    }
    let mut report = Report::new(
        json!({"ok": exit == Exit::Done, "checks": doctor.checks, "warnings": doctor.warnings}),
        text,
    );
    report.exit = exit;
    Ok(report)
}

fn describe(check: &Check) -> (String, Exit) {
    match check {
        Check::Skipped => ("skipped".into(), Exit::Done),
        Check::Valid => ("valid".into(), Exit::Done),
        Check::Health { worker_protocols } => {
            let protocols = worker_protocols
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            (format!("healthy, worker protocols {protocols}"), Exit::Done)
        }
        Check::Pools {
            configured,
            ready,
            paused,
        } => (
            format!("{ready} of {configured} ready, paused {paused}"),
            Exit::Done,
        ),
        Check::Unauthorized | Check::Forbidden => ("authentication failed".into(), Exit::Usage),
        Check::InvalidConfig => ("invalid configuration".into(), Exit::Usage),
        Check::InvalidTargets => ("invalid targets".into(), Exit::Usage),
        Check::Unreachable | Check::Unavailable => {
            ("service unavailable".into(), Exit::Unavailable)
        }
        Check::NotFound => ("endpoint not found".into(), Exit::Failed),
        Check::InvalidResponse => ("invalid service response".into(), Exit::Failed),
    }
}
