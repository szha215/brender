use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, Write},
    os::{
        fd::OwnedFd,
        unix::{
            fs::{chown, fchown},
            net::UnixStream as Socket,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use brender_capture::DRAIN_TIMEOUT as DRAIN;
use brender_protocol::{
    MAX_COMMAND_ERROR_CHARS, MAX_ERROR_CHARS, is_supported_blender_version,
    redact::redact_text,
    runner::{
        Device, MAX_RUNNER_LINE_BYTES, RunnerFailure, RunnerReply, RunnerRequest, RunnerResult,
        UsedSettings, parse_ready_line, parse_ready_line_supported, parse_reply_line,
        validate_used_device,
    },
    types::{BlenderVersion, Positive, SecretString},
    wire::FailureReason,
};
use command_fds::{CommandFdExt, FdMapping};
use rustix::{
    fs::{Mode, OFlags, open},
    process::{Pid, Signal, kill_process_group},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    process::Child,
    task::JoinHandle,
    time::{Instant, timeout},
};

use crate::{Error, Result};

const EXIT: Duration = Duration::from_secs(5);
const REAP: Duration = Duration::from_secs(10);
const OPTIX_CACHE_NAME: &str = "optix7cache.db";
const DEFAULT_OPTIX_CACHE_FILE: &str = "/opt/brender-runner/optix/optix7cache.db";

pub type Wrapper = Arc<dyn Fn(Command, &Path, &Path) -> Result<Command> + Send + Sync>;

pub struct RunnerConfig {
    pub executable: PathBuf,
    pub script: PathBuf,
    pub version: Option<String>,
    pub required_device: Option<Device>,
    pub optix_cache_file: Option<PathBuf>,
    pub start_timeout: Duration,
    pub wrap_command: Option<Wrapper>,
    pub on_cleanup: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            executable: "/opt/blender/blender".into(),
            script: "/opt/brender-runner/start.py".into(),
            version: None,
            required_device: None,
            optix_cache_file: Some(PathBuf::from(DEFAULT_OPTIX_CACHE_FILE)),
            start_timeout: Duration::from_secs(300),
            wrap_command: None,
            on_cleanup: None,
        }
    }
}

impl RunnerConfig {
    fn command(
        &self,
        home: &Path,
        scenes: &Path,
        socket: Socket,
        output: Socket,
    ) -> Result<tokio::process::Command> {
        if cfg!(target_os = "macos") && self.wrap_command.is_none() {
            return Err(Error::Config);
        }
        let mut command = Command::new(&self.executable);
        command
            .args([
                "--background",
                "--factory-startup",
                "--disable-autoexec",
                "--offline-mode",
                "--python-exit-code",
                "1",
                "--python",
            ])
            .arg(&self.script)
            .args(["--", "3"]);
        base_environment(&mut command, home);
        if let Some(wrap) = &self.wrap_command {
            command = wrap(command, home, scenes)?;
            let explicit: Vec<_> = command
                .get_envs()
                .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
                .collect();
            base_environment(&mut command, home);
            for (key, value) in explicit {
                match value {
                    Some(value) => command.env(key, value),
                    None => command.env_remove(key),
                };
            }
        }
        command
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(OwnedFd::from(output.try_clone()?))
            .stderr(OwnedFd::from(output));
        command
            .fd_mappings(vec![FdMapping {
                parent_fd: socket.into(),
                child_fd: 3,
            }])
            .map_err(|_| Error::Config)?;
        let mut command = tokio::process::Command::from(command);
        command.process_group(0).kill_on_drop(true);
        Ok(command)
    }
}

fn base_environment(command: &mut Command, home: &Path) {
    command
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("OPTIX_CACHE_PATH", home)
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8");
    if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
        command.env("LD_LIBRARY_PATH", path);
    }
}

