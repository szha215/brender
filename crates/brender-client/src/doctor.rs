use brender_protocol::{
    client::{PoolStatus, PoolsAnswer},
    types::Positive,
};
use serde::Serialize;
use std::fmt::Write;

use crate::{BrenderApi, CallPolicy, ClientError, ConfigProblem, PROBE_TIMEOUT, Retry};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DoctorMode {
    Offline,
    Online,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Check {
    Skipped,
    Valid,
    Health {
        worker_protocols: Vec<Positive>,
    },
    Pools {
        configured: usize,
        ready: usize,
        paused: bool,
    },
    Unauthorized,
    Forbidden,
    Unreachable,
    Unavailable,
    NotFound,
    InvalidResponse,
    InvalidTargets,
    InvalidConfig,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DoctorReport {
    pub checks: Vec<NamedCheck>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct NamedCheck {
    pub id: &'static str,
    #[serde(flatten)]
    pub status: Check,
    pub hint: Option<String>,
}

impl DoctorReport {
    #[must_use]
    pub fn from_config_problem(problem: &ConfigProblem) -> Self {
        let config = NamedCheck {
            id: "config",
            status: Check::InvalidConfig,
            hint: Some(problem.to_string()),
        };
        let mut checks = vec![config];
        checks.extend(
            ["health", "auth", "pools", "targets"].map(|id| NamedCheck::new(id, Check::Skipped)),
        );
        Self { checks }
    }
}

impl NamedCheck {
    fn new(id: &'static str, status: Check) -> Self {
        Self {
            id,
            status,
            hint: None,
        }
    }
}

impl From<ClientError> for Check {
    fn from(error: ClientError) -> Self {
        match error {
            ClientError::Unauthorized => Self::Unauthorized,
            ClientError::Forbidden => Self::Forbidden,
            ClientError::Http | ClientError::DeadlineExceeded => Self::Unreachable,
            ClientError::Unavailable => Self::Unavailable,
            ClientError::NotFound => Self::NotFound,
            _ => Self::InvalidResponse,
        }
    }
}

impl BrenderApi {
    pub async fn doctor(&self, mode: DoctorMode) -> DoctorReport {
        let mut health = NamedCheck::new("health", Check::Skipped);
        let mut auth = NamedCheck::new("auth", Check::Skipped);
        let mut pools = NamedCheck::new("pools", Check::Skipped);
        let mut targets = NamedCheck::new("targets", Check::Skipped);
        if mode == DoctorMode::Online {
            let probe = self.with_policy(CallPolicy {
                deadline: Some(
                    self.policy
                        .deadline
                        .unwrap_or(PROBE_TIMEOUT)
                        .min(PROBE_TIMEOUT),
                ),
                retry: Retry::Never,
                ..self.policy
            });
            health.status = match probe.health().await {
                Ok(answer) => Check::Health {
                    worker_protocols: answer.worker_protocols,
                },
                Err(error) => error.into(),
            };
            if matches!(health.status, Check::Health { .. }) {
                match probe.list_pools().await {
                    Ok(answer) => {
                        auth.status = Check::Valid;
                        pools.status = Check::Pools {
                            configured: answer.pools.len(),
                            ready: answer
                                .pools
                                .iter()
                                .filter(|p| p.enabled && p.status == PoolStatus::Ready)
                                .count(),
                            paused: answer.paused,
                        };
                        targets = self.check_targets(&answer);
                    }
                    Err(error) => {
                        pools.status = error.into();
                        if matches!(pools.status, Check::Unauthorized | Check::Forbidden) {
                            auth.status = pools.status.clone();
                        }
                    }
                }
            }
        }
        DoctorReport {
            checks: vec![
                NamedCheck::new("config", Check::Valid),
                health,
                auth,
                pools,
                targets,
            ],
        }
    }

    fn check_targets(&self, pools: &PoolsAnswer) -> NamedCheck {
        use brender_protocol::redact::redact_text;
        let mut check = NamedCheck::new("targets", Check::Valid);
        let mut hints = Vec::new();
        let default = self
            .config
            .default_target
            .as_deref()
            .map(|name| ("default_target", name));
        for (label, name) in default
            .into_iter()
            .chain(self.config.targets.keys().map(|s| (s.as_str(), s.as_str())))
        {
            let hint = match self.config.resolve_target(Some(name), pools) {
                Err(error) => {
                    check.status = Check::InvalidTargets;
                    error.to_string()
                }
                Ok(target) => {
                    let mut hint = redact_text(&target.selected_entry);
                    if let Some(id) = target.chosen_pool() {
                        if id.as_ref() != hint {
                            let _ = write!(hint, " ({id})");
                        }
                        if let Some(reason) = pools
                            .pools
                            .iter()
                            .find(|p| p.pool == *id)
                            .and_then(crate::target::unavailable)
                        {
                            check.status = Check::InvalidTargets;
                            let _ = write!(hint, " is {reason}");
                        }
                    }
                    if !target.matched_pools.is_empty() {
                        let _ = write!(
                            hint,
                            " ({})",
                            crate::error::pool_names(&target.matched_pools)
                        );
                    }
                    for skipped in target.skipped {
                        let _ = write!(hint, ", skipped {skipped}");
                    }
                    hint
                }
            };
            hints.push(format!("{} -> {hint}", redact_text(label)));
        }
        if !hints.is_empty() {
            check.hint = Some(hints.join("\n"));
        }
        check
    }
}
