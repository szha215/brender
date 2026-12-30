use crate::{Error, Result};
use std::{path::Path, process::Command, time::Duration};

pub struct SandboxPaths<'a> {
    pub blender_app: &'a Path,
    pub runner: &'a Path,
    pub scenes: &'a Path,
    pub workspace: &'a Path,
    pub metal_cache: &'a Path,
}

fn directory(path: &Path) -> Result<String> {
    let resolved = path.canonicalize().map_err(|_| Error::Config)?;
    let value = resolved.to_str().ok_or(Error::Config)?;
    if !resolved.is_dir()
        || resolved.parent().is_none()
        || value.contains(['"', '\\'])
        || value.chars().any(char::is_control)
        || resolved
            .components()
            .any(|c| c.as_os_str() == "org.blenderfoundation.blender")
    {
        return Err(Error::Config);
    }
    Ok(value.to_owned())
}

pub fn build_profile(paths: &SandboxPaths<'_>) -> Result<String> {
    let app = directory(paths.blender_app)?;
    let runner = directory(paths.runner)?;
    let scenes = directory(paths.scenes)?;
    let work = directory(paths.workspace)?;
    let cache = directory(paths.metal_cache)?;
    let dirs = [&app, &runner, &scenes, &work, &cache];
    for (i, path) in dirs.iter().enumerate() {
        if dirs
            .iter()
            .enumerate()
            .any(|(j, other)| i != j && Path::new(path).starts_with(other))
        {
            return Err(Error::Config);
        }
    }
    Ok(format!(
        include_str!("sandbox.sb"),
        app = app,
        runner = runner,
        scenes = scenes,
        work = work,
        cache = cache
    ))
}

const EXEC: &str = "/usr/bin/sandbox-exec";

pub async fn verify_sandbox() -> Result<()> {
    for (policy, expected) in [("allow", true), ("deny", false)] {
        let status = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::process::Command::new(EXEC)
                .env_clear()
                .args([
                    "-p",
                    &format!("(version 1)({policy} default)"),
                    "/usr/bin/true",
                ])
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| Error::Config)?
        .map_err(|_| Error::Config)?
        .status;
        if status.success() != expected {
            return Err(Error::Config);
        }
    }
    Ok(())
}

pub fn wrap(command: &Command, paths: &SandboxPaths<'_>) -> Result<Command> {
    let profile = build_profile(paths)?;
    let mut sandbox = Command::new(EXEC);
    sandbox
        .arg("-p")
        .arg(profile)
        .arg(command.get_program())
        .args(command.get_args());
    Ok(sandbox)
}
