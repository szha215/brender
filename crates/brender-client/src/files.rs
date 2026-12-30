use std::{io, path::Path, time::Duration};

use brender_protocol::{
    client::{SceneAnswer, SceneState},
    types::{FrameNumber, JobId, Sha256},
    wire::Download,
};
use md5::{Digest, Md5};
use reqwest::{Method, Response, StatusCode, header};
use tempfile::{NamedTempFile, TempPath};
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::watch,
    task::spawn_blocking,
    time::{Instant, timeout},
};

use crate::{
    BrenderApi, ClientError, FIRST_PAUSE, Result,
    api::{backoff, response_is_zstd, status_error},
};

mod upload;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Overwrite {
    Refuse,
    Replace,
}

#[derive(Clone, Copy)]
pub(crate) enum Renew<'a> {
    Same,
    Frame(&'a JobId, FrameNumber),
    Manifest(&'a JobId),
    Scene(&'a Sha256),
}

impl<'a> Renew<'a> {
    fn scene_hash(self) -> Option<&'a Sha256> {
        match self {
            Self::Scene(hash) => Some(hash),
            _ => None,
        }
    }

    async fn refresh(self, api: &BrenderApi, original: &Download) -> Result<Download> {
        match self {
            Self::Same => Ok(original.clone()),
            Self::Frame(id, number) => api.renew_frame(id, number).await,
            Self::Manifest(id) => api.sign_manifest(id).await,
            Self::Scene(hash) => scene_download(&api.scene(hash).await?).cloned(),
        }
    }
}

fn scene_download(scene: &SceneAnswer) -> Result<&Download> {
    if !matches!(scene.state, SceneState::Ready | SceneState::Marked) || scene.upload.is_some() {
        return Err(ClientError::NotFound);
    }
    scene.download.as_ref().ok_or(ClientError::NotFound)
}

struct Checksums {
    md5: Md5,
    sha256: Option<sha2::Sha256>,
}

impl Checksums {
    fn new(hash: Option<&Sha256>) -> Self {
        Self {
            md5: Md5::new(),
            sha256: hash.map(|_| sha2::Sha256::new()),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        self.md5.update(bytes);
        if let Some(sha) = &mut self.sha256 {
            sha.update(bytes);
        }
    }

    fn matches(self, download: &Download, hash: Option<&Sha256>) -> bool {
        let digest: [u8; 16] = self.md5.finalize().into();
        download.md5 == digest.into()
            && self.sha256.map(|sha| hex(&sha.finalize())).as_deref() == hash.map(AsRef::as_ref)
    }
}

const NO_ADDRESS: &str = "https://address-left-out.invalid/";
const BLOCK_BYTES: usize = 1 << 20;

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

async fn while_progressing<T, F: Future<Output = Result<T>>>(
    idle: Duration,
    transfer: impl FnOnce(watch::Sender<Instant>) -> F,
) -> Result<T> {
    let progress = watch::Sender::new(Instant::now());
    let mut operation = std::pin::pin!(transfer(progress.clone()));
    loop {
        let remaining = idle.saturating_sub(progress.borrow().elapsed());
        if remaining.is_zero() {
            return Err(ClientError::DeadlineExceeded);
        }
        if let Ok(result) = timeout(remaining, &mut operation).await {
            return result;
        }
    }
}

struct TransferRetry {
    started: Option<Instant>,
    pause: Duration,
}

impl TransferRetry {
    fn new() -> Self {
        Self {
            started: None,
            pause: FIRST_PAUSE,
        }
    }

    async fn wait(&mut self, budget: Duration) -> Result<()> {
        let started = self.started.get_or_insert_with(Instant::now);
        if started.elapsed().saturating_add(self.pause) >= budget {
            return Err(ClientError::DeadlineExceeded);
        }
        backoff(&mut self.pause).await;
        Ok(())
    }
}

struct PendingPath {
    path: Option<TempPath>,
    runtime: tokio::runtime::Handle,
}

impl Drop for PendingPath {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            self.runtime.spawn_blocking(move || drop(path));
        }
    }
}

struct PartialFile {
    file: File,
    size: u64,
    checksums: Checksums,
}

impl PartialFile {
    async fn create(target: &Path, hash: Option<&Sha256>) -> Result<(Self, PendingPath)> {
        let folder = target
            .parent()
            .ok_or(ClientError::InvalidRequest)?
            .to_owned();
        let (file, pending) = spawn_blocking(move || {
            let (file, path) = NamedTempFile::new_in(folder)?.into_parts();
            let pending = PendingPath {
                path: Some(path),
                runtime: tokio::runtime::Handle::current(),
            };
            io::Result::Ok((file, pending))
        })
        .await
        .map_err(io::Error::other)??;
        Ok((
            Self {
                file: File::from_std(file),
                size: 0,
                checksums: Checksums::new(hash),
            },
            pending,
        ))
    }

