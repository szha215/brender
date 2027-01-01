use brender_client::{BrenderApi, ClientConfig, ClientError};
use brender_host::{
    Error,
    orphan::ProcessIdentity,
    runner::{Clock, HostConfig, Spawn, Worker, run_with},
    state::{helper_lock, set_locally_paused},
};
use brender_protocol::{
    EXPECTED_BLENDER_VERSION,
    host::HostTakeAnswer,
    types::{BlenderVersion, UtcTime},
};
use rustix::process::Pid;
use serde_json::{Value, json};
use std::{cell::Cell, fs, io, rc::Rc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::CancellationToken;

type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;
const POLL: &str = "poll";
const TAKE: &str = "orders/work/take";
const END: &str = "orders/work/ended";
const BYE: &str = "disconnect";
const DIGEST: &str = "sha256:b417836c722732d675a2df731ccd8624858e29c77bd3bd969272e46d8013f235";

struct Reply {
    path: &'static str,
    status: u16,
    data: Value,
    action: Action,
}

#[derive(Clone, Copy)]
enum Action {
    None,
    Pause,
    Stop,
    TouchPauseFile,
    RemovePauseFile,
    SymlinkPauseFile,
    DirPauseFile,
    LocalResume,
}

fn ok(path: &'static str, data: Value) -> Reply {
    Reply {
        path,
        status: 200,
        data,
        action: Action::None,
    }
}
fn idle() -> Reply {
    ok(POLL, json!({}))
}
fn pending() -> Reply {
    ok(POLL, json!({"pending_execution_id":"work"}))
}
fn held() -> Reply {
    ok(POLL, json!({"held_execution_id":"work"}))
}
fn ended() -> Reply {
    ok(END, json!({}))
}
fn bye() -> Reply {
    ok(BYE, json!({}))
}
fn fail(path: &'static str, status: u16, code: &str) -> Reply {
    Reply {
        path,
        status,
        data: json!({"code":code,"message":"rejected"}),
        action: Action::None,
    }
}
fn take() -> Reply {
    ok(
        TAKE,
        json!({"execution_id":"work","worker_id":"wrk-aaaaaaaaaaaaaaaaaaaa","start_token":"test","timeout_seconds":1,
        "image_slot":1,"image_digest":DIGEST,"api_url":"http://localhost"}),
    )
}

#[derive(Default)]
struct Events {
    elapsed: Cell<Duration>,
    stop: CancellationToken,
    disconnect: Cell<bool>,
    spawned: Cell<u32>,
    stopped: Cell<Option<Duration>>,
    finish: Option<Duration>,
    blender_version: Option<&'static str>,
}
#[derive(Clone)]
struct Fake(Rc<Events>);
impl Clock for Fake {
    fn now(&self) -> Duration {
        self.0.elapsed.get()
    }
    fn utc(&self) -> UtcTime {
        UtcTime::UNIX_EPOCH + self.now()
    }
    fn sleep(&self, d: Duration) -> impl Future<Output = ()> {
        assert!(d <= Duration::from_millis(250));
        if self.0.disconnect.get() {
            self.0.stop.cancel();
        } else {
            self.0.elapsed.set(self.now() + d);
        }
        std::future::ready(())
    }
}

struct Identity(Option<&'static str>);

impl ProcessIdentity for Identity {
    fn identity(&self, _: Pid) -> Option<(String, String)> {
        self.0.map(|command| ("start".into(), command.into()))
    }
}

impl Spawn for Fake {
    type Child = Self;
    fn prepare(
        &mut self,
        c: &HostConfig,
    ) -> impl Future<Output = brender_host::Result<BlenderVersion>> {
        assert!(!c.state_dir.join("worker-mac.pid").exists());
        assert!(
            matches!(helper_lock(&c.state_dir,&c.pool),Err(Error::Io(e)) if e.kind()==io::ErrorKind::WouldBlock)
        );
        let version = self.0.blender_version.unwrap_or(EXPECTED_BLENDER_VERSION);
        std::future::ready(version.parse().map_err(Into::into))
    }
    fn spawn(&mut self, _: &HostConfig, order: &HostTakeAnswer) -> brender_host::Result<Self> {
        assert_eq!(order.execution_id.as_ref(), "work");
        self.0.spawned.set(self.0.spawned.get() + 1);
        Ok(self.clone())
    }
}

impl Worker for Fake {
    fn pid(&self) -> Pid {
        rustix::process::getpid()
    }
    fn finished(&mut self) -> io::Result<bool> {
        Ok(self.0.finish.is_some_and(|end| self.now() >= end))
    }
    fn stop(&mut self) -> impl Future<Output = io::Result<()>> {
        assert_eq!(self.0.stopped.replace(Some(self.now())), None);
        std::future::ready(Ok(()))
    }
}

async fn request(socket: &mut TcpStream, path: &str, key: &str) -> Test<Value> {
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    assert_eq!(line, format!("POST /host/v1/pools/mac/{path} HTTP/1.1\r\n"));
    let mut size = None;
    let mut authenticated = false;
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            return Err("unexpected EOF".into());
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                size = Some(value.trim().parse::<usize>()?);
            }
            if name.eq_ignore_ascii_case("authorization") {
                authenticated = value.trim() == format!("Bearer {key}");
            }
        }
    }
    assert!(authenticated);
    let mut bytes = vec![0; size.ok_or("missing length")?];
    reader.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

