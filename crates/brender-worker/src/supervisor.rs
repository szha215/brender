use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use brender_protocol::{
    MAX_ERROR_CHARS, RUNNER_JSONL_VERSION,
    runner::{Device, Format, RunnerRequest, RunnerResult, UsedSettings},
    types::{BlenderVersion, Dimension, FrameNumber, Milliseconds},
    wire::{FailureReason, ImageFormat, JobFailureIn, PhasesIn, RenderSettings, WorkerReportIn},
    worker::{
        EndRequest, HeartbeatRequest, LeaseName, RegisterAnswer, RendersOn, WorkAssignment,
        WorkerEndReason as End,
    },
};
use tempfile::TempDir;
use tokio::{
    signal::unix::{SignalKind, signal},
    time::{Instant, sleep, timeout, timeout_at},
};

use crate::{
    Error, Result,
    api::{Api, Config},
    batch,
    blender_process::{BlenderProcess, RunnerConfig, verify_used_device},
    duration, millis, private_dir, session,
};

pub enum Phase {
    Starting,
    Loading,
    Rendering,
    Uploading,
    Idle,
}

struct Timing {
    current: Phase,
    since: Instant,
    totals: PhasesIn,
    frame: Option<(FrameNumber, Instant)>,
    unsaved: bool,
    output_tail: String,
}

impl Timing {
    fn tick(&mut self) -> PhasesIn {
        let slot = match self.current {
            Phase::Starting => &mut self.totals.starting_ms,
            Phase::Loading => &mut self.totals.loading_ms,
            Phase::Rendering => &mut self.totals.rendering_ms,
            Phase::Uploading => &mut self.totals.uploading_ms,
            Phase::Idle => &mut self.totals.idle_ms,
        };
        let now = Instant::now();
        *slot = millis(
            Duration::from_millis(i64::from(*slot).unsigned_abs()) + now.duration_since(self.since),
        );
        self.since = now;
        self.totals.clone()
    }
}

pub(crate) struct Worker {
    pub api: Api,
    pub assignment: RegisterAnswer,
    pub runner: RunnerConfig,
    pub device: Device,
    pub limit: Instant,
    pub scenes: TempDir,
    timing: Mutex<Timing>,
}

pub async fn run(config: Config, runner: RunnerConfig) -> Result<End> {
    run_with_signal(config, runner, signal(SignalKind::terminate())?).await
}

pub async fn run_with_signal(
    config: Config,
    runner: RunnerConfig,
    mut terminate: tokio::signal::unix::Signal,
) -> Result<End> {
    let started = Instant::now();
    let (api, assignment) = tokio::select! {
        biased;
        _=terminate.recv()=>return Ok(End::Maintenance),
        result=Api::register(config,started)=>result?,
    };
    let device = match assignment.renders_on {
        RendersOn::Optix => Device::Optix,
        RendersOn::Metal => Device::Metal,
        RendersOn::CpuForTests => Device::Cpu,
    };
    let limit = started
        .checked_add(duration(assignment.time_limit_seconds))
        .ok_or(Error::Protocol)?;
    let timing = Mutex::new(Timing {
        current: Phase::Starting,
        since: started,
        totals: PhasesIn::default(),
        frame: None,
        unsaved: false,
        output_tail: String::new(),
    });
    let scenes = private_dir()?;
    if rustix::process::geteuid().is_root() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(scenes.path(), std::fs::Permissions::from_mode(0o711))?;
    }
    let worker = Worker {
        api,
        assignment,
        runner,
        device,
        limit,
        scenes,
        timing,
    };
    let outcome = tokio::select! {
        result=worker.work()=>result,
        _=terminate.recv()=>Ok(End::Maintenance),
    };
    if let Err(error @ (Error::Unreachable | Error::WorkerEnded)) = outcome {
        return Err(error);
    }
    let end = worker.report(outcome)?;
    if end.reason == End::Maintenance {
        timeout(Duration::from_secs(8), worker.api.end_worker(&end))
            .await
            .map_err(|_| Error::Unreachable)??;
    } else {
        worker.api.end_worker(&end).await?;
    }
    Ok(end.reason)
}

