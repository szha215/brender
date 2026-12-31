use std::{
    fs,
    io::{self, Write},
    path::Path,
    time::Duration,
};
use tempfile::NamedTempFile;

use brender_client::{
    BrenderApi, CallPolicy, ClientConfig, ClientError, ConfigProblem, Overwrite, Placement,
    PlacementDefault, Retry,
};
use brender_protocol::types::OperationId;

use crate::{
    Result,
    args::{Create, Output, Target},
};

pub mod admin;
pub mod doctor;
pub mod init;
pub mod jobs;
pub mod local;
pub mod pools;
pub mod ps;
pub mod scenes;
pub mod server;
pub mod sessions;
pub mod spend;

const WAIT_BUDGET: Duration = Duration::from_hours(24);

fn write_file(path: &Path, bytes: &[u8], overwrite: Overwrite) -> Result<()> {
    let dir = path.parent().ok_or(ConfigProblem::MissingPath)?;
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    let result = match overwrite {
        Overwrite::Replace => {
            match fs::symlink_metadata(path) {
                Ok(meta) if !meta.is_file() => return Err(ConfigProblem::NotRegular.into()),
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            file.persist(path)
        }
        Overwrite::Refuse => file.persist_noclobber(path),
    };
    match result {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
            Err(ClientError::DestinationExists)
        }
        Err(e) => Err(e.error.into()),
    }
}

fn mutation_api(api: &BrenderApi) -> BrenderApi {
    api.with_policy(CallPolicy {
        retry: Retry::Never,
        ..CallPolicy::default()
    })
}

fn operation_id(id: Option<OperationId>) -> Result<OperationId> {
    id.map_or_else(
        || OperationId::random().map_err(|_| ClientError::Io(io::ErrorKind::Other)),
        Ok,
    )
}

impl Create {
    async fn resolve(
        self,
        api: &BrenderApi,
        config: &ClientConfig,
        default: PlacementDefault,
        flags: &Output,
    ) -> Result<(Option<Placement>, String)> {
        let placement = self.target.resolve(api, config, default, flags).await?;
        let key = match self.idempotency_key {
            Some(key) => key,
            None => operation_id(None)?.to_string(),
        };
        Ok((placement, key))
    }
}

impl Target {
    async fn resolve(
        self,
        api: &BrenderApi,
        config: &ClientConfig,
        default: PlacementDefault,
        flags: &Output,
    ) -> Result<Option<Placement>> {
        if self.auto {
            return Ok(Some(Placement::Auto));
        }
        if let Some(pool) = self.pool {
            return Ok(Some(Placement::Pool(pool)));
        }
        if let Some(filter) = Placement::filter(self.provider, self.region, self.gpu) {
            return Ok(Some(filter));
        }
        let fallback = match default {
            PlacementDefault::KeepOriginal => None,
            PlacementDefault::UseConfig => config.default_target.as_deref(),
        };
        let Some(selector) = self.on.as_deref().or(fallback) else {
            return Ok(None);
        };
        if selector == "auto" {
            return Ok(Some(Placement::Auto));
        }
        let target = config.resolve_target(Some(selector), &api.list_pools().await?)?;
        for skipped in &target.skipped {
            flags.progress(&format!("Skipped {skipped}"));
        }
        let entry = &target.selected_entry;
        let choice = match target.chosen_pool() {
            Some(pool) if pool.as_ref() != entry => format!("{entry} (pool {pool})"),
            _ => entry.clone(),
        };
        flags.progress(&format!("Selected {choice}"));
        Ok(Some(target.placement))
    }
}
