use std::{collections::BTreeMap, sync::Arc, time::Duration};

use aws_lc_rs::rsa::KeyPair;
use axum::http::StatusCode;
use brender_cloud::{
    billing::BigQueryBilling,
    firestore::FirestoreState,
    gcs::{GcsBlobs, GcsEndpoints},
    google_auth::GoogleAuth,
    oidc::GoogleOidcVerifier,
    ports::{ComputeLookup, Machine, MachineFields, MachineState},
};
use brender_core::{
    models::{
        ApiKey, BillLine, BillPart, Correction, Cost, EndEvidence, EndReason, Ended, FrameNumber,
        JobSpec, KeyRole, LedgerEntry, Milliseconds, MoneyState, Outcome, Phases, PinnedImage,
        Project, ProviderTimes, RenderSettings, Scene, SceneState, Scope, SecretString,
        StoredObject, UnitPrices, UtcTime, Work, WorkerReport, WorkerState,
    },
    tokens::{TokenKind, hash_secret, token_text},
    transitions::{
        jobs::chunks_of,
        workers::{End, Launch, LaunchResult, Registration},
    },
};
use brender_protocol::types::WorkerId;
use brender_server_local::{
    BlobStore, CloudParts, ComputeKey, ComputeRegistry, ServerError, Services, StateStore,
    actual::compute_actual_report, build_router, driver,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::cloud_server::{
    CloudMockState, CommitFault, MockCompute, cloud_env_settings, mock_cloud_router,
    rsa_jwks_and_key, serve, sign_oidc_jwt, test_http_client,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct CloudHarness {
    services: Services,
    app_url: String,
    mock_state: CloudMockState,
    l4_compute: Arc<MockCompute>,
    g5_compute: Arc<MockCompute>,
    rsa: KeyPair,
    proj_tok: String,
}

async fn setup_cloud_harness() -> TestResult<CloudHarness> {
    setup_cloud_harness_with_retry(None).await
}

async fn setup_cloud_harness_with_retry(
    retry: Option<(Duration, Duration, Duration)>,
) -> TestResult<CloudHarness> {
    let (rsa, jwks) = rsa_jwks_and_key()?;
    let mock_state = CloudMockState::default();
    *mock_state.jwks_doc.lock().await = jwks;
    let mock_base = serve(mock_cloud_router(mock_state.clone())).await?;
    let settings = cloud_env_settings("abcdefgh2345", &"a".repeat(64))?;
    let auth = GoogleAuth::metadata_with_endpoints(&mock_base, &mock_base)?;
    let mut fs = FirestoreState::with_api_base(
        Arc::clone(&settings),
        auth.clone(),
        &format!("{mock_base}/v1"),
    )?;
    if let Some((patience, initial, max_pause)) = retry {
        fs = fs.with_retry_timing(patience, initial, max_pause);
    }
    let gcs = GcsBlobs::with_endpoints(
        &settings,
        auth.clone(),
        &GcsEndpoints {
            api_base: format!("{mock_base}/storage/v1"),
            upload_base: format!("{mock_base}/upload/storage/v1"),
            sign_origin: mock_base.clone(),
        },
    )?;
    let bq = BigQueryBilling::with_api_base(&settings, auth, &format!("{mock_base}/bigquery/v2"))?;
    let oidc = GoogleOidcVerifier::with_certs_url(&format!("{mock_base}/certs"))?;
    let l4_compute = Arc::new(MockCompute::default());
    let g5_compute = Arc::new(MockCompute::default());
    let mut compute = ComputeRegistry::default();
    compute.insert(
        ComputeKey::CloudRun("us-central1".into()),
        Arc::clone(&l4_compute) as _,
    );
    compute.insert(
        ComputeKey::Ec2("us-east-1".into()),
        Arc::clone(&g5_compute) as _,
    );
    let state = StateStore::Firestore(Arc::new(fs));
    state.ensure_deployment_async(UtcTime::now()).await?;
    let services = Services::from_parts(CloudParts {
        settings,
        state,
        blobs: BlobStore::Gcs(Arc::new(gcs)),
        compute,
        billing: Some(Arc::new(bq)),
        identity: Some(Arc::new(oidc)),
        run_local_ticker: false,
    });
    let proj_tok = seed_base_project_and_images(&services).await?;
    let app_url = serve(build_router(services.clone())).await?;
    Ok(CloudHarness {
        services,
        app_url,
        mock_state,
        l4_compute,
        g5_compute,
        rsa,
        proj_tok,
    })
}

async fn seed_base_project_and_images(services: &Services) -> TestResult<String> {
    let now = services.now();
    let img = sample_image();
    let proj_sec = "b".repeat(64);
    let proj_hash = hash_secret(&proj_sec);
    let img_c = img.clone();
    services
        .blocking(move |svc| {
            for pool in ["l4", "g5"] {
                let _ = svc.state.hold_image_slot(pool, "d", img_c.clone(), now)?;
                let _ = svc.state.image_is_in_slot(pool, "d", &img_c, now)?;
                let _ = svc.state.make_image_default(pool, "d", 1)?;
            }
            let _ = svc.state.create_project(Project {
                project_id: "proj-a".into(),
                name: "Project A".into(),
                created_at: now,
                pool_order: Vec::new(),
            })?;
            let _ = svc.state.create_key(ApiKey::new(
                "projkey23456".into(),
                KeyRole::Project {
                    project_id: "proj-a".into(),
                    scopes: vec![Scope::Render, Scope::Session],
                },
                proj_hash,
                now,
            ))?;
            Ok(())
        })
        .await?;
    Ok(token_text(
        TokenKind::ApiKey,
        "projkey23456",
        &brender_core::models::SecretString::new(proj_sec),
    )
    .expose()
    .clone())
}

fn sample_image() -> PinnedImage {
    PinnedImage {
        slot: 1,
        digest: format!("sha256:{}", "a".repeat(64)),
        worker_protocol: 4,
        blender_version: "5.3.1".into(),
    }
}

fn build_seed_spec(
    job_id: &str,
    pool_id: &str,
    sha: String,
    created_at: UtcTime,
) -> TestResult<JobSpec> {
    Ok(JobSpec {
        job_id: job_id.to_owned(),
        project_id: "proj-a".into(),
        key_id: "projkey23456".into(),
        label: None,
        request_hash: format!("{:064x}", job_id.len()),
        scene_sha256: sha,
        frames: vec![FrameNumber::try_from(1)?],
        chunk_frames: 10,
        render: RenderSettings::default(),
        allow_scripts: false,
        frame_timeout_seconds: 600,
        pool_id: pool_id.to_owned(),
        pool_reason: String::new(),
        image: sample_image(),
        api_url: "https://api.example.test".into(),
        test: false,
        retry_of: None,
        created_at,
    })
}

async fn seed_job_and_worker(
    services: &Services,
    job_id: &str,
    worker_id: &str,
    pool_id: &str,
    launched_at: UtcTime,
) -> TestResult {
    let sha = "c".repeat(64);
    let spec = build_seed_spec(job_id, pool_id, sha.clone(), launched_at)?;
    let job_owned = job_id.to_owned();
    let wid_owned = worker_id.to_owned();
    services
        .blocking(move |svc| {
            seed_ready_scene(&svc, &sha, launched_at)?;
            let _ = svc.state.create_job(spec.clone(), false)?;
            let chunks = chunks_of(&spec)?;
            let _ = svc.state.add_chunks(&job_owned, &chunks)?;
            let _ = svc.state.queue_job(&job_owned)?;
            let _ = svc.state.begin_tick("seed-tick", launched_at)?;
            let reserved = svc.state.reserve_worker(
                Launch {
                    tick_id: "seed-tick",
                    worker_id: &wid_owned,
                    start_token_hash: SecretString::new(hash_secret("start-sec")),
                    minimum_seconds: 300,
                    work: Work::Job(job_owned),
                },
                &BTreeMap::new(),
                launched_at,
            )?;
            assert!(matches!(reserved, Outcome::Done { .. }));
            let ended_turn = svc.state.end_tick("seed-tick", 0, false, launched_at)?;
            assert!(matches!(ended_turn, Outcome::Done { .. }));
            Ok(())
        })
        .await?;
    Ok(())
}

fn seed_ready_scene(svc: &Services, sha: &str, at: UtcTime) -> Result<(), ServerError> {
    let key = format!("scenes/proj-a/{sha}/s.blend");
    let scene = Scene {
        project_id: "proj-a".into(),
        sha256: sha.to_owned(),
        size: 128,
        md5: "d".repeat(32),
        state: SceneState::Uploading,
        upload_key: key.clone(),
        object: None,
        created_at: at,
        open_uses: 0,
        cleanup_at: None,
    };
    let _ = svc.state.start_scene_upload(scene, at)?;
    let _ = svc.state.confirm_scene(
        "proj-a",
        sha,
        StoredObject {
            key,
            size: 128,
            md5: "d".repeat(32),
            generation: "1".into(),
        },
        at,
    )?;
    Ok(())
}

async fn settle_unconfirmed_worker(
    services: &Services,
    wid: &'static str,
    exec_id: &'static str,
    t0: UtcTime,
    now: UtcTime,
    register: bool,
) -> TestResult {
    services
        .blocking(move |svc| {
            let launched =
                svc.state
                    .record_launch(wid, LaunchResult::Accepted(exec_id.into()), t0)?;
            assert!(matches!(launched, Outcome::Done { .. }));
            if register {
                let reg = svc.state.register_worker(
                    wid,
                    Registration {
                        start_token_hash: &hash_secret("start-sec"),
                        worker_token_hash: SecretString::new(hash_secret("wrk-sec")),
                        uptime_ms: Milliseconds::default(),
                    },
                    t0,
                )?;
                assert!(matches!(reg, Outcome::Done { .. }));
            }
            let ended = svc.state.end_worker(
                wid,
                &End {
                    reason: if register {
                        EndReason::NoWork
                    } else {
                        EndReason::StartTimeout
                    },
                    report: WorkerReport::default(),
                    machine_ended: false,
                },
                now,
            )?;
            assert!(matches!(ended, Outcome::Done { .. }));
            let settled = svc.state.settle_worker(
                wid,
                &EndEvidence::CouldNotLook {
                    reason: "outage".into(),
                    saw_a_machine: true,
                },
                now,
            )?;
            assert!(matches!(settled, Outcome::Done { .. }));
            Ok(())
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn cloud_tick_reconciles_to_confirm_settled_worker_via_correct() -> TestResult {
    let harness = setup_cloud_harness().await?;
    let now = UtcTime::now();
    let t0 = UtcTime::from_second(now.as_second() - 10_000)?;
    let wid = "wrk-aaaaaaaaaaaaaaaaaaaa";
    seed_job_and_worker(&harness.services, "job-confirm", wid, "l4", t0).await?;
    settle_unconfirmed_worker(&harness.services, wid, "exec-confirm-1", t0, now, true).await?;
    let ended_machine = Machine::new(MachineFields {
        execution_id: "exec-confirm-1".into(),
        worker_id: Some(WorkerId::try_from(wid)?),
        pool_id: "l4".into(),
        state: MachineState::Ended,
        created_at: t0,
        started_at: Some(t0),
        ended_at: Some(UtcTime::from_second(t0.as_second() + 45)?),
        provider_times: ProviderTimes::new(),
    })?;
    harness
        .l4_compute
        .find_map
        .lock()
        .await
        .insert(wid.into(), ComputeLookup::Found(ended_machine));

    let client = test_http_client()?;
    let jwt = sign_oidc_jwt(
        &harness.rsa,
        "tick@example.test",
        "https://api.example.test",
    )?;
    let resp = client
        .post(format!("{}/internal/tick", harness.app_url))
        .bearer_auth(&jwt)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);

    let (to_confirm, corrs) = harness
        .services
        .blocking(move |svc| {
            let pools = svc.state.read_pools()?;
            let l4 = pools
                .into_iter()
                .find(|p| p.pool_id == "l4")
                .ok_or_else(|| ServerError::Config("missing l4".into()))?;
            let (_, corrs) = svc.state.read_costs("job-confirm")?;
            Ok((l4.to_confirm, corrs))
        })
        .await?;
    assert!(to_confirm.is_empty(), "to_confirm should be reconciled");
    assert_eq!(corrs.len(), 1);
    Ok(())
}

#[tokio::test]
async fn cloud_tick_adopts_lost_launch_ended_and_rejects_mismatched_ended_execution() -> TestResult
{
    let harness = setup_cloud_harness().await?;
    let now = UtcTime::now();
    let old = UtcTime::from_second(now.as_second() - 300)?;
    let wid_adopt = "wrk-bbbbbbbbbbbbbbbbbbbb";
    seed_job_and_worker(&harness.services, "job-adopt", wid_adopt, "l4", old).await?;
    let adopted_machine = Machine::new(MachineFields {
        execution_id: "exec-adopted-ended".into(),
        worker_id: Some(WorkerId::try_from(wid_adopt)?),
        pool_id: "l4".into(),
        state: MachineState::Ended,
        created_at: old,
        started_at: Some(old),
        ended_at: Some(UtcTime::from_second(old.as_second() + 30)?),
        provider_times: ProviderTimes::new(),
    })?;
    harness
        .l4_compute
        .find_map
        .lock()
        .await
        .insert(wid_adopt.into(), ComputeLookup::Found(adopted_machine));

    harness
        .services
        .blocking(|svc| driver::run_tick(&svc, false))
        .await?;
    let adopted = harness
        .services
        .blocking(move |svc| svc.state.read_worker(wid_adopt))
        .await?
        .ok_or("missing adopted worker")?;
    assert_eq!(adopted.execution_id.as_deref(), Some("exec-adopted-ended"));
    assert_ne!(adopted.state, WorkerState::Launching);

    assert_mismatched_ended_rejected(&harness, now).await
}

async fn assert_mismatched_ended_rejected(harness: &CloudHarness, now: UtcTime) -> TestResult {
    let t_open = UtcTime::from_second(now.as_second() - 1_000)?;
    let t_settled = UtcTime::from_second(now.as_second() - 10_000)?;
    let wid_open = "wrk-cccccccccccccccccccc";
    let wid_settled = "wrk-dddddddddddddddddddd";
    seed_mismatched_g5_workers(harness, wid_open, wid_settled, t_open, t_settled, now).await?;
    harness
        .services
        .blocking(|svc| driver::run_tick(&svc, false))
        .await?;
    let (open_state, to_confirm, corrs) = harness
        .services
        .blocking(move |svc| {
            let w = svc
                .state
                .read_worker(wid_open)?
                .ok_or_else(|| ServerError::Config("missing open".into()))?;
            let pools = svc.state.read_pools()?;
            let g5 = pools
                .into_iter()
                .find(|p| p.pool_id == "g5")
                .ok_or_else(|| ServerError::Config("missing g5".into()))?;
            let (_, corrs) = svc.state.read_costs("job-mis-set")?;
            Ok((w.state, g5.to_confirm, corrs))
        })
        .await?;
    assert_eq!(open_state, WorkerState::Ended);
    assert!(to_confirm.contains(&wid_settled.to_owned()));
    assert_eq!(corrs.len(), 0);
    Ok(())
}

fn ended_machine(
    exec_id: &str,
    wid: &str,
    pool_id: &str,
    started: UtcTime,
    ended: UtcTime,
) -> TestResult<Machine> {
    Ok(Machine::new(MachineFields {
        execution_id: exec_id.to_owned(),
        worker_id: Some(WorkerId::try_from(wid)?),
        pool_id: pool_id.to_owned(),
        state: MachineState::Ended,
        created_at: started,
        started_at: Some(started),
        ended_at: Some(ended),
        provider_times: ProviderTimes::new(),
    })?)
}

async fn seed_mismatched_g5_workers(
    harness: &CloudHarness,
    wid_open: &'static str,
    wid_settled: &'static str,
    t_open: UtcTime,
    t_settled: UtcTime,
    now: UtcTime,
) -> TestResult {
    seed_job_and_worker(&harness.services, "job-mis-open", wid_open, "g5", t_open).await?;
    seed_job_and_worker(
        &harness.services,
        "job-mis-set",
        wid_settled,
        "g5",
        t_settled,
    )
    .await?;
    harness
        .services
        .blocking(move |svc| {
            let launched = svc.state.record_launch(
                wid_open,
                LaunchResult::Accepted("i-real-open".into()),
                t_open,
            )?;
            assert!(matches!(launched, Outcome::Done { .. }));
            let ended = svc.state.end_worker(
                wid_open,
                &End {
                    reason: EndReason::StartTimeout,
                    report: WorkerReport::default(),
                    machine_ended: false,
                },
                now,
            )?;
            assert!(matches!(ended, Outcome::Done { .. }));
            Ok(())
        })
        .await?;
    settle_unconfirmed_worker(
        &harness.services,
        wid_settled,
        "i-real-settled",
        t_settled,
        now,
        false,
    )
    .await?;
    let mut find = harness.g5_compute.find_map.lock().await;
    find.insert(
        wid_open.into(),
        ComputeLookup::Found(ended_machine("i-wrong-open", wid_open, "g5", t_open, now)?),
    );
    find.insert(
        wid_settled.into(),
        ComputeLookup::Found(ended_machine(
            "i-wrong-settled",
            wid_settled,
            "g5",
            t_settled,
            now,
        )?),
    );
    Ok(())
}

#[tokio::test]
async fn cloud_tick_stops_open_worker_when_owner_job_already_finalized() -> TestResult {
    let harness = setup_cloud_harness().await?;
    let now = UtcTime::now();
    let wid = "wrk-eeeeeeeeeeeeeeeeeeee";
    seed_job_and_worker(&harness.services, "job-ended-own", wid, "l4", now).await?;
    harness
        .services
        .blocking(move |svc| {
            let _ = svc.state.record_launch(wid, LaunchResult::Unclear, now)?;
            let _ = svc.state.cancel_job("job-ended-own")?;
            let _ = svc.state.finish_job(
                "job-ended-own",
                StoredObject {
                    key: "jobs/job-ended-own/manifest.json".into(),
                    size: 2,
                    md5: "d".repeat(32),
                    generation: "1".into(),
                },
                now,
            )?;
            Ok(())
        })
        .await?;
    let active_machine = Machine::new(MachineFields {
        execution_id: "exec-stray-late".into(),
        worker_id: Some(WorkerId::try_from(wid)?),
        pool_id: "l4".into(),
        state: MachineState::Running,
        created_at: now,
        started_at: Some(now),
        ended_at: None,
        provider_times: ProviderTimes::new(),
    })?;
    harness.l4_compute.active.lock().await.push(active_machine);

    let client = test_http_client()?;
    let jwt = sign_oidc_jwt(
        &harness.rsa,
        "tick@example.test",
        "https://api.example.test",
    )?;
    let resp = client
        .post(format!("{}/internal/tick", harness.app_url))
        .bearer_auth(&jwt)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let worker = harness
        .services
        .blocking(move |svc| svc.state.read_worker(wid))
        .await?
        .ok_or("missing worker")?;
    assert_eq!(worker.state, WorkerState::Ended);
    assert!(
        harness
            .l4_compute
            .canceled
            .lock()
            .await
            .contains(&"exec-stray-late".to_owned())
    );
    Ok(())
}

#[test]
fn gcs_chunk_commit_works_on_single_blocking_thread_and_cleans_orphan_on_refusal() -> TestResult {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?;
    rt.block_on(async {
        let harness = setup_cloud_harness().await?;
        let client = test_http_client()?;
        let data = b"orphan-and-single-thread-chunk-scene".to_vec();
        let sha = hex_sha256(&data);
        let put = client
            .put(format!("{}/v1/scenes/chunks/{sha}", harness.app_url))
            .bearer_auth(&harness.proj_tok)
            .body(data.clone())
            .send()
            .await?;
        assert_eq!(put.status(), StatusCode::NO_CONTENT);

        let sha_c = sha.clone();
        let now = harness.services.now();
        harness
            .services
            .blocking(move |svc| {
                let conflicting = Scene {
                    project_id: "proj-a".into(),
                    sha256: sha_c.clone(),
                    size: 999,
                    md5: "f".repeat(32),
                    state: SceneState::Uploading,
                    upload_key: format!("scenes/proj-a/{sha_c}/conflict.blend"),
                    object: None,
                    created_at: now,
                    open_uses: 0,
                    cleanup_at: None,
                };
                let _ = svc.state.start_scene_upload(conflicting, now)?;
                Ok(())
            })
            .await?;

        let commit = client
            .post(format!("{}/v1/scenes/chunks/commit", harness.app_url))
            .bearer_auth(&harness.proj_tok)
            .json(&json!({"sha256": sha, "size": data.len(), "chunks": [sha]}))
            .send()
            .await?;
        assert_eq!(commit.status(), StatusCode::CONFLICT);
        let remaining_scene_objs: Vec<String> = harness
            .mock_state
            .gcs_objects
            .lock()
            .await
            .keys()
            .filter(|k| k.starts_with("scenes/"))
            .cloned()
            .collect();
        assert!(
            remaining_scene_objs.is_empty(),
            "orphan GCS scene blobs were not deleted: {remaining_scene_objs:?}"
        );
        Ok(())
    })
}

fn hex_sha256(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[test]
fn actual_report_rejects_orphan_correction_and_unparseable_stored_decimals() -> TestResult {
    let settings = cloud_env_settings("abcdefgh2345", &"a".repeat(64))?;
    let now = UtcTime::from_second(1_767_200_000)?;
    let orphan_corr = Correction {
        worker_id: "wrk-zzzzzzzzzzzzzzzzzzzz".into(),
        number: 1,
        project_id: "proj-a".into(),
        work: Work::Job("job-old".into()),
        day: "2026-12-30".into(),
        month: "2026-12".into(),
        made_at: now,
        change: Cost {
            gpu_nano_usd: 100,
            cpu_nano_usd: 0,
            memory_nano_usd: 0,
        },
        started_at: Some(UtcTime::from_second(now.as_second() - 60)?),
        ended_at: Some(now),
        provider_times: ProviderTimes::new(),
    };
    let orphan_res = compute_actual_report(
        &[],
        &[orphan_corr],
        &[],
        "2026-12-30",
        "2026-12-30",
        &settings,
        now,
    );
    assert!(matches!(
        orphan_res,
        Err(ServerError::StoreUnavailable(msg)) if msg.contains("corrections without a ledger entry")
    ));

    let bad_bill = BillLine {
        day: "2026-12-30".into(),
        pool_id: Some("l4".into()),
        part: BillPart::Gpu,
        item: "Cloud Run: GPU".into(),
        project_wide: false,
        currency: "USD".into(),
        per_usd: Some("1".into()),
        list_amount: "not-a-decimal".into(),
        cost_amount: "1.00".into(),
        credit_amount: "0".into(),
        rows: 1,
        read_at: Some(now),
    };
    let bad_res = compute_actual_report(
        &[],
        &[],
        &[bad_bill],
        "2026-12-30",
        "2026-12-30",
        &settings,
        now,
    );
    assert!(matches!(
        bad_res,
        Err(ServerError::StoreUnavailable(msg)) if msg.contains("invalid stored bill")
    ));
    Ok(())
}

fn sample_settled_entry(t0: UtcTime, t1: UtcTime) -> TestResult<LedgerEntry> {
    Ok(LedgerEntry {
        worker_id: "wrk-ffffffffffffffffffff".into(),
        project_id: "proj-a".into(),
        work: Work::Job("job-phase".into()),
        label: None,
        key_id: "projkey23456".into(),
        pool_id: "l4".into(),
        gpu: "nvidia-l4".into(),
        cpu: 4,
        memory_gib: 16,
        region: "us-central1".into(),
        image_digest: sample_image().digest,
        execution_id: Some("exec-phase".into()),
        launched_at: t0,
        process_started_at: Some(t0),
        day: "2026-12-30".into(),
        month: "2026-12".into(),
        started_at: Some(t0),
        ended_at: Some(t1),
        provider_times: ProviderTimes::new(),
        phases: Phases {
            starting_ms: Milliseconds::try_from(20_000)?,
            loading_ms: Milliseconds::try_from(10_000)?,
            rendering_ms: Milliseconds::try_from(50_000)?,
            uploading_ms: Milliseconds::try_from(10_000)?,
            idle_ms: Milliseconds::try_from(10_000)?,
        },
        frames_done: 5,
        frames_lost: 0,
        end_reason: Some(EndReason::NoWork),
        money: MoneyState::Settled,
        reserved: Cost::default(),
        price_version: 1,
        prices: UnitPrices {
            gpu_nano_usd_per_second: brender_core::models::NanoUsd::default(),
            cpu_nano_usd_per_second: brender_core::models::NanoUsd::default(),
            memory_nano_usd_per_second: brender_core::models::NanoUsd::default(),
            minimum_billed_ms: 1000,
            billed_step_ms: 1000,
        },
        cost: Some(Cost {
            gpu_nano_usd: 1_000_000_000,
            cpu_nano_usd: 0,
            memory_nano_usd: 0,
        }),
        settled_at: Some(t1),
    })
}

#[tokio::test]
async fn spend_report_computes_paid_worker_phase_shares() -> TestResult {
    let harness = setup_cloud_harness().await?;
    let t0 = UtcTime::from_second(1_767_100_000)?;
    let t1 = UtcTime::from_second(1_767_100_100)?;
    let entry = sample_settled_entry(t0, t1)?;
    let doc = brender_cloud::firestore::codec::FsDocument {
        name: format!(
            "{}/demo-gcp/databases/demo-state/documents/records/LedgerEntry:wrk-ffffffffffffffffffff",
            "projects"
        ),
        fields: brender_cloud::firestore::codec::encode_row(
            &brender_cloud::firestore::records::row_of(&entry.into())?,
        )?,
    };
    harness
        .mock_state
        .fs_docs
        .lock()
        .await
        .insert(doc.name.clone(), doc);
    let client = test_http_client()?;
    let report: Value = client
        .get(format!(
            "{}/v1/spend?first_day=2026-12-30&last_day=2026-12-30&group_by=pool",
            harness.app_url
        ))
        .bearer_auth(&harness.proj_tok)
        .send()
        .await?
        .json()
        .await?;
    let total = report.get("total").ok_or("missing total")?;
    assert_eq!(
        total.get("starting_nano_usd").and_then(Value::as_i64),
        Some(200_000_000)
    );
    assert_eq!(
        total.get("rendering_nano_usd").and_then(Value::as_i64),
        Some(500_000_000)
    );
    Ok(())
}

async fn insert_fs_record(
    harness: &CloudHarness,
    id: &str,
    rec: brender_core::models::Record,
) -> TestResult {
    let name = format!(
        "{}/demo-gcp/databases/demo-state/documents/records/{id}",
        "projects"
    );
    let fields = brender_cloud::firestore::codec::encode_row(
        &brender_cloud::firestore::records::row_of(&rec)?,
    )?;
    harness.mock_state.fs_docs.lock().await.insert(
        name.clone(),
        brender_cloud::firestore::codec::FsDocument { name, fields },
    );
    Ok(())
}

#[tokio::test]
async fn actual_report_loads_entry_outside_launch_window_for_correction() -> TestResult {
    let harness = setup_cloud_harness().await?;
    let old_launch: UtcTime = "2026-12-01T18:00:00Z".parse()?;
    let corr_start: UtcTime = "2026-12-30T18:00:00Z".parse()?;
    let corr_end: UtcTime = "2026-12-30T18:01:00Z".parse()?;
    let mut entry = sample_settled_entry(old_launch, "2026-12-01T18:01:00Z".parse()?)?;
    entry.worker_id = "wrk-oooooooooooooooooooo".into();
    entry.day = "2026-12-01".into();
    entry.started_at = None;
    entry.ended_at = None;
    entry.cost = Some(Cost::default());
    entry.prices.gpu_nano_usd_per_second = brender_core::models::NanoUsd::try_from(1_000_000)?;
    entry.prices.cpu_nano_usd_per_second = brender_core::models::NanoUsd::try_from(100_000)?;
    let corr = Correction {
        worker_id: "wrk-oooooooooooooooooooo".into(),
        number: 1,
        project_id: "proj-a".into(),
        work: Work::Job("job-phase".into()),
        day: "2026-12-30".into(),
        month: "2026-12".into(),
        made_at: corr_end,
        change: Cost {
            gpu_nano_usd: 250_000_000,
            cpu_nano_usd: 0,
            memory_nano_usd: 0,
        },
        started_at: Some(corr_start),
        ended_at: Some(corr_end),
        provider_times: ProviderTimes::new(),
    };
    insert_fs_record(
        &harness,
        "LedgerEntry:wrk-oooooooooooooooooooo",
        entry.into(),
    )
    .await?;
    insert_fs_record(
        &harness,
        "Correction:wrk-oooooooooooooooooooo:1",
        corr.into(),
    )
    .await?;
    let report = harness
        .services
        .blocking(|svc| {
            brender_server_local::actual::build_actual_report(&svc, "2026-12-30", "2026-12-30")
        })
        .await?;
    let gpu_row = report
        .rows
        .iter()
        .find(|r| r.pool.as_deref() == Some("l4") && r.part == BillPart::Gpu)
        .ok_or("missing l4 gpu row from out-of-window entry")?;
    assert_eq!(gpu_row.ledger_nano_usd, Some(250_000_000));
    Ok(())
}

#[tokio::test]
async fn gcs_chunk_commit_preserves_object_on_concurrent_confirm_retry_and_ambiguous_store_error()
-> TestResult {
    let harness = setup_cloud_harness_with_retry(Some((
        Duration::from_millis(120),
        Duration::from_millis(10),
        Duration::from_millis(20),
    )))
    .await?;
    let client = test_http_client()?;

    let data_retry = b"concurrent-confirm-same-key-scene-bytes".to_vec();
    let sha_retry = hex_sha256(&data_retry);
    let put_a = client
        .put(format!("{}/v1/scenes/chunks/{sha_retry}", harness.app_url))
        .bearer_auth(&harness.proj_tok)
        .body(data_retry.clone())
        .send()
        .await?;
    assert_eq!(put_a.status(), StatusCode::NO_CONTENT);
    *harness.mock_state.commit_fault.lock().await = Some(CommitFault::ConfirmSceneAndFailOnce {
        doc_suffix: format!("Scene:proj-a:{sha_retry}"),
    });
    let commit_a = client
        .post(format!("{}/v1/scenes/chunks/commit", harness.app_url))
        .bearer_auth(&harness.proj_tok)
        .json(&json!({"sha256": sha_retry, "size": data_retry.len(), "chunks": [sha_retry]}))
        .send()
        .await?;
    assert_eq!(commit_a.status(), StatusCode::OK);
    let body_a: Value = commit_a.json().await?;
    assert_eq!(body_a.get("state").and_then(Value::as_str), Some("ready"));
    let sha_lookup = sha_retry.clone();
    let stored_scene = harness
        .services
        .blocking(move |svc| svc.state.read_scene("proj-a", &sha_lookup))
        .await?
        .ok_or("missing committed scene")?;
    let stored_obj = stored_scene.object.ok_or("missing committed object")?;
    let gcs_retry = harness
        .mock_state
        .gcs_objects
        .lock()
        .await
        .get(&stored_obj.key)
        .map(|(bytes, _)| bytes.clone());
    assert_eq!(gcs_retry, Some(data_retry));

    assert_ambiguous_commit_preserves_gcs_object(&harness, &client).await
}

async fn assert_ambiguous_commit_preserves_gcs_object(
    harness: &CloudHarness,
    client: &reqwest::Client,
) -> TestResult {
    let data = b"ambiguous-store-unavailable-scene-bytes".to_vec();
    let sha = hex_sha256(&data);
    let put = client
        .put(format!("{}/v1/scenes/chunks/{sha}", harness.app_url))
        .bearer_auth(&harness.proj_tok)
        .body(data.clone())
        .send()
        .await?;
    assert_eq!(put.status(), StatusCode::NO_CONTENT);
    *harness.mock_state.commit_fault.lock().await = Some(CommitFault::AlwaysFailSceneCommit {
        doc_suffix: format!("Scene:proj-a:{sha}"),
    });
    let commit = client
        .post(format!("{}/v1/scenes/chunks/commit", harness.app_url))
        .bearer_auth(&harness.proj_tok)
        .json(&json!({"sha256": sha, "size": data.len(), "chunks": [sha]}))
        .send()
        .await?;
    assert_eq!(commit.status(), StatusCode::SERVICE_UNAVAILABLE);
    let prefix = format!("scenes/proj-a/{sha}/");
    let preserved: Vec<Vec<u8>> = harness
        .mock_state
        .gcs_objects
        .lock()
        .await
        .iter()
        .filter(|(k, _)| k.starts_with(&prefix))
        .map(|(_, (bytes, _))| bytes.clone())
        .collect();
    assert_eq!(preserved, vec![data]);
    Ok(())
}

fn running_machine(exec_id: &str, wid: &str, pool_id: &str, at: UtcTime) -> TestResult<Machine> {
    Ok(Machine::new(MachineFields {
        execution_id: exec_id.to_owned(),
        worker_id: Some(WorkerId::try_from(wid)?),
        pool_id: pool_id.to_owned(),
        state: MachineState::Running,
        created_at: at,
        started_at: Some(at),
        ended_at: None,
        provider_times: ProviderTimes::new(),
    })?)
}

async fn settle_confirmed_worker(
    services: &Services,
    wid: &'static str,
    exec_id: &'static str,
    t0: UtcTime,
    now: UtcTime,
) -> TestResult {
    services
        .blocking(move |svc| {
            let launched =
                svc.state
                    .record_launch(wid, LaunchResult::Accepted(exec_id.into()), t0)?;
            assert!(matches!(launched, Outcome::Done { .. }));
            let reg = svc.state.register_worker(
                wid,
                Registration {
                    start_token_hash: &hash_secret("start-sec"),
                    worker_token_hash: SecretString::new(hash_secret("wrk-sec")),
                    uptime_ms: Milliseconds::default(),
                },
                t0,
            )?;
            assert!(matches!(reg, Outcome::Done { .. }));
            let ended = svc.state.end_worker(
                wid,
                &End {
                    reason: EndReason::NoWork,
                    report: WorkerReport::default(),
                    machine_ended: true,
                },
                now,
            )?;
            assert!(matches!(ended, Outcome::Done { .. }));
            let settled = svc.state.settle_worker(
                wid,
                &EndEvidence::Ended(Ended {
                    started_at: t0,
                    ended_at: now,
                    provider_times: ProviderTimes::new(),
                }),
                now,
            )?;
            assert!(matches!(settled, Outcome::Done { .. }));
            Ok(())
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn cloud_tick_ignores_mismatched_active_machine_for_settled_and_to_confirm_workers()
-> TestResult {
    let harness = setup_cloud_harness().await?;
    let now = UtcTime::now();
    let t0 = UtcTime::from_second(now.as_second() - 10_000)?;
    let wid_settled = "wrk-44444444444444444444";
    let wid_confirm = "wrk-22222222222222222222";
    seed_job_and_worker(&harness.services, "job-act-set", wid_settled, "l4", t0).await?;
    settle_confirmed_worker(&harness.services, wid_settled, "exec-settled-a", t0, now).await?;
    seed_job_and_worker(&harness.services, "job-act-conf", wid_confirm, "g5", t0).await?;
    settle_unconfirmed_worker(
        &harness.services,
        wid_confirm,
        "exec-settled-c",
        t0,
        now,
        false,
    )
    .await?;
    let before_expected_at = harness
        .services
        .blocking(move |svc| svc.state.read_worker(wid_confirm))
        .await?
        .ok_or("missing confirm worker")?
        .expected_at;

    harness.l4_compute.active.lock().await.push(running_machine(
        "exec-running-b",
        wid_settled,
        "l4",
        t0,
    )?);
    harness.g5_compute.find_map.lock().await.insert(
        wid_confirm.into(),
        ComputeLookup::Found(running_machine("exec-running-d", wid_confirm, "g5", t0)?),
    );

    harness
        .services
        .blocking(|svc| driver::run_tick(&svc, false))
        .await?;

    assert!(
        !harness
            .l4_compute
            .canceled
            .lock()
            .await
            .contains(&"exec-running-b".to_owned())
    );
    assert!(
        !harness
            .g5_compute
            .canceled
            .lock()
            .await
            .contains(&"exec-running-d".to_owned())
    );
    assert_mismatched_active_workers_untouched(
        &harness,
        wid_settled,
        wid_confirm,
        before_expected_at,
    )
    .await
}

async fn assert_mismatched_active_workers_untouched(
    harness: &CloudHarness,
    wid_settled: &'static str,
    wid_confirm: &'static str,
    before_expected_at: Option<UtcTime>,
) -> TestResult {
    let (w_set, w_conf, l4_confirm, g5_confirm, corrs) = harness
        .services
        .blocking(move |svc| {
            let w_set = svc
                .state
                .read_worker(wid_settled)?
                .ok_or_else(|| ServerError::Config("missing settled".into()))?;
            let w_conf = svc
                .state
                .read_worker(wid_confirm)?
                .ok_or_else(|| ServerError::Config("missing confirm".into()))?;
            let pools = svc.state.read_pools()?;
            let l4 = pools
                .iter()
                .find(|p| p.pool_id == "l4")
                .ok_or_else(|| ServerError::Config("missing l4".into()))?
                .to_confirm
                .clone();
            let g5 = pools
                .iter()
                .find(|p| p.pool_id == "g5")
                .ok_or_else(|| ServerError::Config("missing g5".into()))?
                .to_confirm
                .clone();
            let (_, corrs) = svc.state.read_costs("job-act-conf")?;
            Ok((w_set, w_conf, l4, g5, corrs))
        })
        .await?;
    assert_eq!(w_set.state, WorkerState::Settled);
    assert_eq!(w_set.execution_id.as_deref(), Some("exec-settled-a"));
    assert_eq!(w_set.expected_at, None);
    assert!(!l4_confirm.contains(&wid_settled.to_owned()));
    assert_eq!(w_conf.state, WorkerState::Settled);
    assert_eq!(w_conf.execution_id.as_deref(), Some("exec-settled-c"));
    assert_eq!(w_conf.expected_at, before_expected_at);
    assert!(g5_confirm.contains(&wid_confirm.to_owned()));
    assert_eq!(corrs.len(), 0);
    Ok(())
}

async fn register_running_worker(
    services: &Services,
    wid: &'static str,
    exec_id: &'static str,
    now: UtcTime,
) -> TestResult {
    services
        .blocking(move |svc| {
            let launched =
                svc.state
                    .record_launch(wid, LaunchResult::Accepted(exec_id.into()), now)?;
            assert!(matches!(launched, Outcome::Done { .. }));
            let reg = svc.state.register_worker(
                wid,
                Registration {
                    start_token_hash: &hash_secret("start-sec"),
                    worker_token_hash: SecretString::new(hash_secret("wrk-sec")),
                    uptime_ms: Milliseconds::default(),
                },
                now,
            )?;
            assert!(matches!(reg, Outcome::Done { .. }));
            Ok(())
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn in_request_tick_after_pause_stop_workers_cancels_cloud_worker() -> TestResult {
    let harness = setup_cloud_harness().await?;
    let now = UtcTime::now();
    let wid = "wrk-33333333333333333333";
    seed_job_and_worker(
        &harness.services,
        "job-33333333333333333333",
        wid,
        "l4",
        now,
    )
    .await?;
    register_running_worker(&harness.services, wid, "exec-pause-now", now).await?;
    harness
        .l4_compute
        .active
        .lock()
        .await
        .push(running_machine("exec-pause-now", wid, "l4", now)?);

    let admin_tok = token_text(
        TokenKind::ApiKey,
        "abcdefgh2345",
        &SecretString::new("a".repeat(64)),
    )
    .expose()
    .clone();
    let client = test_http_client()?;
    let resp = client
        .post(format!("{}/v1/admin/pause", harness.app_url))
        .bearer_auth(&admin_tok)
        .json(&json!({"stop_workers": true}))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        harness
            .l4_compute
            .canceled
            .lock()
            .await
            .contains(&"exec-pause-now".to_owned()),
        "in_request tick after pause with stop_workers=true must deliver compute.cancel"
    );
    let worker = harness
        .services
        .blocking(move |svc| svc.state.read_worker(wid))
        .await?
        .ok_or("missing paused worker")?;
    assert_eq!(worker.state, WorkerState::Ended);
    assert_eq!(worker.end_reason, Some(EndReason::Paused));
    Ok(())
}

#[test]
fn actual_report_rejects_malformed_per_usd_after_missing_rate_in_same_group() -> TestResult {
    let settings = cloud_env_settings("abcdefgh2345", &"a".repeat(64))?;
    let now = UtcTime::from_second(1_767_200_000)?;
    let missing_rate = BillLine {
        day: "2026-12-30".into(),
        pool_id: Some("l4".into()),
        part: BillPart::Gpu,
        item: "Cloud Run: GPU".into(),
        project_wide: false,
        currency: "EUR".into(),
        per_usd: None,
        list_amount: "1.00".into(),
        cost_amount: "1.00".into(),
        credit_amount: "0".into(),
        rows: 1,
        read_at: Some(now),
    };
    let bad_rate = BillLine {
        per_usd: Some("bad".into()),
        list_amount: "2.00".into(),
        cost_amount: "2.00".into(),
        ..missing_rate.clone()
    };
    let res = compute_actual_report(
        &[],
        &[],
        &[missing_rate.clone(), bad_rate.clone()],
        "2026-12-30",
        "2026-12-30",
        &settings,
        now,
    );
    assert!(matches!(
        res,
        Err(ServerError::StoreUnavailable(msg)) if msg.contains("per_usd")
    ));

    let unread_none = BillLine {
        read_at: None,
        ..missing_rate
    };
    let unread_zero = BillLine {
        read_at: None,
        per_usd: Some("0".into()),
        ..bad_rate
    };
    let unread_res = compute_actual_report(
        &[],
        &[],
        &[unread_none, unread_zero],
        "2026-12-30",
        "2026-12-30",
        &settings,
        now,
    );
    assert!(matches!(
        unread_res,
        Err(ServerError::StoreUnavailable(msg)) if msg.contains("per_usd")
    ));
    Ok(())
}