impl Worker {
    async fn work(&self) -> Result<End> {
        match &self.assignment.work {
            WorkAssignment::Render {
                render,
                frame_timeout_seconds,
                ..
            } => timeout_at(
                self.limit,
                batch::render(self, render, duration(*frame_timeout_seconds)),
            )
            .await
            .map_err(|_| Error::Limit)?,
            WorkAssignment::Session {
                generation,
                idle_seconds,
                ..
            } => {
                let deadline = self
                    .limit
                    .checked_add(session::GRACE)
                    .ok_or(Error::Protocol)?;
                timeout_at(
                    deadline,
                    self.beating(
                        None,
                        None,
                        session::serve(self, *generation, duration(*idle_seconds)),
                    ),
                )
                .await
                .map_err(|_| Error::Limit)?
            }
        }
    }

    fn report(&self, outcome: Result<End>) -> Result<EndRequest> {
        let mut timing = self.timing.lock().map_err(|_| Error::Io)?;
        let mut report = WorkerReportIn {
            phases: timing.tick(),
            unfinished_frame_ms: timing
                .frame
                .map_or_else(Milliseconds::default, |(_, at)| millis(at.elapsed())),
            ..Default::default()
        };
        let reason = match outcome {
            Ok(end) => end,
            Err(Error::Stopped) => End::Stopped,
            Err(Error::JobEnded) => End::JobEnded,
            Err(Error::Limit) => End::TimeLimit,
            Err(e @ Error::Scene { reason, .. }) => {
                report.failure = Some(JobFailureIn {
                    reason,
                    message: e.to_string().chars().take(MAX_ERROR_CHARS).collect(),
                    frame: timing.frame.map(|(frame, _)| frame),
                    output_tail: std::mem::take(&mut timing.output_tail),
                    needed_nano_usd: None,
                });
                End::SceneFailed
            }
            Err(e) => {
                report.message = e.to_string().chars().take(MAX_ERROR_CHARS).collect();
                End::Crashed
            }
        };
        if timing.unsaved {
            report.message = "changes after the last save were lost".into();
        }
        Ok(EndRequest { reason, report })
    }

    pub fn failure_tail(&self, runner: &BlenderProcess) -> Result<()> {
        let text = runner.last_output().join("\n");
        let skip = text
            .chars()
            .count()
            .saturating_sub(brender_protocol::MAX_OUTPUT_TAIL_CHARS);
        self.timing.lock().map_err(|_| Error::Io)?.output_tail = text.chars().skip(skip).collect();
        Ok(())
    }

    pub fn unsaved(&self) -> Result<()> {
        self.timing.lock().map_err(|_| Error::Io)?.unsaved = true;
        Ok(())
    }

    pub fn phase(&self, phase: Phase) -> Result<()> {
        let mut clock = self.timing.lock().map_err(|_| Error::Io)?;
        clock.tick();
        clock.current = phase;
        Ok(())
    }

    pub fn frame(&self, frame: Option<FrameNumber>) -> Result<()> {
        self.timing.lock().map_err(|_| Error::Io)?.frame = frame.map(|f| (f, Instant::now()));
        Ok(())
    }

    pub async fn beat(&self, lease: Option<&LeaseName>, frame: Option<FrameNumber>) -> Result<()> {
        let phases = self.timing.lock().map_err(|_| Error::Io)?.tick();
        let message = match lease {
            Some(name) => HeartbeatRequest::Leased {
                phases,
                lease: name.clone(),
                current_frame: frame,
            },
            None => HeartbeatRequest::Idle { phases },
        };
        self.api.heartbeat(&message).await
    }

    pub async fn beating<T>(
        &self,
        lease: Option<&LeaseName>,
        frame: Option<FrameNumber>,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let beats = async {
            loop {
                sleep(duration(self.assignment.heartbeat_seconds)).await;
                self.beat(lease, frame).await?;
            }
        };
        tokio::select! {r=beats=>r,r=work=>r}
    }

