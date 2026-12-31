use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

use brender_protocol::{
    INLINE_PICTURE_BYTES_MAX, MAX_COMMAND_ERROR_CHARS,
    redact::redact_text,
    runner::{RunnerRequest, RunnerResult},
    types::{
        FrameNumber, MAX_WAIT_SECONDS, OperationId, PictureName, Positive, SecretBase64, Sha256,
    },
    wire::{CommandKind, RenderSettings},
    worker::{
        CommandResultIn, CommandWork, FinishCommandRequest, InterruptRequest, NextCommandRequest,
        PictureIn, PictureUploadRequest, SaveCommitRequest, SaveUploadRequest,
        WorkerEndReason as End,
    },
};
use sha2::Digest;
use tokio::{
    io::AsyncReadExt,
    time::{Instant, sleep},
};

use crate::{
    Error, Result,
    blender_process::BlenderProcess,
    duration, hex, millis, operation,
    picture::{self, Artifact},
    supervisor::{Phase, Worker, extension, format, path_text, resolution, runner_extension},
};

pub const GRACE: Duration = Duration::from_secs(240);

struct Session<'a> {
    worker: &'a Worker,
    runner: BlenderProcess,
    generation: Positive,
    sequence: i64,
    dirty: Option<Positive>,
    scene: PathBuf,
    sha: Sha256,
}

struct Budget {
    allowed: Duration,
    spent: Duration,
    limit: Instant,
}

impl Budget {
    async fn request(
        &mut self,
        runner: &mut BlenderProcess,
        make: impl FnOnce(Positive) -> RunnerRequest,
    ) -> Result<RunnerResult> {
        let start = Instant::now();
        let left = self
            .allowed
            .saturating_sub(self.spent)
            .min(self.limit.saturating_duration_since(start));
        if left.is_zero() {
            return Err(Error::Timeout);
        }
        let result = runner.request(left, make).await;
        self.spent += start.elapsed();
        result
    }
}

pub async fn serve(worker: &Worker, generation: Positive, idle: Duration) -> Result<End> {
    let scene = worker.download().await?;
    let (runner, _) = worker.open(&scene, None, false).await?;
    worker.api.session_ready(generation).await?;
    let mut session = Session {
        worker,
        runner,
        generation,
        sequence: 0,
        dirty: None,
        scene,
        sha: worker.assignment.scene_sha256.clone(),
    };
    let end = session.poll(idle).await?;
    if let Some(sequence) = session.dirty {
        let mut budget = Budget {
            allowed: GRACE,
            spent: Duration::ZERO,
            limit: worker.limit + GRACE,
        };
        match session.save(sequence, &mut budget).await {
            Ok(_) => (),
            Err(
                e @ (Error::Unreachable | Error::WorkerEnded | Error::JobEnded | Error::Stopped),
            ) => return Err(e),
            Err(_) => worker.unsaved()?,
        }
    }
    let _ = session.runner.quit().await;
    Ok(end)
}

fn result() -> CommandResultIn {
    CommandResultIn {
        output: String::new(),
        error: String::new(),
        pictures: Vec::new(),
        scene_sha256: None,
        run_ms: brender_protocol::types::Milliseconds::default(),
    }
}

