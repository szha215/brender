#![forbid(unsafe_code)]

use std::{env, process::ExitCode};

use brender_client::{BrenderApi, ClientConfig, ClientError, ConfigProblem, DoctorMode};
use clap::Parser;

use args::{Cli, Command};
use output::{Exit, Report, diagnostic};

mod args;
mod commands;
mod frames;
mod output;

type Result<T = Report> = std::result::Result<T, ClientError>;

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) if error.use_stderr() => {
            diagnostic(error.to_string().trim_end());
            return Exit::Usage.into();
        }
        Err(help) => {
            return if help.print().is_ok() {
                Exit::Done
            } else {
                Exit::Failed
            }
            .into();
        }
    };
    execute(cli)
}

#[tokio::main(flavor = "current_thread")]
async fn execute(cli: Cli) -> ExitCode {
    tokio::select! {
        result = run(cli.command, &cli.output, cli.config, cli.api_url) => cli.output.finish(result),
        signal = tokio::signal::ctrl_c() => {
            if let Err(error) = signal {
                return cli.output.finish(Err(error.into()));
            }
            diagnostic("brender: interrupted. Submitted jobs and sessions may still be running.");
            Exit::Interrupted.into()
        }
    }
}

async fn run(
    command: Command,
    flags: &args::Output,
    path: Option<String>,
    url: Option<String>,
) -> Result {
    let connect = || {
        if path.as_deref().is_some_and(|s| s.trim().is_empty()) {
            return Err(ClientError::from(ConfigProblem::ReadConfig));
        }
        if url.as_deref().is_some_and(|s| s.trim().is_empty()) {
            return Err(ClientError::from(ConfigProblem::InvalidUrl));
        }
        let config = ClientConfig::from_environment(|name| match name {
            "BRENDER_CONFIG" if path.is_some() => path.clone(),
            "BRENDER_API_URL" if url.is_some() => url.clone(),
            _ => env::var(name).ok(),
        })?;
        Ok((BrenderApi::new(config.clone())?, config))
    };
    match command {
        Command::Init(init) => commands::init::run(init, url, path),
        Command::Doctor { offline } => {
            let mode = if offline {
                DoctorMode::Offline
            } else {
                DoctorMode::Online
            };
            commands::doctor::run(connect().map(|(api, _)| api), mode).await
        }
        Command::Pools => commands::pools::run(&connect()?.0).await,
        Command::Scene(scene) => commands::scenes::run(&connect()?.0, scene).await,
        Command::Job(job) => {
            let (api, config) = connect()?;
            commands::jobs::run(&api, &config, flags, job).await
        }
        Command::Session(session) => {
            let (api, config) = connect()?;
            commands::sessions::run(&api, &config, flags, session).await
        }
    }
}
