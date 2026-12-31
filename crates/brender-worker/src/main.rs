#![forbid(unsafe_code)]

use std::{
    env,
    path::{self, Path, PathBuf},
    process::ExitCode,
};

use brender_protocol::{redact::redact_text, worker::WorkerEndReason};
use brender_worker::{Error, api::Config, blender_process::RunnerConfig, run_with_signal};
use tokio::signal::unix::{SignalKind, signal};

const USAGE_EXIT: u8 = 3;

fn resolve_runner_script(dir: &Path) -> Option<PathBuf> {
    let abs_dir = path::absolute(dir).ok()?;
    [
        abs_dir.join("start.py"),
        abs_dir.join("__main__.py"),
        abs_dir.join("brender_runner").join("__main__.py"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

#[tokio::main]
async fn main() -> ExitCode {
    let Ok(terminate) = signal(SignalKind::terminate()) else {
        eprintln!("could not install SIGTERM handler");
        return ExitCode::FAILURE;
    };
    let Ok(config) = Config::from_environment() else {
        eprintln!("invalid worker configuration");
        return ExitCode::from(USAGE_EXIT);
    };
    let mut runner = RunnerConfig::default();
    if let Some(bin) = env::var_os("BRENDER_BLENDER_BIN").filter(|v| !v.is_empty()) {
        runner.executable = PathBuf::from(bin);
    }
    if let Some(dir) = env::var_os("BRENDER_RUNNER_DIR").filter(|v| !v.is_empty()) {
        let Some(script) = resolve_runner_script(&PathBuf::from(dir)) else {
            eprintln!("invalid BRENDER_RUNNER_DIR: missing start.py or __main__.py");
            return ExitCode::from(USAGE_EXIT);
        };
        runner.script = script;
    }
    match run_with_signal(config, runner, terminate).await {
        Ok(WorkerEndReason::Crashed) => ExitCode::FAILURE,
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", redact_text(&error.to_string()));
            if matches!(error, Error::Config) {
                ExitCode::from(USAGE_EXIT)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::resolve_runner_script;

    #[test]
    fn resolve_runner_script_absolutizes_relative_runner_dir()
    -> Result<(), Box<dyn std::error::Error>> {
        let found = resolve_runner_script(Path::new("../../runtime/blender"))
            .ok_or("expected runner script in ../../runtime/blender")?;
        assert!(found.is_absolute());
        assert!(found.is_file());
        let nested = resolve_runner_script(Path::new("../../runtime/blender/brender_runner"))
            .ok_or("expected runner script in ../../runtime/blender/brender_runner")?;
        assert!(nested.is_absolute());
        assert!(nested.is_file());
        Ok(())
    }
}