impl Session<'_> {
    async fn poll(&mut self, idle: Duration) -> Result<End> {
        let mut idle_at = Instant::now().checked_add(idle).ok_or(Error::Protocol)?;
        loop {
            if self.runner.exited()? {
                self.recover(None, result(), Error::Runner).await?;
            }
            let deadline = idle_at.min(self.worker.limit);
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(if deadline == self.worker.limit {
                    End::TimeLimit
                } else {
                    End::Idle
                });
            }
            self.worker.phase(Phase::Idle)?;
            let wait = i64::try_from(left.as_secs())
                .map_err(|_| Error::Protocol)?
                .min(MAX_WAIT_SECONDS);
            let request = NextCommandRequest {
                generation: self.generation,
                wait_seconds: wait.try_into()?,
            };
            let started = Instant::now();
            let answer = self.worker.api.next_command(&request).await?;
            if answer.stop {
                return Ok(End::Stopped);
            }
            if let Some(command) = answer.command {
                self.execute(command).await?;
                idle_at = Instant::now().checked_add(idle).ok_or(Error::Protocol)?;
            } else {
                sleep(
                    Duration::from_millis(50)
                        .saturating_sub(started.elapsed())
                        .min(left),
                )
                .await;
            }
        }
    }

    async fn execute(&mut self, command: CommandWork) -> Result<()> {
        if i64::from(command.sequence) <= self.sequence {
            return Err(Error::Stale);
        }
        self.sequence = command.sequence.into();
        self.runner.forget_output();
        self.worker.phase(Phase::Rendering)?;
        let mut result = result();
        let mut budget = Budget {
            allowed: duration(command.timeout_seconds),
            spent: Duration::ZERO,
            limit: self.worker.limit,
        };
        let outcome = match command.kind {
            CommandKind::Run => {
                self.dirty = Some(command.sequence);
                self.run(&command, &mut budget, &mut result).await
            }
            CommandKind::Save => {
                budget.limit += GRACE;
                self.save(command.sequence, &mut budget)
                    .await
                    .map(|warning| {
                        result.scene_sha256 = Some(self.sha.clone());
                        result.output = warning;
                    })
            }
        };
        result.run_ms = millis(budget.spent);
        self.complete(command.command_id, result, outcome).await
    }

    async fn complete(
        &mut self,
        command_id: OperationId,
        mut result: CommandResultIn,
        outcome: Result<()>,
    ) -> Result<()> {
        match outcome {
            Ok(()) => (),
            Err(Error::Code { output, traceback }) => {
                result.output = bounded(output.expose());
                result.error = format!("The code failed.\n{}", redact_text(traceback.expose()))
                    .chars()
                    .take(MAX_COMMAND_ERROR_CHARS)
                    .collect();
            }
            Err(
                e @ (Error::Runner
                | Error::Timeout
                | Error::Scene {
                    reason: brender_protocol::wire::FailureReason::GpuInactive,
                    ..
                }),
            ) => {
                return self.recover(Some(command_id), result, e).await;
            }
            Err(
                e @ (Error::Command(_)
                | Error::Scene { .. }
                | Error::Picture
                | Error::Link
                | Error::Storage
                | Error::Integrity
                | Error::Refused(413)
                | Error::Mismatch
                | Error::RetrySave),
            ) => {
                result.error = e
                    .to_string()
                    .chars()
                    .take(MAX_COMMAND_ERROR_CHARS)
                    .collect();
            }
            Err(e) => return Err(e),
        }
        let message = FinishCommandRequest {
            generation: self.generation,
            command_id,
            succeeded: result.error.is_empty(),
            result,
        };
        self.finish(message).await
    }

    async fn finish(&self, mut message: FinishCommandRequest) -> Result<()> {
        let api = &self.worker.api;
        match api.finish_command(&message).await {
            Err(Error::Refused(413) | Error::Mismatch) if !message.result.pictures.is_empty() => (),
            other => return other,
        }
        let retry = async {
            for picture in &mut message.result.pictures {
                if let PictureIn::Inline { name, data, .. } = picture {
                    let file = picture::inline(data.expose().as_ref().to_vec()).await?;
                    *picture = self
                        .upload_picture(&message.command_id, name.clone(), &file)
                        .await?;
                }
            }
            api.finish_command(&message).await
        }
        .await;
        match retry {
            Err(
                Error::Refused(413)
                | Error::Mismatch
                | Error::Link
                | Error::Storage
                | Error::StorageUnavailable
                | Error::Integrity
                | Error::Io
                | Error::Picture
                | Error::Config,
            ) => {
                message.succeeded = false;
                message.result.error = "The preview could not be stored".into();
                message.result.pictures.clear();
                api.finish_command(&message).await
            }
            other => other,
        }
    }

    async fn run(
        &mut self,
        command: &CommandWork,
        budget: &mut Budget,
        result: &mut CommandResultIn,
    ) -> Result<()> {
        if !command.code.is_empty() {
            let response = budget
                .request(&mut self.runner, |id| RunnerRequest::RunCode {
                    id,
                    code: command.code.clone(),
                })
                .await?;
            let RunnerResult::Code(code) = response else {
                return Err(Error::Runner);
            };
            result.output = bounded(&code.output);
        }
        if let Some(preview) = &command.preview {
            let mut seen = HashSet::new();
            let mut remaining = INLINE_PICTURE_BYTES_MAX;
            for &frame in &preview.frames {
                if !seen.insert(frame) {
                    continue;
                }
                let (name, file) = self.preview(&preview.render, frame, budget).await?;
                self.worker.phase(Phase::Uploading)?;
                let size = usize::try_from(i64::from(file.size)).map_err(|_| Error::Picture)?;
                let picture = if size <= remaining {
                    let data = tokio::fs::read(file.path()).await?;
                    if data.len() != size || hex(&md5::Md5::digest(&data)) != file.md5.as_ref() {
                        return Err(Error::Integrity);
                    }
                    remaining -= size;
                    PictureIn::Inline {
                        name,
                        data: SecretBase64::new(data.try_into()?),
                        md5: file.md5,
                    }
                } else {
                    self.upload_picture(&command.command_id, name, &file)
                        .await?
                };
                result.pictures.push(picture);
            }
        }
        Ok(())
    }

    async fn preview(
        &mut self,
        render: &RenderSettings,
        frame: FrameNumber,
        budget: &mut Budget,
    ) -> Result<(PictureName, Artifact)> {
        self.worker.phase(Phase::Rendering)?;
        let suffix = extension(render.format);
        let runner_suffix = runner_extension(render.format);
        let name = format!("{:04}.{suffix}", i64::from(frame)).parse()?;
        let path = self
            .runner
            .workspace()
            .join(format!("{}.{runner_suffix}", operation()?));
        let output = path_text(&path)?;
        let reply = budget
            .request(&mut self.runner, |id| RunnerRequest::RenderPreview {
                id,
                frame,
                output,
                resolution: resolution(render),
                samples: render.samples,
                camera: render.camera.clone(),
                format: format(render.format),
            })
            .await?;
        let RunnerResult::Render(rendered) = reply else {
            return Err(Error::Runner);
        };
        let size = self
            .worker
            .check(&rendered.used, render, self.runner.blender_version())?;
        let file = picture::picture(
            path.clone(),
            self.runner.owner(),
            render.format,
            size,
            rendered.bytes,
        )
        .await;
        let _ = tokio::fs::remove_file(path).await;
        Ok((name, file?))
    }

    async fn upload_picture(
        &self,
        command: &OperationId,
        name: PictureName,
        file: &Artifact,
    ) -> Result<PictureIn> {
        let request = PictureUploadRequest {
            generation: self.generation,
            command_id: command.clone(),
            name: name.clone(),
            size: file.size,
            md5: file.md5.clone(),
        };
        for _ in 0..3 {
            let target = self.worker.api.request_picture_upload(&request).await?;
            match self.worker.api.storage.upload(&target.upload, file).await {
                Err(Error::Link) => continue,
                result => result?,
            }
            return Ok(PictureIn::Uploaded {
                name,
                key: target.key,
            });
        }
        Err(Error::Link)
    }

    async fn save(&mut self, sequence: Positive, budget: &mut Budget) -> Result<String> {
        let path = self
            .runner
            .workspace()
            .join(format!("{}.blend", operation()?));
        let output = path_text(&path)?;
        let response = budget
            .request(&mut self.runner, |id| RunnerRequest::Save { id, output })
            .await?;
        let RunnerResult::Save(saved) = response else {
            return Err(Error::Runner);
        };
        self.worker.phase(Phase::Uploading)?;
        let copy = picture::save(
            path.clone(),
            self.runner.owner(),
            saved.bytes,
            self.worker.scenes.path().to_owned(),
        )
        .await;
        let _ = tokio::fs::remove_file(path).await;
        let file = copy?;
        self.store(&file, sequence).await?;
        let (_, new) = file.file.keep().map_err(|_| Error::Io)?;
        let old = std::mem::replace(&mut self.scene, new);
        self.sha = file.sha256;
        self.dirty = None;
        tokio::fs::remove_file(old).await?;
        if i64::from(saved.count) > 0 || !saved.not_packed.is_empty() {
            return Ok(format!(
                "Warning, {} files are outside the saved scene",
                saved.count
            ));
        }
        Ok(String::new())
    }

    async fn store(&self, file: &Artifact, sequence: Positive) -> Result<()> {
        let api = &self.worker.api;
        let generation = self.generation;
        let upload = SaveUploadRequest {
            generation,
            sha256: file.sha256.clone(),
            md5: file.md5.clone(),
            size: file.size,
        };
        let commit = SaveCommitRequest {
            generation,
            save_id: operation()?,
            sha256: file.sha256.clone(),
            last_sequence: i64::from(sequence).try_into()?,
        };
        let started = Instant::now();
        let mut mismatched = false;
        let mut links = 0;
        loop {
            let attempt = async {
                if let Some(target) = api.request_save_upload(&upload).await?.upload {
                    api.storage.upload(&target, file).await?;
                }
                api.commit_save(&commit).await
            }
            .await;
            match attempt {
                Err(Error::Link) if links < 2 => links += 1,
                Err(Error::Mismatch) if !mismatched => mismatched = true,
                Err(Error::RetrySave) if started.elapsed() < Duration::from_secs(120) => {
                    sleep(Duration::from_secs(15)).await;
                }
                result => return result,
            }
        }
    }

    async fn recover(
        &mut self,
        command_id: Option<OperationId>,
        mut result: CommandResultIn,
        error: Error,
    ) -> Result<()> {
        self.runner.stop().await?;
        result.error = error
            .to_string()
            .chars()
            .take(MAX_COMMAND_ERROR_CHARS)
            .collect();
        if command_id.is_some() {
            result.output = bounded(&self.runner.last_output().join("\n"));
        }
        let mut request = InterruptRequest {
            generation: self.generation,
            command_id,
            result,
        };
        let answer = match self.worker.api.interrupt(&request).await {
            Err(Error::Refused(413) | Error::Mismatch) if !request.result.pictures.is_empty() => {
                request.result.pictures.clear();
                self.worker.api.interrupt(&request).await?
            }
            result => result?,
        };
        if answer.generation <= self.generation {
            return Err(Error::Stale);
        }
        self.generation = answer.generation;
        if self.dirty.take().is_some()
            && (request.command_id.is_none() || Instant::now() >= self.worker.limit)
        {
            self.worker.unsaved()?;
        }
        if Instant::now() >= self.worker.limit {
            return Err(Error::Limit);
        }
        verify(&self.scene, &self.sha).await?;
        (self.runner, _) = self.worker.open(&self.scene, None, true).await?;
        self.worker.api.session_ready(self.generation).await
    }
}

fn bounded(value: &str) -> String {
    brender_capture::bounded_tail(&redact_text(value)).to_owned()
}

async fn verify(path: &Path, expected: &Sha256) -> Result<()> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut sha = sha2::Sha256::new();
    let mut block = vec![0; 1 << 20];
    loop {
        let count = file.read(&mut block).await?;
        if count == 0 {
            break;
        }
        sha.update(block.get(..count).ok_or(Error::Integrity)?);
    }
    if hex(&sha.finalize()) != expected.as_ref() {
        return Err(Error::Integrity);
    }
    Ok(())
}
