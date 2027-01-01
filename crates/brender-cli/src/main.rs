#![forbid(unsafe_code)]

use std::{env, process::ExitCode};

use brender_client::{BrenderApi, ClientConfig, ClientError, ConfigProblem, DoctorMode};
use brender_mcp::McpError;
use clap::Parser;

use args::{Cli, ClientCommand, Command};
use output::{Exit, OutputMode, Report, diagnostic};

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
    match cli.command {
        Command::Server(args) => run_multi_thread(commands::server::run_server_cmd(args)),
        Command::Up(args) => run_multi_thread(commands::server::run_up_cmd(args)),
        Command::Mcp => {
            let runtime = build_current_thread();
            let Some(runtime) = runtime else {
                return Exit::Failed.into();
            };
            let exit = runtime.block_on(mcp(cli));
            runtime.shutdown_background();
            exit.into()
        }
        Command::Host(command) => {
            let Some(runtime) = build_current_thread() else {
                return Exit::Failed.into();
            };
            runtime.block_on(commands::local::host(
                command,
                &cli.output,
                cli.config.as_deref(),
                cli.api_url.as_deref(),
            ))
        }
        Command::Worker(command) => {
            let Some(runtime) = build_current_thread() else {
                return Exit::Failed.into();
            };
            runtime.block_on(commands::local::worker(command))
        }
        Command::Client(command) => {
            let Some(runtime) = build_current_thread() else {
                return Exit::Failed.into();
            };
            runtime.block_on(execute(*command, cli.output, cli.config, cli.api_url))
        }
    }
}

fn build_current_thread() -> Option<tokio::runtime::Runtime> {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => Some(runtime),
        Err(error) => {
            diagnostic(&format!("brender: {error}"));
            None
        }
    }
}

fn run_multi_thread(future: impl std::future::Future<Output = ExitCode>) -> ExitCode {
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(future),
        Err(error) => {
            diagnostic(&format!("brender: {error}"));
            Exit::Failed.into()
        }
    }
}

async fn execute(
    command: ClientCommand,
    output: args::Output,
    config: Option<String>,
    url: Option<String>,
) -> ExitCode {
    let mode = match command {
        ClientCommand::Ps { watch: true } => OutputMode::Stream,
        _ => OutputMode::Single,
    };
    tokio::select! {
        result = run(command, &output, config, url) => output.finish(result, mode),
        signal = tokio::signal::ctrl_c() => {
            if let Err(error) = signal {
                return output.finish(Err(error.into()), mode);
            }
            if mode == OutputMode::Single {
                diagnostic("brender: interrupted. Submitted jobs and sessions may still be running.");
            }
            Exit::Interrupted.into()
        }
    }
}

async fn mcp(cli: Cli) -> Exit {
    if cli.output.json || cli.output.compact || cli.output.quiet {
        diagnostic("brender mcp does not accept --json, --compact or --quiet");
        return Exit::Usage;
    }
    let config = match load_client_config(cli.config.as_deref(), cli.api_url.as_deref()) {
        Ok(config) => config,
        Err(error) => {
            diagnostic(&format!("brender mcp: {error}"));
            return Exit::Usage;
        }
    };
    match brender_mcp::serve_stdio(config).await {
        Ok(()) => Exit::Done,
        Err(error) => {
            diagnostic(&format!("brender mcp: {error}"));
            match error {
                McpError::Interrupted => Exit::Interrupted,
                McpError::Terminated => Exit::Terminated,
                McpError::Client(error) => error.class().into(),
                _ => Exit::Failed,
            }
        }
    }
}

fn load_config(path: Option<&str>, url: Option<&str>) -> Result<ClientConfig> {
    validate_config_overrides(path, url)?;
    ClientConfig::from_environment(|name| match name {
        "BRENDER_CONFIG" if path.is_some() => path.map(str::to_owned),
        "BRENDER_API_URL" if url.is_some() => url.map(str::to_owned),
        _ => env::var(name).ok(),
    })
}

fn load_client_config(path: Option<&str>, url: Option<&str>) -> Result<ClientConfig> {
    validate_config_overrides(path, url)?;
    let cwd = env::current_dir().ok();
    ClientConfig::from_environment_in(
        |name| match name {
            "BRENDER_CONFIG" if path.is_some() => path.map(str::to_owned),
            "BRENDER_API_URL" if url.is_some() => url.map(str::to_owned),
            _ => env::var(name).ok(),
        },
        cwd.as_deref(),
    )
}

fn validate_config_overrides(path: Option<&str>, url: Option<&str>) -> Result<()> {
    if path.is_some_and(|s| s.trim().is_empty()) {
        return Err(ClientError::from(ConfigProblem::ReadConfig));
    }
    if url.is_some_and(|s| s.trim().is_empty()) {
        return Err(ClientError::from(ConfigProblem::InvalidUrl));
    }
    Ok(())
}

async fn run(
    command: ClientCommand,
    flags: &args::Output,
    path: Option<String>,
    url: Option<String>,
) -> Result<Option<Report>> {
    let connect = || {
        let config = load_client_config(path.as_deref(), url.as_deref())?;
        Ok((BrenderApi::new(config.clone())?, config))
    };
    let connect_unscoped = || {
        let config = load_config(path.as_deref(), url.as_deref())?;
        Ok::<_, ClientError>((BrenderApi::new(config.clone())?, config))
    };
    match command {
        ClientCommand::Init(init) => commands::init::run(init, url, path),
        ClientCommand::Doctor { offline } => {
            let mode = if offline {
                DoctorMode::Offline
            } else {
                DoctorMode::Online
            };
            commands::doctor::run(connect().map(|(api, _)| api), mode).await
        }
        ClientCommand::Pools => commands::pools::run(&connect()?.0).await,
        ClientCommand::Ps { watch } => return commands::ps::run(&connect()?.0, flags, watch).await,
        ClientCommand::Spend(spend) => commands::spend::run(&connect()?.0, spend).await,
        ClientCommand::Admin(admin) => commands::admin::run(&connect_unscoped()?.0, admin).await,
        ClientCommand::Scene(scene) => commands::scenes::run(&connect()?.0, scene).await,
        ClientCommand::Job(job) => {
            let (api, config) = connect()?;
            commands::jobs::run(&api, &config, flags, job).await
        }
        ClientCommand::Session(session) => {
            let (api, config) = connect()?;
            commands::sessions::run(&api, &config, flags, session).await
        }
    }
    .map(Some)
}
