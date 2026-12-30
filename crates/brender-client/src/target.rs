use crate::{ClientConfig, ClientError, ConfigProblem, Placement, Result};
use brender_protocol::{
    client::{PoolAvailability, PoolStatus, PoolsAnswer, Provider},
    redact::redact_text,
    types::{Gpu, PoolId, Region},
};
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlacementDefault {
    UseConfig,
    KeepOriginal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SkipReason {
    #[error("disabled")]
    Disabled,
    #[error("offline")]
    Offline,
    #[error("no image")]
    NoImage,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkippedEntry {
    pub entry: String,
    pub reason: SkipReason,
}

impl fmt::Display for SkippedEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", redact_text(&self.entry), self.reason)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedTarget {
    pub placement: Placement,
    pub selected_entry: String,
    pub matched_pools: Vec<PoolId>,
    pub skipped: Vec<SkippedEntry>,
}

impl ResolvedTarget {
    #[must_use]
    pub fn chosen_pool(&self) -> Option<&PoolId> {
        match &self.placement {
            Placement::Pool(id) => Some(id),
            _ => None,
        }
    }
}

pub(crate) fn unavailable(pool: &PoolAvailability) -> Option<SkipReason> {
    match pool.status {
        PoolStatus::Disabled => Some(SkipReason::Disabled),
        _ if !pool.enabled => Some(SkipReason::Disabled),
        PoolStatus::Offline => Some(SkipReason::Offline),
        PoolStatus::NoImage => Some(SkipReason::NoImage),
        _ => None,
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Selection {
    Direct,
    Preset,
}

enum Entry {
    Usable(Placement, Vec<PoolId>),
    Skip(SkipReason),
}

impl ClientConfig {
    pub fn resolve_placement(
        &self,
        selector: Option<&str>,
        pools: &PoolsAnswer,
        default: PlacementDefault,
    ) -> Result<Option<ResolvedTarget>> {
        if selector.is_none() && default == PlacementDefault::KeepOriginal {
            return Ok(None);
        }
        self.resolve_target(selector, pools).map(Some)
    }

    pub fn resolve_target(
        &self,
        selector: Option<&str>,
        pools: &PoolsAnswer,
    ) -> Result<ResolvedTarget> {
        let selector = selector
            .or(self.default_target.as_deref())
            .unwrap_or("auto");
        let preset = self.targets.get(selector);
        let selection = if preset.is_some() {
            Selection::Preset
        } else {
            Selection::Direct
        };
        let entries = match preset {
            Some(entries)
                if entries.is_empty() || entries.iter().any(|s| self.targets.contains_key(s)) =>
            {
                return Err(ConfigProblem::InvalidTarget.into());
            }
            Some(entries) => entries.iter().map(String::as_str).collect(),
            None => vec![selector],
        };
        let mut skipped = Vec::new();
        let mut selected = None;
        for entry in entries {
            let resolution = self.resolve_entry(entry, &pools.pools, selection)?;
            if selected.is_some() {
                continue;
            }
            match resolution {
                Entry::Skip(reason) => skipped.push(SkippedEntry {
                    entry: entry.into(),
                    reason,
                }),
                Entry::Usable(placement, pools) => selected = Some((entry, placement, pools)),
            }
        }
        let Some((entry, placement, matched_pools)) = selected else {
            return Err(ClientError::NoUsablePool {
                selector: selector.into(),
                skipped,
            });
        };
        Ok(ResolvedTarget {
            placement,
            selected_entry: entry.into(),
            matched_pools,
            skipped,
        })
    }

    fn resolve_entry(
        &self,
        selector: &str,
        pools: &[PoolAvailability],
        selection: Selection,
    ) -> Result<Entry> {
        if selector == "auto" {
            return Ok(Entry::Usable(Placement::Auto, Vec::new()));
        }
        if let Some(pool) = pools.iter().find(|p| p.pool.as_ref() == selector) {
            if selection == Selection::Preset
                && let Some(reason) = unavailable(pool)
            {
                return Ok(Entry::Skip(reason));
            }
            return Ok(Entry::Usable(
                Placement::Pool(pool.pool.clone()),
                Vec::new(),
            ));
        }
        let unknown = || ClientError::UnknownTarget {
            selector: selector.into(),
            available_presets: self.targets.keys().cloned().collect(),
        };
        let filter = Filter::parse(selector, pools).ok_or_else(unknown)?;
        let mut usable = Vec::new();
        let mut skipped = None;
        for pool in pools.iter().filter(|p| filter.matches(p)) {
            match unavailable(pool) {
                None => usable.push(pool),
                Some(SkipReason::Disabled) if selection == Selection::Direct => {}
                Some(reason) => skipped = Some(reason),
            }
        }
        match usable.as_slice() {
            [] => skipped.map(Entry::Skip).ok_or_else(unknown),
            [pool] if skipped.is_none() || filter.gpu.is_some() => Ok(Entry::Usable(
                Placement::Pool(pool.pool.clone()),
                Vec::new(),
            )),
            [pool, rest @ ..] => {
                if rest
                    .iter()
                    .any(|p| p.provider != pool.provider || !same_gpu(&p.gpu, &pool.gpu))
                {
                    return Err(ClientError::AmbiguousTarget {
                        selector: selector.into(),
                        candidates: usable.iter().map(|p| p.pool.clone()).collect(),
                    });
                }
                let gpu = Gpu::try_from(pool.gpu.as_str()).map_err(|_| ClientError::Json)?;
                Placement::filter(Some(pool.provider), filter.region, Some(gpu))
                    .map(|placement| {
                        Entry::Usable(placement, usable.iter().map(|p| p.pool.clone()).collect())
                    })
                    .ok_or(ClientError::InvalidRequest)
            }
        }
    }
}

fn same_gpu(left: &str, right: &str) -> bool {
    left == right || matches!((Gpu::try_from(left), Gpu::try_from(right)), (Ok(a), Ok(b)) if a == b)
}

struct Filter {
    provider: Option<Provider>,
    region: Option<Region>,
    gpu: Option<Gpu>,
}

impl Filter {
    fn parse(selector: &str, pools: &[PoolAvailability]) -> Option<Self> {
        let parts: Vec<_> = selector.split('/').collect();
        let (provider, region, gpu) = match parts.as_slice() {
            [name] => match name.parse() {
                Ok(provider) => (Some(provider), None, None),
                Err(_) => (None, None, Some(name.parse().ok()?)),
            },
            [name, part] => {
                let provider = name.parse().ok()?;
                if pools
                    .iter()
                    .any(|p| p.provider == provider && p.region == *part)
                {
                    (Some(provider), Some(part.parse().ok()?), None)
                } else {
                    (Some(provider), None, Some(part.parse().ok()?))
                }
            }
            [name, region, gpu] => (
                Some(name.parse().ok()?),
                Some(region.parse().ok()?),
                Some(gpu.parse().ok()?),
            ),
            _ => return None,
        };
        Some(Self {
            provider,
            region,
            gpu,
        })
    }

    fn matches(&self, pool: &PoolAvailability) -> bool {
        self.provider.is_none_or(|p| p == pool.provider)
            && self
                .region
                .as_ref()
                .is_none_or(|r| r.as_ref() == pool.region)
            && self
                .gpu
                .as_ref()
                .is_none_or(|g| same_gpu(g.as_ref(), &pool.gpu))
    }
}
