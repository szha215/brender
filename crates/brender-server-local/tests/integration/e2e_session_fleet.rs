use std::{fs, path::Path, time::Duration};

use super::support::{Bootstrapped, TestResult, TestServer, bootstrap_metal, spawn_host_loop};
use brender_client::{
    BrenderApi, FleetEventStream, Overwrite, PictureDelivery, SettleMode, WaitOutcome,
};
use brender_protocol::{
    client::{
        CommandAnswer, CommandRequest, CommandState, PoolStatus, SessionRequest, SessionState,
        fleet::{ActiveWork, FleetEvent, HostStatus},
    },
    types::{FrameNumber, OperationId, Positive, SessionId},
    wire::{CommandKind, ImageFormat, PreviewSettingsIn, RenderSettingsIn},
};
use futures_util::TryStreamExt;
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_session_inline_overflow_save_and_fleet_sse_telemetry() -> TestResult {
    let server = TestServer::start().await?;
    let env = bootstrap_metal(&server).await?;
    let host_stop = CancellationToken::new();
    let host_task = spawn_host_loop(&server, &env.host_key, host_stop.clone())?;
    let client = server.api_with_key(&env.project_key)?;
    let viewer = server.api_with_key(&env.view_key)?;
    wait_for_pool_ready(&client).await?;
    let mut sse = viewer.fleet_events(None).await?;
    assert_initial_snapshot(&mut sse).await?;
    let started = start_test_session(&server, &client).await?;
    let WaitOutcome::Finished(ready) = client
        .wait_for_session(
            &started.session_id,
            SettleMode::UntilOpen,
            Duration::from_secs(30),
            |_| {},
        )
        .await?
    else {
        return Err("session did not become ready".into());
    };
    assert_eq!(ready.state, SessionState::Ready);
    verify_fleet_and_sse(&viewer, &mut sse, &started.session_id, &env).await?;
    verify_previews_and_save(&client, &started.session_id, server.dir.path()).await?;
    let _ = client
        .stop_and_reconcile(&started.session_id, Duration::from_secs(20))
        .await?;
    let ended = client.session_status(&started.session_id).await?;
    assert_eq!(ended.state, SessionState::Ended);
    host_stop.cancel();
    let _ = host_task.await;
    server.shutdown().await;
    Ok(())
}

async fn assert_initial_snapshot(sse: &mut FleetEventStream) -> TestResult {
    let first = tokio::time::timeout(Duration::from_secs(5), sse.try_next())
        .await??
        .ok_or("missing initial fleet snapshot")?;
    let FleetEvent::Snapshot(initial) = first.event else {
        return Err(format!("expected initial snapshot, got {:?}", first.event).into());
    };
    assert!(!initial.paused);
    assert!(
        initial
            .hosts
            .iter()
            .any(|h| h.pool.as_ref() == "mac-1" && h.status == HostStatus::Online)
    );
    Ok(())
}

async fn start_test_session(
    server: &TestServer,
    client: &BrenderApi,
) -> TestResult<brender_protocol::client::SessionAnswer> {
    let scene_path = server.dir.path().join("scene.blend");
    fs::write(&scene_path, b"BLENDER-initial")?;
    let uploaded = client.upload_scene(&scene_path).await?;
    Ok(client
        .start_session(
            &SessionRequest {
                pool: Some("mac-1".parse()?),
                provider: None,
                region: None,
                gpu: None,
                scene_sha256: uploaded.sha256,
                minutes: Some(Positive::try_from(10)?),
                allow_scripts: false,
                label: Some("live-e2e".parse()?),
            },
            "session-e2e-key-1",
        )
        .await?)
}