fn resolve_blender_owner() -> Result<(u32, Option<(u32, u32)>)> {
    let current = rustix::process::geteuid();
    if !current.is_root() {
        return Ok((current.as_raw(), None));
    }
    let account = nix::unistd::User::from_name("blender")
        .map_err(|_| Error::Config)?
        .ok_or(Error::Config)?;
    let uid = account.uid.as_raw();
    let gid = account.gid.as_raw();
    if uid == 0 || gid == 0 {
        return Err(Error::Config);
    }
    Ok((uid, Some((uid, gid))))
}

fn restrict_user(command: &mut Command, home: &Path, owner: Option<(u32, u32)>) -> Result<()> {
    if let Some((uid, gid)) = owner {
        chown(home, Some(uid), Some(gid))?;
        command.gid(gid).uid(uid);
    }
    Ok(())
}

fn open_optix_cache_source(source: &Path) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let fd = open(source, flags, Mode::empty()).map_err(io::Error::from)?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "OptiX cache source is not a regular file",
        ));
    }
    Ok(file)
}

fn write_optix_cache(
    input: &mut File,
    destination: &Path,
    owner: Option<(u32, u32)>,
) -> io::Result<()> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = open(destination, flags, Mode::RUSR | Mode::WUSR).map_err(io::Error::from)?;
    let mut output = File::from(fd);
    let copy_result = (|| -> io::Result<()> {
        io::copy(input, &mut output)?;
        if let Some((uid, gid)) = owner {
            fchown(&output, Some(uid), Some(gid))?;
        }
        Ok(())
    })();
    if copy_result.is_err() {
        drop(output);
        let _ = fs::remove_file(destination);
    }
    copy_result
}

fn write_optix_cache_warning(writer: &mut impl Write, error: &io::Error) {
    let _ = writeln!(
        writer,
        "warning: could not stage OptiX cache: {}",
        redact_text(&error.to_string())
    );
}

fn stage_optix_cache(source: &Path, home: &Path, owner: Option<(u32, u32)>) {
    let Ok(meta) = fs::symlink_metadata(source) else {
        return;
    };
    if !meta.is_file() {
        return;
    }
    let destination = home.join(OPTIX_CACHE_NAME);
    let result = open_optix_cache_source(source)
        .and_then(|mut input| write_optix_cache(&mut input, &destination, owner));
    if let Err(error) = result {
        write_optix_cache_warning(&mut io::stderr(), &error);
    }
}

async fn stage_optix_cache_in(
    source: PathBuf,
    home: TempDir,
    owner: Option<(u32, u32)>,
) -> Result<TempDir> {
    tokio::task::spawn_blocking(move || {
        stage_optix_cache(&source, home.path(), owner);
        home
    })
    .await
    .map_err(|_| Error::Io)
}

#[derive(Default)]
struct Tail {
    lines: VecDeque<Vec<u8>>,
    pending: Vec<u8>,
}

impl Tail {
    fn push(&mut self, data: &[u8]) {
        for part in data.split_inclusive(|b| *b == b'\n') {
            self.pending.extend(
                part.iter()
                    .take(8000 - self.pending.len())
                    .take_while(|b| **b != b'\n'),
            );
            if part.ends_with(b"\n") {
                if self.lines.len() == 200 {
                    self.lines.pop_front();
                }
                self.lines.push_back(std::mem::take(&mut self.pending));
            }
        }
    }

    fn read(&mut self, stream: &UnixStream) -> bool {
        let mut buffer = [0; 8192];
        match stream.try_read(&mut buffer) {
            Ok(0) => false,
            Ok(n) => {
                if let Some(bytes) = buffer.get(..n) {
                    self.push(bytes);
                }
                true
            }
            Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
        }
    }
}

struct Output {
    stream: UnixStream,
    tail: Mutex<Tail>,
}

impl Output {
    fn pending(&self, tail: &mut Tail) {
        let mut buffer = [0; 8192];
        let start = Instant::now();
        while start.elapsed() < DRAIN {
            match rustix::io::read(&self.stream, buffer.as_mut_slice()) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Some(data) = buffer.get(..n) {
                        tail.push(data);
                    }
                }
            }
        }
    }
    async fn drain(&self) {
        while self.stream.readable().await.is_ok() {
            if !self
                .tail
                .lock()
                .is_ok_and(|mut tail| tail.read(&self.stream))
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    }
}

