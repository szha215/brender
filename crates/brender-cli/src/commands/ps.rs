use std::io::{self, Write};

use brender_client::{BrenderApi, ClientError};
use brender_protocol::{
    client::fleet::{ActiveWork, FleetEvent, FleetSnapshot, HostActivity, WorkerActivity},
    redact::redact_text,
};
use futures_util::TryStreamExt;
use serde_json::json;

use crate::{Result, args::Output, output::Report};

pub async fn run(api: &BrenderApi, flags: &Output, watch: bool) -> Result<Option<Report>> {
    let result = if watch {
        stream(api, flags).await.map(|()| None)
    } else {
        api.fleet()
            .await
            .map(|snapshot| Some(Report::new(json!(snapshot), table(&snapshot))))
    };
    match result {
        Err(error @ ClientError::NotFound) => {
            let route = if watch {
                "/v1/fleet/events"
            } else {
                "/v1/fleet"
            };
            Ok(Some(Report::problem(
                error.class().into(),
                "fleet_unavailable",
                &format!(
                    "This server does not expose fleet telemetry at {route} yet. Try brender pools and brender session list."
                ),
            )))
        }
        other => other,
    }
}

async fn stream(api: &BrenderApi, flags: &Output) -> Result<()> {
    let mut events = api.fleet_events(None).await?;
    while let Some(envelope) = events.try_next().await? {
        let line = if flags.json || flags.compact {
            let mut data = json!(envelope);
            flags.prepare_json(&mut data);
            data.to_string()
        } else {
            redact_text(&match &envelope.event {
                FleetEvent::Snapshot(snapshot) => table(snapshot),
                FleetEvent::HostUpdated(host) => format!("Host {}", host_row(host)),
                FleetEvent::WorkerUpdated(worker) => format!("Worker {}", worker_row(worker)),
                FleetEvent::Heartbeat { observed_at } => format!("Heartbeat {observed_at}"),
            })
        };
        writeln!(io::stdout().lock(), "{line}")?;
    }
    Ok(())
}

fn table(snapshot: &FleetSnapshot) -> String {
    let mut lines = Vec::new();
    if snapshot.paused {
        lines.push("Fleet paused".into());
    }
    if !snapshot.hosts.is_empty() {
        lines.push(format!(
            "{:<24} {:<16} {:<10} {:<21} WORKERS",
            "HOST", "POOL", "STATUS", "GPU"
        ));
        lines.extend(snapshot.hosts.iter().map(host_row));
    }
    if !snapshot.workers.is_empty() {
        lines.push(format!(
            "{:<24} {:<16} {:<14} WORK",
            "WORKER", "POOL", "STATE"
        ));
        lines.extend(snapshot.workers.iter().map(worker_row));
    }
    if snapshot.hosts.is_empty() && snapshot.workers.is_empty() {
        lines.push("No active hosts or workers".into());
    }
    lines.join("\n")
}

fn host_row(host: &HostActivity) -> String {
    format!(
        "{:<24} {:<16} {:<10} {:<21} {}/{}",
        host.host_id,
        host.pool,
        host.status.to_string(),
        host.gpu,
        host.active_workers,
        host.max_workers
    )
}

fn worker_row(worker: &WorkerActivity) -> String {
    let mut row = format!(
        "{:<24} {:<16} {}",
        worker.worker_id, worker.pool, worker.state
    );
    if let Some(work) = &worker.work {
        let (detail, label) = match work {
            ActiveWork::Job {
                job_id,
                label,
                current_frame,
                frames_done,
                frames_total,
            } => {
                let frame = current_frame.map_or_else(String::new, |n| format!(", frame {n}"));
                (
                    format!("{job_id} {frames_done}/{frames_total} frames{frame}"),
                    label,
                )
            }
            ActiveWork::Session {
                session_id,
                label,
                commands_run,
                idle_seconds,
                ..
            } => {
                let idle = idle_seconds.map_or_else(String::new, |n| format!(", idle {n}s"));
                let unit = if i64::from(*commands_run) == 1 {
                    "command"
                } else {
                    "commands"
                };
                (format!("{session_id} {commands_run} {unit}{idle}"), label)
            }
        };
        row = format!("{row:<56} {detail}");
        if let Some(label) = label {
            row.push(' ');
            row.push_str(label.as_ref());
        }
    }
    row
}