struct Trace {
    calls: Vec<(Duration, Value)>,
    spawned: u32,
    stopped: Option<Duration>,
    result: brender_host::Result<()>,
}
impl Trace {
    fn field(&self, n: usize, key: &str) -> Test<&Value> {
        self.calls
            .get(n)
            .and_then(|(_, body)| body.get(key))
            .ok_or_else(|| format!("missing {key} on call {n}").into())
    }
    fn times(&self) -> Vec<u128> {
        self.calls.iter().map(|(t, _)| t.as_millis()).collect()
    }
}

fn apply_action(action: Action, fake: &Fake, config: &HostConfig) -> Test<bool> {
    match action {
        Action::None => Ok(false),
        Action::Pause => {
            set_locally_paused(&config.state_dir, &config.pool, true)?;
            Ok(false)
        }
        Action::LocalResume => {
            set_locally_paused(&config.state_dir, &config.pool, false)?;
            Ok(false)
        }
        Action::TouchPauseFile => {
            if let Some(path) = &config.pause_file {
                fs::write(path, b"paused\n")?;
            }
            Ok(false)
        }
        Action::RemovePauseFile => {
            if let Some(path) = &config.pause_file {
                let _ = fs::remove_file(path);
            }
            Ok(false)
        }
        Action::SymlinkPauseFile => {
            if let Some(path) = &config.pause_file {
                let target = config.state_dir.join("target.txt");
                fs::write(&target, b"x")?;
                std::os::unix::fs::symlink(&target, path)?;
            }
            Ok(false)
        }
        Action::DirPauseFile => {
            if let Some(path) = &config.pause_file {
                fs::create_dir(path)?;
            }
            Ok(false)
        }
        Action::Stop => {
            fake.0.stop.cancel();
            Ok(true)
        }
    }
}

async fn serve(
    listener: TcpListener,
    script: Vec<Reply>,
    fake: &Fake,
    config: &HostConfig,
    key: &str,
) -> Test<Vec<(Duration, Value)>> {
    let pid = config.state_dir.join("worker-mac.pid");
    let session = config.state_dir.join("session-mac.json");
    let mut calls = vec![];
    let mut steps = script.into_iter().peekable();
    while let Some(reply) = steps.next() {
        let (mut socket, _) = listener.accept().await?;
        let body = request(&mut socket, reply.path, key).await?;
        if body
            .get("running_execution_id")
            .is_some_and(Value::is_string)
        {
            assert!(pid.try_exists()?);
        }
        if reply.path == END {
            assert!(!pid.try_exists()?);
        }
        if reply.path != POLL {
            let saved: Value = serde_json::from_slice(&fs::read(&session)?)?;
            assert_eq!(body.get("session_id"), saved.get("session_id"));
        }
        calls.push((fake.now(), body));
        if apply_action(reply.action, fake, config)? {
            continue;
        }
        fake.0
            .disconnect
            .set(steps.peek().is_some_and(|r| r.path == BYE));
        let data = reply.data.to_string();
        let response = format!(
            "HTTP/1.1 {} Reply\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{data}",
            reply.status,
            data.len()
        );
        socket.write_all(response.as_bytes()).await?;
    }
    Ok(calls)
}

