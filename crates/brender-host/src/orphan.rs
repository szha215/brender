use crate::{Result, state, subprocess::helper_output};
use brender_protocol::types::PoolId;
use rustix::process::{
    Pid, Signal, getpgid, getpgrp, getpid, kill_process_group, test_kill_process_group,
};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

const MARKER: &str = "brender worker metal";

pub trait ProcessIdentity {
    fn identity(&self, pid: Pid) -> Option<(String, String)>;
}

pub struct Ps;

impl ProcessIdentity for Ps {
    fn identity(&self, pid: Pid) -> Option<(String, String)> {
        let read = |field: &str| {
            let value = helper_output(
                Command::new(if Path::new("/bin/ps").exists() {
                    "/bin/ps"
                } else {
                    "ps"
                })
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("LC_ALL", "C")
                .env("TZ", "UTC")
                .args(["-ww", "-o", field, "-p", &pid.to_string()]),
                Duration::from_secs(5),
            )
            .ok()?;
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        };
        Some((read("lstart=")?, read("command=")?))
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    pid: i32,
    pgid: i32,
    pool_id: PoolId,
    lstart: String,
    marker: String,
}

fn matches_worker(command: &str) -> bool {
    command.match_indices(MARKER).any(|(start, _)| {
        let (prefix, rest) = command.split_at(start);
        (prefix.is_empty() || prefix.ends_with('/') || prefix.ends_with(char::is_whitespace))
            && rest
                .strip_prefix(MARKER)
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(char::is_whitespace))
    })
}

impl Record {
    fn proven(&self, pool: &PoolId, ps: &impl ProcessIdentity) -> Option<Pid> {
        if self.pid <= 1
            || self.pgid != self.pid
            || &self.pool_id != pool
            || self.marker != MARKER
            || self.lstart.trim().is_empty()
        {
            return None;
        }
        let pid = Pid::from_raw(self.pid)?;
        if pid == getpid() || pid == getpgrp() || getpgid(Some(pid)).ok()? != pid {
            return None;
        }
        let (start, cmd) = ps.identity(pid)?;
        (start == self.lstart && matches_worker(&cmd)).then_some(pid)
    }
}

pub fn record_pid(dir: &Path, pool: &PoolId, pid: Pid, ps: &impl ProcessIdentity) -> Result<()> {
    let (lstart, command) = ps.identity(pid).ok_or("cannot identify Metal worker")?;
    if !matches_worker(&command) {
        return Err("unexpected Metal worker command".into());
    }
    let data = Record {
        pid: pid.as_raw_nonzero().get(),
        pgid: pid.as_raw_nonzero().get(),
        pool_id: pool.clone(),
        lstart,
        marker: MARKER.into(),
    };
    state::atomic_write(
        &dir.join(format!("worker-{pool}.pid")),
        &serde_json::to_vec(&data).map_err(io::Error::other)?,
    )
}

pub(crate) fn clear(dir: &Path, pool: &PoolId) {
    if let Err(e) = state::remove(&dir.join(format!("worker-{pool}.pid"))) {
        eprintln!("could not remove stale worker record ({e})");
    }
}

pub(crate) fn signal(group: Pid, sig: Signal) -> io::Result<()> {
    match kill_process_group(group, sig) {
        Ok(()) | Err(rustix::io::Errno::SRCH | rustix::io::Errno::PERM) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn cleanup_orphan(
    dir: &Path,
    pool: &PoolId,
    grace: Duration,
    ps: &impl ProcessIdentity,
) -> Result<bool> {
    let path = dir.join(format!("worker-{pool}.pid"));
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let record = if meta.is_file() && meta.len() <= 4096 {
        serde_json::from_slice::<Record>(&fs::read(&path)?).ok()
    } else {
        None
    };
    let Some(pid) = record.and_then(|r| r.proven(pool, ps)) else {
        clear(dir, pool);
        return Ok(false);
    };
    signal(pid, Signal::TERM)?;
    let start = Instant::now();
    while start.elapsed() < grace && test_kill_process_group(pid).is_ok() {
        std::thread::sleep(Duration::from_millis(100).min(grace.saturating_sub(start.elapsed())));
    }
    signal(pid, Signal::KILL)?;
    clear(dir, pool);
    Ok(true)
}