struct Cleanup(Option<Arc<dyn Fn() + Send + Sync>>);

impl Cleanup {
    fn run(&mut self) {
        if let Some(cleanup) = self.0.take() {
            cleanup();
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.run();
    }
}

struct ChildProcess {
    child: Child,
    owner: u32,
    group: Option<Pid>,
    channel: BufReader<UnixStream>,
    home: TempDir,
    output: Arc<Output>,
    drain: JoinHandle<()>,
    device: Device,
    sequence: i64,
    cleanup: Mutex<Cleanup>,
}

pub struct BlenderProcess {
    inner: ChildProcess,
    blender_version: BlenderVersion,
}

fn stream(socket: Socket) -> Result<UnixStream> {
    socket.set_nonblocking(true)?;
    Ok(UnixStream::from_std(socket)?)
}

fn validate_ready(line: &[u8], expected_version: Option<&str>) -> Result<BlenderVersion> {
    let ready = match expected_version {
        Some(expected) => {
            if !is_supported_blender_version(expected) {
                return Err(Error::Runner);
            }
            parse_ready_line(line, expected).map_err(|_| Error::Runner)?
        }
        None => parse_ready_line_supported(line).map_err(|_| Error::Runner)?,
    };
    Ok(ready.blender_version)
}

impl ChildProcess {
    async fn spawn(config: &RunnerConfig, device: Device, scenes: &Path) -> Result<Self> {
        if config
            .required_device
            .is_some_and(|required| required != device)
        {
            return Err(Error::scene(FailureReason::GpuInactive, None));
        }
        let cleanup = Cleanup(config.on_cleanup.clone());
        if cfg!(target_os = "macos") {
            crate::macos_sandbox::verify_sandbox().await?;
        }
        let mut home = crate::private_dir()?;
        let (parent, runner) = Socket::pair()?;
        let (reader, writer) = Socket::pair()?;
        let output = Arc::new(Output {
            stream: stream(reader)?,
            tail: Mutex::default(),
        });
        let channel = BufReader::new(stream(parent)?);
        let mut command = config.command(home.path(), scenes, runner, writer)?;
        let (owner, drop_owner) = resolve_blender_owner()?;
        if device == Device::Optix
            && let Some(source) = config.optix_cache_file.clone()
        {
            home = stage_optix_cache_in(source, home, drop_owner).await?;
        }
        restrict_user(command.as_std_mut(), home.path(), drop_owner)?;
        let child = command.spawn()?;
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .ok_or(Error::Io)?;
        let drain = tokio::spawn({
            let output = output.clone();
            async move { output.drain().await }
        });
        Ok(Self {
            child,
            owner,
            group: Some(group),
            channel,
            home,
            output,
            drain,
            device,
            sequence: 0,
            cleanup: Mutex::new(cleanup),
        })
    }

    async fn line(&mut self) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        let mut reader = (&mut self.channel).take(MAX_RUNNER_LINE_BYTES as u64);
        tokio::select! {
            biased;
            result=reader.read_until(b'\n',&mut data)=>{result.map_err(|_|Error::Runner)?;}
            _=self.child.wait()=>return Err(Error::Runner)
        }
        if !data.ends_with(b"\n") {
            return Err(Error::Runner);
        }
        Ok(data)
    }

