use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use brender_protocol::{
    MAX_SCENE_CHUNKS,
    client::{
        SceneAnswer, SceneChunkCommitRequest, SceneChunkPlanAnswer, SceneChunkPlanRequest,
        SceneChunkRef, SceneState, SceneUploadRequest,
    },
    types::Sha256 as SceneHash,
    wire::{ErrorAnswer, SignedUpload},
};
use futures_util::{TryStreamExt, future::try_join_all};
use md5::{Digest, Md5};
use reqwest::{
    Body, Method, StatusCode,
    header::{CONTENT_ENCODING, CONTENT_LENGTH, HeaderName, HeaderValue},
};
use sha2::Sha256;
use tempfile::NamedTempFile;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
    sync::Semaphore,
    task::spawn_blocking,
    time::Instant,
};
use tokio_util::io::ReaderStream;

use super::{BLOCK_BYTES, TransferRetry, hex, storage_error, while_progressing};
use crate::{
    BrenderApi, ClientError, FIRST_PAUSE, Result, Retry,
    api::{RequestKind, backoff, bounded, read_api_body, status_error},
};

const MAX_REFUSED_ADDRESSES: usize = 3;
const BLEND_STARTS: &[&[u8]] = &[b"BLENDER", b"\x28\xb5\x2f\xfd", b"\x1f\x8b"];
const CHUNKED_UPLOAD_MIN_BYTES: u64 = 65_536;
const CDC_MIN_BYTES: usize = 32 * 1024;
const CDC_AVG_BYTES: usize = 128 * 1024;
const CDC_MAX_BYTES: usize = 512 * 1024;
const CHUNK_UPLOAD_CONCURRENCY: usize = 4;
const ZSTD_LEVEL: i32 = 3;

#[derive(Clone)]
struct ChunkSpan {
    offset: u64,
    len: usize,
    sha256: SceneHash,
}

struct ChunkedScan {
    upload: SceneUploadRequest,
    spans: Vec<ChunkSpan>,
    plan: SceneChunkPlanRequest,
}

enum ScanResult {
    Chunked(ChunkedScan),
    FallbackLegacy,
}

enum PlanOutcome {
    Ready(SceneAnswer),
    Upload(Vec<SceneHash>),
    Fallback,
}

async fn describe(file: &mut File) -> Result<SceneUploadRequest> {
    let mut block = vec![0; BLOCK_BYTES];
    let mut sha256 = Sha256::new();
    let mut md5 = Md5::new();
    let mut size = 0_i64;
    loop {
        let n = file.read(&mut block).await?;
        if n == 0 {
            break;
        }
        let bytes = block.get(..n).ok_or(ClientError::IntegrityMismatch)?;
        if size == 0 && !BLEND_STARTS.iter().any(|prefix| bytes.starts_with(prefix)) {
            return Err(ClientError::InvalidRequest);
        }
        sha256.update(bytes);
        md5.update(bytes);
        size = size
            .checked_add(i64::try_from(n).map_err(|_| ClientError::TooLarge)?)
            .ok_or(ClientError::TooLarge)?;
    }
    Ok(SceneUploadRequest {
        sha256: hex(&sha256.finalize())
            .parse()
            .map_err(|_| ClientError::IntegrityMismatch)?,
        md5: hex(&md5.finalize())
            .parse()
            .map_err(|_| ClientError::IntegrityMismatch)?,
        size: size.try_into().map_err(|_| ClientError::InvalidRequest)?,
    })
}

