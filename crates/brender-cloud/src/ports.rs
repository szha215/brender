use std::collections::BTreeMap;
use std::fmt::{self, Debug, Display, Formatter};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use brender_core::models::{BillLine, ProviderTimes, Seconds, StoredObject, UtcTime};
use brender_protocol::types::{
    BlobKey, ImageDigest, Md5, ProjectId, Secret, SecretHeaders, SecretString, Sha256, WorkerId,
};
use thiserror::Error;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Error)]
pub enum CloudError {
    #[error("invalid cloud configuration: {0}")]
    Config(String),
    #[error("cloud authentication failed: {0}")]
    Auth(String),
    #[error("blob storage unavailable: {0}")]
    BlobsUnavailable(String),
    #[error("billing export unavailable: {0}")]
    BillUnavailable(String),
    #[error("invalid request: {0}")]
    InvalidInput(String),
    #[error("missing scene chunk: {0}")]
    ChunkMissing(String),
    #[error("scene chunk verification failed: {0}")]
    ChunkMismatch(String),
    #[error("scene chunk exceeds maximum size: {0}")]
    ChunkTooLarge(String),
}

#[derive(Debug, Error)]
pub enum IdentityError {
    #[error("identity verification unavailable: {0}")]
    Unavailable(String),
}

#[derive(Clone)]
pub struct LaunchRequest {
    pub worker_id: WorkerId,
    pub pool_id: String,
    pub image_slot: u8,
    pub image_digest: ImageDigest,
    pub timeout_seconds: Seconds,
    pub api_url: String,
    pub start_token: SecretString,
}

