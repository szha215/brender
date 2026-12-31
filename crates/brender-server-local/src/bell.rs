use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Mutex,
    time::Duration,
};

use brender_protocol::client::fleet::{FleetSnapshot, HostActivity, WorkerActivity};
use tokio::sync::{broadcast, watch};

const MAX_FLEET_HISTORY: usize = 256;
const BROADCAST_CAPACITY: usize = 256;

#[derive(Default)]
pub struct Bell {
    channels: Mutex<HashMap<String, watch::Sender<u64>>>,
}

pub struct BellListener {
    rx: watch::Receiver<u64>,
}

impl Bell {
    pub fn ring(&self, key: &str) {
        let Ok(mut channels) = self.channels.lock() else {
            return;
        };
        if let Some(tx) = channels.get(key) {
            let next = tx.borrow().wrapping_add(1);
            let _ = tx.send(next);
        }
        channels.retain(|_, tx| tx.receiver_count() > 0);
    }

    #[must_use]
    pub fn listen(&self, key: &str) -> BellListener {
        let rx = if let Ok(mut channels) = self.channels.lock() {
            let tx = channels
                .entry(key.to_owned())
                .or_insert_with(|| watch::channel(0u64).0);
            let mut rx = tx.subscribe();
            let _ = rx.borrow_and_update();
            rx
        } else {
            watch::channel(0u64).1
        };
        BellListener { rx }
    }
}

impl BellListener {
    pub async fn wait(&mut self, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, self.rx.changed()).await;
    }

    pub async fn changed(&mut self) -> bool {
        self.rx.changed().await.is_ok()
    }
}

#[derive(Clone)]
pub enum FleetDelta {
    FullSnapshot,
    HostUpdated(HostActivity),
    WorkerUpdated {
        worker: WorkerActivity,
        project_id: String,
    },
}

#[derive(Clone)]
pub struct StoredFleetEvent {
    pub seq: u64,
    pub delta: FleetDelta,
}

struct FleetState {
    next_seq: u64,
    last: Option<FleetSnapshot>,
    last_worker_projects: BTreeMap<String, String>,
    history: VecDeque<StoredFleetEvent>,
}

pub struct FleetHub {
    state: Mutex<FleetState>,
    tx: broadcast::Sender<StoredFleetEvent>,
}

impl Default for FleetHub {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            state: Mutex::new(FleetState {
                next_seq: 1,
                last: None,
                last_worker_projects: BTreeMap::new(),
                history: VecDeque::with_capacity(MAX_FLEET_HISTORY),
            }),
            tx,
        }
    }
}

impl FleetHub {
    #[must_use]
    pub fn has_subscribers(&self) -> bool {
        self.tx.receiver_count() > 0
    }

    #[must_use]
    pub fn seed_baseline(
        &self,
        snapshot: FleetSnapshot,
        worker_projects: BTreeMap<String, String>,
    ) -> (FleetSnapshot, BTreeMap<String, String>) {
        let Ok(mut state) = self.state.lock() else {
            return (snapshot, worker_projects);
        };
        if let Some(existing) = &state.last {
            return (existing.clone(), state.last_worker_projects.clone());
        }
        state.last = Some(snapshot.clone());
        state.last_worker_projects = worker_projects.clone();
        (snapshot, worker_projects)
    }

    pub fn invalidate_replay(&self) {
        if let Ok(mut state) = self.state.lock()
            && (state.last.is_some() || !state.history.is_empty())
        {
            state.last = None;
            state.last_worker_projects.clear();
            state.history.clear();
            state.next_seq = state.next_seq.saturating_add(1);
        }
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<StoredFleetEvent> {
        self.tx.subscribe()
    }

    pub fn publish(&self, current: FleetSnapshot, worker_projects: &BTreeMap<String, String>) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let deltas = match &state.last {
            None if self.tx.receiver_count() > 0 => vec![FleetDelta::FullSnapshot],
            None => Vec::new(),
            Some(prev) => diff_snapshots(prev, &current, worker_projects),
        };
        state.last = Some(current);
        state.last_worker_projects = worker_projects.clone();
        for delta in deltas {
            let seq = state.next_seq;
            state.next_seq = state.next_seq.saturating_add(1);
            let event = StoredFleetEvent { seq, delta };
            state.history.push_back(event.clone());
            while state.history.len() > MAX_FLEET_HISTORY {
                state.history.pop_front();
            }
            let _ = self.tx.send(event);
        }
    }

    #[must_use]
    pub fn replay_after(&self, last_id: u64) -> Option<Vec<StoredFleetEvent>> {
        let state = self.state.lock().ok()?;
        let latest = state.next_seq.saturating_sub(1);
        if last_id == latest {
            return Some(Vec::new());
        }
        let earliest = state.history.front()?.seq;
        if last_id < earliest.saturating_sub(1) || last_id > latest {
            return None;
        }
        Some(
            state
                .history
                .iter()
                .filter(|event| event.seq > last_id)
                .cloned()
                .collect(),
        )
    }

    #[must_use]
    pub fn current_seq(&self) -> u64 {
        self.state
            .lock()
            .map_or(0, |s| s.next_seq.saturating_sub(1))
    }
}

fn diff_snapshots(
    prev: &FleetSnapshot,
    curr: &FleetSnapshot,
    worker_projects: &BTreeMap<String, String>,
) -> Vec<FleetDelta> {
    if prev.paused != curr.paused {
        return vec![FleetDelta::FullSnapshot];
    }
    let host_removed = prev
        .hosts
        .iter()
        .any(|h| !curr.hosts.iter().any(|c| c.host_id == h.host_id));
    let worker_removed = prev
        .workers
        .iter()
        .any(|w| !curr.workers.iter().any(|c| c.worker_id == w.worker_id));
    if host_removed || worker_removed {
        return vec![FleetDelta::FullSnapshot];
    }
    let mut deltas = Vec::new();
    for host in &curr.hosts {
        let changed = prev
            .hosts
            .iter()
            .find(|h| h.host_id == host.host_id)
            .is_none_or(|old| old != host);
        if changed {
            deltas.push(FleetDelta::HostUpdated(host.clone()));
        }
    }
    for worker in &curr.workers {
        let changed = prev
            .workers
            .iter()
            .find(|w| w.worker_id == worker.worker_id)
            .is_none_or(|old| old != worker);
        if changed {
            let project_id = worker_projects
                .get(worker.worker_id.as_ref())
                .cloned()
                .unwrap_or_default();
            deltas.push(FleetDelta::WorkerUpdated {
                worker: worker.clone(),
                project_id,
            });
        }
    }
    deltas
}
