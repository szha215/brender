use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use brender_core::models::{Seconds, StoredObject, UtcTime};
use brender_core::settings::Settings;
use brender_protocol::{
    MAX_SCENE_BYTES, MAX_SCENE_CHUNK_BYTES, MAX_SCENE_CHUNKS,
    types::{BlobKey, Md5, ProjectId, Secret, SecretString, Sha256},
};
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use md5::{Digest as _, Md5 as Md5Hasher};
use reqwest::{Body, Client};
use serde::Deserialize;
use sha2::Sha256 as Sha256Hasher;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};
use url::Url;

use crate::google_auth::GoogleAuth;
use crate::hex::{decode as decode_hex, encode_lower, sha256_hex, uri_encode};
use crate::http::{
    read_bounded, read_json_bounded, read_text_bounded, shared_cloud_client, validate_endpoint,
};
use crate::ports::{BoxFuture, CloudBlobs, CloudError, SignedPut};

pub const DEFAULT_API_BASE: &str = "https://storage.googleapis.com/storage/v1";
pub const DEFAULT_UPLOAD_BASE: &str = "https://storage.googleapis.com/upload/storage/v1";
pub const DEFAULT_SIGN_ORIGIN: &str = "https://storage.googleapis.com";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_SIGNED_URL_SECONDS: Seconds = 604_800;
const STREAM_BUFFER_BYTES: usize = 64 * 1024;
const MAX_META_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_READ_BYTES: usize = 64 * 1024 * 1024;
const ASSEMBLE_CHUNK_CONCURRENCY: usize = 16;

#[derive(Clone, Debug)]
pub struct GcsEndpoints {
    pub api_base: String,
    pub upload_base: String,
    pub sign_origin: String,
}

