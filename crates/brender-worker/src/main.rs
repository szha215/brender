#![forbid(unsafe_code)]

use brender_protocol::worker::WorkerEndReason;
use brender_worker::{api::Config, blender_process::RunnerConfig, run};
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let Ok(config) = Config::from_environment() else {
        eprintln!("invalid worker configuration");
        return ExitCode::from(2);
    };
    match run(config, RunnerConfig::default()).await {
        Ok(WorkerEndReason::Crashed) => ExitCode::FAILURE,
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
