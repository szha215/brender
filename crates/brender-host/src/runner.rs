use brender_client::{BrenderApi, ClientError};
use brender_protocol::{
    WORKER_PROTOCOL,
    host::{
        HostDisconnectRequest, HostEndedRequest, HostPollAnswer, HostPollRequest, HostTakeAnswer,
        HostTakeRequest,
    },
    types::{BlenderVersion, OperationId, PoolId, UtcTime},
};
use rustix::process::Pid;
use std::{
    io,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

use crate::{
    ACTIVE_POLL_SECONDS, Error, HARD_DEADLINE_GRACE_SECONDS, IDLE_POLL_SECONDS,
    RECENT_IDLE_POLL_SECONDS, RECENT_IDLE_WINDOW_SECONDS, Result, metal_image_digest,
    orphan::{self, ProcessIdentity},
    state,
    subprocess::{Metal, caffeinate},
};

pub struct HostConfig {
    pub pool: PoolId,
    pub state_dir: PathBuf,
    pub source_app: Option<PathBuf>,
    pub runner_dir: Option<PathBuf>,
    pub keep_awake: bool,
    pub pause_file: Option<PathBuf>,
}

pub trait Worker {
    fn pid(&self) -> Pid;
    fn finished(&mut self) -> io::Result<bool>;
    fn stop(&mut self) -> impl Future<Output = io::Result<()>>;
}

pub trait Spawn {
    type Child: Worker;
    fn prepare(&mut self, config: &HostConfig) -> impl Future<Output = Result<BlenderVersion>>;
    fn spawn(&mut self, config: &HostConfig, order: &HostTakeAnswer) -> Result<Self::Child>;
}

pub trait Clock {
    fn now(&self) -> Duration;
    fn utc(&self) -> UtcTime;
    fn sleep(&self, delay: Duration) -> impl Future<Output = ()>;
}

impl Clock for Instant {
    fn now(&self) -> Duration {
        self.elapsed()
    }
    fn utc(&self) -> UtcTime {
        UtcTime::now()
    }
    fn sleep(&self, delay: Duration) -> impl Future<Output = ()> {
        tokio::time::sleep(delay)
    }
}

enum Order<W> {
    Idle,
    Taking(OperationId),
    Running {
        worker: W,
        id: OperationId,
        start: UtcTime,
        deadline: Duration,
    },
    Ended(OperationId, HostEndedRequest),
}

struct Host<'a, S: Spawn, C, P> {
    api: &'a BrenderApi,
    config: &'a HostConfig,
    pause_file: Option<PathBuf>,
    clock: C,
    spawn: S,
    identity: std::sync::Arc<P>,
    poll_failed: bool,
    stop: CancellationToken,
    poll: HostPollRequest,
    connected: bool,
    order: Order<S::Child>,
    activity: Option<Duration>,
}

pub async fn run(api: &BrenderApi, config: &HostConfig) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let stop = CancellationToken::new();
    let host = run_with(
        api,
        config,
        Metal::default(),
        Instant::now(),
        orphan::Ps,
        stop.clone(),
    );
    tokio::pin!(host);
    tokio::select! {
        result=&mut host=>return result,
        _=term.recv()=>(),
        _=interrupt.recv()=>(),
    }
    stop.cancel();
    host.await
}

pub async fn run_with(
    api: &BrenderApi,
    config: &HostConfig,
    mut spawn: impl Spawn,
    clock: impl Clock,
    identity: impl ProcessIdentity + Send + Sync + 'static,
    stop: CancellationToken,
) -> Result<()> {
    let pause_file = config
        .pause_file
        .as_deref()
        .map(state::validate_pause_file)
        .transpose()?;
    let _lock = match state::helper_lock(&config.state_dir, &config.pool) {
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
            return Err("another host holds the pool lock".into());
        }
        result => result?,
    };
    let dir = config.state_dir.clone();
    let pool_id = config.pool.clone();
    let identity = tokio::task::spawn_blocking(move || {
        orphan::cleanup_orphan(&dir, &pool_id, Duration::from_secs(3), &identity)?;
        Ok::<_, Error>(std::sync::Arc::new(identity))
    })
    .await
    .map_err(io::Error::other)??;
    let blender_version = tokio::select! {
        ()=stop.cancelled()=>return Ok(()),
        result=spawn.prepare(config)=>result?,
    };
    let _awake = if config.keep_awake {
        caffeinate(std::process::id())
    } else {
        None
    };
    let poll = HostPollRequest {
        session_id: session()?,
        previous_session_id: state::previous(&config.state_dir, &config.pool)?,
        paused: false,
        blender_version,
        worker_protocol: WORKER_PROTOCOL.try_into()?,
        running_execution_id: None,
    };
    let mut host = Host {
        api,
        config,
        pause_file,
        clock,
        spawn,
        identity,
        stop,
        poll,
        connected: false,
        poll_failed: false,
        order: Order::Idle,
        activity: None,
    };
    let result = host.drive().await;
    let conflict = matches!(&result,Err(Error::Api(ClientError::Refused(answer))) if answer.code=="host_conflict");
    let cleanup = host.shutdown(result.is_ok(), conflict).await;
    result.and(cleanup)
}

