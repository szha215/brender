use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use brender_core::{models::StoredObject, settings::Settings};
use brender_protocol::{
    types::{BlobKey, Secret, SecretHeaders, SecretUrl, Url, UtcTime},
    wire::SignedUpload,
};
use futures_util::StreamExt;
use md5::{Digest as _, Md5};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::error::{ApiError, ServerError, ServerResult};

const CHUNK_COPY_BYTES: usize = 64 * 1024;
const MAX_CHUNK_BYTES: usize = 1_048_576;

pub struct AssembledScene {
    path: Option<PathBuf>,
    pub size: u64,
    pub md5: String,
}

impl Drop for AssembledScene {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveError {
    WrongContent,
    AlreadyExists,
    Unavailable,
}

#[derive(Clone)]
pub struct LocalBlobs {
    folder: PathBuf,
    data: PathBuf,
    public_url: String,
    secret: [u8; 32],
}

impl LocalBlobs {
    pub fn open(settings: &Settings) -> ServerResult<Self> {
        let folder = settings
            .blob_folder
            .as_deref()
            .ok_or_else(|| ServerError::Config("blob_folder is needed".into()))?;
        let folder = std::path::absolute(folder)
            .map_err(|e| ServerError::Config(format!("invalid blob_folder: {e}")))?;
        let data = folder.join(".data");
        fs::create_dir_all(&data).map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        set_dir_mode_0700(&folder).map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        set_dir_mode_0700(&data).map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret)
            .map_err(|_| ServerError::Config("could not generate signing key".into()))?;
        Ok(Self {
            folder,
            data,
            public_url: settings.public_url.trim_end_matches('/').to_owned(),
            secret,
        })
    }

    pub fn sign_put(
        &self,
        key: &str,
        size: u64,
        md5: &str,
        valid_seconds: u64,
        now: UtcTime,
    ) -> ServerResult<SignedUpload> {
        let mut facts = BTreeMap::new();
        facts.insert("size".into(), size.to_string());
        facts.insert("md5".into(), md5.to_owned());
        let url = self.sign("PUT", key, valid_seconds, now, facts)?;
        let md5_header = md5_content_header(md5)?;
        let mut headers = BTreeMap::new();
        headers.insert("Content-MD5".into(), md5_header);
        Ok(SignedUpload {
            url: SecretUrl::new(Url::try_from(url).map_err(|e| ServerError::Config(e.into()))?),
            headers: SecretHeaders::new(headers),
        })
    }

    pub fn sign_get(
        &self,
        stored: &StoredObject,
        valid_seconds: u64,
        now: UtcTime,
    ) -> ServerResult<String> {
        let mut facts = BTreeMap::new();
        facts.insert("generation".into(), stored.generation.clone());
        self.sign("GET", &stored.key, valid_seconds, now, facts)
    }

    #[must_use]
    pub fn allows(
        &self,
        method: &str,
        key: &str,
        query: &BTreeMap<String, String>,
        now: UtcTime,
    ) -> bool {
        let Some(signature) = query.get("signature") else {
            return false;
        };
        let facts: BTreeMap<String, String> = query
            .iter()
            .filter(|(k, _)| k.as_str() != "signature")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let Ok(expected) = self.signature(method, key, &facts) else {
            return false;
        };
        if !bool::from(expected.as_bytes().ct_eq(signature.as_bytes())) {
            return false;
        }
        let Some(expires) = facts.get("expires").and_then(|s| s.parse::<i64>().ok()) else {
            return false;
        };
        now.as_second() < expires
    }