    fn kill(&mut self) {
        if let Some(pid) = self.group.take() {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }

    async fn stop(&mut self) -> Result<()> {
        self.kill();
        timeout(REAP, self.child.wait())
            .await
            .map_err(|_| Error::Timeout)??;
        if !self.drain.is_finished() && timeout(DRAIN, &mut self.drain).await.is_err() {
            self.drain.abort();
        }
        self.cleanup.get_mut().map_err(|_| Error::Io)?.run();
        Ok(())
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        self.kill();
        self.drain.abort();
    }
}

impl BlenderProcess {
    pub async fn start_in(config: &RunnerConfig, device: Device, scenes: &Path) -> Result<Self> {
        let mut inner = ChildProcess::spawn(config, device, scenes).await?;
        let ready = timeout(config.start_timeout, inner.line())
            .await
            .map_err(|_| Error::Timeout)
            .and_then(std::convert::identity)
            .and_then(|line| validate_ready(&line, config.version.as_deref()));
        match ready {
            Ok(blender_version) => Ok(Self {
                inner,
                blender_version,
            }),
            Err(error) => {
                inner.stop().await?;
                Err(error)
            }
        }
    }

    #[must_use]
    pub fn blender_version(&self) -> &BlenderVersion {
        &self.blender_version
    }

    #[must_use]
    pub fn owner(&self) -> u32 {
        self.inner.owner
    }

    #[must_use]
    pub fn workspace(&self) -> &Path {
        self.inner.home.path()
    }

    #[must_use]
    pub fn last_output(&self) -> Vec<String> {
        let Ok(mut tail) = self.inner.output.tail.lock() else {
            return Vec::new();
        };
        self.inner.output.pending(&mut tail);
        let partial = (!tail.pending.is_empty()).then_some(&tail.pending);
        tail.lines
            .iter()
            .skip(usize::from(partial.is_some() && tail.lines.len() == 200))
            .chain(partial)
            .map(|line| {
                redact_text(&String::from_utf8_lossy(line))
                    .chars()
                    .take(2000)
                    .collect()
            })
            .collect()
    }

    pub fn forget_output(&self) {
        if let Ok(mut tail) = self.inner.output.tail.lock() {
            self.inner.output.pending(&mut tail);
            *tail = Tail::default();
        }
    }

    async fn exchange(&mut self, request: &RunnerRequest) -> Result<RunnerReply> {
        let mut line = serde_json::to_vec(request).map_err(|_| Error::Runner)?;
        line.push(b'\n');
        if line.len() > MAX_RUNNER_LINE_BYTES {
            return Err(Error::Runner);
        }
        self.inner
            .channel
            .get_mut()
            .write_all(&line)
            .await
            .map_err(|_| Error::Runner)?;
        parse_reply_line(&self.inner.line().await?, request, self.inner.device).map_err(|e| match e
        {
            RunnerFailure::CommandFailed => {
                Error::Command("preview did not use the required GPU device".into())
            }
            RunnerFailure::GpuInactive => Error::scene(FailureReason::GpuInactive, None),
            RunnerFailure::BlenderCrashed => Error::Runner,
        })
    }

    pub async fn request(
        &mut self,
        limit: Duration,
        make: impl FnOnce(Positive) -> RunnerRequest,
    ) -> Result<RunnerResult> {
        self.inner.sequence = self.inner.sequence.checked_add(1).ok_or(Error::Runner)?;
        let id = self.inner.sequence.try_into()?;
        let request = make(id);
        if request.id() != id || self.inner.group.is_none() {
            return Err(Error::Runner);
        }
        match timeout(limit, self.exchange(&request)).await {
            Ok(Ok(RunnerReply::Success { result, .. })) => Ok(result),
            Ok(Ok(RunnerReply::Refused { error, .. }))
                if error.code.as_ref() == "code_failed"
                    && matches!(request, RunnerRequest::RunCode { .. }) =>
            {
                let detail = |key: &str| {
                    SecretString::new(
                        error
                            .details
                            .get(key)
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                    )
                };
                Err(Error::Code {
                    output: detail("output"),
                    traceback: detail("traceback"),
                })
            }
            Ok(Ok(RunnerReply::Refused { error, .. })) => {
                let reason = refusal(error.code.as_ref(), &error.message);
                if matches!(reason, Error::Scene { .. })
                    && let Ok(mut tail) = self.inner.output.tail.lock()
                {
                    tail.push(format!("\n{}\n", redact_text(&error.message)).as_bytes());
                }
                Err(reason)
            }
            Ok(Err(error @ Error::Command(_))) => Err(error),
            failure => {
                self.stop().await?;
                Err(match failure {
                    Ok(Err(e)) => e,
                    _ => Error::Timeout,
                })
            }
        }
    }

