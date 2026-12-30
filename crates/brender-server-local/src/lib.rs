#![forbid(unsafe_code)]

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use brender_core::settings::Settings;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

pub mod auth;
pub mod bell;
pub mod compression;
pub mod driver;
pub mod error;
pub mod localfs;
pub mod money;
pub mod recent;
pub mod routes;
pub mod services;
pub mod sqlite;
pub mod submission;

pub use error::{ApiError, ServerError, ServerResult};
pub use routes::build_router;
pub use services::Services;

pub const DEFAULT_LOCAL_PORT: u16 = 8680;
pub const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const TICK_INTERVAL: Duration = Duration::from_secs(1);

pub fn set_private_umask() {
    #[cfg(unix)]
    {
        use rustix::{fs::Mode, process::umask};
        let _ = umask(Mode::from_bits_truncate(0o077));
    }
}

pub fn resolve_bind_addr(
    settings: &Settings,
    listen_override: Option<&str>,
) -> ServerResult<SocketAddr> {
    let parsed = url::Url::parse(&settings.public_url)
        .map_err(|_| ServerError::Config("invalid public_url".into()))?;
    let is_https = parsed.scheme() == "https";
    if let Some(raw) = listen_override {
        let addr: SocketAddr = raw
            .parse()
            .map_err(|_| ServerError::Config(format!("invalid listen address: {raw}")))?;
        if !addr.ip().is_loopback() {
            return Err(ServerError::Config(
                "plain HTTP requires a loopback bind address".into(),
            ));
        }
        return Ok(addr);
    }
    let port = parsed
        .port()
        .unwrap_or(if is_https { DEFAULT_LOCAL_PORT } else { 80 });
    if is_https {
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    let host = parsed.host_str().unwrap_or("127.0.0.1");
    let ip = match host {
        "localhost" | "127.0.0.1" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        "[::1]" | "::1" => IpAddr::V6(Ipv6Addr::LOCALHOST),
        other => other
            .parse::<IpAddr>()
            .map_err(|_| ServerError::Config(format!("unsupported bind host: {other}")))?,
    };
    if !ip.is_loopback() {
        return Err(ServerError::Config(
            "plain HTTP requires a loopback bind address".into(),
        ));
    }
    Ok(SocketAddr::new(ip, port))
}

#[must_use]
pub fn spawn_ticker(services: Services, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(TICK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                _ = interval.tick() => {
                    let svc = services.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(err) = driver::run_tick(&svc, false) {
                            eprintln!(
                                "brender tick error: {}",
                                brender_protocol::redact::redact_text(&err.to_string())
                            );
                        }
                        if let Err(err) = svc.publish_fleet_sync() {
                            eprintln!(
                                "brender fleet sync error: {}",
                                brender_protocol::redact::redact_text(&err.to_string())
                            );
                        }
                    }).await;
                }
            }
        }
    })
}

pub async fn serve_with_shutdown(
    services: Services,
    listener: TcpListener,
    stop: CancellationToken,
) -> ServerResult<()> {
    serve_with_shutdown_timeout(services, listener, stop, GRACEFUL_SHUTDOWN_TIMEOUT).await
}

pub async fn serve_with_shutdown_timeout(
    services: Services,
    listener: TcpListener,
    stop: CancellationToken,
    graceful_timeout: Duration,
) -> ServerResult<()> {
    let mut ticker = spawn_ticker(services.clone(), stop.clone());
    let svc_shutdown = services.shutdown.clone();
    let router = build_router(services);
    let server = std::future::IntoFuture::into_future(
        axum::serve(listener, router).with_graceful_shutdown({
            let stop = stop.clone();
            async move {
                stop.cancelled().await;
                svc_shutdown.cancel();
            }
        }),
    );
    let mut server = std::pin::pin!(server);
    let (result, deadline) = tokio::select! {
        res = &mut server => (res.map_err(ServerError::Io), tokio::time::Instant::now() + graceful_timeout),
        () = stop.cancelled() => {
            let deadline = tokio::time::Instant::now() + graceful_timeout;
            let res = match tokio::time::timeout_at(deadline, &mut server).await {
                Ok(res) => res.map_err(ServerError::Io),
                Err(_) => Ok(()),
            };
            (res, deadline)
        }
    };
    stop.cancel();
    if tokio::time::timeout_at(deadline, &mut ticker)
        .await
        .is_err()
    {
        ticker.abort();
    }
    result
}

pub async fn run_server(
    settings: Settings,
    new: bool,
    listen_override: Option<&str>,
) -> ServerResult<Option<PathBuf>> {
    set_private_umask();
    let addr = resolve_bind_addr(&settings, listen_override)?;
    let (services, admin_key) = Services::open(settings, new)?;
    if let Some(ref key_path) = admin_key {
        eprintln!("first admin key written to {}", key_path.display());
    }
    let listener = TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    eprintln!("brender server listening on http://{bound}");
    let stop = CancellationToken::new();
    let signal_stop = stop.clone();
    tokio::spawn(async move {
        wait_shutdown_signal().await;
        signal_stop.cancel();
    });
    serve_with_shutdown(services, listener, stop).await?;
    Ok(admin_key)
}

pub async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            () = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
