use std::fs::{Permissions, set_permissions};
use std::io::{self, ErrorKind, PipeWriter, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::retry_on_intr;
use rustix::net::{Shutdown, shutdown};

use crate::{CaptureError, CapturedOutput, KEPT_BYTES, decode_report};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("unsupported target for peer credential verification");

const HELPER_TIMEOUT: Duration = Duration::from_secs(2);

struct Helper(Child);

impl Helper {
    fn reap(mut self) -> io::Result<()> {
        thread::Builder::new()
            .name("brender-capture-reap".into())
            .spawn(move || self.0.wait())?;
        Ok(())
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

pub struct CaptureSession {
    helper: Helper,
    control: UnixStream,
    writer: PipeWriter,
}

impl CaptureSession {
    pub fn spawn(helper: impl AsRef<Path>, output: impl Into<Stdio>) -> Result<Self, CaptureError> {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let path = directory.path().join("control");
        let listener = UnixListener::bind(&path)?;
        set_permissions(&path, Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let (reader, writer) = io::pipe()?;
        let mut helper = Helper(
            Command::new(helper.as_ref())
                .arg("--control-socket")
                .arg(&path)
                .stdin(reader)
                .stdout(output)
                .process_group(0)
                .spawn()?,
        );
        let control = accept_helper(&listener, &mut helper.0)?;
        directory.close()?;
        Ok(Self {
            helper,
            control,
            writer,
        })
    }

    #[must_use]
    pub fn id(&self) -> u32 {
        self.helper.0.id()
    }

    pub fn writer(&self) -> io::Result<PipeWriter> {
        self.writer.try_clone()
    }

    pub fn finish(self) -> Result<CapturedOutput, CaptureError> {
        drop(self.writer);
        retry_on_intr(|| shutdown(&self.control, Shutdown::Write)).map_err(io::Error::from)?;
        let output = read_report(self.control, Instant::now() + HELPER_TIMEOUT)?;
        self.helper.reap()?;
        Ok(output)
    }
}

fn read_report(mut control: UnixStream, deadline: Instant) -> Result<CapturedOutput, CaptureError> {
    control.set_nonblocking(true)?;
    let events = PollFlags::IN | PollFlags::HUP | PollFlags::ERR;
    let mut report = vec![0; KEPT_BYTES + 9];
    let mut filled = 0;
    while filled < report.len() {
        let ready = retry_on_intr(|| {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(0);
            }
            let timeout = Timespec::try_from(remaining).map_err(|_| rustix::io::Errno::OVERFLOW)?;
            poll(&mut [PollFd::new(&control, events)], Some(&timeout))
        })
        .map_err(io::Error::from)?;
        if ready == 0 {
            return Err(CaptureError::HelperTimeout);
        }
        match control.read(report.split_at_mut(filled).1) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(e) => return Err(e.into()),
        }
    }
    report.truncate(filled);
    decode_report(&report)
}

fn accept_helper(listener: &UnixListener, child: &mut Child) -> Result<UnixStream, CaptureError> {
    let deadline = Instant::now() + HELPER_TIMEOUT;
    let interval = Timespec {
        tv_sec: 0,
        tv_nsec: 50_000_000,
    };
    let mut fds = [PollFd::new(listener, PollFlags::IN)];
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            return Err(CaptureError::HelperExited(status));
        }
        if retry_on_intr(|| poll(&mut fds, Some(&interval))).map_err(io::Error::from)? == 0 {
            continue;
        }
        match listener.accept() {
            Ok((link, _)) => {
                verify_peer(&link, child.id())?;
                return Ok(link);
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(CaptureError::HelperTimeout)
}

fn verify_peer(link: &UnixStream, expected: u32) -> Result<(), CaptureError> {
    #[cfg(target_os = "linux")]
    let pid = retry_on_intr(|| rustix::net::sockopt::socket_peercred(link))
        .map_err(io::Error::from)?
        .pid
        .as_raw_pid();
    #[cfg(target_os = "macos")]
    let pid = {
        use nix::sys::socket::{getsockopt, sockopt::LocalPeerPid};
        retry_on_intr(|| {
            getsockopt(link, LocalPeerPid)
                .map_err(|e| rustix::io::Errno::from_raw_os_error(e as i32))
        })
        .map_err(io::Error::from)?
    };
    let actual = u32::try_from(pid).map_err(|_| io::Error::from(ErrorKind::InvalidData))?;
    if actual != expected {
        return Err(CaptureError::PeerMismatch { expected, actual });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn another_process_cannot_impersonate_the_helper() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("control");
        let listener = UnixListener::bind(&path)?;
        let _client = UnixStream::connect(&path)?;
        let (link, _) = listener.accept()?;
        assert!(matches!(
            verify_peer(&link, 0),
            Err(CaptureError::PeerMismatch {expected: 0, actual}) if actual == std::process::id()
        ));
        Ok(())
    }

    #[test]
    fn report_is_read_after_the_helper_has_closed_its_socket() -> Result<(), CaptureError> {
        let (control, peer) = UnixStream::pair()?;
        let mut tail = crate::RingTail::default();
        tail.push(b"done");
        tail.write_report(peer)?;

        let output = read_report(control, Instant::now() + HELPER_TIMEOUT)?;
        assert_eq!(output.text, "done");
        assert_eq!(output.total_bytes, 4);
        assert!(!output.truncated);
        Ok(())
    }

    #[test]
    fn partial_reads_do_not_renew_the_report_deadline() -> io::Result<()> {
        let (control, mut peer) = UnixStream::pair()?;
        let sender = thread::spawn(move || {
            for _ in 0..20 {
                if peer.write_all(&[0]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        let deadline = Instant::now() + Duration::from_millis(100);
        assert!(matches!(
            read_report(control, deadline),
            Err(CaptureError::HelperTimeout)
        ));
        sender
            .join()
            .map_err(|_| io::Error::other("sender failed"))?;
        Ok(())
    }
}