fn scan_chunks_blocking(path: &Path) -> Result<ScanResult> {
    let file = std::fs::File::open(path)?;
    let chunker = fastcdc::v2020::StreamCDC::new(file, CDC_MIN_BYTES, CDC_AVG_BYTES, CDC_MAX_BYTES);
    let mut full_sha = Sha256::new();
    let mut full_md5 = Md5::new();
    let mut size = 0_i64;
    let mut spans = Vec::new();
    let mut refs = Vec::new();
    for item in chunker {
        if refs.len() >= MAX_SCENE_CHUNKS {
            return Ok(ScanResult::FallbackLegacy);
        }
        let chunk = item.map_err(|_| ClientError::Io(std::io::ErrorKind::Other))?;
        if size == 0
            && !BLEND_STARTS
                .iter()
                .any(|prefix| chunk.data.starts_with(prefix))
        {
            return Err(ClientError::InvalidRequest);
        }
        full_sha.update(&chunk.data);
        full_md5.update(&chunk.data);
        let chunk_len = i64::try_from(chunk.length).map_err(|_| ClientError::TooLarge)?;
        size = size.checked_add(chunk_len).ok_or(ClientError::TooLarge)?;
        let chunk_sha: SceneHash = hex(&Sha256::digest(&chunk.data))
            .parse()
            .map_err(|_| ClientError::IntegrityMismatch)?;
        refs.push(SceneChunkRef {
            sha256: chunk_sha.clone(),
            size: chunk_len
                .try_into()
                .map_err(|_| ClientError::InvalidRequest)?,
        });
        spans.push(ChunkSpan {
            offset: chunk.offset,
            len: chunk.length,
            sha256: chunk_sha,
        });
    }
    let sha256: SceneHash = hex(&full_sha.finalize())
        .parse()
        .map_err(|_| ClientError::IntegrityMismatch)?;
    let md5 = hex(&full_md5.finalize())
        .parse()
        .map_err(|_| ClientError::IntegrityMismatch)?;
    let positive_size = size.try_into().map_err(|_| ClientError::InvalidRequest)?;
    Ok(ScanResult::Chunked(ChunkedScan {
        upload: SceneUploadRequest {
            sha256: sha256.clone(),
            size: positive_size,
            md5,
        },
        spans,
        plan: SceneChunkPlanRequest {
            sha256,
            size: positive_size,
            chunks: refs,
        },
    }))
}

fn read_and_compress_chunk(path: &Path, offset: u64, len: usize) -> Result<(Vec<u8>, bool)> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut raw = vec![0u8; len];
    file.read_exact(&mut raw)?;
    if let Ok(compressed) = zstd_native::compress(&raw, ZSTD_LEVEL)
        && compressed.len() < raw.len()
    {
        return Ok((compressed, true));
    }
    Ok((raw, false))
}

fn verified(scene: SceneAnswer, expected: &SceneHash) -> Result<SceneAnswer> {
    if scene.sha256 != *expected
        || !matches!(scene.state, SceneState::Ready | SceneState::Marked)
        || scene.upload.is_some()
    {
        return Err(ClientError::IntegrityMismatch);
    }
    Ok(scene)
}

impl BrenderApi {
    pub async fn scene(&self, hash: &SceneHash) -> Result<SceneAnswer> {
        let scene: SceneAnswer = self
            .call(self.get(&format!("scenes/{hash}")), RequestKind::Idempotent)
            .await?;
        if scene.sha256 != *hash {
            return Err(ClientError::IntegrityMismatch);
        }
        Ok(scene)
    }

    pub async fn upload_scene(&self, path: &Path) -> Result<SceneAnswer> {
        self.upload_scene_with_progress(path, || {}).await
    }

    pub async fn upload_scene_bytes(&self, bytes: &[u8]) -> Result<SceneAnswer> {
        self.upload_scene_bytes_with_progress(bytes, || {}).await
    }

    pub async fn upload_scene_bytes_with_progress(
        &self,
        bytes: &[u8],
        started: impl FnOnce(),
    ) -> Result<SceneAnswer> {
        let data = bytes.to_vec();
        let temp = spawn_blocking(move || -> std::io::Result<NamedTempFile> {
            let mut file = NamedTempFile::new()?;
            file.write_all(&data)?;
            file.flush()?;
            Ok(file)
        })
        .await
        .map_err(std::io::Error::other)??;
        let result = self.upload_scene_with_progress(temp.path(), started).await;
        let cleanup = spawn_blocking(move || temp.close()).await;
        if result.is_ok() {
            cleanup.map_err(std::io::Error::other)??;
        }
        result
    }

    pub async fn upload_scene_with_progress(
        &self,
        path: &Path,
        started: impl FnOnce(),
    ) -> Result<SceneAnswer> {
        let mut started = Some(started);
        let mut file = File::open(path).await?;
        let file_len = file.metadata().await?.len();
        if file_len >= CHUNKED_UPLOAD_MIN_BYTES {
            let owned = path.to_owned();
            if let ScanResult::Chunked(scan) = spawn_blocking(move || scan_chunks_blocking(&owned))
                .await
                .map_err(std::io::Error::other)??
            {
                if scan.plan.validate().is_ok()
                    && let Some(answer) = self.try_chunked_upload(path, &scan, &mut started).await?
                {
                    return Ok(answer);
                }
                return self
                    .upload_scene_legacy(&mut file, scan.upload, started)
                    .await;
            }
        }
        let request = describe(&mut file).await?;
        self.upload_scene_legacy(&mut file, request, started).await
    }

