#![forbid(unsafe_code)]

use std::{env, fs, path::PathBuf, process::ExitCode};

use brender_core::settings::Settings;
use brender_protocol::redact::redact_text;

const USAGE_EXIT: u8 = 3;

struct ApiArgs {
    settings: Option<PathBuf>,
    new: bool,
    listen: Option<String>,
    help: bool,
}

fn set_unique<T>(slot: &mut Option<T>, flag: &str, value: T) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate {flag} flag"));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_args() -> Result<ApiArgs, String> {
    let mut parsed = ApiArgs {
        settings: None,
        new: false,
        listen: None,
        help: false,
    };
    let mut iter = env::args_os().skip(1);
    while let Some(arg) = iter.next() {
        let text = arg
            .to_str()
            .ok_or_else(|| "invalid UTF-8 argument".to_owned())?;
        match text {
            "-h" | "--help" => parsed.help = true,
            "--new" => parsed.new = true,
            "--settings" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--settings requires a file path".to_owned())?;
                set_unique(&mut parsed.settings, "--settings", PathBuf::from(val))?;
            }
            "--listen" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--listen requires an address".to_owned())?;
                let addr = val
                    .to_str()
                    .ok_or_else(|| "invalid UTF-8 listen address".to_owned())?;
                set_unique(&mut parsed.listen, "--listen", addr.to_owned())?;
            }
            other => {
                if let Some(val) = other.strip_prefix("--settings=") {
                    set_unique(&mut parsed.settings, "--settings", PathBuf::from(val))?;
                } else if let Some(val) = other.strip_prefix("--listen=") {
                    set_unique(&mut parsed.listen, "--listen", val.to_owned())?;
                } else {
                    return Err(format!("unexpected argument: {other}"));
                }
            }
        }
    }
    Ok(parsed)
}

fn load_settings(explicit_file: Option<PathBuf>) -> Result<Settings, String> {
    if let Some(settings_path) = explicit_file.or_else(|| {
        env::var_os("BRENDER_SETTINGS_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }) {
        let text = fs::read_to_string(&settings_path)
            .map_err(|err| format!("could not read {}: {err}", settings_path.display()))?;
        return Settings::from_toml(&text).map_err(|err| format!("invalid settings: {err}"));
    }
    let has_env = env::var_os("BRENDER_SERVER_PUBLIC_URL").is_some_and(|v| !v.is_empty())
        || env::var_os("BRENDER_SERVER_SETTINGS_FILE").is_some_and(|v| !v.is_empty());
    if has_env {
        return Settings::from_env().map_err(|err| format!("invalid settings: {err}"));
    }
    Err(
        "pass --settings <FILE>, set BRENDER_SETTINGS_FILE, or set BRENDER_SERVER_PUBLIC_URL"
            .into(),
    )
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(args) => args,
        Err(msg) => {
            eprintln!("brender-api: {}", redact_text(&msg));
            return ExitCode::from(USAGE_EXIT);
        }
    };
    if args.help {
        println!("Usage: brender-api [--settings <FILE>] [--new] [--listen <ADDR>]");
        return ExitCode::SUCCESS;
    }
    let settings = match load_settings(args.settings) {
        Ok(settings) => settings,
        Err(msg) => {
            eprintln!("brender-api: {}", redact_text(&msg));
            return ExitCode::from(USAGE_EXIT);
        }
    };
    match brender_server_local::run_server(settings, args.new, args.listen.as_deref()).await {
        Ok(_) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("brender-api: {}", redact_text(&err.to_string()));
            ExitCode::FAILURE
        }
    }
}