    pub fn exited(&mut self) -> Result<bool> {
        if self.inner.child.try_wait()?.is_some() {
            self.inner.kill();
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn quit(mut self) -> Result<()> {
        let answer = self.request(REAP, |id| RunnerRequest::Quit { id }).await;
        let clean = answer.is_ok()
            && matches!(timeout(EXIT,self.inner.child.wait()).await,Ok(Ok(status)) if status.success());
        self.stop().await?;
        if clean { Ok(()) } else { Err(Error::Runner) }
    }

    pub async fn stop(&mut self) -> Result<()> {
        self.inner.stop().await
    }
}

pub fn verify_used_device(used: &UsedSettings, device: Device) -> Result<()> {
    if validate_used_device(used, device) {
        Ok(())
    } else {
        Err(Error::scene(FailureReason::GpuInactive, None))
    }
}

const CYCLES_HINT: &str = "set bpy.context.scene.render.engine = 'CYCLES'";

fn refusal(raw_code: &str, raw_message: &str) -> Error {
    let scene = match raw_code {
        "scene_unreadable" => Some(FailureReason::SceneUnreadable),
        "wrong_engine" => Some(FailureReason::WrongEngine),
        "scene_unsupported" => Some(FailureReason::SceneUnsupported),
        "camera_missing" | "setting_refused" => Some(FailureReason::SettingsInvalid),
        "files_missing" => Some(FailureReason::FilesMissing),
        "script_blocked" => Some(FailureReason::ScriptsBlocked),
        "gpu_unavailable" | "cpu_not_allowed" => Some(FailureReason::GpuInactive),
        _ => None,
    };
    if let Some(reason) = scene {
        let message = redact_text(raw_message);
        return Error::scene(reason, scene_detail(reason, message.trim()));
    }
    let code = raw_code.trim();
    let message = raw_message.trim();
    let composed = match (code.is_empty(), message.is_empty()) {
        (true, true) => return Error::Command("Blender refused command".into()),
        (false, true) => redact_text(code),
        (true, false) => redact_text(message),
        (false, false) => redact_text(&format!("{code}: {message}")),
    };
    let trimmed = composed.trim();
    let text = if trimmed.is_empty() {
        "Blender refused command".into()
    } else {
        trimmed.chars().take(MAX_COMMAND_ERROR_CHARS).collect()
    };
    Error::Command(text)
}

fn scene_detail(reason: FailureReason, message: &str) -> Option<String> {
    if reason == FailureReason::WrongEngine {
        if message.is_empty() {
            return Some(CYCLES_HINT.into());
        }
        let prefix: String = message.chars().take(MAX_ERROR_CHARS / 2).collect();
        if !prefix.contains("CYCLES") {
            return Some(format!("{CYCLES_HINT}; {message}"));
        }
    }
    (!message.is_empty()).then(|| message.to_owned())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::{self, Write},
        os::unix::fs::{PermissionsExt, symlink},
        time::Duration,
    };

    use super::{
        OPTIX_CACHE_NAME, open_optix_cache_source, stage_optix_cache, stage_optix_cache_in,
        write_optix_cache_warning,
    };

    struct FailingWriter(io::ErrorKind);

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "simulated stderr failure"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(self.0, "simulated stderr flush failure"))
        }
    }

    #[test]
    fn open_optix_cache_source_rejects_symlink_and_directory()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let regular = dir.path().join("real.db");
        fs::write(&regular, b"optix-data")?;
        let link = dir.path().join("link.db");
        symlink(&regular, &link)?;

        let symlink_err = open_optix_cache_source(&link)
            .err()
            .ok_or("expected symlink open to fail")?;
        assert_eq!(
            symlink_err.raw_os_error(),
            Some(rustix::io::Errno::LOOP.raw_os_error())
        );

        let subdir = dir.path().join("dir");
        fs::create_dir(&subdir)?;
        let dir_err = open_optix_cache_source(&subdir)
            .err()
            .ok_or("expected directory open to fail")?;
        assert_eq!(dir_err.kind(), std::io::ErrorKind::InvalidInput);
        Ok(())
    }

    #[test]
    fn stage_optix_cache_preserves_existing_file_and_cleans_up_on_chown_error()
    -> Result<(), Box<dyn std::error::Error>> {
        let source_dir = tempfile::tempdir()?;
        let source = source_dir.path().join(OPTIX_CACHE_NAME);
        fs::write(&source, b"new-cache-bytes")?;

        let existing_home = tempfile::tempdir()?;
        let existing_dest = existing_home.path().join(OPTIX_CACHE_NAME);
        fs::write(&existing_dest, b"existing-bytes")?;
        stage_optix_cache(&source, existing_home.path(), None);
        assert_eq!(fs::read(&existing_dest)?, b"existing-bytes");

        if !rustix::process::geteuid().is_root() {
            let clean_home = tempfile::tempdir()?;
            stage_optix_cache(&source, clean_home.path(), Some((0, 0)));
            assert!(!clean_home.path().join(OPTIX_CACHE_NAME).exists());
        }
        Ok(())
    }

    #[test]
    fn optix_cache_warning_ignores_full_or_broken_stderr_and_redacts_secrets()
    -> Result<(), Box<dyn std::error::Error>> {
        let error = io::Error::other("brw_secret_token https://example.invalid/signed?sig=abc");
        for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::StorageFull] {
            write_optix_cache_warning(&mut FailingWriter(kind), &error);
        }
        #[cfg(target_os = "linux")]
        {
            let mut full = fs::OpenOptions::new().write(true).open("/dev/full")?;
            write_optix_cache_warning(&mut full, &error);
        }
        let mut buffer = Vec::new();
        write_optix_cache_warning(&mut buffer, &error);
        let rendered = String::from_utf8(buffer)?;
        assert!(rendered.starts_with("warning: could not stage OptiX cache: "));
        assert!(!rendered.contains("brw_secret_token"));
        assert!(!rendered.contains("sig=abc"));
        Ok(())
    }

    #[test]
    fn stage_optix_cache_in_runs_off_executor_and_retains_tempdir_on_cancel()
    -> Result<(), Box<dyn std::error::Error>> {
        let source_dir = tempfile::tempdir()?;
        let source = source_dir.path().join(OPTIX_CACHE_NAME);
        let payload = vec![0x5Au8; 256 * 1024];
        fs::write(&source, &payload)?;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()?;
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocker = runtime.spawn_blocking(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        entered_rx.recv_timeout(Duration::from_secs(5))?;

        let cancel_home = tempfile::tempdir()?;
        let cancel_path = cancel_home.path().to_owned();
        let home = tempfile::tempdir()?;

        runtime.block_on(async {
            let mut timer_won = false;
            {
                let mut staging =
                    std::pin::pin!(stage_optix_cache_in(source.clone(), cancel_home, None));
                tokio::select! {
                    biased;
                    _ = &mut staging => {}
                    () = tokio::time::sleep(Duration::from_millis(10)) => {
                        timer_won = true;
                    }
                }
            }
            assert!(timer_won);
            assert!(cancel_path.exists());

            release_tx.send(())?;
            blocker.await?;

            let staged_home = stage_optix_cache_in(source, home, None).await?;
            let dest = staged_home.path().join(OPTIX_CACHE_NAME);
            assert_eq!(fs::metadata(&dest)?.permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::read(&dest)?, payload);
            Ok::<(), Box<dyn std::error::Error>>(())
        })?;

        runtime.shutdown_timeout(Duration::from_secs(5));
        assert!(!cancel_path.exists());
        Ok(())
    }
}
