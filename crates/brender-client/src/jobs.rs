use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use brender_protocol::{
    client::{
        FrameAnswer, FrameList, FrameState, JobAnswer, JobList, JobRequest, JobState, RetryRequest,
    },
    types::{Count, FrameNumber, JobId, Md5, Positive, Sha256},
    wire::{Download, ImageFormat},
};
use futures_util::future::try_join_all;
use serde::Deserialize;
use tokio::{fs, sync::Semaphore, time::Instant};

use crate::{
    BrenderApi, ClientError, DEFAULT_DOWNLOAD_CONCURRENCY, Result,
    api::{Retry, wait_query},
};

#[derive(Deserialize)]
struct Manifest {
    version: u64,
    job_id: JobId,
    outcome: JobState,
    scene_sha256: Sha256,
    frames: Vec<ManifestFrame>,
}

#[derive(Deserialize)]
struct ManifestFrame {
    number: FrameNumber,
    state: FrameState,
    object: Option<StoredFile>,
}

#[derive(Deserialize)]
struct StoredFile {
    size: Count,
    md5: Md5,
}

impl BrenderApi {
    pub async fn submit_job(&self, request: &JobRequest, key: &str) -> Result<JobAnswer> {
        request
            .validate()
            .map_err(|_| ClientError::InvalidRequest)?;
        self.call(self.keyed("jobs", key)?.json(request), Retry::Reconcile)
            .await
    }

    pub async fn list_jobs(&self, limit: Option<Positive>, page: Option<&str>) -> Result<JobList> {
        self.call(
            self.get("jobs")
                .query(&[("limit", limit)])
                .query(&[("page", page)]),
            Retry::Idempotent,
        )
        .await
    }

    pub async fn job_status(&self, id: &JobId) -> Result<JobAnswer> {
        self.call(self.get(&format!("jobs/{id}")), Retry::Idempotent)
            .await
    }

    pub async fn wait_for_job(&self, id: &JobId, budget: Duration) -> Result<JobAnswer> {
        let start = Instant::now();
        let mut cursor = None;
        loop {
            let remaining = budget.saturating_sub(start.elapsed());
            let query = wait_query(remaining, cursor.as_deref());
            let request = self.get(&format!("jobs/{id}")).query(&query);
            let job: JobAnswer = self
                .call_within(remaining, request, Retry::Idempotent)
                .await?;
            if job.job_id != *id {
                return Err(ClientError::Json);
            }
            if job.state.ended() {
                return Ok(job);
            }
            cursor = Some(job.cursor);
        }
    }

    pub async fn cancel_job(&self, id: &JobId) -> Result<JobAnswer> {
        self.call(self.post(&format!("jobs/{id}/cancel")), Retry::Idempotent)
            .await
    }

    pub async fn retry_job(
        &self,
        id: &JobId,
        key: &str,
        request: Option<&RetryRequest>,
    ) -> Result<JobAnswer> {
        let mut post = self.keyed(&format!("jobs/{id}/retry"), key)?;
        if let Some(request) = request {
            request
                .validate()
                .map_err(|_| ClientError::InvalidRequest)?;
            if request.auto
                || request.pool.is_some()
                || request.provider.is_some()
                || request.region.is_some()
                || request.gpu.is_some()
            {
                post = post.json(request);
            }
        }
        self.call(post, Retry::Reconcile).await
    }

    pub async fn list_frames(
        &self,
        id: &JobId,
        after: Option<FrameNumber>,
        limit: Option<Positive>,
    ) -> Result<FrameList> {
        let request = self
            .get(&format!("jobs/{id}/frames"))
            .query(&[("after", after)])
            .query(&[("limit", limit)]);
        self.call(request, Retry::Idempotent).await
    }

    async fn renew_frame(&self, id: &JobId, number: FrameNumber) -> Result<Download> {
        let after = FrameNumber::try_from(i64::from(number) - 1).ok();
        let limit = Positive::try_from(1).map_err(|_| ClientError::InvalidRequest)?;
        let page = self.list_frames(id, after, Some(limit)).await?;
        page.frames
            .into_iter()
            .next()
            .filter(|f| f.number == number && f.state == FrameState::Done)
            .and_then(|f| f.download)
            .ok_or(ClientError::NotFound)
    }

