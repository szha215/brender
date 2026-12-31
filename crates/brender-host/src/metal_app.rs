use crate::{
    Result,
    runner_files::Staged,
    state::{Lock, atomic_write, lock, private_dir, remove},
};
use brender_protocol::{is_supported_blender_version, types::BlenderVersion};
use brender_worker::{
    blender_process::RunnerConfig,
    macos_sandbox::{self, SandboxPaths},
};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

pub const BUNDLE_ID: &str = "io.brender.blender-worker";
const BIN: &str = "Contents/MacOS/Blender";
const PLIST: &str = "Contents/Info.plist";

pub fn validate_state_dir(path: &Path) -> Result<PathBuf> {
    let mut resolved = env::current_dir()?;
    for part in path.components() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => (),
            _ => {
                resolved.push(part);
                match resolved.symlink_metadata() {
                    Ok(_) => resolved = resolved.canonicalize()?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
    let lower = PathBuf::from(resolved.to_string_lossy().to_ascii_lowercase());
    if lower.starts_with("/users")
        || lower.starts_with("/system/volumes/data/users")
        || resolved.parent().is_none()
    {
        return Err("choose a private state directory outside /Users".into());
    }
    Ok(resolved)
}

#[cfg(target_os = "macos")]
pub fn darwin_user_cache_dir() -> Result<PathBuf> {
    let raw = run(Command::new("/usr/bin/getconf").arg("DARWIN_USER_CACHE_DIR"))?;
    if !Path::new(raw.trim()).is_absolute() {
        return Err("invalid user cache directory".into());
    }
    Ok(fs::canonicalize(raw.trim())?)
}

#[cfg(not(target_os = "macos"))]
pub fn darwin_user_cache_dir() -> Result<PathBuf> {
    Ok(env::home_dir()
        .ok_or("missing home directory")?
        .join(".cache"))
}

pub fn state_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    match explicit {
        Some(path) => validate_state_dir(path),
        None => validate_state_dir(&darwin_user_cache_dir()?.join("brender-metal-host")),
    }
}

pub fn source_app(explicit: Option<&Path>) -> Result<PathBuf> {
    let path = match explicit {
        Some(path) => path.to_owned(),
        None if Path::new("/Applications/Blender.app").is_dir() => {
            "/Applications/Blender.app".into()
        }
        None => env::home_dir()
            .ok_or("missing home directory")?
            .join("Applications/Blender.app"),
    };
    path.canonicalize()
        .map_err(|_| "Blender.app not found, specify --blender-app".into())
}

fn run(command: &mut Command) -> Result<String> {
    run_for(command, Duration::from_secs(120))
}

fn run_for(command: &mut Command, limit: Duration) -> Result<String> {
    command.env_clear().env("PATH", "/usr/bin:/bin");
    Ok(crate::subprocess::helper_output(command, limit)?)
}

fn clone_tree(from: &Path, to: &Path) -> Result<()> {
    if !from.symlink_metadata()?.is_dir() || to.try_exists()? || to.is_symlink() {
        return Err("invalid APFS clone paths".into());
    }
    run(Command::new("/bin/cp").arg("-cR").arg(from).arg(to))?;
    Ok(())
}

fn erase(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path)?,
        Ok(_) => remove(path)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn stamp(source: &Path, blender_version: &BlenderVersion) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(format!("{blender_version}\n{BUNDLE_ID}\n"));
    hash.update(fs::read(source.join(PLIST))?);
    let meta = source.join(BIN).metadata()?;
    let ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    hash.update(format!("{}:{ns}", meta.len()));
    Ok(brender_worker::hex(&hash.finalize())
        .chars()
        .take(16)
        .collect())
}