    async fn reset_file(&mut self) -> Result<()> {
        self.file.rewind().await?;
        self.file.set_len(0).await?;
        self.size = 0;
        self.checksums.md5.reset();
        if let Some(sha) = &mut self.checksums.sha256 {
            sha.reset();
        }
        Ok(())
    }

    async fn receive_zstd(
        &mut self,
        mut response: Response,
        expected: u64,
        progress: &watch::Sender<Instant>,
    ) -> Result<()> {
        let mut decoder = zstd_native::StreamDecoder::new();
        let window_log = expected
            .max(1024)
            .checked_next_power_of_two()
            .map_or(27, u64::trailing_zeros)
            .clamp(10, 27);
        decoder.set_window_log_max(window_log);
        let mut out = vec![0u8; 64 * 1024];
        while let Some(chunk) = response.chunk().await? {
            let mut input = chunk.as_ref();
            while !input.is_empty() {
                let step = decoder
                    .decode(input, &mut out)
                    .map_err(|_| ClientError::IntegrityMismatch)?;
                input = input
                    .get(step.read..)
                    .ok_or(ClientError::IntegrityMismatch)?;
                self.write_decoded(&out, step.written, expected, progress)
                    .await?;
                if step.read == 0 && step.written == 0 {
                    return Err(ClientError::IntegrityMismatch);
                }
            }
        }
        loop {
            let step = decoder
                .decode(&[], &mut out)
                .map_err(|_| ClientError::IntegrityMismatch)?;
            self.write_decoded(&out, step.written, expected, progress)
                .await?;
            if step.written == 0 {
                if !step.at_frame_boundary || self.size != expected {
                    return Err(ClientError::IntegrityMismatch);
                }
                return Ok(());
            }
        }
    }

    async fn write_decoded(
        &mut self,
        out: &[u8],
        written: usize,
        expected: u64,
        progress: &watch::Sender<Instant>,
    ) -> Result<()> {
        if written == 0 {
            return Ok(());
        }
        let len = written as u64;
        if len > expected - self.size {
            return Err(ClientError::IntegrityMismatch);
        }
        let bytes = out.get(..written).ok_or(ClientError::IntegrityMismatch)?;
        self.file.write_all(bytes).await?;
        self.checksums.update(bytes);
        self.size += len;
        progress.send_replace(Instant::now());
        Ok(())
    }

    async fn receive(
        &mut self,
        mut response: Response,
        expected: u64,
        progress: &watch::Sender<Instant>,
    ) -> Result<()> {
        if response_is_zstd(&response) {
            if response.status() == StatusCode::PARTIAL_CONTENT {
                return Err(ClientError::IntegrityMismatch);
            }
            if self.size != 0 {
                self.reset_file().await?;
            }
            return self.receive_zstd(response, expected, progress).await;
        }
        if response.status() == StatusCode::PARTIAL_CONTENT {
            let range = response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok());
            let last = expected.checked_sub(1).ok_or(ClientError::TooLarge)?;
            if range != Some(&format!("bytes {}-{last}/{expected}", self.size)) {
                return Err(ClientError::IntegrityMismatch);
            }
        } else if self.size != 0 {
            self.reset_file().await?;
        }
        if response
            .content_length()
            .is_some_and(|n| n > expected - self.size)
        {
            return Err(ClientError::TooLarge);
        }
        while let Some(chunk) = response.chunk().await? {
            let len = chunk.len() as u64;
            if len > expected - self.size {
                return Err(ClientError::TooLarge);
            }
            self.file.write_all(&chunk).await?;
            self.checksums.update(&chunk);
            self.size += len;
            if len > 0 {
                progress.send_replace(Instant::now());
            }
        }
        if self.size != expected {
            return Err(ClientError::Http);
        }
        Ok(())
    }

    async fn publish(
        mut self,
        pending: &mut PendingPath,
        target: &Path,
        download: &Download,
        overwrite: Overwrite,
        hash: Option<&Sha256>,
    ) -> Result<()> {
        if !self.checksums.matches(download, hash) {
            return Err(ClientError::IntegrityMismatch);
        }
        self.file.flush().await?;
        self.file.sync_all().await?;
        drop(self.file);
        if overwrite == Overwrite::Replace && complete(target, download, overwrite, hash).await? {
            return Ok(());
        }
        let destination = target.to_owned();
        let path = pending.path.take().ok_or(ClientError::InvalidRequest)?;
        let result = spawn_blocking(move || {
            if overwrite == Overwrite::Replace {
                path.persist(destination)
            } else {
                path.persist_noclobber(destination)
            }
            .map_err(|error| error.error)
        })
        .await
        .map_err(io::Error::other)?;
        match result {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if complete(target, download, Overwrite::Refuse, hash).await? {
                    Ok(())
                } else {
                    Err(ClientError::DestinationExists)
                }
            }
            Err(err) => Err(err.into()),
        }
    }
}