impl Default for GcsEndpoints {
    fn default() -> Self {
        Self {
            api_base: DEFAULT_API_BASE.to_owned(),
            upload_base: DEFAULT_UPLOAD_BASE.to_owned(),
            sign_origin: DEFAULT_SIGN_ORIGIN.to_owned(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GcsObjectMeta {
    name: Option<String>,
    size: Option<StringOrU64>,
    md5_hash: Option<String>,
    generation: Option<StringOrU64>,
    updated: Option<String>,
    time_created: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrU64 {
    Text(String),
    Number(u64),
}

impl StringOrU64 {
    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Text(s) => s.parse().ok(),
            Self::Number(n) => Some(*n),
        }
    }

    fn into_string(self) -> String {
        match self {
            Self::Text(s) => s,
            Self::Number(n) => n.to_string(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GcsListResponse {
    #[serde(default)]
    items: Vec<GcsObjectMeta>,
    next_page_token: Option<String>,
}

#[derive(Clone)]
pub struct GcsBlobs {
    bucket: String,
    api_base: String,
    upload_base: String,
    sign_origin: String,
    sign_host: String,
    auth: GoogleAuth,
    http: Client,
    request_timeout: Duration,
}

impl GcsBlobs {
    pub fn new(settings: &Settings, auth: GoogleAuth) -> Result<Self, CloudError> {
        Self::with_endpoints(settings, auth, &GcsEndpoints::default())
    }

    pub fn with_endpoints(
        settings: &Settings,
        auth: GoogleAuth,
        endpoints: &GcsEndpoints,
    ) -> Result<Self, CloudError> {
        let project = settings.gcp_project.as_deref().filter(|p| !p.is_empty());
        let bucket = settings.bucket.as_deref().filter(|b| !b.is_empty());
        let (Some(_), Some(bucket)) = (project, bucket) else {
            return Err(CloudError::Config(
                "gcp_project and bucket are needed".into(),
            ));
        };
        Self::from_bucket(bucket, auth, endpoints)
    }

    pub fn from_bucket(
        bucket: &str,
        auth: GoogleAuth,
        endpoints: &GcsEndpoints,
    ) -> Result<Self, CloudError> {
        if bucket.is_empty() || bucket.contains('/') {
            return Err(CloudError::Config("invalid bucket name".into()));
        }
        validate_endpoint(&endpoints.api_base, false)?;
        validate_endpoint(&endpoints.upload_base, false)?;
        let sign_url = validate_endpoint(&endpoints.sign_origin, false)?;
        let sign_host = format_host(&sign_url)?;
        Ok(Self {
            bucket: bucket.to_owned(),
            api_base: endpoints.api_base.trim_end_matches('/').to_owned(),
            upload_base: endpoints.upload_base.trim_end_matches('/').to_owned(),
            sign_origin: endpoints.sign_origin.trim_end_matches('/').to_owned(),
            sign_host,
            auth,
            http: shared_cloud_client()?,
            request_timeout: DEFAULT_TIMEOUT,
        })
    }

    #[must_use]
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub async fn sign_v4_at(
        &self,
        method: &str,
        key: &str,
        valid_seconds: Seconds,
        headers: &BTreeMap<String, String>,
        generation: Option<&str>,
        now: UtcTime,
    ) -> Result<SecretString, CloudError> {
        if valid_seconds == 0 || valid_seconds > MAX_SIGNED_URL_SECONDS {
            return Err(CloudError::InvalidInput(
                "signed URL expiration out of range".into(),
            ));
        }
        let email = self.auth.service_account_email().await.map_err(|_| {
            CloudError::BlobsUnavailable("Cloud Storage gave no clear answer: AuthError".into())
        })?;
        let (date_stamp, goog_date) = format_goog_timestamps(now);
        let scope = format!("{date_stamp}/auto/storage/goog4_request");
        let credential = format!("{email}/{scope}");
        let (canonical_headers, signed_headers) = build_canonical_headers(&self.sign_host, headers);
        let canonical_uri = format!(
            "/{}/{}",
            uri_encode(&self.bucket, true),
            uri_encode(key, false)
        );
        let mut query_pairs = vec![
            ("X-Goog-Algorithm".to_owned(), "GOOG4-RSA-SHA256".to_owned()),
            ("X-Goog-Credential".to_owned(), credential),
            ("X-Goog-Date".to_owned(), goog_date.clone()),
            ("X-Goog-Expires".to_owned(), valid_seconds.to_string()),
            ("X-Goog-SignedHeaders".to_owned(), signed_headers.clone()),
        ];
        if let Some(gen_val) = generation {
            query_pairs.push(("generation".to_owned(), gen_val.to_owned()));
        }
        let canonical_query = build_canonical_query(&query_pairs);
        let canonical_request = format!(
            "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\nUNSIGNED-PAYLOAD"
        );
        let hashed_req = sha256_hex(canonical_request.as_bytes());
        let string_to_sign = format!("GOOG4-RSA-SHA256\n{goog_date}\n{scope}\n{hashed_req}");
        let sig_bytes = self
            .auth
            .sign_blob(string_to_sign.as_bytes())
            .await
            .map_err(|_| {
                CloudError::BlobsUnavailable("Cloud Storage gave no clear answer: SignError".into())
            })?;
        let sig_hex = encode_lower(&sig_bytes);
        Ok(Secret::new(format!(
            "{}{canonical_uri}?{canonical_query}&X-Goog-Signature={sig_hex}",
            self.sign_origin
        )))
    }

    async fn sign_put_impl(
        &self,
        key: &BlobKey,
        size: u64,
        md5: &Md5,
        valid_seconds: Seconds,
    ) -> Result<SignedPut, CloudError> {
        let md5_bytes = decode_hex(md5.as_ref())
            .map_err(|_| CloudError::InvalidInput("invalid MD5 hex".into()))?;
        let mut headers = BTreeMap::new();
        headers.insert("Cache-Control".into(), "no-transform".into());
        headers.insert("Content-MD5".into(), STANDARD.encode(md5_bytes));
        headers.insert(
            "x-goog-content-length-range".into(),
            format!("{size},{size}"),
        );
        headers.insert("x-goog-if-generation-match".into(), "0".into());
        let url = self
            .sign_v4_at(
                "PUT",
                key.as_ref(),
                valid_seconds,
                &headers,
                None,
                UtcTime::now(),
            )
            .await?;
        Ok(SignedPut::new(url.expose().clone(), headers))
    }

    async fn sign_get_impl(
        &self,
        stored: &StoredObject,
        valid_seconds: Seconds,
    ) -> Result<SecretString, CloudError> {
        let headers = BTreeMap::new();
        self.sign_v4_at(
            "GET",
            &stored.key,
            valid_seconds,
            &headers,
            Some(&stored.generation),
            UtcTime::now(),
        )
        .await
    }

    async fn read_impl(
        &self,
        stored: &StoredObject,
        timeout: Duration,
    ) -> Result<Vec<u8>, CloudError> {
        let token = self.bearer().await?;
        let url = format!(
            "{}/b/{}/o/{}?alt=media&generation={}",
            self.api_base,
            uri_encode(&self.bucket, true),
            uri_encode(&stored.key, true),
            uri_encode(&stored.generation, true)
        );
        let resp = self
            .http
            .get(url)
            .timeout(timeout)
            .bearer_auth(token.expose())
            .send()
            .await
            .map_err(|err| blobs_err(classify_reqwest_error(&err)))?;
        if !resp.status().is_success() {
            return Err(blobs_err(&format!("HTTP {}", resp.status().as_u16())));
        }
        read_bounded(resp, MAX_READ_BYTES).await.map_err(blobs_err)
    }

    async fn stat_impl(&self, key: &BlobKey) -> Result<Option<StoredObject>, CloudError> {
        let token = self.bearer().await?;
        let url = format!(
            "{}/b/{}/o/{}",
            self.api_base,
            uri_encode(&self.bucket, true),
            uri_encode(key.as_ref(), true)
        );
        let resp = self
            .http
            .get(url)
            .timeout(self.request_timeout)
            .bearer_auth(token.expose())
            .send()
            .await
            .map_err(|err| blobs_err(classify_reqwest_error(&err)))?;
        let status = resp.status();
        if status.as_u16() == 404 {
            let body = read_text_bounded(resp, MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            if self.says_missing(&body, key.as_ref()) {
                return Ok(None);
            }
            return Err(blobs_err("NotFound"));
        }
        if !status.is_success() {
            return Err(blobs_err(&format!("HTTP {}", status.as_u16())));
        }
        let meta: GcsObjectMeta = read_json_bounded(resp, MAX_META_BYTES)
            .await
            .map_err(blobs_err)?;
        parse_stored_object(key.as_ref(), meta)
            .ok_or_else(|| {
                CloudError::BlobsUnavailable("Cloud Storage knows no MD5 of this object".into())
            })
            .map(Some)
    }

    async fn write_impl(&self, key: &BlobKey, data: &[u8]) -> Result<StoredObject, CloudError> {
        let resp = self.post_media_if_absent(key, data.to_vec()).await?;
        self.finish_write(key, resp, None).await
    }

    async fn post_media_if_absent(
        &self,
        key: &BlobKey,
        data: Vec<u8>,
    ) -> Result<reqwest::Response, CloudError> {
        let token = self.bearer().await?;
        let url = format!(
            "{}/b/{}/o?uploadType=media&name={}&ifGenerationMatch=0",
            self.upload_base,
            uri_encode(&self.bucket, true),
            uri_encode(key.as_ref(), true)
        );
        self.http
            .post(url)
            .timeout(self.request_timeout)
            .bearer_auth(token.expose())
            .header("Content-Type", "application/octet-stream")
            .body(data)
            .send()
            .await
            .map_err(|err| blobs_err(classify_reqwest_error(&err)))
    }

    async fn finish_write(
        &self,
        key: &BlobKey,
        resp: reqwest::Response,
        expected_digest: Option<(u64, &str)>,
    ) -> Result<StoredObject, CloudError> {
        let status = resp.status().as_u16();
        if status == 412 {
            let stored = self.stat_impl(key).await?.ok_or_else(|| {
                CloudError::BlobsUnavailable("the object was deleted at the same moment".into())
            })?;
            verify_conflict_digest(&stored, expected_digest)?;
            return Ok(stored);
        }
        if !(200..300).contains(&status) {
            return Err(blobs_err(&format!("HTTP {status}")));
        }
        if let Ok(meta) = read_json_bounded::<GcsObjectMeta>(resp, MAX_META_BYTES).await
            && let Some(stored) = parse_stored_object(key.as_ref(), meta)
        {
            verify_conflict_digest(&stored, expected_digest)?;
            return Ok(stored);
        }
        let stored = self.stat_impl(key).await?.ok_or_else(|| {
            CloudError::BlobsUnavailable("the object was deleted at the same moment".into())
        })?;
        verify_conflict_digest(&stored, expected_digest)?;
        Ok(stored)
    }

    async fn list_objects_meta(&self, prefix: &str) -> Result<Vec<GcsObjectMeta>, CloudError> {
        if !prefix.ends_with('/') {
            return Err(CloudError::InvalidInput(
                "a prefix ends with a slash".into(),
            ));
        }
        let mut page_token = String::new();
        let mut seen = BTreeSet::new();
        let mut items = Vec::new();
        loop {
            let token = self.bearer().await?;
            let mut url = format!(
                "{}/b/{}/o?prefix={}",
                self.api_base,
                uri_encode(&self.bucket, true),
                uri_encode(prefix, true)
            );
            if !page_token.is_empty() {
                url.push_str("&pageToken=");
                url.push_str(&uri_encode(&page_token, true));
            }
            let resp = self
                .http
                .get(url)
                .timeout(self.request_timeout)
                .bearer_auth(token.expose())
                .send()
                .await
                .map_err(|err| blobs_err(classify_reqwest_error(&err)))?;
            if !resp.status().is_success() {
                return Err(blobs_err(&format!("HTTP {}", resp.status().as_u16())));
            }
            let page: GcsListResponse = read_json_bounded(resp, MAX_META_BYTES)
                .await
                .map_err(blobs_err)?;
            items.extend(page.items);
            let next = page.next_page_token.unwrap_or_default();
            if next.is_empty() {
                return Ok(items);
            }
            if !seen.insert(next.clone()) {
                return Err(blobs_err("PaginationLoop"));
            }
            page_token = next;
        }
    }

    async fn list_keys_impl(&self, prefix: &str) -> Result<Vec<BlobKey>, CloudError> {
        let items = self.list_objects_meta(prefix).await?;
        let mut keys = Vec::with_capacity(items.len());
        for item in items {
            let name = item.name.ok_or_else(|| blobs_err("MissingObjectName"))?;
            let key = BlobKey::try_from(name).map_err(|_| blobs_err("InvalidBlobKey"))?;
            keys.push(key);
        }
        Ok(keys)
    }

    async fn delete_impl(&self, key: &BlobKey) -> Result<(), CloudError> {
        let _ = self.delete_with_generation(key, None).await?;
        Ok(())
    }

    async fn delete_with_generation(
        &self,
        key: &BlobKey,
        generation: Option<&str>,
    ) -> Result<bool, CloudError> {
        let token = self.bearer().await?;
        let mut url = format!(
            "{}/b/{}/o/{}",
            self.api_base,
            uri_encode(&self.bucket, true),
            uri_encode(key.as_ref(), true)
        );
        if let Some(gen_val) = generation {
            url.push_str("?ifGenerationMatch=");
            url.push_str(&uri_encode(gen_val, true));
        }
        let resp = self
            .http
            .delete(url)
            .timeout(self.request_timeout)
            .bearer_auth(token.expose())
            .send()
            .await
            .map_err(|err| blobs_err(classify_reqwest_error(&err)))?;
        let status = resp.status().as_u16();
        if status == 412 && generation.is_some() {
            return Ok(false);
        }
        if status == 404 {
            let body = read_text_bounded(resp, MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            if self.says_missing(&body, key.as_ref()) {
                return Ok(false);
            }
            return Err(blobs_err("NotFound"));
        }
        if !(200..300).contains(&status) {
            return Err(blobs_err(&format!("HTTP {status}")));
        }
        Ok(true)
    }

    async fn has_chunk_impl(
        &self,
        project_id: &ProjectId,
        chunk_sha256: &Sha256,
    ) -> Result<bool, CloudError> {
        let key = chunk_blob_key(project_id, chunk_sha256)?;
        Ok(self.stat_impl(&key).await?.is_some())
    }

    async fn write_chunk_impl(
        &self,
        project_id: &ProjectId,
        chunk_sha256: &Sha256,
        data: &[u8],
        zstd_compressed: bool,
    ) -> Result<(), CloudError> {
        let max_bytes = usize::try_from(MAX_SCENE_CHUNK_BYTES)
            .map_err(|_| CloudError::InvalidInput("chunk limit overflow".into()))?;
        let raw = if zstd_compressed {
            decompress_chunk_bounded(data, max_bytes)?
        } else {
            if data.is_empty() {
                return Err(CloudError::InvalidInput("chunk is empty".into()));
            }
            if data.len() > max_bytes {
                return Err(CloudError::ChunkTooLarge(
                    "chunk exceeds 1 MiB limit".into(),
                ));
            }
            data.to_vec()
        };
        if raw.is_empty() {
            return Err(CloudError::InvalidInput("chunk is empty".into()));
        }
        if sha256_hex(&raw) != chunk_sha256.as_ref() {
            return Err(CloudError::ChunkMismatch(
                "chunk SHA-256 does not match".into(),
            ));
        }
        let expected_size = u64::try_from(raw.len())
            .map_err(|_| CloudError::InvalidInput("size overflow".into()))?;
        let expected_md5 = encode_lower(&Md5Hasher::digest(&raw));
        let key = chunk_blob_key(project_id, chunk_sha256)?;
        let resp = self.post_media_if_absent(&key, raw).await?;
        let _ = self
            .finish_write(&key, resp, Some((expected_size, &expected_md5)))
            .await?;
        Ok(())
    }

    async fn assemble_chunks_impl(
        &self,
        project_id: &ProjectId,
        chunks: &[Sha256],
        expected_sha256: &Sha256,
        expected_size: u64,
        target_key: &BlobKey,
    ) -> Result<StoredObject, CloudError> {
        let max_scene = u64::try_from(MAX_SCENE_BYTES)
            .map_err(|_| CloudError::InvalidInput("scene limit overflow".into()))?;
        if chunks.is_empty()
            || chunks.len() > MAX_SCENE_CHUNKS
            || expected_size == 0
            || expected_size > max_scene
        {
            return Err(CloudError::InvalidInput(
                "invalid chunk list or scene size".into(),
            ));
        }
        let required_prefix = format!("scenes/{project_id}/{expected_sha256}/");
        if !target_key.as_ref().starts_with(&required_prefix) {
            return Err(CloudError::InvalidInput(
                "assembly target key does not match project and scene digest".into(),
            ));
        }
        let std_file = tokio::task::spawn_blocking(tempfile::tempfile)
            .await
            .map_err(|_| blobs_err("TempFileJoinError"))?
            .map_err(|_| blobs_err("TempFileError"))?;
        let mut staged = tokio::fs::File::from_std(std_file);
        let (total_bytes, actual_sha, assembled_md5) = self
            .stream_chunks_to_file(project_id, chunks, expected_size, &mut staged)
            .await?;
        staged.flush().await.map_err(|_| blobs_err("FlushError"))?;
        if total_bytes != expected_size || actual_sha != expected_sha256.as_ref() {
            return Err(CloudError::ChunkMismatch(
                "assembled scene checksum or size mismatch".into(),
            ));
        }
        self.upload_staged_file(target_key, staged, total_bytes, &assembled_md5)
            .await
    }

    async fn stream_chunks_to_file(
        &self,
        project_id: &ProjectId,
        chunks: &[Sha256],
        expected_size: u64,
        staged: &mut tokio::fs::File,
    ) -> Result<(u64, String, String), CloudError> {
        let max_chunk = u64::try_from(MAX_SCENE_CHUNK_BYTES)
            .unwrap_or(1_048_576)
            .min(expected_size);
        let mut join_set = tokio::task::JoinSet::new();
        let mut ready: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
        let mut next_spawn = 0usize;
        let mut next_write = 0usize;
        let mut scene_hasher = Sha256Hasher::new();
        let mut scene_md5 = Md5Hasher::new();
        let mut total_bytes = 0u64;
        self.fill_chunk_tasks(
            &mut join_set,
            0,
            &mut next_spawn,
            project_id,
            chunks,
            max_chunk,
        );
        while let Some(joined) = join_set.join_next().await {
            let Ok((idx, Ok(bytes))) = joined else {
                join_set.abort_all();
                return Err(match joined {
                    Ok((_, Err(err))) => err,
                    Ok((_, Ok(_))) | Err(_) => blobs_err("ChunkTaskJoinError"),
                });
            };
            ready.insert(idx, bytes);
            if let Err(err) = drain_ready_chunks(
                &mut ready,
                &mut next_write,
                expected_size,
                staged,
                (&mut scene_hasher, &mut scene_md5),
                &mut total_bytes,
            )
            .await
            {
                join_set.abort_all();
                return Err(err);
            }
            let buf = ready.len();
            self.fill_chunk_tasks(
                &mut join_set,
                buf,
                &mut next_spawn,
                project_id,
                chunks,
                max_chunk,
            );
        }
        Ok((
            total_bytes,
            encode_lower(&scene_hasher.finalize()),
            encode_lower(&scene_md5.finalize()),
        ))
    }

    fn fill_chunk_tasks(
        &self,
        join_set: &mut tokio::task::JoinSet<(usize, Result<Vec<u8>, CloudError>)>,
        buffered_count: usize,
        next_spawn: &mut usize,
        project_id: &ProjectId,
        chunks: &[Sha256],
        max_chunk: u64,
    ) {
        while join_set.len() + buffered_count < ASSEMBLE_CHUNK_CONCURRENCY
            && let Some(chunk_sha) = chunks.get(*next_spawn)
        {
            let idx = *next_spawn;
            *next_spawn += 1;
            let blobs = self.clone();
            let pid = project_id.clone();
            let sha = chunk_sha.clone();
            join_set.spawn(async move {
                let res = blobs.fetch_verified_chunk(&pid, &sha, max_chunk).await;
                (idx, res)
            });
        }
    }

    async fn fetch_verified_chunk(
        &self,
        project_id: &ProjectId,
        expected_chunk_sha: &Sha256,
        max_chunk: u64,
    ) -> Result<Vec<u8>, CloudError> {
        let chunk_key = chunk_blob_key(project_id, expected_chunk_sha)?;
        let resp = self
            .fetch_chunk_response(&chunk_key, expected_chunk_sha)
            .await?;
        if let Some(len) = resp.content_length()
            && len > max_chunk
        {
            return Err(CloudError::ChunkMismatch(
                "chunk or assembled scene exceeds expected size".into(),
            ));
        }
        let mut chunk_hasher = Sha256Hasher::new();
        let mut chunk_bytes = 0u64;
        let initial = resp
            .content_length()
            .and_then(|n| usize::try_from(n).ok())
            .map_or(0, |n| {
                n.min(usize::try_from(max_chunk).unwrap_or(1_048_576))
            });
        let mut out = Vec::with_capacity(initial);
        let mut bytes_stream = resp.bytes_stream();
        while let Some(part) = bytes_stream.next().await {
            let bytes = part.map_err(|_| blobs_err("StreamReadError"))?;
            let len = u64::try_from(bytes.len()).map_err(|_| blobs_err("SizeOverflow"))?;
            chunk_bytes = chunk_bytes
                .checked_add(len)
                .ok_or_else(|| CloudError::ChunkMismatch("chunk size overflow".into()))?;
            if chunk_bytes > max_chunk {
                return Err(CloudError::ChunkMismatch(
                    "chunk or assembled scene exceeds expected size".into(),
                ));
            }
            chunk_hasher.update(&bytes);
            out.extend_from_slice(&bytes);
        }
        if encode_lower(&chunk_hasher.finalize()) != expected_chunk_sha.as_ref() {
            return Err(CloudError::ChunkMismatch(
                "stored chunk checksum mismatch".into(),
            ));
        }
        Ok(out)
    }

    async fn fetch_chunk_response(
        &self,
        chunk_key: &BlobKey,
        expected_chunk_sha: &Sha256,
    ) -> Result<reqwest::Response, CloudError> {
        let token = self.bearer().await?;
        let url = format!(
            "{}/b/{}/o/{}?alt=media",
            self.api_base,
            uri_encode(&self.bucket, true),
            uri_encode(chunk_key.as_ref(), true)
        );
        let resp = self
            .http
            .get(url)
            .timeout(self.request_timeout)
            .bearer_auth(token.expose())
            .send()
            .await
            .map_err(|err| blobs_err(classify_reqwest_error(&err)))?;
        let status = resp.status();
        if status.as_u16() == 404 {
            let body = read_text_bounded(resp, MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_default();
            if self.says_missing(&body, chunk_key.as_ref()) {
                return Err(CloudError::ChunkMissing(expected_chunk_sha.to_string()));
            }
            return Err(blobs_err("NotFound"));
        }
        if !status.is_success() {
            return Err(blobs_err(&format!("HTTP {}", status.as_u16())));
        }
        Ok(resp)
    }

    async fn upload_staged_file(
        &self,
        target_key: &BlobKey,
        mut staged: tokio::fs::File,
        total_bytes: u64,
        expected_md5: &str,
    ) -> Result<StoredObject, CloudError> {
        staged
            .seek(std::io::SeekFrom::Start(0))
            .await
            .map_err(|_| blobs_err("TempSeekError"))?;
        let token = self.bearer().await?;
        let url = format!(
            "{}/b/{}/o?uploadType=media&name={}&ifGenerationMatch=0",
            self.upload_base,
            uri_encode(&self.bucket, true),
            uri_encode(target_key.as_ref(), true)
        );
        let body_stream = stream::unfold(staged, |mut file| async move {
            let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
            match file.read(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    Some((Ok::<Bytes, std::io::Error>(Bytes::from(buf)), file))
                }
                Err(err) => Some((Err(err), file)),
            }
        });
        let resp = self
            .http
            .post(url)
            .timeout(UPLOAD_TIMEOUT)
            .bearer_auth(token.expose())
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", total_bytes.to_string())
            .body(Body::wrap_stream(body_stream))
            .send()
            .await
            .map_err(|err| blobs_err(classify_reqwest_error(&err)))?;
        self.finish_write(target_key, resp, Some((total_bytes, expected_md5)))
            .await
    }

    async fn prune_expired_chunks_impl(&self, max_age: Duration) -> Result<usize, CloudError> {
        let items = self.list_objects_meta("chunks/").await?;
        let now = UtcTime::now();
        let mut removed = 0usize;
        for item in items {
            let Some(name) = item.name.as_deref() else {
                continue;
            };
            if !is_chunk_object_name(name) {
                continue;
            }
            let Some(generation) = item
                .generation
                .map(StringOrU64::into_string)
                .filter(|g| !g.is_empty())
            else {
                continue;
            };
            let stamp_str = item.updated.as_deref().or(item.time_created.as_deref());
            let Some(ts) = stamp_str.and_then(|s| s.parse::<UtcTime>().ok()) else {
                continue;
            };
            if is_expired(ts, now, max_age) {
                let key = BlobKey::try_from(name).map_err(|_| blobs_err("InvalidBlobKey"))?;
                if self.delete_with_generation(&key, Some(&generation)).await? {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    async fn bearer(&self) -> Result<SecretString, CloudError> {
        self.auth
            .access_token()
            .await
            .map_err(|_| blobs_err("AuthError"))
    }

    fn says_missing(&self, body: &str, key: &str) -> bool {
        body.contains(&format!("No such object: {}/{key}", self.bucket))
    }
}

impl CloudBlobs for GcsBlobs {
    fn sign_put<'a>(
        &'a self,
        key: &'a BlobKey,
        size: u64,
        md5: &'a Md5,
        valid_seconds: Seconds,
    ) -> BoxFuture<'a, Result<SignedPut, CloudError>> {
        Box::pin(self.sign_put_impl(key, size, md5, valid_seconds))
    }

    fn sign_get<'a>(
        &'a self,
        stored: &'a StoredObject,
        valid_seconds: Seconds,
    ) -> BoxFuture<'a, Result<SecretString, CloudError>> {
        Box::pin(self.sign_get_impl(stored, valid_seconds))
    }

    fn read<'a>(
        &'a self,
        stored: &'a StoredObject,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>, CloudError>> {
        Box::pin(self.read_impl(stored, timeout))
    }

    fn stat<'a>(
        &'a self,
        key: &'a BlobKey,
    ) -> BoxFuture<'a, Result<Option<StoredObject>, CloudError>> {
        Box::pin(self.stat_impl(key))
    }

    fn write<'a>(
        &'a self,
        key: &'a BlobKey,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<StoredObject, CloudError>> {
        Box::pin(self.write_impl(key, data))
    }

    fn list_keys<'a>(&'a self, prefix: &'a str) -> BoxFuture<'a, Result<Vec<BlobKey>, CloudError>> {
        Box::pin(self.list_keys_impl(prefix))
    }

    fn delete<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Result<(), CloudError>> {
        Box::pin(self.delete_impl(key))
    }

    fn has_chunk<'a>(
        &'a self,
        project_id: &'a ProjectId,
        chunk_sha256: &'a Sha256,
    ) -> BoxFuture<'a, Result<bool, CloudError>> {
        Box::pin(self.has_chunk_impl(project_id, chunk_sha256))
    }

    fn write_chunk<'a>(
        &'a self,
        project_id: &'a ProjectId,
        chunk_sha256: &'a Sha256,
        data: &'a [u8],
        zstd_compressed: bool,
    ) -> BoxFuture<'a, Result<(), CloudError>> {
        Box::pin(self.write_chunk_impl(project_id, chunk_sha256, data, zstd_compressed))
    }

    fn assemble_chunks<'a>(
        &'a self,
        project_id: &'a ProjectId,
        chunks: &'a [Sha256],
        expected_sha256: &'a Sha256,
        expected_size: u64,
        target_key: &'a BlobKey,
    ) -> BoxFuture<'a, Result<StoredObject, CloudError>> {
        Box::pin(self.assemble_chunks_impl(
            project_id,
            chunks,
            expected_sha256,
            expected_size,
            target_key,
        ))
    }

    fn prune_expired_chunks(&self, max_age: Duration) -> BoxFuture<'_, Result<usize, CloudError>> {
        Box::pin(self.prune_expired_chunks_impl(max_age))
    }
}

