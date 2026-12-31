use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    time::Duration,
};

use brender_protocol::{
    MAX_ERROR_CHARS,
    runner::{FrameResult, RunnerRequest, RunnerResult, UsedSettings},
    types::{FrameNumber, Milliseconds, OperationId},
    wire::{FailureReason, FramePartsIn, RenderSettings},
    worker::{
        ChunkWork, ClaimAnswer, ClaimRequest, EndReason, FrameCommitRequest, FrameFailureRequest,
        FrameUploadRequest, LeaseName, WorkerEndReason as End,
    },
};
use tokio::time::Instant;

use crate::{
    Error, Result,
    blender_process::BlenderProcess,
    millis, operation, picture,
    supervisor::{Phase, Worker, path_text, runner_extension},
};

struct Batch<'a> {
    worker: &'a Worker,
    settings: &'a RenderSettings,
    timeout: Duration,
    scene: Option<PathBuf>,
    runner: Option<BlenderProcess>,
    pinned: Option<UsedSettings>,
}

struct Attempt<'a> {
    lease: &'a LeaseName,
    frame: FrameNumber,
    id: OperationId,
    format: brender_protocol::wire::ImageFormat,
    owner: u32,
    next: Option<FrameNumber>,
}

pub async fn render(worker: &Worker, settings: &RenderSettings, timeout: Duration) -> Result<End> {
    let mut batch = Batch {
        worker,
        settings,
        timeout,
        scene: None,
        runner: None,
        pinned: None,
    };
    let mut previous = None;
    loop {
        worker.phase(Phase::Idle)?;
        let request = ClaimRequest {
            claim_id: operation()?,
            previous: previous.clone(),
        };
        let answer = worker
            .beating(None, None, worker.api.claim_chunk(&request))
            .await?;
        match answer {
            ClaimAnswer::End(end) => {
                if let Some(process) = batch.runner.take() {
                    let _ = process.quit().await;
                }
                return end_reason(end);
            }
            ClaimAnswer::Chunk(chunk) => {
                let lease = LeaseName {
                    chunk_index: chunk.chunk_index,
                    epoch: chunk.epoch,
                };
                if previous.as_ref().is_some_and(|old: &LeaseName| {
                    old.chunk_index == lease.chunk_index && old.epoch >= lease.epoch
                }) {
                    return Err(Error::LeaseLost);
                }
                match batch.chunk(&lease, chunk).await {
                    Err(Error::LeaseLost) => {
                        batch.runner = None;
                        worker.frame(None)?;
                    }
                    result => result?,
                }
                previous = Some(lease);
            }
        }
    }
}

fn end_reason(end: EndReason) -> Result<End> {
    Ok(match end {
        EndReason::NoWork => End::NoWork,
        EndReason::JobEnded => End::JobEnded,
        EndReason::Yielded => End::Yielded,
        EndReason::TimeLimit => End::TimeLimit,
        EndReason::Maintenance => End::Maintenance,
        EndReason::Stopped => End::Stopped,
        _ => return Err(Error::Protocol),
    })
}

