use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use brender_core::{
    models::{ApiKey, KeyRole, Outcome, UtcTime},
    settings::{BlobBackend, Settings, StateBackend},
    tokens::{TokenKind, hash_secret, new_key_id, new_secret, token_text},
};

use super::SqliteState;
use crate::error::{ServerError, ServerResult};

pub fn open_folders(settings: &Settings, new: bool) -> ServerResult<()> {
    let Some(sqlite_path_str) = settings.sqlite_path.as_deref() else {
        return Ok(());
    };
    let sqlite_path = Path::new(sqlite_path_str);
    let data = if settings.blob_backend == BlobBackend::Localfs {
        settings
            .blob_folder
            .as_deref()
            .map(|folder| (Path::new(folder), Path::new(folder).join(".data")))
    } else {
        None
    };
    if new {
        validate_new_folders(sqlite_path, data.as_ref())?;
        create_new_folders(sqlite_path, data.as_ref())?;
    } else {
        validate_existing_folders(sqlite_path, data.as_ref())?;
    }
    Ok(())
}

fn validate_new_folders(sqlite_path: &Path, data: Option<&(&Path, PathBuf)>) -> ServerResult<()> {
    if sqlite_path.exists() {
        return Err(ServerError::Config(format!(
            "{} exists already, start without --new",
            sqlite_path.display()
        )));
    }
    if let Some((folder, data_dir)) = data {
        let non_empty = folder.is_dir()
            && fs::read_dir(folder)
                .map_err(|e| ServerError::Config(e.to_string()))?
                .next()
                .is_some();
        if data_dir.exists() || non_empty {
            return Err(ServerError::Config(format!(
                "{} is not empty: refusing to pair a new database with existing blobs",
                folder.display()
            )));
        }
    }
    Ok(())
}

fn create_new_folders(sqlite_path: &Path, data: Option<&(&Path, PathBuf)>) -> ServerResult<()> {
    if let Some(parent) = sqlite_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| ServerError::Config(e.to_string()))?;
    }
    if let Some((folder, data_dir)) = data {
        fs::create_dir_all(folder).map_err(|e| ServerError::Config(e.to_string()))?;
        set_dir_mode_0700(folder)?;
        fs::create_dir(data_dir).map_err(|_| {
            ServerError::Config(format!(
                "{} is not empty: refusing to pair a new database with existing blobs",
                folder.display()
            ))
        })?;
        set_dir_mode_0700(data_dir)?;
    }
    Ok(())
}

fn set_dir_mode_0700(path: &Path) -> ServerResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|e| ServerError::Config(format!("chmod {}: {e}", path.display())))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn validate_existing_folders(
    sqlite_path: &Path,
    data: Option<&(&Path, PathBuf)>,
) -> ServerResult<()> {
    if !sqlite_path.exists() {
        return Err(ServerError::Config(format!(
            "there is no {}, add --new to begin a new and empty service",
            sqlite_path.display()
        )));
    }
    if let Some((_, data_dir)) = data
        && !data_dir.is_dir()
    {
        return Err(ServerError::Config(format!(
            "there is no {}: is a disk missing?",
            data_dir.display()
        )));
    }
    Ok(())
}

pub fn first_admin_key(
    state: &SqliteState,
    settings: &Settings,
    now: UtcTime,
) -> ServerResult<Option<PathBuf>> {
    if settings.state_backend == StateBackend::Firestore
        || settings.blob_backend == BlobBackend::Gcs
        || settings.first_admin_key_id.is_some()
    {
        return Ok(None);
    }
    let Some(sqlite_path) = settings.sqlite_path.as_deref() else {
        return Ok(None);
    };
    if !state.list_keys(None)?.is_empty() {
        return Ok(None);
    }
    let mut id_bytes = [0u8; 8];
    let mut secret_bytes = [0u8; 32];
    getrandom::fill(&mut id_bytes)
        .map_err(|_| ServerError::Config("could not generate admin key ID".into()))?;
    getrandom::fill(&mut secret_bytes)
        .map_err(|_| ServerError::Config("could not generate admin key secret".into()))?;
    let key_id = new_key_id(id_bytes);
    let secret = new_secret(secret_bytes);
    let key_text = token_text(TokenKind::ApiKey, &key_id, &secret);
    let key_path = PathBuf::from(format!("{sqlite_path}.admin-key"));
    write_private_key_file(&key_path, key_text.expose())?;
    let record = ApiKey::new(key_id, KeyRole::Admin, hash_secret(secret.expose()), now);
    match state.create_key(record)? {
        Outcome::Done { .. } => Ok(Some(key_path)),
        Outcome::Refused(detail) => Err(ServerError::Config(detail.message)),
    }
}

fn write_private_key_file(path: &Path, key: &str) -> ServerResult<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| ServerError::Config(format!("could not write {}: {e}", path.display())))?;
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, fchmod};
        let mode = Mode::from_bits_truncate(0o600);
        fchmod(&file, mode).map_err(|e| ServerError::Config(e.to_string()))?;
    }
    writeln!(file, "{key}")
        .map_err(|e| ServerError::Config(format!("could not write {}: {e}", path.display())))?;
    file.sync_all()
        .map_err(|e| ServerError::Config(format!("could not sync {}: {e}", path.display())))?;
    Ok(())
}
