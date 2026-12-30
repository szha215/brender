use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, atomic::AtomicI64},
};

use brender_core::{models::UtcTime, settings::Settings, transitions::pools::fleet_snapshot};
use brender_protocol::client::fleet::FleetSnapshot;
use tokio_util::sync::CancellationToken;

use crate::{
    bell::{Bell, FleetHub},
    driver,
    error::{ServerError, ServerResult},
    localfs::LocalBlobs,
    recent::RecentPictures,
    sqlite::{SqliteState, setup},
};

#[derive(Clone)]
pub struct Services {
    pub settings: Arc<Settings>,
    pub state: SqliteState,
    pub blobs: LocalBlobs,
    pub bell: Arc<Bell>,
    pub fleet: Arc<FleetHub>,
    pub recent: Arc<RecentPictures>,
    pub shutdown: CancellationToken,
    pub(crate) last_chunk_prune_sec: Arc<AtomicI64>,
}

impl Services {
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
        let state = SqliteState::open_with_mode(Arc::clone(&settings), sqlite_path, new)?;
        let blobs = LocalBlobs::open(&settings)?;
        let now = UtcTime::now();
        state.ensure_deployment(now)?;
        let admin_key = setup::first_admin_key(&state, &settings, now)?;
        let services = Self {
            settings,
            state,
            blobs,
            bell: Arc::new(Bell::default()),
            fleet: Arc::new(FleetHub::default()),
            recent: Arc::new(RecentPictures::default()),
            shutdown: CancellationToken::new(),
            last_chunk_prune_sec: Arc::new(AtomicI64::new(i64::MIN)),
        };
        let _ = services.publish_fleet_sync();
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
}