    pub async fn download(&self) -> Result<PathBuf> {
        self.phase(Phase::Loading)?;
        let path = self.scenes.path().join("scene.blend");
        let assignment = &self.assignment;
        for _ in 0..3 {
            match self
                .api
                .storage
                .download(&assignment.scene, &assignment.scene_sha256, &path)
                .await
            {
                Err(Error::Integrity) => (),
                result => return result.map(|()| path),
            }
        }
        Err(Error::Integrity)
    }

    pub async fn open(
        &self,
        scene: &Path,
        settings: Option<&RenderSettings>,
        was_open: bool,
    ) -> Result<(BlenderProcess, Option<UsedSettings>)> {
        self.phase(Phase::Loading)?;
        let mut runner =
            BlenderProcess::start_in(&self.runner, self.device, self.scenes.path()).await?;
        let scene = path_text(scene)?;
        let blender_version = runner.blender_version().clone();
        let device = self.device;
        let allow_scripts = self.assignment.allow_scripts;
        let protocol = RUNNER_JSONL_VERSION;
        let result = runner
            .request(Duration::from_mins(15), |id| match settings {
                Some(render) => RunnerRequest::Open {
                    id,
                    protocol,
                    scene,
                    blender_version,
                    device,
                    allow_scripts,
                    resolution: resolution(render),
                    samples: render.samples,
                    camera: render.camera.clone(),
                    format: format(render.format),
                },
                None => RunnerRequest::OpenLive {
                    id,
                    protocol,
                    scene,
                    blender_version,
                    device,
                    allow_scripts,
                },
            })
            .await;
        let opened = match result {
            Ok(RunnerResult::Open(open)) => self
                .check(
                    &open.used,
                    settings.ok_or(Error::Runner)?,
                    runner.blender_version(),
                )
                .map(|_| Some(open.used)),
            Ok(RunnerResult::Empty {}) if settings.is_none() => Ok(None),
            Err(Error::Runner | Error::Timeout) if !was_open => {
                Err(Error::scene(FailureReason::SceneUnreadable, None))
            }
            Err(error) => Err(error),
            _ => Err(Error::Runner),
        };
        if matches!(opened, Err(Error::Scene { .. })) {
            self.failure_tail(&runner)?;
        }
        Ok((runner, opened?))
    }

    pub fn check(
        &self,
        used: &UsedSettings,
        render: &RenderSettings,
        expected_blender_version: &BlenderVersion,
    ) -> Result<[u32; 2]> {
        verify_used_device(used, self.device)?;
        if used.engine != "CYCLES" {
            return Err(Error::scene(
                FailureReason::WrongEngine,
                Some("set bpy.context.scene.render.engine = 'CYCLES'".into()),
            ));
        }
        let actual = used.resolution.map(i64::from);
        if &used.blender_version != expected_blender_version
            || used.format != format(render.format)
            || resolution(render).is_some_and(|size| size.map(i64::from) != actual)
            || render
                .samples
                .is_some_and(|n| i64::from(n) != i64::from(used.samples))
            || render
                .camera
                .as_ref()
                .is_some_and(|name| name.as_ref() != used.camera)
        {
            return Err(Error::scene(FailureReason::SettingsInvalid, None));
        }
        let [w, h] = actual;
        Ok([
            w.try_into().map_err(|_| Error::Picture)?,
            h.try_into().map_err(|_| Error::Picture)?,
        ])
    }
}

pub fn path_text(path: &Path) -> Result<String> {
    Ok(path.to_str().ok_or(Error::Io)?.to_owned())
}

pub fn resolution(render: &RenderSettings) -> Option<[Dimension; 2]> {
    render.width.zip(render.height).map(|(w, h)| [w, h])
}

pub fn format(image: ImageFormat) -> Format {
    match image {
        ImageFormat::Png | ImageFormat::Webp => Format::Png,
        ImageFormat::Jpeg => Format::Jpeg,
        ImageFormat::Exr => Format::Exr,
    }
}

pub fn extension(image: ImageFormat) -> &'static str {
    match image {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::Webp => "webp",
        ImageFormat::Exr => "exr",
    }
}

pub fn runner_extension(image: ImageFormat) -> &'static str {
    match image {
        ImageFormat::Png | ImageFormat::Webp => "png",
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::Exr => "exr",
    }
}