async fn drain_ready_chunks(
    ready: &mut BTreeMap<usize, Vec<u8>>,
    next_write: &mut usize,
    expected_size: u64,
    staged: &mut tokio::fs::File,
    hashers: (&mut Sha256Hasher, &mut Md5Hasher),
    total_bytes: &mut u64,
) -> Result<(), CloudError> {
    while let Some(bytes) = ready.remove(next_write) {
        let len = u64::try_from(bytes.len()).map_err(|_| blobs_err("SizeOverflow"))?;
        *total_bytes = total_bytes
            .checked_add(len)
            .ok_or_else(|| CloudError::ChunkMismatch("scene size overflow".into()))?;
        if *total_bytes > expected_size {
            return Err(CloudError::ChunkMismatch(
                "chunk or assembled scene exceeds expected size".into(),
            ));
        }
        hashers.0.update(&bytes);
        hashers.1.update(&bytes);
        staged
            .write_all(&bytes)
            .await
            .map_err(|_| blobs_err("TempWriteError"))?;
        *next_write += 1;
    }
    Ok(())
}

fn verify_conflict_digest(
    stored: &StoredObject,
    expected: Option<(u64, &str)>,
) -> Result<(), CloudError> {
    if let Some((expected_size, expected_md5)) = expected
        && (stored.size != expected_size || stored.md5 != expected_md5)
    {
        return Err(CloudError::ChunkMismatch(
            "existing object digest or size does not match uploaded content".into(),
        ));
    }
    Ok(())
}

