#![forbid(unsafe_code)]

use brender_protocol::{types::ApiToken, worker::WorkerEndReason};
use brender_worker::{Error, Result, api::Config, blender_process::RunnerConfig, run};
use std::{env, process::ExitCode};

fn config() -> Result<Config> {
    let required = |name| env::var(name).map_err(|_| Error::Config);
    let mut config = Config::new(
        required("BRENDER_API_URL")?,
        required("BRENDER_WORKER_ID")?.parse()?,
        ApiToken::new(required("BRENDER_START_TOKEN")?),
    );
    if let Some(value) = env::var_os("BRENDER_WORKER_IDENTITY_AUDIENCE") {
        config.identity_audience = Some(value.into_string().map_err(|_| Error::Config)?);
    } else if env::var_os("CLOUD_RUN_EXECUTION").is_some() {
        config.identity_audience = Some(config.url.clone());
    }
    Ok(config)
}

#[tokio::main]
async fn main() -> ExitCode {
    let Ok(config) = config() else {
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