fn session() -> Result<OperationId> {
    OperationId::random().map_err(|_| "could not generate host session".into())
}

impl<S: Spawn, C: Clock, P: ProcessIdentity + Send + Sync + 'static> Host<'_, S, C, P> {
    fn paused(&self) -> Result<bool> {
        Ok(
            state::is_locally_paused(&self.config.state_dir, &self.config.pool)?
                || self
                    .pause_file
                    .as_deref()
                    .is_some_and(state::is_pause_file_present),
        )
    }

    async fn drive(&mut self) -> Result<()> {
        while !self.stop.is_cancelled() {
            match self.step().await {
                Ok(()) => (),
                Err(Error::Api(error)) => self.refusal(error)?,
                Err(e) => return Err(e),
            }
            let end = self.clock.now() + self.interval()?;
            while !self.stop.is_cancelled() && self.clock.now() < end && !self.finished()? {
                let left = end.saturating_sub(self.clock.now());
                tokio::select! {
                    ()=self.stop.cancelled()=>break,
                    ()=self.clock.sleep(left.min(Duration::from_millis(250)))=>()
                }
            }
        }
        Ok(())
    }

    fn interval(&self) -> Result<Duration> {
        let seconds = if matches!(self.order, Order::Running { .. }) {
            ACTIVE_POLL_SECONDS
        } else if !self.poll_failed
            && !matches!(self.order, Order::Ended(..))
            && !self.paused()?
            && self.activity.is_some_and(|t| {
                self.clock.now().saturating_sub(t)
                    < Duration::from_secs_f64(RECENT_IDLE_WINDOW_SECONDS)
            })
        {
            RECENT_IDLE_POLL_SECONDS
        } else {
            IDLE_POLL_SECONDS
        };
        Ok(Duration::from_secs_f64(seconds))
    }

    fn refusal(&mut self, mut error: ClientError) -> Result<()> {
        match &mut error {
            ClientError::Refused(a) if a.code == "protocol_not_served" => {
                a.message.push_str(" Upgrade brender on this Mac.");
                return Err(error.into());
            }
            ClientError::Unauthorized | ClientError::Forbidden | ClientError::NotFound => {
                return Err(error.into());
            }
            ClientError::Refused(a) if a.code == "host_conflict" && !self.connected => {
                self.poll.session_id = session()?;
                self.poll.previous_session_id = None;
            }
            ClientError::Refused(a)
                if matches!(a.code.as_str(), "host_conflict" | "token_invalid") =>
            {
                return Err(error.into());
            }
            _ => (),
        }
        eprintln!("host request failed ({error})");
        Ok(())
    }

    fn finished(&mut self) -> Result<bool> {
        if let Order::Running {
            worker, deadline, ..
        } = &mut self.order
        {
            return Ok(worker.finished()? || self.clock.now() >= *deadline);
        }
        Ok(false)
    }

    async fn finish(&mut self) -> Result<()> {
        if let Order::Running {
            worker, id, start, ..
        } = &mut self.order
        {
            if !worker.finished()? {
                worker.stop().await?;
            }
            let (id, start) = (id.clone(), *start);
            self.activity = Some(self.clock.now());
            self.poll.running_execution_id = None;
            self.end(id, Some(start));
            orphan::clear(&self.config.state_dir, &self.config.pool);
        }
        Ok(())
    }

    fn end(&mut self, id: OperationId, started_at: Option<UtcTime>) {
        self.order = Order::Ended(
            id,
            HostEndedRequest {
                session_id: self.poll.session_id.clone(),
                started_at,
                ended_at: self.clock.utc(),
            },
        );
    }

    async fn flush(&mut self) -> Result<()> {
        if let Order::Ended(id, request) = &self.order {
            let result = self.api.host_ended(&self.config.pool, id, request).await;
            match result {
                Ok(()) => (),
                Err(ClientError::Refused(a))
                    if matches!(a.code.as_str(), "host_conflict" | "token_invalid") =>
                {
                    self.order = Order::Idle;
                    return Err(ClientError::Refused(a).into());
                }
                Err(
                    e @ (ClientError::Refused(_)
                    | ClientError::NotFound
                    | ClientError::Unauthorized
                    | ClientError::Forbidden
                    | ClientError::TooLarge),
                ) => eprintln!("host ended report refused ({e})"),
                Err(e) => return Err(e.into()),
            }
            self.order = Order::Idle;
        }
        Ok(())
    }