fn chunk_blob_key(project_id: &ProjectId, chunk_sha256: &Sha256) -> Result<BlobKey, CloudError> {
    BlobKey::try_from(format!("chunks/{project_id}/{chunk_sha256}"))
        .map_err(|_| CloudError::InvalidInput("invalid chunk blob key".into()))
}

fn is_chunk_object_name(name: &str) -> bool {
    let mut parts = name.split('/');
    let Some("chunks") = parts.next() else {
        return false;
    };
    let Some(project) = parts.next() else {
        return false;
    };
    let Some(hash) = parts.next() else {
        return false;
    };
    parts.next().is_none() && ProjectId::try_from(project).is_ok() && Sha256::try_from(hash).is_ok()
}

fn is_expired(updated: UtcTime, now: UtcTime, max_age: Duration) -> bool {
    if now < updated {
        return false;
    }
    let Ok(elapsed) = updated.duration_until(now).try_into() else {
        return false;
    };
    let age: Duration = elapsed;
    age >= max_age
}

fn decompress_chunk_bounded(data: &[u8], max_bytes: usize) -> Result<Vec<u8>, CloudError> {
    zstd_native::decompress_with_limit(data, max_bytes).map_err(|err| match err {
        zstd_native::Error::OutputTooLarge => {
            CloudError::ChunkTooLarge("decompressed chunk exceeds 1 MiB limit".into())
        }
        _ => CloudError::InvalidInput("invalid zstd chunk stream".into()),
    })
}