    async fn try_chunked_upload(
        &self,
        path: &Path,
        scan: &ChunkedScan,
        started: &mut Option<impl FnOnce()>,
    ) -> Result<Option<SceneAnswer>> {
        let missing = match self.plan_scene_chunks(&scan.plan).await? {
            PlanOutcome::Fallback => return Ok(None),
            PlanOutcome::Ready(answer) => return Ok(Some(answer)),
            PlanOutcome::Upload(missing) => missing,
        };
        if let Some(notify) = started.take() {
            notify();
        }
        let by_hash: HashMap<&SceneHash, &ChunkSpan> =
            scan.spans.iter().map(|span| (&span.sha256, span)).collect();
        let mut seen = HashSet::new();
        let mut to_upload = Vec::new();
        for hash in missing {
            if seen.insert(hash.clone()) {
                let entry = by_hash.get(&hash).ok_or(ClientError::IntegrityMismatch)?;
                to_upload.push((*entry).clone());
            }
        }
        let slots = Semaphore::new(CHUNK_UPLOAD_CONCURRENCY);
        let uploads = to_upload.into_iter().map(|span| {
            let slots = &slots;
            let file_path = path.to_owned();
            async move {
                let _permit = slots
                    .acquire()
                    .await
                    .map_err(|_| ClientError::Unavailable)?;
                self.upload_one_chunk(file_path, span).await
            }
        });
        try_join_all(uploads).await?;
        let commit = SceneChunkCommitRequest {
            sha256: scan.upload.sha256.clone(),
            size: scan.upload.size,
            chunks: scan.spans.iter().map(|s| s.sha256.clone()).collect(),
        };
        let answer: SceneAnswer = self
            .call(
                self.post("scenes/chunks/commit").json(&commit),
                RequestKind::Idempotent,
            )
            .await?;
        Ok(Some(verified(answer, &scan.upload.sha256)?))
    }

    async fn plan_scene_chunks(&self, request: &SceneChunkPlanRequest) -> Result<PlanOutcome> {
        let budget = self.policy.deadline;
        let operation = async {
            let mut pause = FIRST_PAUSE;
            loop {
                let attempt = self.post("scenes/chunks/plan").json(request);
                let attempt = if budget.is_none_or(|limit| limit > self.policy.idle_timeout) {
                    attempt.timeout(self.policy.idle_timeout)
                } else {
                    attempt
                };
                match self.send_plan_once(attempt, &request.sha256).await {
                    Err(ClientError::Unavailable | ClientError::Http)
                        if self.policy.retry == Retry::Automatic =>
                    {
                        backoff(&mut pause).await;
                    }
                    result => return result,
                }
            }
        };
        match budget {
            Some(limit) => bounded(limit, operation).await,
            None => operation.await,
        }
    }

    async fn send_plan_once(
        &self,
        request: reqwest::RequestBuilder,
        expected: &SceneHash,
    ) -> Result<PlanOutcome> {
        let response = self.send(request).await?;
        let status = response.status();
        if matches!(
            status,
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
        ) {
            return Ok(PlanOutcome::Fallback);
        }
        if let Some(error) = status_error(status) {
            return Err(error);
        }
        let bytes = read_api_body(response).await?;
        if !status.is_success() {
            let refusal = serde_json::from_slice(&bytes).unwrap_or_else(|_| ErrorAnswer {
                code: format!("http_{}", status.as_u16()),
                message: status.to_string(),
                possible_seconds: None,
                needed_nano_usd: None,
                work: None,
            });
            return Err(ClientError::Refused(refusal));
        }
        let plan: SceneChunkPlanAnswer =
            serde_json::from_slice(&bytes).map_err(|_| ClientError::Json)?;
        if plan.sha256 != *expected {
            return Err(ClientError::IntegrityMismatch);
        }
        if matches!(plan.status, SceneState::Ready | SceneState::Marked) {
            return Ok(PlanOutcome::Ready(SceneAnswer {
                sha256: plan.sha256,
                state: plan.status,
                upload: None,
                download: None,
                kept_until: None,
            }));
        }
        Ok(PlanOutcome::Upload(plan.missing))
    }

