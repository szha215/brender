use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, atomic::AtomicI64},
};

use brender_cloud::{
    billing::BigQueryBilling,
    firestore::FirestoreState,
    gcs::GcsBlobs,
    google_auth::GoogleAuth,
    oidc::GoogleOidcVerifier,
    ports::{BillReader, IdentityVerifier},
};
use brender_core::{
    models::UtcTime,
    settings::{Backend, BlobBackend, Settings, StateBackend},
    transitions::pools::fleet_snapshot,
};
use brender_protocol::{
    client::fleet::{FleetSnapshot, HostStatus},
    types::Count,
};
use tokio_util::sync::CancellationToken;

use crate::{
    bell::{Bell, FleetHub},
    driver,
    error::{ServerError, ServerResult},
    localfs::LocalBlobs,
    recent::RecentPictures,
    sqlite::{SqliteState, setup},
    store::{BlobStore, ComputeRegistry, StateStore},
};

#[derive(Clone)]
pub struct Services {
    pub settings: Arc<Settings>,
    pub state: StateStore,
    pub blobs: BlobStore,
    pub compute: ComputeRegistry,
    pub billing: Option<Arc<dyn BillReader>>,
    pub identity: Option<Arc<dyn IdentityVerifier>>,
    pub run_local_ticker: bool,
    pub bell: Arc<Bell>,
    pub fleet: Arc<FleetHub>,
    pub recent: Arc<RecentPictures>,
    pub shutdown: CancellationToken,
    pub(crate) last_chunk_prune_sec: Arc<AtomicI64>,
}

pub struct CloudParts {
    pub settings: Arc<Settings>,
    pub state: StateStore,
    pub blobs: BlobStore,
    pub compute: ComputeRegistry,
    pub billing: Option<Arc<dyn BillReader>>,
    pub identity: Option<Arc<dyn IdentityVerifier>>,
    pub run_local_ticker: bool,
}

impl Services {
    #[must_use]
    pub fn from_parts(parts: CloudParts) -> Self {
        Self {
            settings: parts.settings,
            state: parts.state,
            blobs: parts.blobs,
            compute: parts.compute,
            billing: parts.billing,
            identity: parts.identity,
            run_local_ticker: parts.run_local_ticker,
            bell: Arc::new(Bell::default()),
            fleet: Arc::new(FleetHub::default()),
            recent: Arc::new(RecentPictures::default()),
            shutdown: CancellationToken::new(),
            last_chunk_prune_sec: Arc::new(AtomicI64::new(i64::MIN)),
        }
    }

    pub fn open(settings: Settings, new: bool) -> ServerResult<(Self, Option<PathBuf>)> {
        settings
            .validate()
            .map_err(|msg| ServerError::Config(msg.to_owned()))?;
        setup::open_folders(&settings, new)?;
        let sqlite_path = PathBuf::from(
            settings
                .sqlite_path
                .as_deref()
                .ok_or_else(|| ServerError::Config("sqlite_path is required".into()))?,
        );
        let settings = Arc::new(settings);
        let sqlite = SqliteState::open_with_mode(Arc::clone(&settings), sqlite_path, new)?;
        let blobs = LocalBlobs::open(&settings)?;
        let now = UtcTime::now();
        sqlite.ensure_deployment(now)?;
        let admin_key = setup::first_admin_key(&sqlite, &settings, now)?;
        let services = Self::from_parts(CloudParts {
            settings,
            state: StateStore::Sqlite(sqlite),
            blobs: BlobStore::Local(blobs),
            compute: ComputeRegistry::default(),
            billing: None,
            identity: None,
            run_local_ticker: true,
        });
        let _ = services.publish_fleet_sync();
        Ok((services, admin_key))
    }

