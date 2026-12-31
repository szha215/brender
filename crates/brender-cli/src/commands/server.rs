use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
};

use brender_core::{
    models::{ApiKey, KeyRole, Outcome, PinnedImage, Project, Scope},
    settings::Settings,
    tokens::{TokenKind, hash_secret, new_key_id, new_secret, token_text},
    transitions::host::metal_image_digest,
};
use brender_protocol::{EXPECTED_BLENDER_VERSION, WORKER_PROTOCOL, types::PoolId};
use brender_server_local::{
    DEFAULT_LOCAL_PORT, Services, resolve_bind_addr, serve_with_shutdown, set_private_umask,
    wait_shutdown_signal,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::{
    args::{ServerArgs, UpArgs},
    commands::admin::open_new_private,
    output::{Exit, diagnostic},
};

pub async fn run_server_cmd(args: ServerArgs) -> ExitCode {
    let settings = match load_server_settings(args.settings) {
        Ok(settings) => settings,
        Err(msg) => {
            diagnostic(&format!("brender server: {msg}"));
            return Exit::Usage.into();
        }
    };
    match brender_server_local::run_server(settings, args.new, args.listen.as_deref()).await {
        Ok(_) => Exit::Done.into(),
        Err(err) => {
            diagnostic(&format!("brender server: {err}"));
            Exit::Failed.into()
        }
    }
}

fn load_server_settings(explicit_file: Option<PathBuf>) -> std::result::Result<Settings, String> {
    if let Some(settings_path) = explicit_file.or_else(|| {
        env::var_os("BRENDER_SETTINGS_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }) {
        let text = fs::read_to_string(&settings_path)
            .map_err(|err| format!("could not read {}: {err}", settings_path.display()))?;
        return Settings::from_toml(&text).map_err(|err| format!("invalid settings: {err}"));
    }
    let has_env = env::var_os("BRENDER_SERVER_PUBLIC_URL").is_some_and(|v| !v.is_empty())
        || env::var_os("BRENDER_SERVER_SETTINGS_FILE").is_some_and(|v| !v.is_empty());
    if has_env {
        return Settings::from_env().map_err(|err| format!("invalid settings: {err}"));
    }
    Err(
        "pass --settings <FILE>, set BRENDER_SETTINGS_FILE, or set BRENDER_SERVER_PUBLIC_URL"
            .into(),
    )
}

pub async fn run_up_cmd(args: UpArgs) -> ExitCode {
    match run_up(args).await {
        Ok(()) => Exit::Done.into(),
        Err(msg) => {
            diagnostic(&format!("brender up: {msg}"));
            Exit::Failed.into()
        }
    }
}

async fn run_up(args: UpArgs) -> std::result::Result<(), String> {
    set_private_umask();
    let data_dir = resolve_data_dir(args.data_dir);
    fs::create_dir_all(&data_dir).map_err(|e| format!("create data dir: {e}"))?;
    let data_dir = std::path::absolute(&data_dir).map_err(|e| e.to_string())?;
    let port = args.port.unwrap_or(DEFAULT_LOCAL_PORT);
    let initial_url = args
        .public_url
        .unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
    let settings_path = data_dir.join("settings.toml");
    let sqlite_path = data_dir.join("state.sqlite3");
    let blobs_dir = data_dir.join("blobs");
    if !settings_path.exists() {
        let toml = render_up_settings(&initial_url, &sqlite_path, &blobs_dir, &args.pool);
        fs::write(&settings_path, toml).map_err(|e| format!("write settings: {e}"))?;
    }
    let text = fs::read_to_string(&settings_path).map_err(|e| format!("read settings: {e}"))?;
    let settings = Settings::from_toml(&text).map_err(|e| format!("invalid settings: {e}"))?;
    let listen_override = args.port.map(|p| format!("127.0.0.1:{p}"));
    let bind_addr =
        resolve_bind_addr(&settings, listen_override.as_deref()).map_err(|e| e.to_string())?;
    let is_new = !sqlite_path.exists();
    let (services, _admin_key) = Services::open(settings, is_new).map_err(|e| e.to_string())?;
    let host_key_path = data_dir.join("host.key");
    let client_key_path = data_dir.join("client.key");
    bootstrap_up_state(&services, &args.pool, &host_key_path, &client_key_path)?;
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| format!("bind {bind_addr}: {e}"))?;
    let bound = listener.local_addr().map_err(|e| e.to_string())?;
    let public_url = services.settings.public_url.clone();
    print_up_banner(
        &public_url,
        bound,
        &args.pool,
        &client_key_path,
        &host_key_path,
    );
    let stop = CancellationToken::new();
    let signal_stop = stop.clone();
    tokio::spawn(async move {
        wait_shutdown_signal().await;
        signal_stop.cancel();
    });
    serve_with_shutdown(services, listener, stop)
        .await
        .map_err(|e| e.to_string())
}

fn resolve_data_dir(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir;
    }
    if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("brender-local");
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".local/share/brender-local");
    }
    PathBuf::from("brender-local-data")
}