impl Batch<'_> {
    async fn prepare(&mut self) -> Result<()> {
        if self.scene.is_none() {
            self.scene = Some(self.worker.download().await?);
        }
        if self.runner.is_none() {
            let path = self.scene.as_deref().ok_or(Error::Io)?;
            let (runner, used) = self
                .worker
                .open(path, Some(self.settings), self.pinned.is_some())
                .await?;
            let used = used.ok_or(Error::Runner)?;
            self.pin(&used)?;
            self.pinned = Some(used);
            self.runner = Some(runner);
        }
        Ok(())
    }

    fn pin(&self, used: &UsedSettings) -> Result<()> {
        if self.pinned.as_ref().is_some_and(|first| {
            first.resolution != used.resolution
                || first.samples != used.samples
                || (self.settings.camera.is_some() && first.camera != used.camera)
                || first.color_mode != used.color_mode
                || first.color_depth != used.color_depth
        }) {
            return Err(Error::scene(FailureReason::SettingsInvalid, None));
        }
        Ok(())
    }

    async fn chunk(&mut self, lease: &LeaseName, chunk: ChunkWork) -> Result<()> {
        let worker = self.worker;
        let mut order = VecDeque::from(chunk.frames);
        let mut mismatched = HashSet::new();
        while let Some(frame) = order.pop_front() {
            worker.beating(Some(lease), None, self.prepare()).await?;
            worker.phase(Phase::Rendering)?;
            worker.beat(Some(lease), Some(frame)).await?;
            worker.frame(Some(frame))?;
            let attempt = Attempt {
                lease,
                frame,
                id: operation()?,
                format: self.settings.format,
                owner: self.runner.as_ref().ok_or(Error::Runner)?.owner(),
                next: order.front().copied(),
            };
            let result = worker
                .beating(Some(lease), Some(frame), self.render_one(&attempt))
                .await;
            match result {
                Ok(()) | Err(Error::Closed) => (),
                Err(Error::Mismatch) if mismatched.insert(frame) => order.push_front(frame),
                Err(
                    e @ (Error::Timeout
                    | Error::Runner
                    | Error::Command(_)
                    | Error::Picture
                    | Error::Storage
                    | Error::Link
                    | Error::Mismatch
                    | Error::Refused(413)),
                ) => {
                    if matches!(e, Error::Timeout | Error::Runner) {
                        self.runner = None;
                    }
                    if attempt.failed(worker, &e).await? {
                        order.push_back(frame);
                    }
                }
                Err(error @ Error::Scene { .. }) => {
                    if let Some(runner) = self.runner.as_ref() {
                        worker.failure_tail(runner)?;
                    }
                    return Err(error);
                }
                Err(e) => return Err(e),
            }
            worker.frame(None)?;
        }
        Ok(())
    }

    async fn render_one(&mut self, attempt: &Attempt<'_>) -> Result<()> {
        let runner = self.runner.as_mut().ok_or(Error::Runner)?;
        let path = runner.workspace().join(format!(
            "{}.{}",
            attempt.id,
            runner_extension(self.settings.format)
        ));
        let output = path_text(&path)?;
        let started = Instant::now();
        let response = runner
            .request(self.timeout, |id| RunnerRequest::RenderFrame {
                id,
                frame: attempt.frame,
                output,
            })
            .await?;
        let elapsed = millis(started.elapsed());
        let RunnerResult::Render(render) = response else {
            return Err(Error::Runner);
        };
        self.pin(&render.used)?;
        self.worker.phase(Phase::Uploading)?;
        let expected_version = self.runner.as_ref().ok_or(Error::Runner)?.blender_version();
        let size = self
            .worker
            .check(&render.used, self.settings, expected_version)?;
        attempt
            .publish(self.worker, &path, render, size, elapsed)
            .await
    }
}

impl Attempt<'_> {
    async fn renewed<T>(&self, worker: &Worker, call: impl AsyncFn() -> Result<T>) -> Result<T> {
        for _ in 0..2 {
            match call().await {
                Err(Error::LeaseExpired) => worker.beat(Some(self.lease), None).await?,
                result => return result,
            }
        }
        Err(Error::LeaseLost)
    }

    async fn failed(&self, worker: &Worker, error: &Error) -> Result<bool> {
        let message = FrameFailureRequest {
            chunk_index: self.lease.chunk_index,
            epoch: self.lease.epoch,
            frame: self.frame,
            attempt_id: self.id.clone(),
            error: error.to_string().chars().take(MAX_ERROR_CHARS).collect(),
        };
        match self
            .renewed(worker, async || worker.api.frame_failure(&message).await)
            .await
        {
            Ok(answer) => Ok(answer.may_try_again),
            Err(Error::Closed) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn publish(
        &self,
        worker: &Worker,
        path: &Path,
        render: FrameResult,
        size: [u32; 2],
        render_ms: Milliseconds,
    ) -> Result<()> {
        let start = Instant::now();
        let artifact =
            picture::picture(path.to_owned(), self.owner, self.format, size, render.bytes).await;
        let _ = tokio::fs::remove_file(path).await;
        let file = artifact?;
        let upload = FrameUploadRequest {
            chunk_index: self.lease.chunk_index,
            epoch: self.lease.epoch,
            frame: self.frame,
            attempt_id: self.id.clone(),
            size: file.size,
            md5: file.md5.clone(),
        };
        let packing = start.elapsed();
        let uploading = Instant::now();
        for _ in 0..3 {
            let target = self
                .renewed(worker, async || {
                    worker.api.request_frame_upload(&upload).await
                })
                .await?;
            match worker.api.storage.upload(&target, &file).await {
                Err(Error::Link) => continue,
                result => result?,
            }
            let parts = FramePartsIn {
                prepare_ms: render.parts.prepare_ms,
                sampling_ms: render.parts.sampling_ms,
                save_ms: render.parts.save_ms.map(|ms| {
                    millis(Duration::from_millis(i64::from(ms).unsigned_abs()) + packing)
                }),
                upload_ms: Some(millis(uploading.elapsed())),
            };
            let message = FrameCommitRequest {
                chunk_index: upload.chunk_index,
                epoch: upload.epoch,
                frame: self.frame,
                attempt_id: self.id.clone(),
                size: file.size,
                md5: file.md5,
                render_ms,
                next_frame: self.next,
            };
            return self
                .renewed(worker, async || {
                    worker.api.commit_frame(&message, &parts).await
                })
                .await;
        }
        Err(Error::Link)
    }
}
