use std::{io, time::Duration};

use brender_client::{
    BrenderApi, CallPolicy, ClientConfig, ClientError, Placement, PlacementDefault, Retry,
};
use brender_protocol::types::OperationId;

use crate::{
    Result,
    args::{Create, Output, Target},
};

pub mod doctor;
pub mod init;
pub mod jobs;
pub mod pools;
pub mod scenes;
pub mod sessions;

const WAIT_BUDGET: Duration = Duration::from_hours(24);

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