    pub fn stat(&self, key: &str) -> ServerResult<Option<StoredObject>> {
        let link = self.link_path(key)?;
        let target = match fs::read_link(&link) {
            Ok(path) => path,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.require_folder()?;
                return Ok(None);
            }
            Err(err) => return Err(ServerError::BlobsUnavailable(err.to_string())),
        };
        let name = target
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| ServerError::BlobsUnavailable("invalid object link".into()))?;
        let (generation, md5) = name
            .split_once('-')
            .ok_or_else(|| ServerError::BlobsUnavailable("invalid object name".into()))?;
        let size = fs::metadata(self.data.join(name))
            .map_err(|err| ServerError::BlobsUnavailable(err.to_string()))?
            .len();
        Ok(Some(StoredObject {
            key: key.to_owned(),
            size,
            md5: md5.to_owned(),
            generation: generation.to_owned(),
        }))
    }

    pub fn file_of(&self, key: &str, generation: &str) -> ServerResult<Option<PathBuf>> {
        let Some(stored) = self.stat(key)? else {
            return Ok(None);
        };
        if stored.generation != generation {
            return Ok(None);
        }
        Ok(Some(
            self.data
                .join(format!("{}-{}", stored.generation, stored.md5)),
        ))
    }

    pub fn read(&self, stored: &StoredObject) -> ServerResult<Vec<u8>> {
        let path = self
            .file_of(&stored.key, &stored.generation)?
            .ok_or_else(|| ServerError::BlobsUnavailable("the object is not there".into()))?;
        fs::read(path).map_err(|e| ServerError::BlobsUnavailable(e.to_string()))
    }

    pub fn write(&self, key: &str, bytes: &[u8]) -> ServerResult<StoredObject> {
        let md5 = hex_lower(&Md5::digest(bytes));
        let path = self.new_data_path(&md5)?;
        let write_result = (|| -> io::Result<()> {
            let mut file = create_private_file(&path)?;
            file.write_all(bytes)?;
            file.sync_all()
        })();
        if let Err(err) = write_result {
            let _ = fs::remove_file(&path);
            return Err(ServerError::BlobsUnavailable(err.to_string()));
        }
        match self.publish(&path, key) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(ServerError::BlobsUnavailable(err.to_string())),
        }
        self.stat(key)?
            .ok_or_else(|| ServerError::BlobsUnavailable("object vanished".into()))
    }

    pub async fn receive(
        &self,
        key: String,
        size: u64,
        md5: String,
        body: axum::body::Body,
    ) -> Result<(), ReceiveError> {
        let path = self
            .new_data_path(&md5)
            .map_err(|_| ReceiveError::Unavailable)?;
        let write_result = stream_to_file(&path, size, &md5, body).await;
        if let Err(err) = write_result {
            let _ = fs::remove_file(&path);
            return Err(err);
        }
        let blobs = self.clone();
        let publish_path = path.clone();
        let published =
            tokio::task::spawn_blocking(move || blobs.publish(&publish_path, &key)).await;
        match published {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) if err.kind() == io::ErrorKind::AlreadyExists => {
                Err(ReceiveError::AlreadyExists)
            }
            Ok(Err(_)) | Err(_) => {
                let _ = fs::remove_file(&path);
                Err(ReceiveError::Unavailable)
            }
        }
    }

    pub fn list_keys(&self, prefix: &str) -> ServerResult<Vec<String>> {
        if !prefix.ends_with('/') {
            return Err(ServerError::Config("prefix must end with slash".into()));
        }
        let probe = self.link_path(&format!("{prefix}x"))?;
        let top = probe
            .parent()
            .ok_or_else(|| ServerError::BlobsUnavailable("invalid prefix".into()))?;
        if !top.exists() {
            self.require_folder()?;
            return Ok(Vec::new());
        }
        let mut keys = Vec::new();
        walk_dir(&self.folder, top, &mut keys)?;
        keys.sort();
        Ok(keys)
    }

    pub fn delete(&self, key: &str) -> ServerResult<()> {
        let link = self.link_path(key)?;
        let target = match fs::read_link(&link) {
            Ok(target) => target,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.require_folder()?;
                return Ok(());
            }
            Err(err) => return Err(ServerError::BlobsUnavailable(err.to_string())),
        };
        if let Some(name) = target.file_name() {
            let data_file = self.data.join(name);
            if let Err(err) = fs::remove_file(data_file)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Err(ServerError::BlobsUnavailable(err.to_string()));
            }
        }
        if let Err(err) = fs::remove_file(link)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(ServerError::BlobsUnavailable(err.to_string()));
        }
        Ok(())
    }

    pub fn has_chunk(&self, project_id: &str, chunk_sha256: &str) -> ServerResult<bool> {
        let path = self.chunk_path(project_id, chunk_sha256)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                touch_chunk_mtime(&path)
            }
            Ok(_) => Err(ServerError::BlobsUnavailable("invalid chunk entry".into())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.require_folder()?;
                Ok(false)
            }
            Err(err) => Err(ServerError::BlobsUnavailable(err.to_string())),
        }
    }

    pub fn write_chunk(
        &self,
        project_id: &str,
        chunk_sha256: &str,
        bytes: &[u8],
    ) -> ServerResult<()> {
        if bytes.is_empty() || bytes.len() > MAX_CHUNK_BYTES {
            return Err(ApiError::too_large("chunk exceeds 1 MiB").into());
        }
        let target = self.chunk_path(project_id, chunk_sha256)?;
        match fs::symlink_metadata(&target) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                if touch_chunk_mtime(&target)? {
                    return Ok(());
                }
            }
            Ok(_) => return Err(ServerError::BlobsUnavailable("invalid chunk entry".into())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(ServerError::BlobsUnavailable(err.to_string())),
        }
        let parent = target
            .parent()
            .ok_or_else(|| ServerError::BlobsUnavailable("missing chunk dir".into()))?;
        let chunks_root = self.folder.join("chunks");
        fs::create_dir_all(parent).map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        set_dir_mode_0700(&chunks_root)
            .map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        set_dir_mode_0700(parent).map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        let temp = self.new_data_path("chunk")?;
        let write_result = (|| -> io::Result<()> {
            let mut file = create_private_file(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&temp, &target)?;
            sync_path(parent)
        })();
        if let Err(err) = write_result {
            let _ = fs::remove_file(&temp);
            return Err(ServerError::BlobsUnavailable(err.to_string()));
        }
        Ok(())
    }

    pub fn assemble_chunks(
        &self,
        project_id: &str,
        chunks: &[String],
        expected_sha256: &str,
        expected_size: u64,
    ) -> ServerResult<AssembledScene> {
        let temp = self.new_data_path("assemble")?;
        let mut staged = AssembledScene {
            path: Some(temp.clone()),
            size: 0,
            md5: String::new(),
        };
        let mut out =
            create_private_file(&temp).map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        let mut sha = Sha256::new();
        let mut md5 = Md5::new();
        let mut total = 0u64;
        let mut buf = vec![0u8; CHUNK_COPY_BYTES];
        for hash in chunks {
            let path = self.chunk_path(project_id, hash)?;
            append_chunk_file(
                &path,
                &mut out,
                &mut sha,
                &mut md5,
                &mut total,
                expected_size,
                &mut buf,
            )?;
        }
        out.sync_all()
            .map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        drop(out);
        if total != expected_size || hex_lower(&sha.finalize()) != expected_sha256 {
            return Err(ApiError::invalid_request("scene checksum or size mismatch").into());
        }
        let md5_hex = hex_lower(&md5.finalize());
        let final_path = self.new_data_path(&md5_hex)?;
        fs::rename(&temp, &final_path).map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        staged.path = Some(final_path);
        staged.size = total;
        staged.md5 = md5_hex;
        Ok(staged)
    }

    pub fn publish_assembled(
        &self,
        mut assembled: AssembledScene,
        key: &str,
    ) -> ServerResult<StoredObject> {
        let path = assembled
            .path
            .take()
            .ok_or_else(|| ServerError::BlobsUnavailable("missing assembled scene".into()))?;
        match self.publish(&path, key) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(ServerError::BlobsUnavailable(err.to_string())),
        }
        self.stat(key)?
            .ok_or_else(|| ServerError::BlobsUnavailable("object vanished".into()))
    }

    pub fn prune_expired_chunks(&self, max_age: Duration) -> ServerResult<usize> {
        let chunks_root = self.folder.join("chunks");
        match fs::symlink_metadata(&chunks_root) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
            Ok(_) => return Ok(0),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.require_folder()?;
                return Ok(0);
            }
            Err(err) => return Err(ServerError::BlobsUnavailable(err.to_string())),
        }
        let now = SystemTime::now();
        let mut removed = 0;
        let entries =
            fs::read_dir(&chunks_root).map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        for project_entry in entries {
            let project_entry =
                project_entry.map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
            let project_path = project_entry.path();
            let Ok(meta) = fs::symlink_metadata(&project_path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            removed += prune_project_chunks(&project_path, now, max_age)?;
            let _ = fs::remove_dir(&project_path);
        }
        Ok(removed)
    }

    fn chunk_path(&self, project_id: &str, chunk_sha256: &str) -> ServerResult<PathBuf> {
        self.link_path(&format!("chunks/{project_id}/{chunk_sha256}"))
    }

    fn link_path(&self, key: &str) -> ServerResult<PathBuf> {
        let validated =
            BlobKey::try_from(key).map_err(|_| ServerError::Config("invalid blob key".into()))?;
        Ok(self.folder.join(validated.as_ref()))
    }

    fn require_folder(&self) -> ServerResult<()> {
        if !self.data.is_dir() {
            return Err(ServerError::BlobsUnavailable(
                "the blob folder is gone".into(),
            ));
        }
        Ok(())
    }

    fn new_data_path(&self, md5: &str) -> ServerResult<PathBuf> {
        self.require_folder()?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random)
            .map_err(|_| ServerError::BlobsUnavailable("random generator failed".into()))?;
        Ok(self.data.join(format!("{}-{md5}", hex_lower(&random))))
    }

    fn publish(&self, file: &Path, key: &str) -> io::Result<()> {
        let link = self
            .link_path(key)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid blob key"))?;
        let publish_step = (|| -> io::Result<()> {
            sync_path(file)?;
            sync_path(&self.data)?;
            let parent = link
                .parent()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent"))?;
            fs::create_dir_all(parent)?;
            let rel = relative_path(parent, file);
            create_symlink(&rel, &link)?;
            Ok(())
        })();
        if let Err(err) = publish_step {
            let _ = fs::remove_file(file);
            return Err(err);
        }
        let mut cursor = link.parent();
        while let Some(dir) = cursor {
            sync_path(dir)?;
            if dir == self.folder {
                break;
            }
            cursor = dir.parent();
        }
        Ok(())
    }

    fn sign(
        &self,
        method: &str,
        key: &str,
        valid_seconds: u64,
        now: UtcTime,
        mut facts: BTreeMap<String, String>,
    ) -> ServerResult<String> {
        let validated =
            BlobKey::try_from(key).map_err(|_| ServerError::Config("invalid blob key".into()))?;
        let expires = now
            .as_second()
            .checked_add(
                i64::try_from(valid_seconds)
                    .map_err(|_| ServerError::Config("invalid expiry".into()))?,
            )
            .ok_or_else(|| ServerError::Config("expiry overflow".into()))?;
        facts.insert("expires".into(), expires.to_string());
        let sig = self.signature(method, validated.as_ref(), &facts)?;
        let mut ser = form_urlencoded::Serializer::new(String::new());
        for (k, v) in &facts {
            ser.append_pair(k, v);
        }
        ser.append_pair("signature", &sig);
        Ok(format!(
            "{}/blobs/{}?{}",
            self.public_url,
            validated.as_ref(),
            ser.finish()
        ))
    }

    fn signature(
        &self,
        method: &str,
        key: &str,
        facts: &BTreeMap<String, String>,
    ) -> ServerResult<String> {
        let pairs: Vec<(&str, &str)> = facts
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let message = serde_json::to_vec(&(method, key, pairs))
            .map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        Ok(hex_lower(&hmac_sha256(&self.secret, &message)))
    }
}

