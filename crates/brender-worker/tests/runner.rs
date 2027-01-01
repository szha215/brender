mod common;
use brender_protocol::runner::{Device, RunnerRequest, RunnerResult};
use brender_worker::{Error, blender_process::BlenderProcess};
use common::{Test, fake};
use std::{path::Path, time::Duration};

async fn start(mode: &'static str, dir: &Path) -> brender_worker::Result<BlenderProcess> {
    BlenderProcess::start_in(&fake(mode, &dir.join("probe")), Device::Metal, dir).await
}

fn command(id: brender_protocol::types::Positive) -> RunnerRequest {
    RunnerRequest::RunCode {
        id,
        code: "print()".into(),
    }
}

#[tokio::test]
async fn metal_worker_refuses_cpu_assignment_before_launch() -> Test {
    let dir = tempfile::tempdir()?;
    let mut config = fake("environment", dir.path());
    config.required_device = Some(Device::Metal);
    let result = BlenderProcess::start_in(&config, Device::Cpu, dir.path()).await;
    assert!(matches!(
        result,
        Err(Error::Scene {
            reason: brender_protocol::wire::FailureReason::GpuInactive,
            ..
        })
    ));
    Ok(())
}

#[tokio::test]
async fn rejects_incompatible_or_oversized_handshake() -> Test {
    let dir = tempfile::tempdir()?;
    for mode in ["version", "version_540", "oversize"] {
        assert!(matches!(start(mode, dir.path()).await, Err(Error::Runner)));
    }
    let runner = start("version_532", dir.path()).await?;
    assert_eq!(runner.blender_version().as_ref(), "5.3.2");
    runner.quit().await?;

    let mut pinned = fake("version_532", &dir.path().join("probe"));
    pinned.version = Some("5.3.1".into());
    assert!(matches!(
        BlenderProcess::start_in(&pinned, Device::Metal, dir.path()).await,
        Err(Error::Runner)
    ));
    let mut bad_pin = fake("version", &dir.path().join("probe"));
    bad_pin.version = Some("5.3.0".into());
    assert!(matches!(
        BlenderProcess::start_in(&bad_pin, Device::Metal, dir.path()).await,
        Err(Error::Runner)
    ));
    Ok(())
}

#[tokio::test]
async fn malformed_replies_terminate_channel_and_hide_payload() -> Test {
    let dir = tempfile::tempdir()?;
    for mode in ["wrong_id", "bad_error"] {
        let mut runner = start(mode, dir.path()).await?;
        let result = runner.request(Duration::from_secs(2), command).await;
        assert_eq!(result, Err(Error::Runner));
        assert!(runner.exited()?);
        assert!(!format!("{result:?}").contains("hidden"));
    }
    Ok(())
}

#[tokio::test]
async fn deadline_kills_forked_descendant_and_reaps_leader() -> Test {
    let dir = tempfile::tempdir()?;
    let mut runner = start("hang", dir.path()).await?;
    let home = runner.workspace().to_owned();
    assert_eq!(
        runner.request(Duration::from_millis(300), command).await,
        Err(Error::Timeout)
    );
    assert!(runner.exited()?);
    drop(runner);
    assert!(!home.exists());
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(std::fs::read_to_string(dir.path().join("probe"))?, "forked");
    Ok(())
}

#[tokio::test]
async fn drains_invalid_utf8_flood_bounds_and_forgets_tail_then_quits() -> Test {
    let dir = tempfile::tempdir()?;
    let mut runner = start("flood", dir.path()).await?;
    let reply = runner.request(Duration::from_secs(2), command).await?;
    assert!(matches!(reply,RunnerResult::Code(c) if c.output=="printed"));
    let lines = runner.last_output();
    assert_eq!(lines.len(), 200);
    assert!(lines.iter().all(|line| line.chars().count() <= 2000));
    assert!(lines.last().is_some_and(|line| line == "last"));
    runner.forget_output();
    assert_eq!(runner.last_output().len(), 0);
    let home = runner.workspace().to_owned();
    runner.quit().await?;
    assert!(!home.exists());
    Ok(())
}

#[tokio::test]
async fn wrapper_environment_survives_and_cleanup_runs_once_even_on_failed_start() -> Test {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let dir = tempfile::tempdir()?;
    for mode in ["environment", "drop", "stop", "version"] {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let mut config = fake(mode, dir.path());
        config.on_cleanup = Some(Arc::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
        }));
        for attempt in 1..=2 {
            let process = BlenderProcess::start_in(&config, Device::Metal, dir.path()).await;
            match mode {
                "version" => assert!(matches!(process, Err(Error::Runner))),
                "drop" => drop(process?),
                "stop" => {
                    let mut runner = process?;
                    runner.stop().await?;
                    assert_eq!(calls.load(Ordering::SeqCst), attempt);
                }
                _ => process?.quit().await?,
            }
            assert_eq!(calls.load(Ordering::SeqCst), attempt);
        }
    }
    Ok(())
}