    async fn upload_one_chunk(&self, path: PathBuf, span: ChunkSpan) -> Result<()> {
        let offset = span.offset;
        let len = span.len;
        let (payload, is_zstd) =
            spawn_blocking(move || read_and_compress_chunk(&path, offset, len))
                .await
                .map_err(std::io::Error::other)??;
        let route = format!("scenes/chunks/{}", span.sha256);
        let budget = self.policy.deadline;
        let operation = async {
            let mut pause = FIRST_PAUSE;
            loop {
                let mut req = self.put_api(&route).body(payload.clone());
                if is_zstd {
                    req = req.header(CONTENT_ENCODING, "zstd");
                }
                if budget.is_none_or(|limit| limit > self.policy.idle_timeout) {
                    req = req.timeout(self.policy.idle_timeout);
                }
                match self.send_chunk_once(req).await {
                    Err(ClientError::Unavailable | ClientError::Http)
                        if self.policy.retry == Retry::Automatic =>
                    {
                        backoff(&mut pause).await;
                    }
                    result => return result,
                }
            }
        };
        match budget {
            Some(limit) => bounded(limit, operation).await,
            None => operation.await,
        }
    }

    async fn send_chunk_once(&self, request: reqwest::RequestBuilder) -> Result<()> {
        let response = self.send(request).await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        if let Some(error) = status_error(status) {
            return Err(error);
        }
        let bytes = read_api_body(response).await?;
        let refusal = serde_json::from_slice(&bytes).unwrap_or_else(|_| ErrorAnswer {
            code: format!("http_{}", status.as_u16()),
            message: status.to_string(),
            possible_seconds: None,
            needed_nano_usd: None,
            work: None,
        });
        Err(ClientError::Refused(refusal))
    }

    async fn upload_scene_legacy(
        &self,
        file: &mut File,
        request: SceneUploadRequest,
        mut started: Option<impl FnOnce()>,
    ) -> Result<SceneAnswer> {
        let mut retries = TransferRetry::new();
        let mut refused = 0;
        loop {
            let scene: SceneAnswer = self
                .call(self.post("scenes").json(&request), RequestKind::Idempotent)
                .await?;
            let Some(upload) = &scene.upload else {
                return verified(scene, &request.sha256);
            };
            if scene.sha256 != request.sha256 || scene.state != SceneState::Uploading {
                return Err(ClientError::IntegrityMismatch);
            }
            if let Some(notify) = started.take() {
                notify();
            }
            let broken = match self.put(upload, file, i64::from(request.size)).await {
                Ok(status) if status.is_success() || status == StatusCode::PRECONDITION_FAILED => {
                    false
                }
                Ok(status @ (StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN)) => {
                    refused += 1;
                    if refused >= MAX_REFUSED_ADDRESSES {
                        return Err(storage_error(status));
                    }
                    true
                }
                Ok(status)
                    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS =>
                {
                    true
                }
                Ok(status) => return Err(storage_error(status)),
                Err(ClientError::Unavailable | ClientError::Http) => true,
                Err(error) => return Err(error),
            };
            let confirm = self.post(&format!("scenes/{}/confirm", request.sha256));
            match self.call(confirm, RequestKind::Idempotent).await {
                Err(ClientError::Refused(error)) if broken && error.code == "scene_missing" => {
                    if self.policy.retry == Retry::Never {
                        return Err(ClientError::Refused(error));
                    }
                    retries.wait(self.policy.idle_timeout).await?;
                }
                result => return verified(result?, &request.sha256),
            }
        }
    }

    async fn put(&self, upload: &SignedUpload, file: &mut File, size: i64) -> Result<StatusCode> {
        let mut request = self.storage(Method::PUT, &upload.url)?;
        let mut signed_length = false;
        for (name, value) in upload.headers.expose() {
            let name = HeaderName::try_from(name).map_err(|_| ClientError::Json)?;
            if name == CONTENT_LENGTH {
                if signed_length || *value != size.to_string() {
                    return Err(ClientError::IntegrityMismatch);
                }
                signed_length = true;
            }
            let mut value = HeaderValue::try_from(value).map_err(|_| ClientError::Json)?;
            value.set_sensitive(true);
            request = request.header(name, value);
        }
        if !signed_length {
            request = request.header(CONTENT_LENGTH, size);
        }
        file.rewind().await?;
        let reader = file
            .try_clone()
            .await?
            .take(u64::try_from(size).map_err(|_| ClientError::TooLarge)?);
        while_progressing(self.policy.idle_timeout, move |progress| async move {
            let chunks = ReaderStream::with_capacity(reader, BLOCK_BYTES).inspect_ok(move |_| {
                progress.send_replace(Instant::now());
            });
            Ok(self
                .send(request.body(Body::wrap_stream(chunks)))
                .await?
                .status())
        })
        .await
    }
}