fn touch_chunk_mtime(path: &Path) -> ServerResult<bool> {
    let file = match fs::OpenOptions::new().write(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(ServerError::BlobsUnavailable(err.to_string())),
    };
    match file.set_modified(SystemTime::now()) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ServerError::BlobsUnavailable(err.to_string())),
    }
}

fn prune_project_chunks(dir: &Path, now: SystemTime, max_age: Duration) -> ServerResult<usize> {
    let mut removed = 0;
    let entries = fs::read_dir(dir).map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
    for entry in entries {
        let entry = entry.map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_none_or(|s| s.parse::<brender_protocol::types::Sha256>().is_err())
        {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let expired = meta
            .modified()
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= max_age);
        if expired {
            match fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(ServerError::BlobsUnavailable(err.to_string())),
            }
        }
    }
    Ok(removed)
}

fn append_chunk_file(
    path: &Path,
    out: &mut File,
    sha: &mut Sha256,
    md5: &mut Md5,
    total: &mut u64,
    expected_size: u64,
    buf: &mut [u8],
) -> ServerResult<()> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(ApiError::refusal(
                brender_core::models::Refusal::SceneMissing,
                "one or more scene chunks are missing",
            )
            .into());
        }
        Err(err) => return Err(ServerError::BlobsUnavailable(err.to_string())),
    };
    loop {
        let n = file
            .read(buf)
            .map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        if n == 0 {
            return Ok(());
        }
        let slice = buf
            .get(..n)
            .ok_or_else(|| ServerError::BlobsUnavailable("short buffer".into()))?;
        *total = total
            .checked_add(n as u64)
            .ok_or_else(|| ApiError::invalid_request("scene size overflow"))?;
        if *total > expected_size {
            return Err(ApiError::invalid_request("scene size mismatch").into());
        }
        sha.update(slice);
        md5.update(slice);
        out.write_all(slice)
            .map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
    }
}

