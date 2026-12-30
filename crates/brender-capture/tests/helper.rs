#![forbid(unsafe_code)]

use std::error::Error;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::symlink;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use brender_capture::{
    CUT_MARKER, CaptureError, CaptureSession, DRAIN_TIMEOUT, RingTail, relay_streams,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::{Errno, fcntl_dupfd_cloexec};
use rustix::process::{Pid, Resource, WaitOptions, getpgid, getrlimit, test_kill_process, waitpid};

const HELPER: &str = env!("CARGO_BIN_EXE_brender-capture");
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
type Test = Result<(), Box<dyn Error>>;

#[test]
fn slow_stdout_receives_every_byte_before_shutdown() -> Test {
    let (mut reader, output) = UnixStream::pair()?;
    reader.set_read_timeout(Some(Duration::from_secs(1)))?;
    let session = CaptureSession::spawn(HELPER, OwnedFd::from(output))?;
    let mut writer = session.writer()?;
    let data: Vec<_> = (0..=255_u8).cycle().take(1_048_575).collect();
    let size = data.len();
    let slow = thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        while bytes.len() < size {
            thread::sleep(Duration::from_millis(2));
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            bytes.extend_from_slice(buffer.split_at(count).0);
        }
        Ok(bytes)
    });
    writer.write_all(&data)?;
    drop(writer);
    let bytes = slow.join().map_err(|_| "reader failed")??;
    assert_eq!(bytes.len(), size);
    assert!(bytes == data);
    assert_eq!(session.finish()?.total_bytes, size as u64);
    Ok(())
}

#[test]
fn finished_session_drains_late_writes_then_reaps_at_eof() -> Test {
    let (mut reader, output) = io::pipe()?;
    let (mut writer, pid) = {
        let session = CaptureSession::spawn(HELPER, output)?;
        let mut writer = session.writer()?;
        let pid = Pid::from_raw(session.id().try_into()?).ok_or("missing pid")?;
        writer.write_all(b"first")?;
        assert_eq!(session.finish()?.text, "first");
        (writer, pid)
    };
    writer.write_all(b"late")?;
    drop(writer);
    assert_eq!(io::read_to_string(&mut reader)?, "firstlate");
    let deadline = Instant::now() + Duration::from_secs(2);
    while test_kill_process(pid).is_ok() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(
        waitpid(Some(pid), WaitOptions::NOHANG),
        Err(Errno::CHILD)
    ));
    Ok(())
}

#[test]
fn isolated_helper_forwards_raw_bytes_and_reports_lossy_text() -> Test {
    let (mut reader, output) = io::pipe()?;
    let session = CaptureSession::spawn(HELPER, output)?;
    let mut writer = session.writer()?;
    let pid = Pid::from_raw(session.id().try_into()?).ok_or("missing pid")?;
    assert_eq!(getpgid(Some(pid))?, pid);
    let bytes = b"hello\x00\xff\n";
    writer.write_all(bytes)?;
    drop(writer);
    let mut forwarded = [0; 8];
    reader.read_exact(&mut forwarded)?;
    assert_eq!(&forwarded, bytes);
    let report = session.finish()?;
    assert_eq!(report.text, "hello\0�\n");
    assert_eq!(report.total_bytes, 8);
    assert!(!report.truncated);
    Ok(())
}

#[test]
fn abandoning_a_capture_reaps_the_helper_even_with_an_open_writer() -> Test {
    let session = CaptureSession::spawn(HELPER, Stdio::null())?;
    let mut writer = session.writer()?;
    let pid = Pid::from_raw(session.id().try_into()?).ok_or("missing pid")?;
    drop(session);
    assert!(matches!(
        waitpid(Some(pid), WaitOptions::NOHANG),
        Err(Errno::CHILD)
    ));
    let mut fds = [PollFd::new(&writer, PollFlags::ERR | PollFlags::HUP)];
    let timeout = Timespec::try_from(Duration::from_secs(2))?;
    assert_eq!(poll(&mut fds, Some(&timeout))?, 1);
    assert!(matches!(writer.write(b"late"), Err(e) if e.kind() == io::ErrorKind::BrokenPipe));
    Ok(())
}

