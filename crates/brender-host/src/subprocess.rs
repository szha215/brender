use crate::{
    Result, STOP_GRACE_SECONDS,
    metal_app::{BUNDLE_ID, MetalBlenderApp, source_app},
    orphan::signal,
    runner::{HostConfig, Spawn, Worker},
    runner_files::locate_runner,
};
use brender_protocol::{host::HostTakeAnswer, types::BlenderVersion};
use rustix::process::{Pid, Signal, kill_process};
use std::{
    env, io,
    io::Read,
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::process::{Child, Command};

pub(crate) fn helper_output(
    command: &mut std::process::Command,
    limit: Duration,
) -> io::Result<String> {
    use rustix::fs::{OFlags, fcntl_setfl};
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = (|| {
        let start = Instant::now();
        let pipe = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
        fcntl_setfl(&pipe, OFlags::NONBLOCK)?;
        let mut input = pipe.take(1 << 20);
        let mut bytes = Vec::new();
        loop {
            let status = child.try_wait()?;
            if let Err(e) = input.read_to_end(&mut bytes)
                && e.kind() != io::ErrorKind::WouldBlock
            {
                return Err(e);
            }
            if input.limit() == 0 {
                return Err(io::Error::other("helper output too large"));
            }
            if let Some(status) = status {
                if !status.success() {
                    return Err(io::Error::other(format!(
                        "{} failed ({status})",
                        command.get_program().display()
                    )));
                }
                return String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData.into());
            }
            if start.elapsed() >= limit {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{} timed out", command.get_program().display()),
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

pub(crate) fn caffeinate(pid: u32) -> Option<Child> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    Command::new("/usr/bin/caffeinate")
        .args(["-is", "-w", &pid.to_string()])
        .env_clear()
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .inspect_err(|e| eprintln!("caffeinate unavailable ({e})"))
        .ok()
}

#[derive(Default)]
pub(crate) struct Metal {
    source: PathBuf,
    runner: PathBuf,
}

impl Spawn for Metal {
    type Child = Process;

    async fn prepare(&mut self, config: &HostConfig) -> Result<BlenderVersion> {
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return Err("brender host run requires Apple Silicon macOS".into());
        }
        self.source = source_app(config.source_app.as_deref())?;
        self.runner = locate_runner(config.runner_dir.as_deref())?;
        let app = MetalBlenderApp::new(&self.source, &config.state_dir, BUNDLE_ID)?;
        let version = app.blender_version().clone();
        app.prepare_cache(&self.runner).await?;
        Ok(version)
    }

    fn spawn(&mut self, config: &HostConfig, order: &HostTakeAnswer) -> Result<Process> {
        let child = Command::new(env::current_exe()?)
            .arg0("brender")
            .args(["worker", "metal"])
            .kill_on_drop(true)
            .process_group(0)
            .stdin(Stdio::null())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", env::home_dir().ok_or("missing home directory")?)
            .env("TMPDIR", env::temp_dir())
            .env(
                "LANG",
                env::var_os("LANG").unwrap_or_else(|| "C.UTF-8".into()),
            )
            .env("BRENDER_WORKER_ID", order.worker_id.as_ref())
            .env("BRENDER_API_URL", order.api_url.as_ref())
            .env("BRENDER_START_TOKEN", order.start_token.expose())
            .env("BRENDER_BLENDER_APP", &self.source)
            .env("BRENDER_STATE_DIR", &config.state_dir)
            .env("BRENDER_RUNNER_DIR", &self.runner)
            .spawn()?;
        let id = child.id().ok_or("missing worker PID")?;
        let pid = Pid::from_raw(i32::try_from(id).map_err(|_| "invalid worker PID")?)
            .ok_or("invalid worker PID")?;
        let awake = caffeinate(id);
        Ok(Process {
            child,
            pid,
            _awake: awake,
        })
    }
}

pub(crate) struct Process {
    child: Child,
    pid: Pid,
    _awake: Option<Child>,
}
impl Worker for Process {
    fn pid(&self) -> Pid {
        self.pid
    }
    fn finished(&mut self) -> io::Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }
    async fn stop(&mut self) -> io::Result<()> {
        if self.finished()? {
            return Ok(());
        }
        match kill_process(self.pid, Signal::TERM) {
            Ok(()) | Err(rustix::io::Errno::SRCH | rustix::io::Errno::PERM) => (),
            Err(e) => return Err(e.into()),
        }
        tokio::select! {
            status=self.child.wait()=>{status?;}
            ()=tokio::time::sleep(Duration::from_secs_f64(STOP_GRACE_SECONDS))=>{
                signal(self.pid,Signal::KILL)?;
                self.child.wait().await?;
            }
        }
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = signal(self.pid, Signal::KILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Process, Worker, helper_output};
    use rustix::process::Pid;
    use std::{io, os::unix::process::ExitStatusExt, process::Command, time::Duration};
    use tokio::process::Command as AsyncCommand;

    #[test]
    fn timed_out_helper_is_killed_and_reaped() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("pid");
        let result = helper_output(
            Command::new("/bin/sh")
                .args(["-c", r#"echo $$ > "$1"; exec /bin/sleep 30"#, "sh"])
                .arg(&path),
            Duration::from_millis(500),
        );
        assert!(matches!(result,Err(e) if e.kind()==io::ErrorKind::TimedOut));
        let pid =
            Pid::from_raw(std::fs::read_to_string(path)?.trim().parse()?).ok_or("invalid PID")?;
        assert_eq!(
            rustix::process::test_kill_process(pid),
            Err(rustix::io::Errno::SRCH)
        );
        Ok(())
    }

    #[tokio::test]
    async fn graceful_stop_targets_the_worker_without_signalling_its_group()
    -> Result<(), Box<dyn std::error::Error>> {
        let child = AsyncCommand::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .process_group(0)
            .spawn()?;
        let group = i32::try_from(child.id().ok_or("missing PID")?)?;
        let pid = Pid::from_raw(group).ok_or("invalid PID")?;
        let mut worker = Process {
            child,
            pid,
            _awake: None,
        };
        let mut peer = AsyncCommand::new("/bin/sleep")
            .arg("30")
            .process_group(group)
            .kill_on_drop(true)
            .spawn()?;
        worker.stop().await?;
        assert_eq!(worker.child.wait().await?.signal(), Some(15));
        peer.kill().await?;
        assert_eq!(peer.wait().await?.signal(), Some(9));
        Ok(())
    }
}