    pub async fn open_async(
        settings: Settings,
        new: bool,
        cloud_mode: bool,
    ) -> ServerResult<(Self, Option<PathBuf>)> {
        settings
            .validate()
            .map_err(|msg| ServerError::Config(msg.to_owned()))?;
        let needs_google = settings.state_backend == StateBackend::Firestore
            || settings.blob_backend == BlobBackend::Gcs
            || settings.billing_export_table.is_some()
            || settings
                .pools
                .iter()
                .any(|p| p.backend == Backend::CloudRun);
        let auth = if needs_google {
            Some(GoogleAuth::from_env().map_err(|e| ServerError::Config(e.to_string()))?)
        } else {
            None
        };
        let settings = Arc::new(settings);
        let state = open_state_store(Arc::clone(&settings), auth.as_ref(), new)?;
        let blobs = open_blob_store(&settings, auth.as_ref())?;
        let compute = ComputeRegistry::from_settings(&settings, auth.as_ref())?;
        let billing = open_billing(&settings, auth.as_ref())?;
        let identity = open_identity(&settings)?;
        let now = UtcTime::now();
        state.ensure_deployment_async(now).await?;
        let admin_key = match state.as_sqlite() {
            Some(sqlite) if !cloud_mode && settings.first_admin_key_id.is_none() => {
                let sqlite = sqlite.clone();
                let cfg = Arc::clone(&settings);
                tokio::task::spawn_blocking(move || setup::first_admin_key(&sqlite, &cfg, now))
                    .await
                    .map_err(|e| ServerError::StoreUnavailable(e.to_string()))??
            }
            _ => None,
        };
        let services = Self::from_parts(CloudParts {
            settings,
            state,
            blobs,
            compute,
            billing,
            identity,
            run_local_ticker: !cloud_mode,
        });
        let _ = services.blocking(|svc| svc.publish_fleet_sync()).await;
        Ok((services, admin_key))
    }

    #[must_use]
    pub fn now(&self) -> UtcTime {
        UtcTime::now()
    }

    pub async fn blocking<T, F>(&self, work: F) -> ServerResult<T>
    where
        T: Send + 'static,
        F: FnOnce(Self) -> ServerResult<T> + Send + 'static,
    {
        let services = self.clone();
        tokio::task::spawn_blocking(move || work(services))
            .await
            .map_err(|e| ServerError::StoreUnavailable(e.to_string()))?
    }

    pub async fn tick_after_change(&self) {
        let services = self.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || {
            if let Err(err) = driver::run_tick(&services, true) {
                eprintln!(
                    "brender tick error: {}",
                    brender_protocol::redact::redact_text(&err.to_string())
                );
            }
            if let Err(err) = services.publish_fleet_sync() {
                eprintln!(
                    "brender fleet sync error: {}",
                    brender_protocol::redact::redact_text(&err.to_string())
                );
            }
        })
        .await
        {
            eprintln!(
                "brender tick join error: {}",
                brender_protocol::redact::redact_text(&err.to_string())
            );
        }
    }

    pub fn publish_fleet_sync(&self) -> ServerResult<()> {
        if !self.fleet.has_subscribers() {
            self.fleet.invalidate_replay();
            return Ok(());
        }
        let now = self.now();
        let snap = self.state.scheduler_snapshot(now)?;
        let worker_projects: BTreeMap<String, String> = snap
            .workers
            .iter()
            .filter(|w| w.at_work())
            .map(|w| (w.worker_id.clone(), w.project_id.clone()))
            .collect();
        let fleet = fleet_snapshot(&self.settings, &snap, now, None)?;
        self.fleet.publish(fleet, &worker_projects);
        Ok(())
    }

    pub fn fleet_snapshot_for(&self, project_id: Option<&str>) -> ServerResult<FleetSnapshot> {
        let now = self.now();
        let snap = self.state.scheduler_snapshot(now)?;
        Ok(fleet_snapshot(&self.settings, &snap, now, project_id)?)
    }

    pub fn fleet_snapshot_and_seed(&self, project_id: Option<&str>) -> ServerResult<FleetSnapshot> {
        let now = self.now();
        let snap = self.state.scheduler_snapshot(now)?;
        let worker_projects: BTreeMap<String, String> = snap
            .workers
            .iter()
            .filter(|w| w.at_work())
            .map(|w| (w.worker_id.clone(), w.project_id.clone()))
            .collect();
        let full = fleet_snapshot(&self.settings, &snap, now, None)?;
        let (authoritative, projects) = self.fleet.seed_baseline(full, worker_projects);
        Ok(match project_id {
            None => authoritative,
            Some(pid) => filter_fleet_snapshot(authoritative, &projects, pid),
        })
    }
}