async fn replay(script: Vec<Reply>, finish: Option<u64>) -> Test<Trace> {
    replay_full(script, finish, None, None).await
}

async fn replay_with_version(
    script: Vec<Reply>,
    finish: Option<u64>,
    blender_version: Option<&'static str>,
) -> Test<Trace> {
    replay_full(script, finish, blender_version, None).await
}

async fn replay_full(
    script: Vec<Reply>,
    finish: Option<u64>,
    blender_version: Option<&'static str>,
    pause_file_name: Option<&str>,
) -> Test<Trace> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let key = format!("host_aaaaaaaaaaaa_{}", "b".repeat(64));
    let api = BrenderApi::new(ClientConfig::new(
        &format!("http://{}", listener.local_addr()?),
        &key,
    )?)?;
    let config = HostConfig {
        pool: "mac".parse()?,
        state_dir: dir.path().to_owned(),
        source_app: None,
        runner_dir: None,
        keep_awake: false,
        pause_file: pause_file_name.map(|name| dir.path().join(name)),
    };
    let fake = Fake(Rc::new(Events {
        finish: finish.map(Duration::from_millis),
        blender_version,
        ..Events::default()
    }));
    let session = dir.path().join("session-mac.json");
    let pid = dir.path().join("worker-mac.pid");
    fs::write(&session, r#"{"session_id":"old"}"#)?;
    fs::write(&pid, "123")?;
    let host = run_with(
        &api,
        &config,
        fake.clone(),
        fake.clone(),
        Identity((finish != Some(0)).then_some("/bin/brender worker metal")),
        fake.0.stop.clone(),
    );
    let disconnected = script
        .last()
        .is_some_and(|r| r.path == BYE && r.status == 200);
    let server = serve(listener, script, &fake, &config, &key);
    let (result, calls) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(host, server) }).await?;
    let calls = calls?;
    assert!(!pid.try_exists()?);
    if result.is_ok() {
        assert_eq!(session.try_exists()?, !disconnected);
        if !disconnected {
            let saved: Value = serde_json::from_slice(&fs::read(session)?)?;
            assert_eq!(
                saved.get("session_id"),
                calls
                    .last()
                    .and_then(|(_, request)| request.get("session_id"))
            );
        }
    }
    Ok(Trace {
        calls,
        spawned: fake.0.spawned.get(),
        stopped: fake.0.stopped.get(),
        result,
    })
}

#[tokio::test]
async fn handover_active_completion_and_recent_idle_cadence() -> Test {
    let trace = replay(
        vec![
            idle(),
            pending(),
            take(),
            idle(),
            ended(),
            idle(),
            idle(),
            bye(),
        ],
        Some(9500),
    )
    .await?;
    assert_eq!(
        trace.times(),
        [0, 6000, 6000, 9000, 9500, 9500, 11000, 11000]
    );
    assert_eq!(trace.spawned, 1);
    assert_eq!(trace.stopped, None);
    assert_eq!(trace.field(0, "previous_session_id")?, "old");
    assert!(trace.field(1, "previous_session_id")?.is_null());
    assert_eq!(trace.field(2, "worker_protocol")?, 4);
    assert_eq!(trace.field(2, "blender_version")?, "5.3.1");
    assert_eq!(trace.field(3, "running_execution_id")?, "work");
    assert_eq!(trace.field(4, "started_at")?, "1970-01-01T00:00:06Z");
    assert_eq!(trace.field(4, "ended_at")?, "1970-01-01T00:00:09.5Z");
    assert_eq!(trace.field(7, "session_id")?, trace.field(0, "session_id")?);
    trace.result?;
    Ok(())
}