async fn verify_fleet_and_sse(
    viewer: &BrenderApi,
    sse: &mut FleetEventStream,
    session_id: &SessionId,
    env: &Bootstrapped,
) -> TestResult {
    let fleet_now = viewer.fleet().await?;
    let active = fleet_now
        .workers
        .iter()
        .find(|w| {
            matches!(
                &w.work,
                Some(ActiveWork::Session { session_id: sid, .. }) if sid == session_id
            )
        })
        .ok_or("expected active session worker in /v1/fleet")?;
    let serialized_fleet = serde_json::to_string(&fleet_now)?;
    assert!(!serialized_fleet.contains(&env.project_key));
    assert!(!serialized_fleet.contains(&env.host_key));
    assert!(!serialized_fleet.contains("signature="));
    assert_eq!(active.pool.as_ref(), "mac-1");
    let mut saw_worker_event = false;
    for _ in 0..16 {
        let Ok(Ok(Some(envelope))) =
            tokio::time::timeout(Duration::from_millis(500), sse.try_next()).await
        else {
            break;
        };
        let encoded = serde_json::to_string(&envelope)?;
        assert!(!encoded.contains(&env.project_key));
        assert!(!encoded.contains("signature="));
        if matches!(
            envelope.event,
            FleetEvent::WorkerUpdated(_) | FleetEvent::HostUpdated(_) | FleetEvent::Snapshot(_)
        ) {
            saw_worker_event = true;
        }
    }
    assert!(saw_worker_event);
    Ok(())
}

async fn verify_previews_and_save(
    client: &BrenderApi,
    session_id: &SessionId,
    root: &Path,
) -> TestResult {
    let inline_done = run_preview_command(client, session_id, 1).await?;
    assert_eq!(inline_done.state, CommandState::Done);
    assert_eq!(inline_done.output, "printed");
    let inline_pic = inline_done.pictures.first().ok_or("missing inline pic")?;
    assert!(inline_pic.data.is_some());
    let overflow_done = run_preview_command(client, session_id, 3).await?;
    assert_eq!(overflow_done.state, CommandState::Done);
    let overflow_pic = overflow_done
        .pictures
        .first()
        .ok_or("missing overflow pic")?;
    assert!(overflow_pic.data.is_none());
    let overflow_path = root.join("overflow.png");
    client
        .download(&overflow_pic.download, &overflow_path, Overwrite::Refuse)
        .await?;
    let overflow_bytes = fs::read(&overflow_path)?;
    assert_eq!(
        overflow_bytes.get(..8),
        Some(b"\x89PNG\r\n\x1a\n".as_slice())
    );
    assert!(!overflow_bytes.windows(6).any(|w| w == b"hidden"));
    let saved_cmd = client
        .save_session(session_id, OperationId::random()?, Positive::try_from(1)?)
        .await?;
    let WaitOutcome::Finished(saved_done) = client
        .wait_for_command_until(
            session_id,
            &saved_cmd,
            Duration::from_secs(20),
            PictureDelivery::Omit,
        )
        .await?
    else {
        return Err("save command did not finish".into());
    };
    assert_eq!(saved_done.state, CommandState::Done);
    let saved_sha = saved_done
        .scene_sha256
        .ok_or("missing saved scene sha256")?;
    let saved_path = root.join("saved.blend");
    client
        .download_scene(&saved_sha, &saved_path, Overwrite::Refuse)
        .await?;
    assert_eq!(fs::read(&saved_path)?, b"BLENDER-saved");
    Ok(())
}

async fn run_preview_command(
    client: &BrenderApi,
    session_id: &SessionId,
    frame: i64,
) -> TestResult<CommandAnswer> {
    let submitted = client
        .submit_command(
            session_id,
            &CommandRequest {
                command_id: OperationId::random()?,
                generation: Positive::try_from(1)?,
                kind: CommandKind::Run,
                code: "print('hi')".into(),
                preview: Some(PreviewSettingsIn {
                    frames: vec![FrameNumber::try_from(frame)?],
                    render: RenderSettingsIn {
                        width: None,
                        height: None,
                        samples: None,
                        camera: None,
                        format: Some(ImageFormat::Png),
                    },
                }),
                timeout_seconds: None,
            },
            Some(brender_protocol::types::WaitSeconds::try_from(20)?),
        )
        .await?;
    let WaitOutcome::Finished(done) = client
        .wait_for_command_until(
            session_id,
            &submitted,
            Duration::from_secs(20),
            PictureDelivery::Inline,
        )
        .await?
    else {
        return Err("preview command timed out".into());
    };
    Ok(done)
}

async fn wait_for_pool_ready(client: &BrenderApi) -> TestResult {
    for _ in 0..100 {
        let pools = client.list_pools().await?;
        if pools
            .pools
            .iter()
            .any(|p| p.pool.as_ref() == "mac-1" && p.status == PoolStatus::Ready)
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("mac-1 pool did not become ready".into())
}