#[tokio::test]
async fn queued_termination_survives_the_preparation_handoff() -> Test {
    use brender_protocol::{types::ApiToken, worker::WorkerEndReason};
    use brender_worker::{api::Config, blender_process::RunnerConfig, run_with_signal};
    use rustix::process::{Signal, getpid, kill_process};
    use tokio::signal::unix::{SignalKind, signal};
    let terminate = signal(SignalKind::terminate())?;
    let mut delivered = signal(SignalKind::terminate())?;
    kill_process(getpid(), Signal::TERM)?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), delivered.recv()).await?,
        Some(())
    );
    let config = Config::new(
        "invalid".into(),
        "wrk-aaaaaaaaaaaaaaaaaaaa".parse()?,
        ApiToken::new(String::new()),
    );
    assert_eq!(
        run_with_signal(config, RunnerConfig::default(), terminate).await?,
        WorkerEndReason::Maintenance
    );
    Ok(())
}

#[tokio::test]
async fn optix_process_stages_regular_cache_file_into_workspace() -> Test {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let payload = b"SQLite format 3\0optix-cache-payload\x01\x02\xfe\xff";
    let source = dir.path().join("optix7cache.db");
    std::fs::write(&source, payload)?;

    let mut config = fake("environment", &dir.path().join("probe"));
    config.optix_cache_file = Some(source);

    let process = BlenderProcess::start_in(&config, Device::Optix, dir.path()).await?;
    let staged = process.workspace().join("optix7cache.db");
    let meta = std::fs::symlink_metadata(&staged)?;
    assert!(meta.is_file());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read(&staged)?, payload);
    process.quit().await?;
    assert!(!staged.exists());
    Ok(())
}

#[tokio::test]
async fn non_optix_devices_do_not_stage_optix_cache_file() -> Test {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("optix7cache.db");
    std::fs::write(&source, b"optix-cache-bytes")?;

    for device in [Device::Metal, Device::Cpu] {
        let mut config = fake("environment", &dir.path().join("probe"));
        config.optix_cache_file = Some(source.clone());
        let process = BlenderProcess::start_in(&config, device, dir.path()).await?;
        assert!(!process.workspace().join("optix7cache.db").exists());
        process.quit().await?;
    }
    Ok(())
}

#[tokio::test]
async fn optix_process_ignores_missing_symlink_and_directory_cache_sources() -> Test {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir()?;

    let mut missing = fake("environment", &dir.path().join("probe"));
    missing.optix_cache_file = Some(dir.path().join("missing.db"));
    let process = BlenderProcess::start_in(&missing, Device::Optix, dir.path()).await?;
    assert!(!process.workspace().join("optix7cache.db").exists());
    process.quit().await?;

    let target = dir.path().join("target.db");
    std::fs::write(&target, b"must-never-be-followed")?;
    let link = dir.path().join("symlink.db");
    symlink(&target, &link)?;
    let mut symlinked = fake("environment", &dir.path().join("probe"));
    symlinked.optix_cache_file = Some(link);
    let process = BlenderProcess::start_in(&symlinked, Device::Optix, dir.path()).await?;
    assert!(!process.workspace().join("optix7cache.db").exists());
    process.quit().await?;

    let subdir = dir.path().join("cache-dir");
    std::fs::create_dir(&subdir)?;
    let mut directory = fake("environment", &dir.path().join("probe"));
    directory.optix_cache_file = Some(subdir);
    let process = BlenderProcess::start_in(&directory, Device::Optix, dir.path()).await?;
    assert!(!process.workspace().join("optix7cache.db").exists());
    process.quit().await?;

    if !rustix::process::geteuid().is_root() {
        use std::os::unix::fs::PermissionsExt;
        let unreadable = dir.path().join("unreadable.db");
        std::fs::write(&unreadable, b"unreadable-cache")?;
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))?;
        let mut config = fake("environment", &dir.path().join("probe"));
        config.optix_cache_file = Some(unreadable);
        let process = BlenderProcess::start_in(&config, Device::Optix, dir.path()).await?;
        assert!(!process.workspace().join("optix7cache.db").exists());
        process.quit().await?;
    }
    Ok(())
}