async fn complete(
    target: &Path,
    download: &Download,
    overwrite: Overwrite,
    hash: Option<&Sha256>,
) -> Result<bool> {
    let metadata = match fs::symlink_metadata(target).await {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if !metadata.is_file() {
        return Err(ClientError::DestinationExists);
    }
    if metadata.len() == size(download)? {
        let mut file = File::open(target).await?;
        let mut checksums = Checksums::new(hash);
        let mut block = vec![0; BLOCK_BYTES];
        loop {
            let n = file.read(&mut block).await?;
            if n == 0 {
                break;
            }
            checksums.update(block.get(..n).ok_or(ClientError::IntegrityMismatch)?);
        }
        if checksums.matches(download, hash) {
            return Ok(true);
        }
    }
    if overwrite == Overwrite::Refuse {
        return Err(ClientError::DestinationExists);
    }
    Ok(false)
}

fn size(download: &Download) -> Result<u64> {
    u64::try_from(i64::from(download.size)).map_err(|_| ClientError::IntegrityMismatch)
}

impl BrenderApi {
    pub async fn download_scene(
        &self,
        hash: &Sha256,
        dest: &Path,
        overwrite: Overwrite,
    ) -> Result<SceneAnswer> {
        let scene = self.scene(hash).await?;
        let download = scene_download(&scene)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).await?;
        }
        self.fetch(download, dest, overwrite, Renew::Scene(hash))
            .await?;
        Ok(scene)
    }

    pub async fn download(
        &self,
        download: &Download,
        target: &Path,
        overwrite: Overwrite,
    ) -> Result<()> {
        self.fetch(download, target, overwrite, Renew::Same).await
    }

    pub(crate) async fn fetch(
        &self,
        download: &Download,
        target: &Path,
        overwrite: Overwrite,
        renew: Renew<'_>,
    ) -> Result<()> {
        let hash = renew.scene_hash();
        if complete(target, download, overwrite, hash).await? {
            return Ok(());
        }
        let (mut part, mut pending) = PartialFile::create(target, hash).await?;
        let result = async {
            self.transfer(download, &mut part, renew).await?;
            part.publish(&mut pending, target, download, overwrite, hash)
                .await
        }
        .await;
        if let Some(path) = pending.path.take() {
            let cleanup = spawn_blocking(move || path.close()).await;
            if result.is_ok() {
                cleanup.map_err(io::Error::other)??;
            }
        }
        result
    }

    async fn transfer(
        &self,
        download: &Download,
        part: &mut PartialFile,
        renew: Renew<'_>,
    ) -> Result<()> {
        let mut current = download.clone();
        let mut retries = TransferRetry::new();
        let mut furthest = 0;
        let mut refused = false;
        loop {
            let result = while_progressing(self.policy.idle_timeout, |progress| {
                self.receive(&current, part, progress)
            })
            .await;
            match result {
                Ok(()) => return Ok(()),
                Err(ClientError::Http | ClientError::Unavailable) => refused = false,
                Err(
                    ClientError::Forbidden
                    | ClientError::NotFound
                    | ClientError::Unauthorized
                    | ClientError::Refused(_),
                ) if !refused => refused = true,
                Err(error) => return Err(error),
            }
            if self.policy.retry == crate::Retry::Never {
                return result;
            }
            if part.size > furthest {
                furthest = part.size;
                retries = TransferRetry::new();
            }
            retries.wait(self.policy.idle_timeout).await?;
            current = renew.refresh(self, download).await?;
            if current.md5 != download.md5 || current.size != download.size {
                return Err(ClientError::IntegrityMismatch);
            }
        }
    }

    async fn receive(
        &self,
        download: &Download,
        part: &mut PartialFile,
        progress: watch::Sender<Instant>,
    ) -> Result<()> {
        if download.url.expose().as_ref() == NO_ADDRESS {
            return Err(ClientError::NotFound);
        }
        let mut request = self.storage(Method::GET, &download.url)?;
        if part.size > 0 {
            request = request
                .header(header::ACCEPT_ENCODING, "identity")
                .header(header::RANGE, format!("bytes={}-", part.size));
        } else {
            request = request.header(header::ACCEPT_ENCODING, "zstd");
        }
        let response = self.send(request).await?;
        if !response.status().is_success() {
            return Err(storage_error(response.status()));
        }
        part.receive(response, size(download)?, &progress).await
    }
}

fn storage_error(status: StatusCode) -> ClientError {
    status_error(status).unwrap_or_else(|| {
        ClientError::Refused(brender_protocol::wire::ErrorAnswer {
            code: "storage_refused".into(),
            message: status.to_string(),
            possible_seconds: None,
            needed_nano_usd: None,
            work: None,
        })
    })
}