pub fn parse_blender_cli_version(output: &str) -> Result<BlenderVersion> {
    let candidate = output
        .lines()
        .find_map(|line| line.strip_prefix("Blender ").map(str::trim))
        .ok_or("could not detect Blender version; requires Blender >=5.3.1, <5.4.0")?;
    if !is_supported_blender_version(candidate) {
        return Err("unsupported Blender version; requires Blender >=5.3.1, <5.4.0".into());
    }
    candidate
        .parse()
        .map_err(|_| "unsupported Blender version; requires Blender >=5.3.1, <5.4.0".into())
}

fn detect_version(app: &Path) -> Result<BlenderVersion> {
    let text = run_for(
        Command::new(app.join(BIN)).arg("--version"),
        Duration::from_secs(30),
    )?;
    parse_blender_cli_version(&text)
}

fn independent(source: &Path, app: &Path) -> Result<()> {
    if app.is_symlink() {
        return Err("refusing a symlinked Blender clone".into());
    }
    for part in ["", "Contents", "Contents/MacOS", PLIST, BIN] {
        let a = source.join(part).symlink_metadata()?;
        let b = app.join(part).symlink_metadata()?;
        let regular = matches!(part, PLIST | BIN);
        if (a.dev(), a.ino()) == (b.dev(), b.ino())
            || a.file_type() != b.file_type()
            || (regular && !b.is_file())
            || (!regular && !b.is_dir())
        {
            return Err("refusing to modify an aliased or invalid Blender clone".into());
        }
    }
    Ok(())
}

fn verify(app: &Path, expected_version: &BlenderVersion) -> Result<String> {
    run(Command::new("/usr/bin/codesign").arg("--verify").arg(app))?;
    let id = run(Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleIdentifier", "raw"])
        .arg(app.join(PLIST)))?;
    if id.trim() != BUNDLE_ID {
        return Err("incorrect worker bundle identifier".into());
    }
    let mut bin = File::open(app.join(BIN))?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 16384];
    loop {
        let n = bin.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(buffer.get(..n).ok_or("invalid read length")?);
    }
    Ok(format!(
        "{expected_version}\n{BUNDLE_ID}\n{}\n",
        brender_worker::hex(&hash.finalize())
    ))
}

fn sweep(dir: &Path) -> Result<()> {
    private_dir(dir)?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let code = name
            .strip_prefix("brender-app-")
            .and_then(|s| s.strip_suffix(".app"))
            .or_else(|| name.strip_prefix("brender-cache-"));
        if code.is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            && entry.file_type()?.is_dir()
        {
            erase(&entry.path())?;
        }
    }
    Ok(())
}

fn manifest(root: &Path, stamp: &str) -> Result<serde_json::Value> {
    let mut files = Vec::new();
    let mut todo = vec![root.to_owned()];
    while let Some(dir) = todo.pop() {
        if !dir.symlink_metadata()?.is_dir() {
            return Err("invalid Metal cache directory".into());
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                todo.push(path);
            } else if kind.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .ok()
                    .and_then(Path::to_str)
                    .ok_or("invalid cache path")?;
                files.push((relative.to_owned(), entry.metadata()?.len()));
            } else {
                return Err("unexpected Metal cache entry".into());
            }
        }
    }
    if files.is_empty() {
        return Err("empty Metal cache".into());
    }
    files.sort_unstable();
    Ok(serde_json::json!({"stamp":stamp,"files":files}))
}

pub struct MetalBlenderApp {
    _lock: Lock,
    source: PathBuf,
    state: PathBuf,
    cache: PathBuf,
    blender_version: BlenderVersion,
    stamp: String,
}