#[tokio::test]
async fn cancel_stops_and_retries_a_lost_end_before_polling() -> Test {
    let cancel = ok(POLL, json!({"cancel_execution_id":"work"}));
    let t = replay(
        vec![
            pending(),
            take(),
            cancel,
            fail(END, 503, "lost"),
            ended(),
            idle(),
            bye(),
        ],
        None,
    )
    .await?;
    assert_eq!(t.stopped, Some(Duration::from_secs(3)));
    assert_eq!(t.times(), [0, 0, 3000, 3000, 9000, 9000, 9000]);
    assert_eq!(t.field(3, "ended_at")?, t.field(4, "ended_at")?);
    t.result?;
    Ok(())
}

#[tokio::test]
async fn lost_take_retries_only_when_held_and_releases_wrong_state() -> Test {
    let t = replay(
        vec![
            pending(),
            fail(TAKE, 503, "lost"),
            held(),
            take(),
            ended(),
            idle(),
            bye(),
        ],
        Some(6250),
    )
    .await?;
    assert_eq!(t.times(), [0, 0, 6000, 6000, 6250, 6250, 6250]);
    assert_eq!(t.field(1, "session_id")?, t.field(3, "session_id")?);
    assert_eq!(t.spawned, 1);
    t.result?;
    let t = replay(
        vec![
            pending(),
            fail(TAKE, 503, "lost"),
            held(),
            fail(TAKE, 409, "wrong_state"),
            ended(),
            bye(),
        ],
        None,
    )
    .await?;
    assert_eq!(t.spawned, 0);
    assert!(t.field(4, "started_at")?.is_null());
    t.result?;
    Ok(())
}

#[tokio::test]
async fn paused_host_releases_held_and_skips_pending_work() -> Test {
    let mut lost = fail(TAKE, 503, "lost");
    lost.action = Action::Pause;
    let t = replay(
        vec![pending(), lost, held(), ended(), pending(), bye()],
        None,
    )
    .await?;
    assert_eq!(t.spawned, 0);
    assert_eq!(t.field(2, "paused")?, true);
    assert!(t.field(3, "started_at")?.is_null());
    t.result?;
    Ok(())
}

#[tokio::test]
async fn unknown_hold_wrong_digest_and_pause_during_take_never_spawn() -> Test {
    let mut wrong = take();
    *wrong.data.get_mut("image_digest").ok_or("missing digest")? =
        json!(format!("sha256:{}", "0".repeat(64)));
    let mut paused = take();
    paused.action = Action::Pause;
    let t = replay(
        vec![
            held(),
            ended(),
            pending(),
            wrong,
            ended(),
            pending(),
            paused,
            ended(),
            bye(),
        ],
        None,
    )
    .await?;
    assert_eq!(t.spawned, 0);
    for n in [1, 4, 7] {
        assert!(t.field(n, "started_at")?.is_null());
    }
    t.result?;
    Ok(())
}

#[tokio::test]
async fn initial_conflict_rotates_session_connected_conflict_stops_without_release() -> Test {
    let conflict = || fail(POLL, 409, "host_conflict");
    let t = replay(vec![conflict(), pending(), take(), conflict()], None).await?;
    assert_ne!(t.field(0, "session_id")?, t.field(1, "session_id")?);
    assert!(t.field(1, "previous_session_id")?.is_null());
    assert_eq!(t.stopped, Some(Duration::from_secs(9)));
    assert!(matches!(t.result,Err(Error::Api(ClientError::Refused(a))) if a.code=="host_conflict"));
    Ok(())
}

