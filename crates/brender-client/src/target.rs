use brender_protocol::{
    client::{PoolAvailability, PoolStatus, PoolsAnswer, Provider},
    types::{Gpu, PoolId, Region},
};

use crate::{ClientConfig, ClientError, Result};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Placement {
    Auto,
    Pool(PoolId),
    Filter {
        provider: Provider,
        region: Region,
        gpu: Option<Gpu>,
    },
}

impl ClientConfig {
    pub fn resolve_target(
        &self,
        selector: Option<&str>,
        pools: &PoolsAnswer,
    ) -> Result<Vec<Placement>> {
        let selector = selector.or(self.default_pool.as_deref()).unwrap_or("auto");
        if let Some(preset) = self.targets.get(selector) {
            if preset.iter().any(|entry| self.targets.contains_key(entry)) {
                return Err(ClientError::InvalidConfig);
            }
            return preset
                .iter()
                .map(|entry| resolve(entry, &pools.pools))
                .collect();
        }
        Ok(vec![resolve(selector, &pools.pools)?])
    }
}

fn provider(name: &str) -> Option<Provider> {
    match name {
        "local" => Some(Provider::Local),
        "gcp" => Some(Provider::Gcp),
        "aws" => Some(Provider::Aws),
        _ => None,
    }
}

fn same_gpu(left: &str, right: &str) -> bool {
    left == right || matches!((Gpu::try_from(left), Gpu::try_from(right)), (Ok(a), Ok(b)) if a == b)
}

fn resolve(selector: &str, pools: &[PoolAvailability]) -> Result<Placement> {
    if selector == "auto" {
        return Ok(Placement::Auto);
    }
    if let Some(found) = pools.iter().find(|p| p.pool.as_ref() == selector) {
        return Ok(Placement::Pool(found.pool.clone()));
    }
    let unknown = || ClientError::UnknownTarget(selector.to_owned());
    let parts: Vec<_> = selector.split('/').collect();
    let (source, region, device) = match parts.as_slice() {
        [name] if provider(name).is_some() => (provider(name), None, None),
        [gpu] => (None, None, Some(*gpu)),
        [name, gpu] => (Some(provider(name).ok_or_else(unknown)?), None, Some(*gpu)),
        [name, region, gpu] => (
            Some(provider(name).ok_or_else(unknown)?),
            Some(*region),
            Some(*gpu),
        ),
        _ => return Err(unknown()),
    };
    let gpu = device
        .map(Gpu::try_from)
        .transpose()
        .map_err(|_| unknown())?;
    let matches: Vec<_> = pools
        .iter()
        .filter(|p| {
            p.enabled
                && p.status != PoolStatus::Disabled
                && source.is_none_or(|s| s == p.provider)
                && region.is_none_or(|r| r == p.region)
                && gpu
                    .as_ref()
                    .is_none_or(|g| Gpu::try_from(p.gpu.as_str()).as_ref() == Ok(g))
        })
        .collect();
    let first = matches.first().ok_or_else(unknown)?;
    if matches.len() == 1 {
        return Ok(Placement::Pool(first.pool.clone()));
    }
    if matches.iter().any(|p| {
        p.provider != first.provider || p.region != first.region || !same_gpu(&p.gpu, &first.gpu)
    }) {
        return Err(ClientError::AmbiguousTarget {
            selector: selector.to_owned(),
            candidates: matches.iter().map(|p| p.pool.clone()).collect(),
        });
    }
    Ok(Placement::Filter {
        provider: first.provider,
        region: Region::try_from(first.region.as_str()).map_err(|_| unknown())?,
        gpu,
    })
}
