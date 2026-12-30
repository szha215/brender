use std::{io::Write, path::Path};

use brender_protocol::{
    client::{SceneAnswer, SceneState, SceneUploadRequest},
    types::Sha256 as SceneHash,
    wire::SignedUpload,
};
use futures_util::TryStreamExt;
use md5::{Digest, Md5};
use reqwest::{
    Body, Method, StatusCode,
    header::{CONTENT_LENGTH, HeaderName, HeaderValue},
};
use sha2::Sha256;
use tempfile::NamedTempFile;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
    task::spawn_blocking,
    time::Instant,
};
use tokio_util::io::ReaderStream;

use super::{BLOCK_BYTES, TransferRetry, hex, storage_error, while_progressing};
use crate::{BrenderApi, ClientError, Result, api::RequestKind};

const MAX_REFUSED_ADDRESSES: usize = 3;
const BLEND_STARTS: &[&[u8]] = &[b"BLENDER", b"\x28\xb5\x2f\xfd", b"\x1f\x8b"];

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
        let request = describe(&mut file).await?;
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
            let broken = match self.put(upload, &mut file, i64::from(request.size)).await {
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
                    if self.policy.retry == crate::Retry::Never {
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