#[tokio::test]
async fn protocol_refusal_stops_worker_and_auth_errors_are_fatal() -> Test {
    let t = replay(
        vec![
            pending(),
            take(),
            fail(POLL, 409, "protocol_not_served"),
            ended(),
        ],
        None,
    )
    .await?;
    assert_eq!(t.stopped, Some(Duration::from_secs(3)));
    assert!(
        matches!(t.result,Err(Error::Api(ClientError::Refused(a))) if a.code=="protocol_not_served")
    );
    for status in [401, 403, 404] {
        let t = replay(vec![fail(POLL, status, "denied")], None).await?;
        assert!(matches!(
            (status, t.result),
            (401, Err(Error::Api(ClientError::Unauthorized)))
                | (403, Err(Error::Api(ClientError::Forbidden)))
                | (404, Err(Error::Api(ClientError::NotFound)))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn stop_during_a_stalled_poll_or_take_releases_before_disconnect() -> Test {
    let mut hung = idle();
    hung.action = Action::Stop;
    let active = replay(vec![pending(), take(), hung, ended(), bye()], None).await?;
    assert_eq!(active.stopped, Some(Duration::from_secs(3)));
    assert!(active.field(3, "started_at")?.is_string());
    active.result?;
    let mut lost = take();
    lost.action = Action::Stop;
    let pending = replay(vec![pending(), lost, ended(), bye()], None).await?;
    assert_eq!(pending.spawned, 0);
    assert!(pending.field(2, "started_at")?.is_null());
    pending.result?;
    Ok(())
}

#[tokio::test]
async fn deadline_stops_hung_worker_even_between_active_polls() -> Test {
    let mut script = vec![pending(), take()];
    script.extend((0..20).map(|_| idle()));
    script.extend([ended(), idle(), bye()]);
    let t = replay(script, None).await?;
    assert_eq!(t.stopped, Some(Duration::from_secs(61)));
    assert_eq!(t.field(22, "ended_at")?, "1970-01-01T00:01:01Z");
    t.result?;
    Ok(())
}

#[tokio::test]
async fn fast_exit_before_pid_record_still_reports_and_polls() -> Test {
    let trace = replay(
        vec![pending(), take(), ended(), idle(), idle(), bye()],
        Some(0),
    )
    .await?;
    assert_eq!(trace.times(), [0, 0, 0, 0, 1500, 1500]);
    assert_eq!(trace.spawned, 1);
    assert!(trace.field(2, "started_at")?.is_string());
    assert!(trace.field(3, "running_execution_id")?.is_null());
    trace.result?;
    Ok(())
}

#[tokio::test]
async fn offline_shutdown_preserves_session_and_succeeds() -> Test {
    let mut hung = idle();
    hung.action = Action::Stop;
    let trace = replay(
        vec![
            pending(),
            take(),
            hung,
            fail(END, 503, "offline"),
            fail(BYE, 503, "offline"),
        ],
        None,
    )
    .await?;
    assert_eq!(trace.stopped, Some(Duration::from_secs(3)));
    assert_eq!(trace.field(4, "session_id")?, trace.field(0, "session_id")?);
    trace.result?;
    Ok(())
}

#[tokio::test]
async fn missing_protocol_reports_upgrade_but_missing_order_is_released() -> Test {
    let mut unsupported = fail(POLL, 404, "protocol_not_served");
    unsupported.data = json!({"code":"protocol_not_served"});
    let trace = replay(vec![unsupported], None).await?;
    assert!(
        matches!(trace.result, Err(Error::Api(ClientError::Refused(a))) if a.code=="protocol_not_served"&&a.message.contains("Upgrade"))
    );
    let trace = replay(
        vec![
            pending(),
            take(),
            fail(END, 404, "gone"),
            idle(),
            idle(),
            bye(),
        ],
        Some(250),
    )
    .await?;
    assert_eq!(trace.times(), [0, 0, 250, 250, 1750, 1750]);
    assert!(trace.field(3, "running_execution_id")?.is_null());
    trace.result?;
    Ok(())
}

#[tokio::test]
async fn recent_work_keeps_short_cadence_on_lost_take_but_not_lost_poll() -> Test {
    let trace = replay(
        vec![
            pending(),
            take(),
            ended(),
            pending(),
            fail(TAKE, 503, "lost"),
            fail(POLL, 503, "lost"),
            held(),
            take(),
            ended(),
            idle(),
            bye(),
        ],
        Some(250),
    )
    .await?;
    assert_eq!(
        trace.times(),
        [0, 0, 250, 250, 250, 1750, 7750, 7750, 7750, 7750, 7750]
    );
    trace.result?;
    Ok(())
}

#[tokio::test]
async fn supported_patch_host_polls_own_version_and_accepts_canonical_digest() -> Test {
    let trace = replay_with_version(
        vec![pending(), take(), ended(), idle(), bye()],
        Some(250),
        Some("5.3.2"),
    )
    .await?;
    assert_eq!(trace.spawned, 1);
    assert_eq!(trace.field(0, "blender_version")?, "5.3.2");
    assert_eq!(trace.field(1, "blender_version")?, "5.3.2");
    assert!(trace.field(2, "started_at")?.is_string());
    trace.result?;

    let rejected = replay_with_version(
        vec![pending(), take(), ended(), bye()],
        Some(250),
        Some("5.4.0"),
    )
    .await?;
    assert_eq!(rejected.spawned, 0);
    assert_eq!(rejected.field(0, "blender_version")?, "5.4.0");
    assert!(rejected.field(2, "started_at")?.is_null());
    rejected.result?;
    Ok(())
}

#[tokio::test]
async fn pause_file_pauses_resumes_and_composes_without_killing_active_worker() -> Test {
    let mut touch_while_running = idle();
    touch_while_running.action = Action::TouchPauseFile;
    let mut local_pause = pending();
    local_pause.action = Action::Pause;
    let mut local_resume = pending();
    local_resume.action = Action::LocalResume;
    let mut remove_file = pending();
    remove_file.action = Action::RemovePauseFile;
    let trace = replay_full(
        vec![
            pending(),
            take(),
            touch_while_running,
            ended(),
            local_pause,
            local_resume,
            remove_file,
            pending(),
            take(),
            ended(),
            idle(),
            bye(),
        ],
        Some(3500),
        None,
        Some("external.pause"),
    )
    .await?;
    assert_eq!(trace.spawned, 2);
    assert_eq!(trace.stopped, None);
    assert!(trace.field(3, "started_at")?.is_string());
    assert_eq!(trace.field(4, "paused")?, true);
    assert_eq!(trace.field(5, "paused")?, true);
    assert_eq!(trace.field(6, "paused")?, true);
    assert_eq!(trace.field(7, "paused")?, false);
    trace.result?;
    Ok(())
}

#[tokio::test]
async fn mid_run_symlink_or_dir_at_pause_file_fails_closed_without_killing_worker() -> Test {
    for action in [Action::SymlinkPauseFile, Action::DirPauseFile] {
        let mut trigger = idle();
        trigger.action = action;
        let trace = replay_full(
            vec![pending(), take(), trigger, ended(), pending(), bye()],
            Some(3500),
            None,
            Some("external.pause"),
        )
        .await?;
        assert_eq!(trace.spawned, 1);
        assert_eq!(trace.stopped, None);
        assert!(trace.field(3, "started_at")?.is_string());
        assert_eq!(trace.field(4, "paused")?, true);
        trace.result?;
    }
    Ok(())
}

#[tokio::test]
async fn startup_rejects_directory_or_symlink_pause_file() -> Test {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let key = format!("host_aaaaaaaaaaaa_{}", "b".repeat(64));
    let api = BrenderApi::new(ClientConfig::new(
        &format!("http://{}", listener.local_addr()?),
        &key,
    )?)?;
    let bad_dir = dir.path().join("pause_dir");
    fs::create_dir(&bad_dir)?;
    let target = dir.path().join("real.flag");
    fs::write(&target, b"")?;
    let bad_link = dir.path().join("pause_link");
    std::os::unix::fs::symlink(&target, &bad_link)?;
    for pause_path in [bad_dir, bad_link] {
        let config = HostConfig {
            pool: "mac".parse()?,
            state_dir: dir.path().to_owned(),
            source_app: None,
            runner_dir: None,
            keep_awake: false,
            pause_file: Some(pause_path),
        };
        let fake = Fake(Rc::new(Events::default()));
        let res = run_with(
            &api,
            &config,
            fake.clone(),
            fake.clone(),
            Identity(None),
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(res, Err(Error::Invalid(_))));
    }
    Ok(())
}