fn filter_fleet_snapshot(
    mut snapshot: FleetSnapshot,
    worker_projects: &BTreeMap<String, String>,
    project_id: &str,
) -> FleetSnapshot {
    snapshot.workers.retain(|w| {
        worker_projects
            .get(w.worker_id.as_ref())
            .is_some_and(|pid| pid == project_id)
    });
    for host in &mut snapshot.hosts {
        let active = snapshot
            .workers
            .iter()
            .filter(|w| w.host_id.as_ref() == Some(&host.host_id))
            .count();
        if let Ok(n) = i64::try_from(active)
            && let Ok(count) = Count::try_from(n)
        {
            host.active_workers = count;
        }
        if host.status == HostStatus::Draining && active == 0 {
            host.status = HostStatus::Paused;
        }
    }
    snapshot
}

fn open_state_store(
    settings: Arc<Settings>,
    auth: Option<&GoogleAuth>,
    new: bool,
) -> ServerResult<StateStore> {
    match settings.state_backend {
        StateBackend::Sqlite => {
            setup::open_folders(&settings, new)?;
            let sqlite_path = PathBuf::from(
                settings
                    .sqlite_path
                    .as_deref()
                    .ok_or_else(|| ServerError::Config("sqlite_path is required".into()))?,
            );
            let sqlite = SqliteState::open_with_mode(settings, sqlite_path, new)?;
            Ok(StateStore::Sqlite(sqlite))
        }
        StateBackend::Firestore => {
            let google = auth.ok_or_else(|| {
                ServerError::Config("Google auth is required for Firestore".into())
            })?;
            let fs = FirestoreState::new(settings, google.clone())
                .map_err(|e| ServerError::Config(e.to_string()))?;
            Ok(StateStore::Firestore(Arc::new(fs)))
        }
    }
}

fn open_blob_store(settings: &Settings, auth: Option<&GoogleAuth>) -> ServerResult<BlobStore> {
    match settings.blob_backend {
        BlobBackend::Localfs => Ok(BlobStore::Local(LocalBlobs::open(settings)?)),
        BlobBackend::Gcs => {
            let google =
                auth.ok_or_else(|| ServerError::Config("Google auth is required for GCS".into()))?;
            let gcs = GcsBlobs::new(settings, google.clone())
                .map_err(|e| ServerError::Config(e.to_string()))?;
            Ok(BlobStore::Gcs(Arc::new(gcs)))
        }
    }
}

fn open_billing(
    settings: &Settings,
    auth: Option<&GoogleAuth>,
) -> ServerResult<Option<Arc<dyn BillReader>>> {
    if settings.billing_export_table.is_none() {
        return Ok(None);
    }
    let google = auth.ok_or_else(|| {
        ServerError::Config("Google auth is required for BigQuery billing".into())
    })?;
    let bq = BigQueryBilling::new(settings, google.clone())
        .map_err(|e| ServerError::Config(e.to_string()))?;
    Ok(Some(Arc::new(bq)))
}

fn open_identity(settings: &Settings) -> ServerResult<Option<Arc<dyn IdentityVerifier>>> {
    if settings.worker_service_account.is_none() && settings.tick_service_account.is_none() {
        return Ok(None);
    }
    let verifier = GoogleOidcVerifier::new().map_err(|e| ServerError::Config(e.to_string()))?;
    Ok(Some(Arc::new(verifier)))
}