impl MetalBlenderApp {
    pub fn new(source: &Path, state: &Path, bundle: &str) -> Result<Self> {
        if bundle != BUNDLE_ID {
            return Err("only the dedicated worker bundle identifier is permitted".into());
        }
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return Err("Metal requires Apple Silicon macOS".into());
        }
        let state = validate_state_dir(state)?;
        let source = source.canonicalize()?;
        let root = darwin_user_cache_dir()?;
        let cache = root.join(BUNDLE_ID);
        if state.starts_with(&cache)
            || cache.starts_with(&state)
            || source.starts_with(&cache)
            || state.starts_with(&source)
            || source.starts_with(&state)
            || cache.starts_with(&source)
        {
            return Err("overlapping Blender, state or cache paths".into());
        }
        let guard = lock(&root.join(format!("{BUNDLE_ID}.lock")))?;
        private_dir(&state)?;
        let blender_version = detect_version(&source)?;
        let stamp = stamp(&source, &blender_version)?;
        Ok(Self {
            _lock: guard,
            source,
            state,
            cache,
            blender_version,
            stamp,
        })
    }

    #[must_use]
    pub fn blender_version(&self) -> &BlenderVersion {
        &self.blender_version
    }

    fn app(&self) -> PathBuf {
        self.state.join(format!("Blender-{}.app", self.stamp))
    }
    fn golden(&self) -> PathBuf {
        self.state.join(format!("metal-cache-{}", self.stamp))
    }

    pub fn prepare_app(&self) -> Result<PathBuf> {
        let staging = self.state.join("staging");
        sweep(&staging)?;
        if detect_version(&self.source)? != self.blender_version {
            return Err("source Blender changed during preparation".into());
        }
        self.clean_cache()?;
        let target = self.app();
        let ready = target.with_extension("ready");
        if let Ok(marker) = fs::read_to_string(&ready)
            && independent(&self.source, &target).is_ok()
            && verify(&target, &self.blender_version).is_ok_and(|actual| actual == marker)
        {
            return Ok(target);
        }
        remove(&ready)?;
        let staged = staging.join(format!("brender-app-{}.app", nonce()?));
        let result = self.publish_app(&staged, &target, &ready);
        erase(&staged)?;
        self.clean_cache()?;
        result?;
        Ok(target)
    }

    fn publish_app(&self, staged: &Path, target: &Path, ready: &Path) -> Result<()> {
        clone_tree(&self.source, staged)?;
        independent(&self.source, staged)?;
        let _ = run(Command::new("/usr/bin/xattr")
            .args(["-drs", "com.apple.quarantine"])
            .arg(staged));
        run(Command::new("/usr/bin/plutil")
            .args(["-replace", "CFBundleIdentifier", "-string", BUNDLE_ID])
            .arg(staged.join(PLIST)))?;
        run(Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(staged))?;
        let marker = verify(staged, &self.blender_version)?;
        if detect_version(staged)? != self.blender_version {
            return Err("staged Blender version changed during preparation".into());
        }
        if stamp(&self.source, &self.blender_version)? != self.stamp {
            return Err("source Blender changed during preparation".into());
        }
        erase(target)?;
        fs::rename(staged, target)?;
        atomic_write(ready, marker.as_bytes())
    }

    pub async fn prepare_cache(&self, runner: &Path) -> Result<PathBuf> {
        macos_sandbox::verify_sandbox().await?;
        self.prepare_app()?;
        let golden = self.golden();
        let ready = golden.with_extension("ready");
        if let Ok(data) = fs::read(&ready)
            && let Ok(saved) = serde_json::from_slice::<serde_json::Value>(&data)
            && manifest(&golden, &self.stamp).is_ok_and(|m| m == saved)
        {
            return Ok(golden);
        }
        remove(&ready)?;
        private_dir(&self.cache)?;
        let staged = self
            .state
            .join("staging")
            .join(format!("brender-cache-{}", nonce()?));
        let result = async {
            self.warm(runner).await?;
            clone_tree(&self.cache, &staged)?;
            let data = manifest(&staged, &self.stamp)?;
            erase(&golden)?;
            fs::rename(&staged, &golden)?;
            atomic_write(&ready, data.to_string().as_bytes())
        }
        .await;
        erase(&staged)?;
        self.clean_cache()?;
        result?;
        Ok(golden)
    }

    async fn warm(&self, source: &Path) -> Result<()> {
        let runner = Staged::new(source)?;
        let script = runner.entry.with_file_name("warm_metal.py");
        if !script.is_file() {
            return Err("missing warm_metal.py".into());
        }
        let temp = tempfile::tempdir()?;
        let work = temp.path().join("work");
        let scenes = temp.path().join("scenes");
        private_dir(&work)?;
        let work = work.canonicalize()?;
        private_dir(&scenes)?;
        let profile = temp.path().join("warm.sb");
        let app = self.app();
        fs::write(
            &profile,
            macos_sandbox::build_profile(&SandboxPaths {
                blender_app: &app,
                runner: runner.directory(),
                scenes: &scenes,
                workspace: &work,
                metal_cache: &self.cache,
            })?,
        )?;
        let mut command = tokio::process::Command::new("/usr/bin/sandbox-exec");
        command
            .arg("-f")
            .arg(profile)
            .arg(app.join(BIN))
            .args([
                "--background",
                "--factory-startup",
                "--disable-autoexec",
                "--offline-mode",
                "-noaudio",
                "--python-exit-code",
                "1",
                "--python",
            ])
            .arg(script)
            .current_dir("/")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("HOME", &work)
            .env("TMPDIR", &work)
            .env("WARM_OUTPUT", work.join("warm.png"))
            .stdin(Stdio::null());
        warm_command(command, Duration::from_secs(300)).await
    }

    pub fn clean_cache(&self) -> Result<()> {
        erase(&self.cache)
    }

    pub fn reset_cache(&self) -> Result<()> {
        self.clean_cache()?;
        clone_tree(&self.golden(), &self.cache)
    }

    pub async fn runner(self, source: &Path) -> Result<RunnerConfig> {
        self.prepare_cache(source).await?;
        let staged = Staged::new(source)?;
        let app = self.app();
        let version = self.blender_version.to_string();
        let shared = Arc::new(self);
        let cleanup = shared.clone();
        Ok(RunnerConfig {
            executable: app.join(BIN),
            version: Some(version),
            required_device: Some(brender_protocol::runner::Device::Metal),
            script: staged.entry.clone(),
            wrap_command: Some(Arc::new(move |command, workspace, scenes| {
                shared
                    .reset_cache()
                    .map_err(|_| brender_worker::Error::Io)?;
                macos_sandbox::wrap(
                    &command,
                    &SandboxPaths {
                        blender_app: &app,
                        runner: staged.directory(),
                        scenes,
                        workspace,
                        metal_cache: &shared.cache,
                    },
                )
            })),
            on_cleanup: Some(Arc::new(move || {
                if let Err(e) = cleanup.clean_cache() {
                    eprintln!("Metal cache cleanup failed ({e})");
                }
            })),
            ..RunnerConfig::default()
        })
    }
}

