use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use brender_client::{BrenderApi, ClientConfig, read_private_key};
use brender_core::{settings::Settings, transitions::host::metal_image_digest};
use brender_host::{
    orphan::ProcessIdentity,
    runner::{Clock, HostConfig, Spawn, Worker as HostWorker, run_with},
};
use brender_protocol::{
    EXPECTED_BLENDER_VERSION, WORKER_PROTOCOL,
    client::{DeployStepRequest, ImageRequest, KeyRequest, ProjectRequest, Scope},
    host::HostTakeAnswer,
    types::{ApiToken, BlenderVersion, OperationId, PoolId, Positive, UtcTime},
};
use brender_server_local::{Services, serve_with_shutdown};
use brender_worker::{api::Config as WorkerConfig, blender_process::RunnerConfig};
use rustix::process::Pid;
use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub struct TestServer {
    pub dir: TempDir,
    pub url: String,
    pub admin_key_path: PathBuf,
    pub sqlite_path: PathBuf,
    pub blobs_dir: PathBuf,
    pub services: Services,
    pub stop: CancellationToken,
    pub task: JoinHandle<()>,
}

impl TestServer {
    pub async fn start() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let sqlite_path = dir.path().join("state.sqlite3");
        let blobs_dir = dir.path().join("blobs");
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let url = format!("http://{addr}");
        let toml = format!(
            "public_url = \"{url}\"\nstate_backend = \"sqlite\"\nblob_backend = \"localfs\"\nsqlite_path = {}\nblob_folder = {}\n\n[[pools]]\npool_id = \"mac-1\"\nbackend = \"metal\"\nregion = \"local\"\ngpu = \"metal\"\ncpu = 8\nmemory_gib = 16\nmax_workers = 1\nenabled = true\n",
            serde_json::json!(sqlite_path.to_string_lossy()),
            serde_json::json!(blobs_dir.to_string_lossy()),
        );
        let settings = Settings::from_toml(&toml)?;
        let (services, admin_key) = Services::open(settings, true)?;
        let admin_key_path = admin_key.ok_or("missing first admin key")?;
        let stop = CancellationToken::new();
        let stop_clone = stop.clone();
        let srv_services = services.clone();
        let task = tokio::spawn(async move {
            let _ = serve_with_shutdown(srv_services, listener, stop_clone).await;
        });
        Ok(Self {
            dir,
            url,
            admin_key_path,
            sqlite_path,
            blobs_dir,
            services,
            stop,
            task,
        })
    }

    pub fn api_with_key(&self, key: &str) -> TestResult<BrenderApi> {
        Ok(BrenderApi::new(ClientConfig::new(&self.url, key)?)?)
    }

    pub fn admin_api(&self) -> TestResult<BrenderApi> {
        let key = read_private_key(&self.admin_key_path)?;
        self.api_with_key(key.expose())
    }

    pub async fn shutdown(self) {
        self.stop.cancel();
        let _ = self.task.await;
    }
}

pub struct Bootstrapped {
    pub admin: BrenderApi,
    pub host_key: String,
    pub project_key: String,
    pub view_key: String,
}

async fn register_metal_image(admin: &BrenderApi, pool: &PoolId) -> TestResult {
    let proto = u64::try_from(WORKER_PROTOCOL)?;
    let digest = metal_image_digest(EXPECTED_BLENDER_VERSION, proto);
    let short = digest
        .strip_prefix("sha256:")
        .unwrap_or(&digest)
        .chars()
        .take(32)
        .collect::<String>();
    let deploy_id: OperationId = format!("local-{short}").parse()?;
    let req = ImageRequest {
        deploy_id: deploy_id.clone(),
        digest: digest.parse()?,
        worker_protocol: Positive::try_from(WORKER_PROTOCOL)?,
        blender_version: EXPECTED_BLENDER_VERSION.parse()?,
    };
    let held = admin.admin_hold_image_slot(pool, &req).await?;
    let slot = held
        .slots
        .iter()
        .find(|s| s.held_by.as_deref() == Some(deploy_id.as_ref()))
        .map(|s| s.number)
        .ok_or("no held slot")?;
    let step = DeployStepRequest { deploy_id };
    let _ = admin.admin_image_ready(pool, slot, &step).await?;
    let _ = admin.admin_make_image_default(pool, slot, &step).await?;
    Ok(())
}