    async fn manifest(
        &self,
        job: &JobAnswer,
        folder: &Path,
        overwrite: bool,
    ) -> Result<BTreeMap<FrameNumber, StoredFile>> {
        let id = &job.job_id;
        if job.files_until.is_none() {
            return Err(ClientError::NotFound);
        }
        let path = folder.join(format!("manifest-{id}.json"));
        let sign = async || {
            self.call(self.get(&format!("jobs/{id}/manifest")), Retry::Idempotent)
                .await
        };
        self.fetch(&sign().await?, &path, overwrite, sign).await?;
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(path).await?).map_err(|_| ClientError::Json)?;
        if manifest.version != 1
            || manifest.job_id != *id
            || manifest.scene_sha256 != job.scene_sha256
            || manifest.outcome != job.state
            || manifest.frames.is_empty()
            || !manifest.frames.is_sorted_by(|a, b| a.number < b.number)
        {
            return Err(ClientError::IntegrityMismatch);
        }
        let mut expected = BTreeMap::new();
        for frame in manifest.frames {
            match (frame.state, frame.object) {
                (FrameState::Done, Some(object)) => {
                    expected.insert(frame.number, object);
                }
                (FrameState::Failed | FrameState::Skipped, None) => {}
                _ => return Err(ClientError::IntegrityMismatch),
            }
        }
        Ok(expected)
    }

    pub async fn download_job_frames(
        &self,
        id: &JobId,
        folder: &Path,
        overwrite: bool,
    ) -> Result<Vec<PathBuf>> {
        let job = self.job_status(id).await?;
        if job.job_id != *id {
            return Err(ClientError::Json);
        }
        fs::create_dir_all(folder).await?;
        let mut expected = if job.state.ended() {
            Some(self.manifest(&job, folder, overwrite).await?)
        } else {
            None
        };
        let extension = match job.format {
            ImageFormat::Png => "png",
            ImageFormat::Exr => "exr",
            ImageFormat::Jpeg => return Err(ClientError::Json),
        };
        let slots = Semaphore::new(DEFAULT_DOWNLOAD_CONCURRENCY);
        let mut files = Vec::new();
        let mut after = None;
        loop {
            let page = self.list_frames(id, after, None).await?;
            if !page.frames.is_sorted_by(|a, b| a.number < b.number)
                || page.frames.first().is_some_and(|f| Some(f.number) <= after)
                || page
                    .next_after
                    .is_some_and(|n| page.frames.last().map(|f| f.number) != Some(n))
            {
                return Err(ClientError::Json);
            }
            let mut batch = Vec::new();
            for frame in page.frames.iter().filter(|f| f.state == FrameState::Done) {
                let download = checked_download(frame, expected.as_mut())?;
                let number = frame.number;
                let path = folder.join(format!("frame_{:04}.{extension}", i64::from(number)));
                let slots = &slots;
                batch.push(async move {
                    let _permit = slots
                        .acquire()
                        .await
                        .map_err(|_| ClientError::Unavailable)?;
                    self.fetch(download, &path, overwrite, async || {
                        self.renew_frame(id, number).await
                    })
                    .await?;
                    Ok::<_, ClientError>(path)
                });
            }
            files.extend(try_join_all(batch).await?);
            after = page.next_after;
            if after.is_none() {
                break;
            }
        }
        if expected.is_some_and(|remaining| !remaining.is_empty()) {
            return Err(ClientError::IntegrityMismatch);
        }
        Ok(files)
    }
}

fn checked_download<'a>(
    frame: &'a FrameAnswer,
    expected: Option<&mut BTreeMap<FrameNumber, StoredFile>>,
) -> Result<&'a Download> {
    let download = frame.download.as_ref().ok_or(ClientError::NotFound)?;
    if let Some(expected) = expected {
        let file = expected
            .remove(&frame.number)
            .ok_or(ClientError::IntegrityMismatch)?;
        if file.md5 != download.md5 || file.size != download.size {
            return Err(ClientError::IntegrityMismatch);
        }
    }
    Ok(download)
}
