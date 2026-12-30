use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use brender_client::{ClientConfig, ClientError, ConfigProblem, Overwrite, read_private_key};
use serde_json::json;
use tempfile::NamedTempFile;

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

fn write_config(path: &Path, text: &str, overwrite: Overwrite) -> Result<()> {
    let dir = path.parent().ok_or(ConfigProblem::MissingPath)?;
    fs::create_dir_all(dir)?;
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    let result = match overwrite {
        Overwrite::Replace => {
            match fs::symlink_metadata(path) {
                Ok(meta) if !meta.is_file() => return Err(ConfigProblem::NotRegular.into()),
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            file.persist(path)
        }
        Overwrite::Refuse => file.persist_noclobber(path),
    };
    match result {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
            Err(ClientError::DestinationExists)
        }
        Err(e) => Err(e.error.into()),
    }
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
    if !init.dry_run {
        let mode = if init.force {
            Overwrite::Replace
        } else {
            Overwrite::Refuse
        };
        write_config(Path::new(&path), &text, mode)?;
    }
    let blender = blender();
    let snippet = json!({"mcpServers":{"brender":{"command":"brender","args":["mcp"],"env":{"BRENDER_CONFIG":path}}}});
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