fn parse_stored_object(key: &str, meta: GcsObjectMeta) -> Option<StoredObject> {
    let size = meta.size?.as_u64()?;
    let md5_b64 = meta.md5_hash?;
    let md5_raw = STANDARD.decode(md5_b64.as_bytes()).ok()?;
    if md5_raw.len() != 16 {
        return None;
    }
    let generation = meta.generation?.into_string();
    if generation.is_empty() {
        return None;
    }
    Some(StoredObject {
        key: key.to_owned(),
        size,
        md5: encode_lower(&md5_raw),
        generation,
    })
}

fn build_canonical_headers(host: &str, headers: &BTreeMap<String, String>) -> (String, String) {
    let mut normalized: BTreeMap<String, String> = BTreeMap::new();
    normalized.insert("host".into(), host.to_owned());
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        let val = v.split_whitespace().collect::<Vec<_>>().join(" ");
        normalized.insert(lower, val);
    }
    let mut canonical = String::new();
    for (k, v) in &normalized {
        let _ = writeln!(canonical, "{k}:{v}");
    }
    let signed = normalized.keys().cloned().collect::<Vec<_>>().join(";");
    (canonical, signed)
}

fn build_canonical_query(pairs: &[(String, String)]) -> String {
    let mut encoded: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (uri_encode(k, true), uri_encode(v, true)))
        .collect();
    encoded.sort();
    encoded
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn format_host(url: &Url) -> Result<String, CloudError> {
    let host = url
        .host_str()
        .ok_or_else(|| CloudError::Config("URL missing host".into()))?;
    let default_port = match url.scheme() {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    };
    match url.port() {
        Some(port) if Some(port) != default_port => Ok(format!("{host}:{port}")),
        _ => Ok(host.to_owned()),
    }
}

fn format_goog_timestamps(now: UtcTime) -> (String, String) {
    let dt = jiff::tz::TimeZone::UTC.to_datetime(now);
    let date_stamp = format!("{:04}{:02}{:02}", dt.year(), dt.month(), dt.day());
    let goog_date = format!(
        "{date_stamp}T{:02}{:02}{:02}Z",
        dt.hour(),
        dt.minute(),
        dt.second()
    );
    (date_stamp, goog_date)
}

fn blobs_err(kind: &str) -> CloudError {
    CloudError::BlobsUnavailable(format!("Cloud Storage gave no clear answer: {kind}"))
}

fn classify_reqwest_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "Timeout"
    } else if err.is_connect() {
        "ConnectError"
    } else {
        "TransportError"
    }
}