impl Drop for MetalBlenderApp {
    fn drop(&mut self) {
        let _ = self.clean_cache();
    }
}

async fn warm_command(mut command: tokio::process::Command, limit: Duration) -> Result<()> {
    use std::os::{fd::OwnedFd, unix::net::UnixStream};
    use tokio::io::AsyncReadExt;
    let (reader, writer) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    let mut output = tokio::net::UnixStream::from_std(reader)?;
    let mut child = command
        .stdout(OwnedFd::from(writer.try_clone()?))
        .stderr(OwnedFd::from(writer))
        .kill_on_drop(true)
        .spawn()?;
    drop(command);
    let mut tail = brender_capture::RingTail::default();
    let result = tokio::time::timeout(limit, async {
        let mut buf = [0; 8192];
        loop {
            let n = output.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            tail.push(buf.split_at(n).0);
        }
        child.wait().await
    })
    .await;
    let reason = match result {
        Ok(Ok(status)) if status.success() => return Ok(()),
        Ok(Ok(status)) => status.to_string(),
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => {
            let _ = child.kill().await;
            "timed out".to_owned()
        }
    };
    let mut report = Vec::new();
    tail.write_report(&mut report)?;
    let text = brender_capture::decode_report(&report)
        .map_err(io::Error::other)?
        .text;
    let text = brender_protocol::redact::redact_text(&text);
    let start = text.char_indices().rev().nth(1499).map_or(0, |(i, _)| i);
    Err(io::Error::other(format!(
        "Metal warm-up failed ({reason})\n{}",
        text.split_at(start).1
    ))
    .into())
}