    async fn step(&mut self) -> Result<()> {
        if self.finished()? {
            self.finish().await?;
        }
        self.flush().await?;
        self.poll.paused = self.paused()?;
        if self.poll.paused && matches!(self.order, Order::Taking(_)) {
            self.order = Order::Idle;
        }
        let poll = self.api.host_poll(&self.config.pool, &self.poll);
        let answer = tokio::select! {
            ()=self.stop.cancelled()=>return Ok(()),
            answer=poll=>answer,
        };
        self.poll_failed = answer.is_err();
        let answer = answer?;
        if !self.connected {
            self.connected = true;
            self.poll.previous_session_id = None;
            state::save(
                &self.config.state_dir,
                &self.config.pool,
                Some(&self.poll.session_id),
            )?;
        }
        if !self.stop.is_cancelled() {
            self.handle(answer).await?;
        }
        self.flush().await
    }

    async fn handle(&mut self, answer: HostPollAnswer) -> Result<()> {
        if let Order::Running { id, .. } = &self.order {
            if answer.cancel_execution_id.as_ref() == Some(id) || self.finished()? {
                self.finish().await?;
            }
        } else if let Some(id) = answer.cancel_execution_id {
            self.end(id, None);
        } else if let Some(id) = answer.held_execution_id {
            if matches!(&self.order,Order::Taking(pending) if *pending==id)
                && !self.poll.paused
                && !self.paused()?
            {
                self.take(id, true).await?;
            } else {
                self.end(id, None);
            }
        } else {
            self.order = Order::Idle;
            if let Some(id) = answer.pending_execution_id
                && !self.poll.paused
                && !self.paused()?
            {
                self.take(id, false).await?;
            }
        }
        Ok(())
    }

    async fn take(&mut self, id: OperationId, held: bool) -> Result<()> {
        let request = HostTakeRequest {
            session_id: self.poll.session_id.clone(),
            blender_version: Some(self.poll.blender_version.clone()),
            worker_protocol: Some(self.poll.worker_protocol),
        };
        self.order = Order::Taking(id.clone());
        let result = tokio::select! {
            ()=self.stop.cancelled()=>return Ok(()),
            result=self.api.host_take(&self.config.pool,&id,&request)=>result,
        };
        let taken = match result {
            Ok(taken) => taken,
            Err(ClientError::Refused(a)) if held && a.code == "wrong_state" => {
                self.end(id, None);
                return Ok(());
            }
            Err(e @ ClientError::Refused(_)) => {
                self.order = Order::Idle;
                return Err(e.into());
            }
            Err(e) => return Err(e.into()),
        };
        self.start(id, &taken).await
    }

    async fn start(&mut self, id: OperationId, taken: &HostTakeAnswer) -> Result<()> {
        let digest = metal_image_digest(
            self.poll.blender_version.as_ref(),
            u32::try_from(WORKER_PROTOCOL).map_err(|_| "invalid protocol")?,
        );
        if taken.execution_id != id || taken.image_digest.as_ref() != digest {
            eprintln!("refusing mismatched Metal order or image digest");
            self.end(id, None);
            return Ok(());
        }
        if self.paused()? || self.stop.is_cancelled() {
            self.end(id, None);
            return Ok(());
        }
        let timeout = u64::try_from(i64::from(taken.timeout_seconds))
            .map_err(|_| "invalid worker timeout")?;
        let start = self.clock.utc();
        let worker = match self.spawn.spawn(self.config, taken) {
            Ok(worker) => worker,
            Err(e) => {
                eprintln!("Metal worker failed to start ({e})");
                self.end(id, None);
                return Ok(());
            }
        };
        let pid = worker.pid();
        let now = self.clock.now();
        let deadline = now + Duration::from_secs(timeout + HARD_DEADLINE_GRACE_SECONDS);
        self.activity = Some(now);
        self.poll.running_execution_id = Some(id.clone());
        self.order = Order::Running {
            worker,
            id,
            start,
            deadline,
        };
        let identity = self.identity.clone();
        let dir = self.config.state_dir.clone();
        let pool = self.config.pool.clone();
        match tokio::task::spawn_blocking(move || {
            orphan::record_pid(&dir, &pool, pid, identity.as_ref())
        })
        .await
        {
            Ok(Ok(())) => (),
            Ok(Err(e)) => eprintln!("could not record Metal worker PID ({e})"),
            Err(_) => eprintln!("worker PID recording task failed"),
        }
        Ok(())
    }

    async fn shutdown(&mut self, clean: bool, conflict: bool) -> Result<()> {
        self.finish().await?;
        if conflict {
            return Ok(());
        }
        if let Order::Taking(id) = &self.order {
            self.end(id.clone(), None);
        }
        match self.flush().await {
            Err(Error::Api(e)) => {
                eprintln!("host shutdown report failed ({e})");
                if matches!(e, ClientError::Refused(a) if a.code=="host_conflict") {
                    return Ok(());
                }
            }
            result => result?,
        }
        if self.connected && clean {
            let request = HostDisconnectRequest {
                session_id: self.poll.session_id.clone(),
            };
            match self.api.host_disconnect(&self.config.pool, &request).await {
                Ok(()) => state::save(&self.config.state_dir, &self.config.pool, None)?,
                Err(e) => eprintln!("host disconnect failed ({e})"),
            }
        }
        Ok(())
    }
}