fn create_private_file(path: &Path) -> io::Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, fchmod};
        fchmod(&file, Mode::from_bits_truncate(0o600))
            .map_err(|e| io::Error::from_raw_os_error(e.raw_os_error()))?;
    }
    Ok(file)
}

fn set_dir_mode_0700(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

const BLOB_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

async fn stream_to_file(
    path: &Path,
    expected_size: u64,
    expected_md5: &str,
    body: axum::body::Body,
) -> Result<(), ReceiveError> {
    use tokio::io::AsyncWriteExt;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts
        .open(path)
        .await
        .map_err(|_| ReceiveError::Unavailable)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .await
            .map_err(|_| ReceiveError::Unavailable)?;
    }
    let mut stream = body.into_data_stream();
    let mut received: u64 = 0;
    let mut hasher = Md5::new();
    while let Some(chunk) = tokio::time::timeout(BLOB_CHUNK_IDLE_TIMEOUT, stream.next())
        .await
        .map_err(|_| ReceiveError::Unavailable)?
    {
        let bytes = chunk.map_err(|_| ReceiveError::WrongContent)?;
        received = received
            .checked_add(bytes.len() as u64)
            .ok_or(ReceiveError::WrongContent)?;
        if received > expected_size {
            return Err(ReceiveError::WrongContent);
        }
        hasher.update(&bytes);
        file.write_all(&bytes)
            .await
            .map_err(|_| ReceiveError::Unavailable)?;
    }
    file.flush().await.map_err(|_| ReceiveError::Unavailable)?;
    if received != expected_size || hex_lower(&hasher.finalize()) != expected_md5 {
        return Err(ReceiveError::WrongContent);
    }
    Ok(())
}