fn render_up_settings(
    public_url: &str,
    sqlite_path: &Path,
    blobs_dir: &Path,
    pool: &PoolId,
) -> String {
    format!(
        "public_url = {}\nstate_backend = \"sqlite\"\nblob_backend = \"localfs\"\nsqlite_path = {}\nblob_folder = {}\n\n[[pools]]\npool_id = {}\nbackend = \"metal\"\nregion = \"local\"\ngpu = \"metal\"\ncpu = 8\nmemory_gib = 16\nmax_workers = 1\nenabled = true\n",
        serde_json::json!(public_url),
        serde_json::json!(sqlite_path.to_string_lossy()),
        serde_json::json!(blobs_dir.to_string_lossy()),
        serde_json::json!(pool.as_ref()),
    )
}

fn ensure_up_metal_image(
    services: &Services,
    pool: &PoolId,
    now: brender_core::models::UtcTime,
) -> std::result::Result<(), String> {
    let proto = u64::try_from(WORKER_PROTOCOL).map_err(|e| e.to_string())?;
    let digest = metal_image_digest(EXPECTED_BLENDER_VERSION, proto);
    let already_default = services
        .state
        .read_pools()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|record| record.pool_id == pool.as_ref())
        .and_then(|record| record.default_image().cloned())
        .is_some_and(|img| {
            img.digest == digest
                && img.worker_protocol == proto
                && img.blender_version == EXPECTED_BLENDER_VERSION
        });
    if already_default {
        return Ok(());
    }
    let short_hex: String = digest
        .strip_prefix("sha256:")
        .unwrap_or(&digest)
        .chars()
        .take(32)
        .collect();
    let deploy_id = format!("local-{short_hex}");
    let image = PinnedImage {
        slot: 1,
        digest,
        worker_protocol: proto,
        blender_version: EXPECTED_BLENDER_VERSION.to_owned(),
    };
    let slot = match services
        .state
        .hold_image_slot(pool.as_ref(), &deploy_id, image, now)
        .map_err(|e| e.to_string())?
    {
        Outcome::Done { value, .. } => value,
        Outcome::Refused(detail) => return Err(detail.message),
    };
    if let Some(pinned) = &slot.image {
        let _ = services
            .state
            .image_is_in_slot(pool.as_ref(), &deploy_id, pinned, now)
            .map_err(|e| e.to_string())?;
        let _ = services
            .state
            .make_image_default(pool.as_ref(), &deploy_id, slot.number)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn bootstrap_up_state(
    services: &Services,
    pool: &PoolId,
    host_key_path: &Path,
    client_key_path: &Path,
) -> std::result::Result<(), String> {
    let now = services.now();
    ensure_up_metal_image(services, pool, now)?;
    let project = Project {
        project_id: "local".into(),
        name: "Local".into(),
        created_at: now,
        pool_order: Vec::new(),
    };
    let _ = services
        .state
        .create_project(project)
        .map_err(|e| e.to_string())?;
    if !host_key_path.exists() {
        create_local_key(services, KeyRole::Host(pool.to_string()), host_key_path)?;
    }
    if !client_key_path.exists() {
        create_local_key(
            services,
            KeyRole::Project {
                project_id: "local".into(),
                scopes: vec![Scope::Render, Scope::Session],
            },
            client_key_path,
        )?;
    }
    Ok(())
}

fn create_local_key(
    services: &Services,
    role: KeyRole,
    path: &Path,
) -> std::result::Result<(), String> {
    let mut id_bytes = [0u8; 8];
    let mut sec_bytes = [0u8; 32];
    getrandom::fill(&mut id_bytes).map_err(|e| e.to_string())?;
    getrandom::fill(&mut sec_bytes).map_err(|e| e.to_string())?;
    let key_id = new_key_id(id_bytes);
    let secret = new_secret(sec_bytes);
    let full = token_text(TokenKind::ApiKey, &key_id, &secret);
    let mut file = open_new_private(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    writeln!(file, "{}", full.expose()).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    let record = ApiKey::new(key_id, role, hash_secret(secret.expose()), services.now());
    match services
        .state
        .create_key(record)
        .map_err(|e| e.to_string())?
    {
        Outcome::Done { .. } => Ok(()),
        Outcome::Refused(detail) => {
            let _ = fs::remove_file(path);
            Err(detail.message)
        }
    }
}

fn print_up_banner(
    public_url: &str,
    bound: std::net::SocketAddr,
    pool: &PoolId,
    client_key: &Path,
    host_key: &Path,
) {
    eprintln!("brender local server listening on http://{bound}");
    println!("export BRENDER_API_URL={public_url}");
    println!(
        "brender init --api-url {public_url} --key-file {}",
        client_key.display()
    );
    println!(
        "BRENDER_API_URL={public_url} BRENDER_API_KEY_FILE={} brender host run --pool {pool}",
        host_key.display()
    );
}
