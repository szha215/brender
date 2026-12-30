use std::{
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use brender_protocol::{
    types::Sha256,
    wire::{Download, FailureReason, SignedUpload},
};
use futures_util::TryStreamExt;
use md5::{Digest, Md5};
use reqwest::{
    Body, Client, Url,
    header::{CONTENT_LENGTH, HeaderMap, HeaderName, HeaderValue, TRANSFER_ENCODING},
};
use tempfile::NamedTempFile;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    time::{Instant, timeout},
};
use tokio_util::io::ReaderStream;

use crate::{
    Error, Result,
    api::{address, backoff, client_builder},
    hex,
    picture::Artifact,
};

const IDLE: Duration = Duration::from_secs(60);

struct Clients {
    download: Client,
    upload: Client,
}

impl Clients {
    fn new(relay: Option<&Path>) -> Result<Self> {
        Ok(Self {
            download: client_builder(relay)?
                .read_timeout(IDLE)
                .build()
                .map_err(|_| Error::Config)?,
            upload: client_builder(relay)?.build().map_err(|_| Error::Config)?,
        })
    }
}

pub struct Storage {
    direct: Clients,
    relay: Option<Clients>,
    pub(crate) budget: Duration,
}

impl Storage {
    pub fn new(relay: Option<&Path>) -> Result<Self> {
        Ok(Self {
            direct: Clients::new(None)?,
            relay: relay.map(|path| Clients::new(Some(path))).transpose()?,
            budget: Duration::from_secs(300),
        })
    }

    fn target(&self, raw: &str) -> Result<(&Clients, Url)> {
        let (url, local) = address(raw)?;
        Ok((
            if local {
                self.relay.as_ref().unwrap_or(&self.direct)
            } else {
                &self.direct
            },
            url,
        ))
    }

    async fn repeat<T>(&self, attempt: impl AsyncFn() -> Result<T>) -> Result<T> {
        let start = Instant::now();
        let mut delay = Duration::from_secs(1);
        loop {
            let result = attempt().await;
            if !matches!(result, Err(Error::StorageUnavailable))
                || !backoff(start, self.budget, &mut delay).await
            {
                return result;
            }
        }
    }

    pub async fn download(&self, source: &Download, sha: &Sha256, target: &Path) -> Result<()> {
        let (http, url) = self.target(source.url.expose().as_ref())?;
        self.repeat(async || Self::get(&http.download, url.clone(), source, sha, target).await)
            .await
    }

    async fn get(
        http: &Client,
        url: Url,
        source: &Download,
        sha: &Sha256,
        target: &Path,
    ) -> Result<()> {
        let mut response = http
            .get(url)
            .header("Accept-Encoding", "identity")
            .send()
            .await
            .map_err(|_| Error::StorageUnavailable)?;
        match response.status().as_u16() {
            200 => (),
            408 | 429 | 500..=599 => return Err(Error::StorageUnavailable),
            400 | 403 => return Err(Error::Link),
            _ => return Err(Error::Storage),
        }
        let expected = i64::from(source.size).unsigned_abs();
        if expected == 0 || response.content_length().is_some_and(|s| s != expected) {
            return Err(Error::Integrity);
        }
        let temp = NamedTempFile::new_in(target.parent().ok_or(Error::Io)?)?;
        let mut file = File::from_std(temp.reopen()?);
        let mut md5 = Md5::new();
        let mut digest = sha2::Sha256::new();
        let mut left = expected;
        while let Some(bytes) = response.chunk().await.map_err(|e| {
            if e.is_timeout() {
                Error::StorageUnavailable
            } else {
                Error::Integrity
            }
        })? {
            left = left
                .checked_sub(bytes.len() as u64)
                .ok_or(Error::Integrity)?;
            digest.update(&bytes);
            md5.update(&bytes);
            file.write_all(&bytes).await?;
        }
        if left != 0 || hex(&md5.finalize()) != source.md5.as_ref() {
            return Err(Error::Integrity);
        }
        if hex(&digest.finalize()) != sha.as_ref() {
            return Err(Error::scene(FailureReason::SceneCorrupt, None));
        }
        file.flush().await?;
        file.set_permissions(std::fs::Permissions::from_mode(0o444))
            .await?;
        file.sync_all().await?;
        temp.persist_noclobber(target).map_err(|_| Error::Io)?;
        Ok(())
    }

    pub async fn upload(&self, target: &SignedUpload, artifact: &Artifact) -> Result<()> {
        let (http, url) = self.target(target.url.expose().as_ref())?;
        self.repeat(async || Self::put(&http.upload, url.clone(), target, artifact).await)
            .await
    }

    async fn put(
        http: &Client,
        url: Url,
        target: &SignedUpload,
        artifact: &Artifact,
    ) -> Result<()> {
        let size = i64::from(artifact.size).unsigned_abs();
        let headers = signed_headers(target, size)?;
        let mut file = File::from_std(artifact.file.as_file().try_clone()?);
        file.rewind().await?;
        let check = Arc::new(Mutex::new((0_u64, Md5::new(), Instant::now())));
        let sent = check.clone();
        let stream =
            ReaderStream::with_capacity(file.take(size), 1 << 20).inspect_ok(move |bytes| {
                if let Ok(mut state) = sent.lock() {
                    state.0 += bytes.len() as u64;
                    state.1.update(bytes);
                    state.2 = Instant::now();
                }
            });
        let mut request = std::pin::pin!(
            http.put(url)
                .headers(headers)
                .body(Body::wrap_stream(stream))
                .send()
        );
        let answer = loop {
            let remaining =
                IDLE.saturating_sub(check.lock().map_err(|_| Error::Integrity)?.2.elapsed());
            if remaining.is_zero() {
                return Err(Error::StorageUnavailable);
            }
            if let Ok(result) = timeout(remaining, &mut request).await {
                break result.map_err(|_| Error::StorageUnavailable)?;
            }
        };
        match answer.status().as_u16() {
            200..=299 => (),
            412 => return Ok(()),
            408 | 429 | 500..=599 => return Err(Error::StorageUnavailable),
            400 | 403 => return Err(Error::Link),
            _ => return Err(Error::Storage),
        }
        let state = check.lock().map_err(|_| Error::Integrity)?;
        if state.0 != size || hex(&state.1.clone().finalize()) != artifact.md5.as_ref() {
            return Err(Error::Integrity);
        }
        Ok(())
    }
}

fn signed_headers(target: &SignedUpload, size: u64) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (key, value) in target.headers.expose() {
        let name = HeaderName::from_bytes(key.as_bytes()).map_err(|_| Error::Protocol)?;
        let mut value = HeaderValue::from_str(value).map_err(|_| Error::Protocol)?;
        value.set_sensitive(true);
        if name == TRANSFER_ENCODING || headers.insert(name, value).is_some() {
            return Err(Error::Protocol);
        }
    }
    let length = HeaderValue::from(size);
    if *headers.entry(CONTENT_LENGTH).or_insert(length.clone()) != length {
        return Err(Error::Integrity);
    }
    Ok(headers)
}
