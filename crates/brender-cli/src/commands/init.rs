use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use brender_client::{ClientConfig, ClientError, ConfigProblem, Overwrite, read_private_key};
use serde_json::json;

use crate::{Result, args::Init, output::Report};

const LOCAL_API: &str = "http://127.0.0.1:8680";

fn blender() -> Option<String> {
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path)
        .map(|dir| dir.join("blender"))
        .chain([PathBuf::from(
            "/Applications/Blender.app/Contents/MacOS/Blender",
        )])
        .find(|file| file.is_file())
        .and_then(|file| file.into_os_string().into_string().ok())
}

fn mcp_command() -> Result<String> {
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            let file = dir.join(format!("brender{}", env::consts::EXE_SUFFIX));
            if let Ok(meta) = file.metadata()
                && meta.is_file()
            {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if meta.permissions().mode() & 0o111 == 0 {
                        continue;
                    }
                }
                return Ok("brender".into());
            }
        }
    }
    absolute(&env::current_exe()?)
}

fn origin(url: Option<String>) -> Result<String> {
    let url = url
        .or_else(|| {
            ["BRENDER_API_URL", "BRENDER_URL"]
                .into_iter()
                .filter_map(|name| env::var(name).ok())
                .find(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| LOCAL_API.to_owned());
    if url.contains(char::is_control) {
        return Err(ConfigProblem::InvalidUrl.into());
    }
    Ok(ClientConfig::validate_url(url.trim())?
        .origin()
        .ascii_serialization())
}

fn absolute(path: &Path) -> Result<String> {
    let path = std::path::absolute(path)?;
    path.to_str()
        .filter(|s| !s.contains(char::is_control))
        .map(str::to_owned)
        .ok_or(ConfigProblem::ReadConfig.into())
}

fn settings(url: &str, target: &str, key_file: Option<&Path>, dest: &Path) -> Result<String> {
    if target.trim().is_empty() || target.contains(char::is_control) {
        return Err(ConfigProblem::InvalidTarget.into());
    }
    let mut text = format!(
        "api_url = {}\ndefault_target = {}\n",
        json!(url),
        json!(target)
    );
    if let Some(key) = key_file {
        read_private_key(key)?;
        if dest.try_exists()? && key.canonicalize()? == dest.canonicalize()? {
            return Err(ClientError::DestinationExists);
        }
        text.push_str("api_key_file = ");
        text.push_str(&json!(absolute(key)?).to_string());
        text.push('\n');
    }
    Ok(text)
}

pub fn run(init: Init, url: Option<String>, config: Option<String>) -> Result {
    let dest = init
        .output
        .or_else(|| config.map(PathBuf::from))
        .map_or_else(ClientConfig::default_path, Ok)?;
    let path = absolute(&dest)?;
    let url = origin(url)?;
    let target = init.default_target.as_deref().unwrap_or("auto");
    let text = settings(&url, target, init.key_file.as_deref(), &dest)?;
    let command = mcp_command()?;
    if init.dry_run && !init.force {
        match fs::symlink_metadata(&dest) {
            Ok(_) => return Err(ClientError::DestinationExists),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if !init.dry_run {
        let mode = if init.force {
            Overwrite::Replace
        } else {
            Overwrite::Refuse
        };
        let dest = Path::new(&path);
        fs::create_dir_all(dest.parent().ok_or(ConfigProblem::MissingPath)?)?;
        super::write_file(dest, text.as_bytes(), mode)?;
    }
    let blender = blender();
    let snippet = json!({"mcpServers":{"brender":{"command":command,"args":["mcp"],"env":{"BRENDER_CONFIG":path}}}});
    let action = if init.dry_run { "Would write" } else { "Wrote" };
    let detected = blender.as_deref().unwrap_or("not found");
    let auth = if init.key_file.is_none() {
        "\nSet the API key or key file in the environment before use."
    } else {
        ""
    };
    let mut report = Report::new(
        json!({"config":path, "dry_run":init.dry_run, "default_target":target, "blender":blender, "mcp":snippet}),
        format!(
            "{action} {path} ({target}){auth}\nBlender: {detected}\nMCP client configuration\n{snippet:#}"
        ),
    );
    report.init_origin = Some(url);
    Ok(report)
}