fn walk_dir(root: &Path, dir: &Path, out: &mut Vec<String>) -> ServerResult<()> {
    for entry in fs::read_dir(dir).map_err(|e| ServerError::BlobsUnavailable(e.to_string()))? {
        let entry = entry.map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let meta = entry
            .file_type()
            .map_err(|e| ServerError::BlobsUnavailable(e.to_string()))?;
        if meta.is_dir() {
            walk_dir(root, &path, out)?;
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

pub fn md5_content_header(md5_hex: &str) -> ServerResult<String> {
    if md5_hex.len() != 32 {
        return Err(ServerError::Config("invalid md5 length".into()));
    }
    let mut raw = [0u8; 16];
    for (idx, slot) in raw.iter_mut().enumerate() {
        let start = idx * 2;
        let pair = md5_hex
            .get(start..start + 2)
            .ok_or_else(|| ServerError::Config("invalid md5".into()))?;
        *slot =
            u8::from_str_radix(pair, 16).map_err(|_| ServerError::Config("invalid md5".into()))?;
    }
    Ok(STANDARD.encode(raw))
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        if let Some(slice) = block.get_mut(..32) {
            slice.copy_from_slice(&digest);
        }
    } else if let Some(slice) = block.get_mut(..key.len()) {
        slice.copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for ((i, o), k) in ipad.iter_mut().zip(opad.iter_mut()).zip(block.iter()) {
        *i ^= *k;
        *o ^= *k;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

fn relative_path(from_dir: &Path, to_file: &Path) -> PathBuf {
    let from_parts: Vec<Component<'_>> = from_dir.components().collect();
    let to_parts: Vec<Component<'_>> = to_file.components().collect();
    let common = from_parts
        .iter()
        .zip(to_parts.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut rel = PathBuf::new();
    for _ in common..from_parts.len() {
        rel.push("..");
    }
    for part in to_parts.iter().skip(common) {
        rel.push(part.as_os_str());
    }
    rel
}

#[cfg(unix)]
fn create_symlink(original: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

#[cfg(unix)]
fn sync_path(path: &Path) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags, fsync, open};
    let fd = open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
        .map_err(|e| io::Error::from_raw_os_error(e.raw_os_error()))?;
    fsync(&fd).map_err(|e| io::Error::from_raw_os_error(e.raw_os_error()))
}

#[cfg(not(unix))]
fn sync_path(path: &Path) -> io::Result<()> {
    if path.is_file() {
        File::open(path)?.sync_all()?;
    }
    Ok(())
}

#[must_use]
pub fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn secret_url(url: String) -> ServerResult<Secret<Url>> {
    Ok(Secret::new(
        Url::try_from(url).map_err(|e| ServerError::Config(e.into()))?,
    ))
}
