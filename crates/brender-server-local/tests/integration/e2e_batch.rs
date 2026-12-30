use std::{fs, path::Path, time::Duration};

use super::support::{TestResult, TestServer, bootstrap_metal, spawn_host_loop};
use brender_client::{BrenderApi, Overwrite, WaitOutcome};
use brender_protocol::{
    client::{JobAnswer, JobRequest, JobState, PoolStatus, SceneState},
    types::{Dimension, FrameNumber, Samples},
    wire::{ImageFormat, RenderSettingsIn},
};
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_native_batch_render_lifecycle_verifies_repacked_pngs_and_manifest() -> TestResult {
    let server = TestServer::start().await?;
    let env = bootstrap_metal(&server).await?;
    let host_stop = CancellationToken::new();
    let host_task = spawn_host_loop(&server, &env.host_key, host_stop.clone())?;
    let client = server.api_with_key(&env.project_key)?;
    wait_for_pool_ready(&client).await?;
    let scene_path = server.dir.path().join("scene.blend");
    fs::write(&scene_path, b"BLENDER-initial")?;
    let uploaded = client.upload_scene(&scene_path).await?;
    assert_eq!(uploaded.state, SceneState::Ready);
    let request = batch_job_request(uploaded.sha256)?;
    let submitted = client.submit_job(&request, "batch-e2e-key-1").await?;
    let replay = client.submit_job(&request, "batch-e2e-key-1").await?;
    assert_eq!(submitted.job_id, replay.job_id);
    let WaitOutcome::Finished(finished) = client
        .wait_for_job(&submitted.job_id, Duration::from_secs(30))
        .await?
    else {
        return Err("batch job timed out".into());
    };
    verify_finished_job(&client, &finished, &server.dir.path().join("frames-out")).await?;
    host_stop.cancel();
    let _ = host_task.await;
    server.shutdown().await;
    Ok(())
}

fn batch_job_request(scene_sha256: brender_protocol::types::Sha256) -> TestResult<JobRequest> {
    Ok(JobRequest {
        pool: Some("mac-1".parse()?),
        provider: None,
        region: None,
        gpu: None,
        scene_sha256,
        frames: vec![
            FrameNumber::try_from(1)?,
            FrameNumber::try_from(2)?,
            FrameNumber::try_from(3)?,
        ],
        render: RenderSettingsIn {
            width: Some(Dimension::try_from(16)?),
            height: Some(Dimension::try_from(16)?),
            samples: Some(Samples::try_from(4)?),
            camera: None,
            format: Some(ImageFormat::Png),
        },
        allow_scripts: false,
        frame_timeout_seconds: None,
        label: Some("e2e-batch".parse()?),
    })
}

async fn verify_finished_job(
    client: &BrenderApi,
    finished: &JobAnswer,
    out_dir: &Path,
) -> TestResult {
    assert_eq!(finished.state, JobState::Succeeded);
    assert_eq!(i64::from(finished.frames.done), 3);
    assert_eq!(i64::from(finished.frames.failed), 0);
    assert_eq!(i64::from(finished.cost.settled_nano_usd), 0);
    let status = client.job_status(&finished.job_id).await?;
    let times = status
        .frame_times
        .ok_or("expected frame_times from X-Brender-Frame-Parts")?;
    assert_eq!(times.middle.prepare_ms.map(i64::from), Some(2));
    assert_eq!(times.middle.sampling_ms.map(i64::from), Some(3));
    let (dl_job, files) = client
        .download_job_frames_with_status(&finished.job_id, out_dir, Overwrite::Refuse)
        .await?;
    assert_eq!(dl_job.state, JobState::Succeeded);
    assert_eq!(files.len(), 3);
    for path in &files {
        let bytes = fs::read(path)?;
        assert_eq!(bytes.get(..8), Some(b"\x89PNG\r\n\x1a\n".as_slice()));
        assert_eq!(
            bytes.get(16..24),
            Some([0, 0, 0, 16, 0, 0, 0, 16].as_slice())
        );
        assert!(!bytes.windows(6).any(|w| w == b"hidden"));
    }
    assert!(
        out_dir
            .join(format!("manifest-{}.json", finished.job_id))
            .is_file()
    );
    Ok(())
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