fn nonce() -> Result<String> {
    let id = brender_protocol::types::OperationId::random()
        .map_err(|_| "could not generate staging name")?;
    Ok(id.as_ref().chars().take(16).collect())
}

#[cfg(test)]
mod tests {
    use super::{BIN, PLIST, independent, manifest, sweep};
    use crate::{Error, Result};
    use std::{fs, os::unix::fs::symlink};

    #[tokio::test]
    async fn failed_warmup_reports_only_a_redacted_unicode_tail() -> Result<()> {
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.env_clear()
            .args([
                "-c",
                r#"printf '%s' "$1"; printf ' brt_private_token end' >&2; exit 2"#,
                "sh",
            ])
            .arg(format!("prefix{}", "界".repeat(2000)));
        let Err(Error::Io(e)) = super::warm_command(cmd, std::time::Duration::from_secs(2)).await
        else {
            return Err("expected warm-up failure".into());
        };
        let message = e.to_string();
        let (_, tail) = message
            .split_once('\n')
            .ok_or("missing warm-up diagnostic")?;
        assert_eq!(tail.chars().count(), 1500);
        assert!(tail.ends_with(" [redacted] end"));
        assert!(!tail.contains("private_token"));
        Ok(())
    }

    #[test]
    fn cloned_bundle_rejects_hardlinked_binary_and_symlinked_plist() -> Result<()> {
        let root = tempfile::tempdir()?;
        let original = root.path().join("original");
        let copy = root.path().join("staged");
        for app in [&original, &copy] {
            fs::create_dir_all(app.join("Contents/MacOS"))?;
            fs::write(app.join(PLIST), "metadata")?;
            fs::write(app.join(BIN), "binary")?;
        }
        independent(&original, &copy)?;
        fs::remove_file(copy.join(BIN))?;
        fs::hard_link(original.join(BIN), copy.join(BIN))?;
        assert!(matches!(
            independent(&original, &copy),
            Err(Error::Invalid(
                "refusing to modify an aliased or invalid Blender clone"
            ))
        ));
        fs::remove_file(copy.join(BIN))?;
        fs::write(copy.join(BIN), "replacement")?;
        fs::remove_file(copy.join(PLIST))?;
        symlink(original.join(PLIST), copy.join(PLIST))?;
        assert!(matches!(
            independent(&original, &copy),
            Err(Error::Invalid(
                "refusing to modify an aliased or invalid Blender clone"
            ))
        ));
        Ok(())
    }

    #[test]
    fn cache_manifest_rejects_links_and_sweep_preserves_their_targets() -> Result<()> {
        let root = tempfile::tempdir()?;
        let stage = root.path().join("brender-cache-0123456789abcdef");
        let owner = root.path().join("org.blenderfoundation.blender");
        fs::create_dir(&owner)?;
        fs::write(owner.join("original"), "unchanged")?;
        fs::create_dir_all(stage.join("shader"))?;
        fs::write(stage.join("shader/data"), "compiled")?;
        assert_eq!(
            manifest(&stage, "stamp")?,
            serde_json::json!({"stamp":"stamp","files":[["shader/data",8]]})
        );
        symlink(&owner, stage.join("link"))?;
        assert!(matches!(
            manifest(&stage, "stamp"),
            Err(Error::Invalid("unexpected Metal cache entry"))
        ));
        sweep(root.path())?;
        assert!(!stage.try_exists()?);
        assert_eq!(fs::read_to_string(owner.join("original"))?, "unchanged");
        Ok(())
    }
}
