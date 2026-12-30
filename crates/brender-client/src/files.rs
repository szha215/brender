use std::{io, path::Path, time::Duration};

use brender_protocol::wire::Download;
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
    api::{backoff, status_error},
};

mod upload;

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

async fn while_progressing<T>(
    idle: Duration,
    transfer: impl AsyncFnOnce(watch::Sender<Instant>) -> Result<T>,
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

struct PartialFile {
    file: File,
    path: TempPath,
    size: u64,
    md5: Md5,
}

impl PartialFile {
    async fn create(target: &Path) -> Result<Self> {
        let folder = target
            .parent()
            .ok_or(ClientError::InvalidRequest)?
            .to_owned();
        let (file, path) = spawn_blocking(move || NamedTempFile::new_in(folder))
            .await
            .map_err(io::Error::other)??
            .into_parts();
        Ok(Self {
            file: File::from_std(file),
            path,
            size: 0,
            md5: Md5::new(),
        })
    }

    async fn receive(
        &mut self,
        mut response: Response,
        expected: u64,
        progress: &watch::Sender<Instant>,
    ) -> Result<()> {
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
            self.file.rewind().await?;
            self.file.set_len(0).await?;
            self.size = 0;
            self.md5.reset();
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
            self.md5.update(&chunk);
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

    async fn publish(mut self, target: &Path, download: &Download, overwrite: bool) -> Result<()> {
        if hex(&self.md5.finalize()) != download.md5.as_ref() {
            return Err(ClientError::IntegrityMismatch);
        }
        self.file.flush().await?;
        self.file.sync_all().await?;
        drop(self.file);
        if overwrite && complete(target, download, true).await? {
            return Ok(());
        }
        let destination = target.to_owned();
        let result = spawn_blocking(move || {
            if overwrite {
                self.path.persist(destination)
            } else {
                self.path.persist_noclobber(destination)
            }
        })
        .await
        .map_err(io::Error::other)?;
        match result {
            Ok(()) => Ok(()),
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
                if complete(target, download, false).await? {
                    Ok(())
                } else {
                    Err(ClientError::DestinationExists)
                }
            }
            Err(err) => Err(err.error.into()),
        }
    }
}

async fn complete(target: &Path, download: &Download, overwrite: bool) -> Result<bool> {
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
        let mut md5 = Md5::new();
        let mut block = vec![0; BLOCK_BYTES];
        loop {
            let n = file.read(&mut block).await?;
            if n == 0 {
                break;
            }
            md5.update(block.get(..n).ok_or(ClientError::IntegrityMismatch)?);
        }
        if hex(&md5.finalize()) == download.md5.as_ref() {
            return Ok(true);
        }
    }
    if !overwrite {
        return Err(ClientError::DestinationExists);
    }
    Ok(false)
}

fn size(download: &Download) -> Result<u64> {
    u64::try_from(i64::from(download.size)).map_err(|_| ClientError::IntegrityMismatch)
}

impl BrenderApi {
    pub async fn download(
        &self,
        download: &Download,
        target: &Path,
        overwrite: bool,
    ) -> Result<()> {
        self.fetch(download, target, overwrite, async || Ok(download.clone()))
            .await
    }

    pub(crate) async fn fetch(
        &self,
        download: &Download,
        target: &Path,
        overwrite: bool,
        renew: impl AsyncFn() -> Result<Download>,
    ) -> Result<()> {
        if complete(target, download, overwrite).await? {
            return Ok(());
        }
        let mut part = PartialFile::create(target).await?;
        let mut current = download.clone();
        let mut retries = TransferRetry::new();
        let mut furthest = 0;
        let mut refused = false;
        loop {
            let result = while_progressing(self.deadline, async |progress| {
                self.receive(&current, &mut part, &progress).await
            })
            .await;
            match result {
                Ok(()) => return part.publish(target, download, overwrite).await,
                Err(ClientError::Http | ClientError::Unavailable) => refused = false,
                Err(
                    ClientError::Forbidden
                    | ClientError::NotFound
                    | ClientError::Unauthorized
                    | ClientError::Refused(_),
                ) if !refused => refused = true,
                Err(error) => return Err(error),
            }
            if part.size > furthest {
                furthest = part.size;
                retries = TransferRetry::new();
            }
            retries.wait(self.deadline).await?;
            current = renew().await?;
            if current.md5 != download.md5 || current.size != download.size {
                return Err(ClientError::IntegrityMismatch);
            }
        }
    }

    async fn receive(
        &self,
        download: &Download,
        part: &mut PartialFile,
        progress: &watch::Sender<Instant>,
    ) -> Result<()> {
        if download.url.expose().as_ref() == NO_ADDRESS {
            return Err(ClientError::NotFound);
        }
        let mut request = self
            .storage(Method::GET, &download.url)?
            .header(header::ACCEPT_ENCODING, "identity");
        if part.size > 0 {
            request = request.header(header::RANGE, format!("bytes={}-", part.size));
        }
        let response = self.send(request).await?;
        if !response.status().is_success() {
            return Err(storage_error(response.status()));
        }
        part.receive(response, size(download)?, progress).await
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