pub async fn bootstrap_metal(server: &TestServer) -> TestResult<Bootstrapped> {
    let admin = server.admin_api()?;
    let pool: PoolId = "mac-1".parse()?;
    register_metal_image(&admin, &pool).await?;
    let _ = admin
        .admin_create_project(&ProjectRequest {
            project_id: "demo".parse()?,
            name: "Demo".into(),
        })
        .await?;
    let host_key = admin
        .admin_create_key(&KeyRequest::Host(pool))
        .await?
        .key
        .expose()
        .clone();
    let project_key = admin
        .admin_create_key(&KeyRequest::Project {
            project_id: "demo".parse()?,
            scopes: vec![Scope::Render, Scope::Session],
        })
        .await?
        .key
        .expose()
        .clone();
    let view_key = admin
        .admin_create_key(&KeyRequest::View)
        .await?
        .key
        .expose()
        .clone();
    Ok(Bootstrapped {
        admin,
        host_key,
        project_key,
        view_key,
    })
}

pub struct FastClock(tokio::time::Instant);

impl Clock for FastClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
    fn utc(&self) -> UtcTime {
        UtcTime::now()
    }
    async fn sleep(&self, delay: Duration) {
        tokio::time::sleep(delay.min(Duration::from_millis(50))).await;
    }
}

pub struct NoOrphans;

impl ProcessIdentity for NoOrphans {
    fn identity(&self, _pid: Pid) -> Option<(String, String)> {
        None
    }
}

pub struct InProcessWorker {
    handle: Option<std::thread::JoinHandle<()>>,
    done: Arc<AtomicBool>,
    stop: CancellationToken,
}

impl HostWorker for InProcessWorker {
    fn pid(&self) -> Pid {
        rustix::process::getpid()
    }

    fn finished(&mut self) -> io::Result<bool> {
        Ok(self.done.load(Ordering::SeqCst))
    }

    async fn stop(&mut self) -> io::Result<()> {
        self.stop.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = tokio::task::spawn_blocking(move || handle.join()).await;
        }
        Ok(())
    }
}

pub struct WorkerSpawner {
    runner_script: PathBuf,
    probe: PathBuf,
}

impl Spawn for WorkerSpawner {
    type Child = InProcessWorker;

    fn prepare(
        &mut self,
        _config: &HostConfig,
    ) -> impl Future<Output = brender_host::Result<BlenderVersion>> {
        std::future::ready(EXPECTED_BLENDER_VERSION.parse().map_err(Into::into))
    }

    fn spawn(
        &mut self,
        _config: &HostConfig,
        order: &HostTakeAnswer,
    ) -> brender_host::Result<Self::Child> {
        let mut wcfg = WorkerConfig::new(
            order.api_url.to_string(),
            order.worker_id.clone(),
            ApiToken::new(order.start_token.expose().clone()),
        );
        wcfg.relay = PathBuf::from("/nonexistent/brender-test-relay.sock");
        let script = self.runner_script.clone();
        let probe = self.probe.clone();
        let runner = RunnerConfig {
            start_timeout: Duration::from_secs(10),
            wrap_command: Some(Arc::new(move |original, _, _| {
                let mut command = Command::new("python3");
                command
                    .arg(&script)
                    .arg("ok")
                    .arg(&probe)
                    .args(original.get_args());
                Ok(command)
            })),
            ..RunnerConfig::default()
        };
        let stop = CancellationToken::new();
        let stop_worker = stop.clone();
        let done = Arc::new(AtomicBool::new(false));
        let done_worker = done.clone();
        let handle = std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                let _ = rt.block_on(async move {
                    tokio::select! {
                        () = stop_worker.cancelled() => Ok(()),
                        res = brender_worker::run(wcfg, runner) => res.map(|_| ()),
                    }
                });
            }
            done_worker.store(true, Ordering::SeqCst);
        });
        Ok(InProcessWorker {
            handle: Some(handle),
            done,
            stop,
        })
    }
}

pub fn spawn_host_loop(
    server: &TestServer,
    host_key: &str,
    stop: CancellationToken,
) -> TestResult<JoinHandle<()>> {
    let api = server.api_with_key(host_key)?;
    let state_dir = server.dir.path().join("host-state");
    fs::create_dir_all(&state_dir)?;
    let probe = server.dir.path().join("runner-probe");
    let runner_script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../brender-worker/tests/runner.py")
        .canonicalize()?;
    let config = HostConfig {
        pool: "mac-1".parse()?,
        state_dir,
        source_app: None,
        runner_dir: None,
        keep_awake: false,
        pause_file: None,
    };
    let spawner = WorkerSpawner {
        runner_script,
        probe,
    };
    Ok(tokio::spawn(async move {
        let _ = run_with(
            &api,
            &config,
            spawner,
            FastClock(tokio::time::Instant::now()),
            NoOrphans,
            stop,
        )
        .await;
    }))
}
