use std::{
    fmt::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use brender_client::{
    BrenderApi, ClientConfig, ClientError, Overwrite, Placed, PlacementDefault, WaitOutcome,
};
use brender_protocol::{
    client::{JobAnswer, JobRequest, JobState, RetryRequest},
    types::JobId,
    wire::RenderSettingsIn,
};
use serde_json::json;

use super::{WAIT_BUDGET, mutation_api};
use crate::{
    Result,
    args::{Job, Output, Submit, render},
    output::{Exit, Recovery, Report, cost, diagnostic},
};

pub async fn run(api: &BrenderApi, config: &ClientConfig, flags: &Output, job: Job) -> Result {
    match job {
        Job::Submit(args) => submit(api, config, flags, args).await,
        Job::Status { job_id } => Ok(describe(&api.job_status(&job_id).await?)),
        Job::Cancel { job_id } => {
            let answer = api.cancel_job(&job_id).await?;
            let mut report = describe(&answer);
            if answer.state == JobState::Cancelled {
                report.exit = Exit::Done;
            }
            Ok(report)
        }
        Job::Retry { job_id, create } => {
            let (placement, key) = create
                .resolve(api, config, PlacementDefault::KeepOriginal, flags)
                .await?;
            let mut request = RetryRequest {
                pool: None,
                provider: None,
                region: None,
                gpu: None,
                auto: None,
            };
            if let Some(place) = placement {
                request
                    .set_placement(place)
                    .map_err(|_| ClientError::InvalidRequest)?;
            }
            match mutation_api(api)
                .retry_job(&job_id, &key, Some(&request))
                .await
            {
                Ok(answer) => Ok(describe(&answer)),
                Err(error) => Ok(Report::mutation_error(&error, Recovery::Creation(&key))),
            }
        }
        Job::Wait {
            job_id,
            timeout,
            to,
            overwrite,
        } => wait(api, &job_id, timeout, to.as_deref(), overwrite, |_| {}).await,
        Job::Download {
            job_id,
            to,
            overwrite,
        } => download(api, &job_id, &to, overwrite).await,
    }
}

async fn submit(api: &BrenderApi, config: &ClientConfig, flags: &Output, args: Submit) -> Result {
    if let Some(folder) = &args.to
        && folder.try_exists()?
        && !folder.is_dir()
    {
        return Err(ClientError::DestinationExists);
    }
    let (placement, key) = args
        .create
        .resolve(api, config, PlacementDefault::UseConfig, flags)
        .await?;
    let mut request = JobRequest {
        pool: None,
        provider: None,
        region: None,
        gpu: None,
        scene_sha256: super::scenes::resolve(api, &args.scene, flags).await?,
        frames: args.frames.0,
        render: RenderSettingsIn {
            camera: args.camera,
            format: Some(args.format),
            ..render(args.resolution, args.samples)
        },
        allow_scripts: args.allow_scripts,
        frame_timeout_seconds: None,
        label: None,
    };
    if let Some(place) = placement {
        request
            .set_placement(place)
            .map_err(|_| ClientError::InvalidRequest)?;
    }
    let answer = match mutation_api(api).submit_job(&request, &key).await {
        Ok(answer) => answer,
        Err(error) => return Ok(Report::mutation_error(&error, Recovery::Creation(&key))),
    };
    if !args.wait {
        return Ok(describe(&answer));
    }
    diagnostic(answer.job_id.as_ref());
    let mut progress = progress(flags);
    progress(&answer);
    wait(
        api,
        &answer.job_id,
        args.timeout,
        args.to.as_deref(),
        args.overwrite,
        progress,
    )
    .await
}

fn progress(flags: &Output) -> impl FnMut(&JobAnswer) {
    let mut last = String::new();
    move |job| {
        let message = match job.state {
            JobState::Queued | JobState::Creating => "waiting".to_owned(),
            JobState::Running => format!("running {}/{} frames", job.frames.done, job.frames.total),
            _ => return,
        };
        if message != last {
            flags.progress(&message);
            last = message;
        }
    }
}

fn describe(job: &JobAnswer) -> Report {
    let mut text = format!(
        "{}  {}  pool {}  {}/{} frames  {}",
        job.job_id,
        job.state,
        job.pool,
        job.frames.done,
        job.frames.total,
        cost(&job.cost, !job.state.ended())
    );
    if let Some(failure) = &job.failure {
        let _ = write!(text, "\nFailed: {}", failure.reason);
    }
    if let Some(reason) = job.waiting {
        let _ = write!(text, "\nWaiting: {reason}");
    }
    let mut report = Report::new(json!(job), text);
    if matches!(job.state, JobState::Failed | JobState::Cancelled) {
        report.exit = Exit::Failed;
    }
    report
}

fn resume_hint(action: &str, id: &JobId, to: Option<&Path>, overwrite: Overwrite) -> String {
    let command = format!("brender {action} {id}");
    let Some(dir) = to else { return command };
    let mut path = brender_protocol::redact::redact_text(&dir.to_string_lossy());
    let separator = if path.starts_with('-') { '=' } else { ' ' };
    let safe = |b: u8| b.is_ascii_alphanumeric() || b"/._-".contains(&b);
    if !path.bytes().all(safe) {
        path = format!("'{}'", path.replace('\'', r"'\''"));
    }
    let flag = match overwrite {
        Overwrite::Replace => " --overwrite",
        Overwrite::Refuse => "",
    };
    format!("{command} --to{separator}{path}{flag}")
}

async fn download(api: &BrenderApi, id: &JobId, dir: &Path, overwrite: Overwrite) -> Result {
    match api
        .download_job_frames_with_status(id, dir, overwrite)
        .await
    {
        Ok((status, files)) => downloaded(&status, &files, dir),
        Err(error) => Ok(Report::resume(
            &error,
            &resume_hint("download", id, Some(dir), overwrite),
            &[("job_id", id.as_ref())],
        )),
    }
}

fn downloaded(job: &JobAnswer, files: &[PathBuf], dir: &Path) -> Result {
    let mut report = describe(job);
    if job.state != JobState::Succeeded
        || i64::from(job.frames.done) != i64::from(job.frames.total)
        || i64::try_from(files.len()).ok() != Some(i64::from(job.frames.total))
    {
        report.exit = Exit::Failed;
    }
    let _ = write!(
        report.text,
        "\nDownloaded {} frames to {}",
        files.len(),
        dir.display()
    );
    report.insert("files", json!(files))?;
    report.insert("frames_total", json!(job.frames.total))?;
    Ok(report)
}

async fn wait(
    api: &BrenderApi,
    id: &JobId,
    timeout: Option<u64>,
    to: Option<&Path>,
    overwrite: Overwrite,
    progress: impl FnMut(&JobAnswer),
) -> Result {
    let budget = timeout.map_or(WAIT_BUDGET, Duration::from_secs);
    let job = match api.wait_for_job_with_progress(id, budget, progress).await {
        Err(error) => {
            return Ok(Report::resume(
                &error,
                &resume_hint("wait", id, to, overwrite),
                &[("job_id", id.as_ref())],
            ));
        }
        Ok(WaitOutcome::Finished(job)) => job,
        Ok(WaitOutcome::StillRunning(job)) => {
            let mut report = describe(&job);
            report.exit = Exit::Unavailable;
            let hint = resume_hint("wait", id, to, overwrite);
            report.insert("recovery", json!(hint))?;
            report
                .diagnostics
                .push(format!("brender: wait timed out. Resume with {hint}"));
            return Ok(report);
        }
    };
    if let Some(dir) = to {
        if i64::from(job.frames.done) == 0 {
            return downloaded(&job, &[], dir);
        }
        return download(api, id, dir, overwrite).await;
    }
    Ok(describe(&job))
}
