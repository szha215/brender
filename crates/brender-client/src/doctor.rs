use brender_protocol::{
    client::{HealthAnswer, PoolStatus, PoolsAnswer},
    types::Positive,
};
use serde::Serialize;

use crate::{
    BrenderApi, ClientError, PROBE_TIMEOUT, Result,
    api::{Retry, bounded},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DoctorMode {
    Offline,
    Online,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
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
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DoctorReport {
    pub client_config: Check,
    pub server_health: Check,
    pub server_pools: Check,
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
        let mut report = DoctorReport {
            client_config: Check::Valid,
            server_health: Check::Skipped,
            server_pools: Check::Skipped,
        };
        if mode == DoctorMode::Offline {
            return report;
        }
        let health: Result<HealthAnswer> = bounded(
            PROBE_TIMEOUT,
            self.call(self.health_request(), Retry::Never),
        )
        .await;
        match health {
            Ok(answer) => {
                report.server_health = Check::Health {
                    worker_protocols: answer.worker_protocols,
                }
            }
            Err(error) => {
                report.server_health = error.into();
                return report;
            }
        }
        let pools: Result<PoolsAnswer> =
            bounded(PROBE_TIMEOUT, self.call(self.get("pools"), Retry::Never)).await;
        report.server_pools = match pools {
            Ok(answer) => Check::Pools {
                configured: answer.pools.len(),
                ready: answer
                    .pools
                    .iter()
                    .filter(|p| p.status == PoolStatus::Ready)
                    .count(),
                paused: answer.paused,
            },
            Err(error) => error.into(),
        };
        report
    }
}
