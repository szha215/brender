use crate::{
    args::{Host, LocalPool, Output, Worker},
    load_config,
    output::{Exit, OutputMode, Report, diagnostic},
};
use brender_client::BrenderApi;
use brender_host::{
    Error, Result,
    metal_app::{BUNDLE_ID, MetalBlenderApp, source_app, state_dir},
    runner::{self, HostConfig},
    runner_files::{Staged, locate_runner},
    state::set_locally_paused,
};
use brender_protocol::worker::WorkerEndReason;
use brender_worker::{api::Config, blender_process::RunnerConfig};
use std::{env, path::PathBuf, process::ExitCode};

pub async fn host(
    command: Host,
    output: &Output,
    path: Option<&str>,
    url: Option<&str>,
) -> ExitCode {
    let result = match command {
        Host::Pause(local) => pause(&local, true).map(Some),
        Host::Resume(local) => pause(&local, false).map(Some),
        Host::Run {
            local,
            blender_app,
            runner,
            keep_awake,
            pause_file,
        } => {
            async {
                let api = BrenderApi::new(load_config(path, url)?)?;
                let config = HostConfig {
                    pool: local.pool,
                    state_dir: state_dir(local.state_dir.as_deref())?,
                    source_app: blender_app,
                    runner_dir: runner,
                    keep_awake,
                    pause_file,
                };
                runner::run(&api, &config).await?;
                Ok(None)
            }
            .await
        }
    };
    output.finish(
        match result {
            Ok(report) => Ok(report),
            Err(Error::Api(e)) => Err(e),
            Err(e) => Ok(Some(Report::problem(
                Exit::Failed,
                "host_error",
                &e.to_string(),
            ))),
        },
        OutputMode::Single,
    )
}

fn pause(local: &LocalPool, paused: bool) -> Result<Report> {
    let pool = &local.pool;
    let dir = state_dir(local.state_dir.as_deref())?;
    set_locally_paused(&dir, pool, paused)?;
    let status = if paused { "paused" } else { "resumed" };
    Ok(Report::new(
        serde_json::json!({"pool":pool,"paused":paused}),
        format!("pool {pool}: {status} on this Mac"),
    ))
}

pub async fn worker(command: Worker) -> ExitCode {
    match start(command).await {
        Ok(WorkerEndReason::Crashed) => Exit::Failed,
        Ok(_) => Exit::Done,
        Err(e) => {
            diagnostic(&format!("brender worker: {e}"));
            match e {
                Error::Worker(brender_worker::Error::Config) | Error::Invalid(_) => Exit::Usage,
                _ => Exit::Failed,
            }
        }
    }
    .into()
}

async fn start(command: Worker) -> Result<WorkerEndReason> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    let config = Config::from_environment()?;
    let staged;
    let runner = match command {
        Worker::Run => {
            let mut runner = RunnerConfig::default();
            if let Some(bin) = env::var_os("BRENDER_BLENDER_BIN") {
                runner.executable = bin.into();
            }
            if env::var_os("BRENDER_RUNNER_DIR").is_some() || !runner.script.is_file() {
                staged = Staged::new(&locate_runner(None)?)?;
                runner.script.clone_from(&staged.entry);
            }
            runner
        }
        Worker::Metal => {
            if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
                return Err(Error::Invalid("Metal requires Apple Silicon macOS"));
            }
            let app = env::var_os("BRENDER_BLENDER_APP").map(PathBuf::from);
            let state = env::var_os("BRENDER_STATE_DIR").map(PathBuf::from);
            let metal = MetalBlenderApp::new(
                &source_app(app.as_deref())?,
                &state_dir(state.as_deref())?,
                BUNDLE_ID,
            )?;
            let source = locate_runner(None)?;
            tokio::select! {
                biased;
                _=terminate.recv()=>return Ok(WorkerEndReason::Maintenance),
                result=metal.runner(&source)=>result?
            }
        }
    };
    Ok(brender_worker::run_with_signal(config, runner, terminate).await?)
}