impl Debug for LaunchRequest {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("LaunchRequest")
            .field("worker_id", &self.worker_id)
            .field("pool_id", &self.pool_id)
            .field("image_slot", &self.image_slot)
            .field("image_digest", &self.image_digest)
            .field("timeout_seconds", &self.timeout_seconds)
            .field("api_url", &self.api_url)
            .field("start_token", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LaunchOutcome {
    Accepted(String),
    NotAccepted {
        message: String,
        allowance_full: bool,
    },
    Unclear(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MachineState {
    Pending,
    Running,
    Ended,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Machine {
    execution_id: String,
    worker_id: Option<WorkerId>,
    pool_id: String,
    state: MachineState,
    created_at: UtcTime,
    started_at: Option<UtcTime>,
    ended_at: Option<UtcTime>,
    provider_times: ProviderTimes,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MachineFields {
    pub execution_id: String,
    pub worker_id: Option<WorkerId>,
    pub pool_id: String,
    pub state: MachineState,
    pub created_at: UtcTime,
    pub started_at: Option<UtcTime>,
    pub ended_at: Option<UtcTime>,
    pub provider_times: ProviderTimes,
}

impl Machine {
    pub fn new(fields: MachineFields) -> Result<Self, CloudError> {
        if fields.ended_at.is_some() != (fields.state == MachineState::Ended) {
            return Err(CloudError::InvalidInput(
                "an ended machine has its end time, and only an ended one".into(),
            ));
        }
        if fields.state == MachineState::Running && fields.started_at.is_none() {
            return Err(CloudError::InvalidInput(
                "a running machine has its start time".into(),
            ));
        }
        if fields.state == MachineState::Pending && fields.started_at.is_some() {
            return Err(CloudError::InvalidInput(
                "a pending machine has not started".into(),
            ));
        }
        if let (Some(started), Some(ended)) = (fields.started_at, fields.ended_at)
            && ended < started
        {
            return Err(CloudError::InvalidInput(
                "a machine ends after its start".into(),
            ));
        }
        Ok(Self {
            execution_id: fields.execution_id,
            worker_id: fields.worker_id,
            pool_id: fields.pool_id,
            state: fields.state,
            created_at: fields.created_at,
            started_at: fields.started_at,
            ended_at: fields.ended_at,
            provider_times: fields.provider_times,
        })
    }

    #[must_use]
    pub fn execution_id(&self) -> &str {
        &self.execution_id
    }

    #[must_use]
    pub fn worker_id(&self) -> Option<&WorkerId> {
        self.worker_id.as_ref()
    }

    #[must_use]
    pub fn pool_id(&self) -> &str {
        &self.pool_id
    }

    #[must_use]
    pub fn state(&self) -> MachineState {
        self.state
    }

    #[must_use]
    pub fn created_at(&self) -> UtcTime {
        self.created_at
    }

    #[must_use]
    pub fn started_at(&self) -> Option<UtcTime> {
        self.started_at
    }

    #[must_use]
    pub fn ended_at(&self) -> Option<UtcTime> {
        self.ended_at
    }

    #[must_use]
    pub fn provider_times(&self) -> &ProviderTimes {
        &self.provider_times
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Listing {
    pub machines: Vec<Machine>,
    pub looked_at: UtcTime,
    pub shutting_down: Vec<Machine>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ComputeLookup {
    Found(Machine),
    NotThere { looked_at: UtcTime },
    CouldNotLook { reason: String, saw_a_machine: bool },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ListError {
    CouldNotLook(String),
    Partial {
        machines: Vec<Machine>,
        message: String,
    },
}

#[must_use]
pub fn what_matters_first(machine: &Machine) -> (bool, bool, i128) {
    let ran_nanos = match (machine.started_at, machine.ended_at) {
        (Some(start), Some(end)) => {
            let secs = i128::from(end.as_second()) - i128::from(start.as_second());
            let subsec =
                i128::from(end.subsec_nanosecond()) - i128::from(start.subsec_nanosecond());
            secs.saturating_mul(1_000_000_000).saturating_add(subsec)
        }
        _ => 0,
    };
    (
        machine.state == MachineState::Ended,
        machine.started_at.is_none(),
        ran_nanos.saturating_neg(),
    )
}

#[derive(Clone, Eq, PartialEq)]
pub struct SignedPut {
    url: SecretString,
    headers: SecretHeaders,
}

impl SignedPut {
    #[must_use]
    pub fn new(url: String, headers: BTreeMap<String, String>) -> Self {
        Self {
            url: Secret::new(url),
            headers: Secret::new(headers),
        }
    }

    #[must_use]
    pub fn url(&self) -> &str {
        self.url.expose()
    }

    #[must_use]
    pub fn headers(&self) -> &BTreeMap<String, String> {
        self.headers.expose()
    }
}

impl Debug for SignedPut {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedPut")
            .field("url", &"[REDACTED]")
            .field("headers", &"[REDACTED]")
            .finish()
    }
}

impl Display for SignedPut {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

pub trait Compute: Send + Sync {
    fn forgets_after(&self) -> Option<Duration>;

    fn launch<'a>(&'a self, request: &'a LaunchRequest) -> BoxFuture<'a, LaunchOutcome>;

    fn list_active(&self) -> BoxFuture<'_, Result<Listing, ListError>>;

    fn find<'a>(&'a self, worker_id: &'a WorkerId) -> BoxFuture<'a, ComputeLookup>;

    fn cancel<'a>(&'a self, execution_id: &'a str) -> BoxFuture<'a, ()>;
}

pub trait CloudBlobs: Send + Sync {
    fn sign_put<'a>(
        &'a self,
        key: &'a BlobKey,
        size: u64,
        md5: &'a Md5,
        valid_seconds: Seconds,
    ) -> BoxFuture<'a, Result<SignedPut, CloudError>>;

    fn sign_get<'a>(
        &'a self,
        stored: &'a StoredObject,
        valid_seconds: Seconds,
    ) -> BoxFuture<'a, Result<SecretString, CloudError>>;

    fn read<'a>(
        &'a self,
        stored: &'a StoredObject,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>, CloudError>>;

    fn stat<'a>(
        &'a self,
        key: &'a BlobKey,
    ) -> BoxFuture<'a, Result<Option<StoredObject>, CloudError>>;

    fn write<'a>(
        &'a self,
        key: &'a BlobKey,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<StoredObject, CloudError>>;

    fn list_keys<'a>(&'a self, prefix: &'a str) -> BoxFuture<'a, Result<Vec<BlobKey>, CloudError>>;

    fn delete<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, Result<(), CloudError>>;

    fn has_chunk<'a>(
        &'a self,
        project_id: &'a ProjectId,
        chunk_sha256: &'a Sha256,
    ) -> BoxFuture<'a, Result<bool, CloudError>>;

    fn write_chunk<'a>(
        &'a self,
        project_id: &'a ProjectId,
        chunk_sha256: &'a Sha256,
        data: &'a [u8],
        zstd_compressed: bool,
    ) -> BoxFuture<'a, Result<(), CloudError>>;

    fn assemble_chunks<'a>(
        &'a self,
        project_id: &'a ProjectId,
        chunks: &'a [Sha256],
        expected_sha256: &'a Sha256,
        expected_size: u64,
        target_key: &'a BlobKey,
    ) -> BoxFuture<'a, Result<StoredObject, CloudError>>;

    fn prune_expired_chunks(&self, max_age: Duration) -> BoxFuture<'_, Result<usize, CloudError>>;
}

pub trait BillReader: Send + Sync {
    fn read_bill_days(
        &self,
        start: UtcTime,
        read_at: UtcTime,
    ) -> BoxFuture<'_, Result<BTreeMap<String, Vec<BillLine>>, CloudError>>;
}

pub trait IdentityVerifier: Send + Sync {
    fn verify_oidc_token<'a>(
        &'a self,
        token: &'a str,
        audience: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, IdentityError>>;
}