#[test]
fn closed_stdout_does_not_lose_the_tail() -> Test {
    let (reader, output) = io::pipe()?;
    drop(reader);
    let session = CaptureSession::spawn(HELPER, output)?;
    let mut writer = session.writer()?;
    writer.write_all(&vec![b'x'; 300_000])?;
    writer.write_all(b"END")?;
    let report = session.finish()?;
    assert_eq!(report.total_bytes, 300_003);
    assert!(report.truncated);
    assert_eq!(
        report.text,
        format!("{CUT_MARKER}{}END", "x".repeat(59_997))
    );
    Ok(())
}

struct Flood(Child);

impl Drop for Flood {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn supervisor_crash_still_drains_stdin_and_exits_successfully() -> Test {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("control");
    let listener = UnixListener::bind(&path)?;
    let (reader, mut writer) = io::pipe()?;
    let (mut output, sink) = io::pipe()?;
    let mut helper = Flood(
        Command::new(HELPER)
            .arg("--control-socket")
            .arg(path)
            .stdin(reader)
            .stdout(sink)
            .spawn()?,
    );
    drop(listener.accept()?);
    writer.write_all(b"after crash")?;
    drop(writer);
    assert_eq!(helper.0.wait()?.code(), Some(0));
    assert_eq!(io::read_to_string(&mut output)?, "after crash");
    Ok(())
}

#[test]
fn flooding_pipe_cannot_hold_the_report_past_the_drain_deadline() -> Test {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("control");
    let listener = UnixListener::bind(&path)?;
    let mut helper = Flood(
        Command::new(HELPER)
            .arg("--control-socket")
            .arg(path)
            .arg("7")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut fds = [PollFd::new(&listener, PollFlags::IN)];
    let timeout = Timespec::try_from(Duration::from_secs(2))?;
    assert_eq!(poll(&mut fds, Some(&timeout))?, 1);
    let (control, _) = listener.accept()?;
    control.set_read_timeout(Some(Duration::from_millis(1500)))?;
    let mut writer = helper.0.stdin.take().ok_or("missing stdin")?;
    let running = Arc::new(AtomicBool::new(true));
    let active = Arc::clone(&running);
    let flood = thread::spawn(move || -> io::Result<()> {
        let chunk = vec![0; 65_536];
        while active.load(Ordering::Relaxed) {
            writer.write_all(&chunk)?;
        }
        Ok(())
    });
    let stdout = helper.0.stdout.as_mut().ok_or("missing stdout")?;
    stdout.read_exact(&mut vec![0; 65_536])?;
    let start = Instant::now();
    control.shutdown(Shutdown::Write)?;
    let mut report = Vec::new();
    control.take(16).read_to_end(&mut report)?;
    assert!(start.elapsed() < DRAIN_TIMEOUT + Duration::from_secs(1));
    let (header, tail) = report.split_first_chunk::<8>().ok_or("short report")?;
    assert!(u64::from_be_bytes(*header) >= 65_536);
    assert_eq!(tail, [0; 7]);
    assert!(helper.0.try_wait()?.is_none());
    running.store(false, Ordering::Relaxed);
    flood.join().map_err(|_| "flood failed")??;
    assert_eq!(helper.0.wait()?.code(), Some(0));
    Ok(())
}

#[test]
fn flood_cannot_delay_report_or_pollute_the_next_command() -> Test {
    let (mut reader, output) = UnixStream::pair()?;
    reader.set_read_timeout(Some(Duration::from_secs(3)))?;
    let session = CaptureSession::spawn(HELPER, OwnedFd::from(output))?;
    let writer = session.writer()?;
    let mut flood = Flood(
        Command::new("cat")
            .arg("/dev/zero")
            .stdout(writer)
            .spawn()?,
    );
    let mut bytes = vec![1; 1_048_576];
    reader.read_exact(&mut bytes)?;
    assert!(bytes.iter().all(|byte| *byte == 0));

    let start = Instant::now();
    let report = session.finish()?;
    assert!(start.elapsed() < Duration::from_millis(1500));
    assert!(report.total_bytes >= 1_048_576);
    assert!(report.truncated);
    assert_eq!(report.text, format!("{CUT_MARKER}{}", "\0".repeat(60_000)));

    let next = CaptureSession::spawn(HELPER, Stdio::null())?;
    let mut writer = next.writer()?;
    writer.write_all(b"next")?;
    reader.read_exact(&mut bytes)?;
    assert!(flood.0.try_wait()?.is_none());
    assert_eq!(next.finish()?.text, "next");
    Ok(())
}

#[test]
fn poll_handles_high_control_fd_and_buffered_input_on_shutdown() -> Test {
    let (mut supervisor, link) = UnixStream::pair()?;
    let (input, mut writer) = io::pipe()?;
    let (mut reader, output) = io::pipe()?;
    let limit = getrlimit(Resource::Nofile).current.unwrap_or(u64::MAX);
    let high = if limit > 1024 { 1024 } else { 3 };
    let control = UnixStream::from(fcntl_dupfd_cloexec(&link, high)?);
    drop(link);
    writer.write_all(b"buffered")?;
    drop(writer);
    supervisor.shutdown(Shutdown::Write)?;
    relay_streams(input, output, control, RingTail::new(3)?)?;
    let mut report = Vec::new();
    supervisor.read_to_end(&mut report)?;
    assert_eq!(report, b"\0\0\0\0\0\0\0\x08red");
    assert_eq!(io::read_to_string(&mut reader)?, "buffered");
    Ok(())
}

#[test]
fn helper_rejects_invalid_limits_before_connecting() -> Test {
    for limit in ["0", "240005"] {
        let output = Command::new(HELPER)
            .args(["--control-socket", "unused", limit])
            .output()?;
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(
            String::from_utf8(output.stderr)?,
            "kept bytes must be in 1..=240004\n"
        );
    }
    let usage = Command::new(HELPER).output()?;
    assert_eq!(usage.status.code(), Some(2));
    assert!(usage.stderr.starts_with(b"usage: brender-capture "));
    let missing = tempfile::tempdir()?.path().join("missing");
    let runtime = Command::new(HELPER)
        .arg("--control-socket")
        .arg(missing)
        .output()?;
    assert_eq!(runtime.status.code(), Some(1));
    assert!(runtime.stderr.starts_with(b"brender-capture: "));
    Ok(())
}

#[test]
fn early_exit_preserves_status_and_reaps_the_child() -> Test {
    let script = Path::new(FIXTURES).join("early-exit.sh");
    let (reader, output) = io::pipe()?;
    let error = CaptureSession::spawn(script, output)
        .err()
        .ok_or("unexpected connection")?;
    assert!(
        matches!(error, CaptureError::HelperExited(status) if status.code() == Some(3)),
        "{error}"
    );
    let pid = Pid::from_raw(io::read_to_string(reader)?.trim().parse()?).ok_or("missing pid")?;
    assert!(matches!(
        waitpid(Some(pid), WaitOptions::NOHANG),
        Err(Errno::CHILD)
    ));
    Ok(())
}

#[test]
fn socket_and_private_directory_are_removed_before_spawn_returns() -> Test {
    let directory = tempfile::tempdir()?;
    let script = directory.path().join("helper");
    symlink(Path::new(FIXTURES).join("inspect-control.sh"), &script)?;
    symlink(HELPER, directory.path().join("capture"))?;
    let (reader, output) = io::pipe()?;
    let session = CaptureSession::spawn(&script, output)?;
    let mut lines = io::BufRead::lines(io::BufReader::new(reader));
    let socket = lines.next().ok_or("missing socket path")??;
    let path = Path::new(&socket);
    assert!(
        lines
            .next()
            .ok_or("missing directory mode")??
            .starts_with("drwx------")
    );
    assert!(!path.try_exists()?);
    assert!(!path.parent().ok_or("missing parent")?.try_exists()?);
    assert_eq!(session.finish()?.total_bytes, 0);
    Ok(())
}
