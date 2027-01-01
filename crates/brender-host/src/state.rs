use crate::Result;
use brender_protocol::types::{OperationId, PoolId};
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, File, Permissions},
    io::{self, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
};

pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    if !path.symlink_metadata()?.is_dir() {
        return Err(io::Error::other("expected a private directory"));
    }
    Ok(())
}

pub struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) fn lock(path: &Path) -> Result<Lock> {
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = File::from(
        rustix::fs::open(path, flags, rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR)
            .map_err(io::Error::from)?,
    );
    if !file.metadata()?.is_file() {
        return Err("invalid lock file".into());
    }
    file.try_lock().map_err(io::Error::from)?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    Ok(Lock(file))
}

pub fn helper_lock(dir: &Path, pool: &PoolId) -> Result<Lock> {
    private_dir(dir)?;
    lock(&dir.join(format!("helper-{pool}.lock")))
}

pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().ok_or("missing state directory")?)?;
    file.as_file()
        .set_permissions(Permissions::from_mode(0o600))?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

pub(crate) fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn set_locally_paused(dir: &Path, pool: &PoolId, paused: bool) -> Result<()> {
    private_dir(dir)?;
    let path = dir.join(format!("paused-{pool}.flag"));
    if paused {
        atomic_write(&path, b"paused\n")?;
    } else {
        remove(&path)?;
    }
    Ok(())
}

pub fn is_locally_paused(dir: &Path, pool: &PoolId) -> Result<bool> {
    Ok(dir.join(format!("paused-{pool}.flag")).try_exists()?)
}

pub fn validate_pause_file(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err("pause file path cannot be empty".into());
    }
    if path.as_os_str().as_bytes().ends_with(b"/")
        || matches!(
            path.components().next_back(),
            None | Some(Component::RootDir | Component::CurDir | Component::ParentDir)
        )
    {
        return Err("pause file must be a regular file path, not a directory".into());
    }
    let abs = std::path::absolute(path)?;
    if abs.parent().is_none() {
        return Err("pause file cannot be the filesystem root".into());
    }
    match fs::symlink_metadata(&abs) {
        Ok(meta) if meta.is_file() => Ok(abs),
        Ok(_) => Err("pause file must be a regular file, not a symlink or directory".into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(abs),
        Err(err) => Err(err.into()),
    }
}

#[must_use]
pub fn is_pause_file_present(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Ok(_) => {
            eprintln!("pause file is not a regular file; treating host as paused");
            true
        }
        Err(err) => {
            eprintln!(
                "could not inspect pause file ({}); treating host as paused",
                err.kind()
            );
            true
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Session {
    session_id: OperationId,
}

pub(crate) fn previous(dir: &Path, pool: &PoolId) -> Result<Option<OperationId>> {
    let path = dir.join(format!("session-{pool}.json"));
    if !path.try_exists()? {
        return Ok(None);
    }
    Ok(serde_json::from_slice::<Session>(&fs::read(path)?)
        .ok()
        .map(|s| s.session_id))
}

pub(crate) fn save(dir: &Path, pool: &PoolId, session: Option<&OperationId>) -> Result<()> {
    let path = dir.join(format!("session-{pool}.json"));
    if let Some(id) = session {
        atomic_write(
            &path,
            &serde_json::to_vec(&Session {
                session_id: id.clone(),
            })
            .map_err(io::Error::other)?,
        )?;
    } else {
        remove(&path)?;
    }
    Ok(())
}
