use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use brender_cloud::cloudrun::{CloudRunCompute, DEPLOYMENT_LABEL, EXECUTIONS_FIELDS};
use brender_cloud::google_auth::GoogleAuth;
use brender_cloud::ports::{
    Compute, ComputeLookup, LaunchOutcome, LaunchRequest, ListError, Machine, MachineState,
};
use brender_core::settings::Settings;
use brender_protocol::types::{ImageDigest, Secret, WorkerId};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Clone)]
struct LaunchMock {
    digest: String,
    mode: Arc<Mutex<String>>,
    captured: Arc<Mutex<Option<Value>>>,
}

#[derive(Clone)]
struct ListMock {
    fields: Arc<Mutex<Vec<String>>>,
    fail_page2: Arc<AtomicUsize>,
}

fn test_settings() -> Result<Settings, Box<dyn std::error::Error>> {
    let toml = r#"
deployment_name = "demo"
public_url = "https://api.example.test"
state_backend = "sqlite"
blob_backend = "localfs"
sqlite_path = "/tmp/state.db"
blob_folder = "/tmp/blobs"

[[pools]]
pool_id = "l4"
backend = "cloudrun"
region = "us-central1"
gpu = "nvidia-l4"
cpu = 4
memory_gib = 16
max_workers = 2
enabled = false
"#;
    let mut settings = Settings::from_toml(toml)?;
    settings.gcp_project = Some("demo-proj".into());
    Ok(settings)
}

fn test_request(worker_id: &str, token: &str) -> Result<LaunchRequest, Box<dyn std::error::Error>> {
    Ok(LaunchRequest {
        worker_id: WorkerId::try_from(worker_id)?,
        pool_id: "l4".into(),
        image_slot: 1,
        image_digest: ImageDigest::try_from(format!("sha256:{}", "a".repeat(64)).as_str())?,
        timeout_seconds: 900,
        api_url: "https://api.example.test".into(),
        start_token: Secret::new(token.into()),
    })
}

async fn serve(app: Router) -> Result<String, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(format!("http://{addr}"))
}

fn metadata_routes(router: Router) -> Router {
    router.route(
        "/computeMetadata/v1/instance/service-accounts/default/token",
        get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
    )
}

fn slot_job_json(digest: &str, max_retries: i64, labelled: bool) -> Value {
    let labels = if labelled {
        json!({ DEPLOYMENT_LABEL: "demo" })
    } else {
        json!({})
    };
    json!({
        "labels": labels,
        "template": {
            "labels": labels,
            "template": {
                "maxRetries": max_retries,
                "containers": [{ "image": format!("us-central1-docker.pkg.dev/demo/repo/worker@{digest}") }]
            }
        }
    })
}

fn job_path(slot: u8) -> String {
    format!(
        "{}/demo-proj/locations/us-central1/jobs/demo-l4-{slot}",
        "projects"
    )
}

async fn handle_get_job(State(st): State<LaunchMock>) -> Json<Value> {
    let current = st.mode.lock().await.clone();
    match current.as_str() {
        "bad_retries" => Json(slot_job_json(&st.digest, 1, true)),
        "unlabelled" => Json(slot_job_json(&st.digest, 0, false)),
        _ => Json(slot_job_json(&st.digest, 0, true)),
    }
}

async fn handle_run_job(
    State(st): State<LaunchMock>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    *st.captured.lock().await = Some(body);
    let current = st.mode.lock().await.clone();
    match current.as_str() {
        "refuse_429" => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error": "quota"})),
        ),
        "err_500" => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"echo": "brt_canary_secret_42"})),
        ),
        _ => {
            let num_exec = format!(
                "{}/123456/locations/us-central1/jobs/demo-l4-1/executions/demo-l4-1-abc",
                "projects"
            );
            (
                StatusCode::OK,
                Json(json!({"metadata": {"name": num_exec}})),
            )
        }
    }
}

#[tokio::test]
async fn cloudrun_launch_accepts_refuses_and_redacts_unclear_token() -> TestResult {
    let state = LaunchMock {
        digest: format!("sha256:{}", "a".repeat(64)),
        mode: Arc::new(Mutex::new("ok".to_owned())),
        captured: Arc::new(Mutex::new(None)),
    };
    let app = metadata_routes(
        Router::new()
            .route(&format!("/v2/{}", job_path(1)), get(handle_get_job))
            .route(&format!("/v2/{}:run", job_path(1)), post(handle_run_job))
            .with_state(state.clone()),
    );
    let base = serve(app).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let compute = CloudRunCompute::with_api_base(&test_settings()?, auth, &format!("{base}/v2/"))?;
    assert_eq!(compute.forgets_after(), None);

    let req = test_request("wrk-aaaaaaaaaaaaaaaaaaaa", "brt_canary_secret_42")?;
    assert_eq!(
        compute.launch(&req).await,
        LaunchOutcome::Accepted(format!("{}/executions/demo-l4-1-abc", job_path(1)))
    );
    let sent = state.captured.lock().await.clone().ok_or("missing body")?;
    let overrides = sent.get("overrides").ok_or("missing overrides")?;
    assert_eq!(overrides.get("taskCount"), Some(&json!(1)));
    assert_eq!(overrides.get("timeout"), Some(&json!("900s")));

    *state.mode.lock().await = "bad_retries".into();
    assert!(matches!(
        compute.launch(&req).await,
        LaunchOutcome::NotAccepted {
            allowance_full: false,
            ..
        }
    ));
    *state.mode.lock().await = "refuse_429".into();
    assert!(matches!(
        compute.launch(&req).await,
        LaunchOutcome::NotAccepted {
            allowance_full: false,
            ..
        }
    ));
    *state.mode.lock().await = "err_500".into();
    let unclear = compute.launch(&req).await;
    match &unclear {
        LaunchOutcome::Unclear(msg) => {
            assert!(msg.contains("HTTP 500"));
            assert!(!msg.contains("brt_canary_secret_42"));
            assert!(!format!("{unclear:?}").contains("brt_canary_secret_42"));
        }
        other => return Err(format!("expected Unclear, got {other:?}").into()),
    }
    Ok(())
}

async fn handle_list_execs(
    State(st): State<ListMock>,
    Query(q): Query<BTreeMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    if let Some(f) = q.get("fields") {
        st.fields.lock().await.push(f.clone());
    }
    if q.get("pageSize").map(String::as_str) != Some("1000") {
        return (StatusCode::BAD_REQUEST, Json(json!({})));
    }
    if q.get("pageToken").map(String::as_str) == Some("p2") {
        if st.fail_page2.load(Ordering::SeqCst) == 1 {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
        }
        return (StatusCode::OK, Json(page2_json()));
    }
    (StatusCode::OK, Json(page1_json()))
}

fn page1_json() -> Value {
    json!({
        "nextPageToken": "p2",
        "executions": [
            {
                "name": format!("{}/executions/ex-1", job_path(1)),
                "labels": { DEPLOYMENT_LABEL: "demo" },
                "createTime": "2026-12-30T09:00:00Z",
                "conditions": [],
                "template": {"containers": [{"env": [{"name": "BRENDER_WORKER_ID", "value": "wrk-aaaaaaaaaaaaaaaaaaaa"}]}]}
            },
            {
                "name": format!("{}/executions/ex-done", job_path(1)),
                "labels": { DEPLOYMENT_LABEL: "demo" },
                "createTime": "2026-12-30T08:00:00Z",
                "startTime": "2026-12-30T08:00:05Z",
                "conditions": [
                    {"type": "Started", "state": "CONDITION_RECONCILING", "lastTransitionTime": "2026-12-30T08:05:00Z"},
                    {"type": "Completed", "state": "CONDITION_SUCCEEDED", "lastTransitionTime": "2026-12-30T08:05:00Z"}
                ],
                "template": {"containers": [{"env": [{"name": "BRENDER_WORKER_ID", "value": "wrk-cccccccccccccccccccc"}]}]}
            }
        ]
    })
}

fn page2_json() -> Value {
    json!({
        "executions": [{
            "name": format!("{}/executions/ex-2", job_path(1)),
            "labels": { DEPLOYMENT_LABEL: "demo" },
            "createTime": "2026-12-30T10:00:00Z",
            "conditions": [
                {"type": "Started", "state": "CONDITION_SUCCEEDED", "lastTransitionTime": "2026-12-30T10:00:10Z"},
                {"type": "Completed", "state": "CONDITION_RECONCILING", "lastTransitionTime": "2026-12-30T10:00:10Z"}
            ],
            "template": {"containers": [{"env": [{"name": "BRENDER_WORKER_ID", "value": "wrk-bbbbbbbbbbbbbbbbbbbb"}]}]}
        }]
    })
}

#[tokio::test]
async fn cloudrun_list_active_verifies_fields_mask_pagination_and_partial() -> TestResult {
    let state = ListMock {
        fields: Arc::new(Mutex::new(Vec::new())),
        fail_page2: Arc::new(AtomicUsize::new(0)),
    };
    let mut router = Router::new().route(
        &format!("/v2/{}/executions", job_path(1)),
        get(handle_list_execs),
    );
    for slot in 2..=4 {
        router = router.route(
            &format!("/v2/{}/executions", job_path(slot)),
            get(|| async { Json(json!({})) }),
        );
    }
    let base = serve(metadata_routes(router.with_state(state.clone()))).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let compute = CloudRunCompute::with_api_base(&test_settings()?, auth, &format!("{base}/v2/"))?;

    let listing = compute.list_active().await.map_err(|e| format!("{e:?}"))?;
    assert_eq!(listing.machines.len(), 2);
    let logged = state.fields.lock().await.clone();
    assert_ne!(logged.len(), 0);
    assert!(logged.iter().all(|f| f == EXECUTIONS_FIELDS));

    state.fail_page2.store(1, Ordering::SeqCst);
    match compute.list_active().await {
        Err(ListError::Partial { machines, message }) => {
            assert!(message.contains("HTTP 500"));
            assert_eq!(machines.len(), 2);
        }
        other => return Err(format!("expected Partial, got {other:?}").into()),
    }
    Ok(())
}

fn find_execs_json() -> Value {
    json!({
        "executions": [
            {
                "name": format!("{}/executions/ex-ended", job_path(1)),
                "labels": { DEPLOYMENT_LABEL: "demo" },
                "createTime": "2026-12-30T09:00:00Z",
                "conditions": [
                    {"type": "Started", "state": "CONDITION_SUCCEEDED", "lastTransitionTime": "2026-12-30T09:01:00Z"},
                    {"type": "Completed", "state": "CONDITION_SUCCEEDED", "lastTransitionTime": "2026-12-30T09:02:00Z"}
                ],
                "template": {"containers": [{"env": [{"name": "BRENDER_WORKER_ID", "value": "wrk-aaaaaaaaaaaaaaaaaaaa"}]}]}
            },
            {
                "name": format!("{}/executions/ex-run", job_path(1)),
                "labels": { DEPLOYMENT_LABEL: "demo" },
                "createTime": "2026-12-30T09:05:00Z",
                "conditions": [
                    {"type": "Started", "state": "CONDITION_SUCCEEDED", "lastTransitionTime": "2026-12-30T09:05:10Z"}
                ],
                "template": {"containers": [{"env": [{"name": "BRENDER_WORKER_ID", "value": "wrk-aaaaaaaaaaaaaaaaaaaa"}]}]}
            }
        ]
    })
}

#[tokio::test]
async fn cloudrun_find_prefers_what_matters_first_and_cancels_own_execution() -> TestResult {
    let cancelled = Arc::new(AtomicUsize::new(0));
    let mut router = Router::new()
        .route(
            &format!("/v2/{}/executions", job_path(1)),
            get(|| async { Json(find_execs_json()) }),
        )
        .route(
            &format!("/v2/{}/executions/ex-run:cancel", job_path(1)),
            post(|State(c): State<Arc<AtomicUsize>>| async move {
                c.fetch_add(1, Ordering::SeqCst);
                Json(json!({}))
            }),
        );
    for slot in 2..=4 {
        router = router.route(
            &format!("/v2/{}/executions", job_path(slot)),
            get(|| async { Json(json!({})) }),
        );
    }
    let base = serve(metadata_routes(router.with_state(cancelled.clone()))).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let compute = CloudRunCompute::with_api_base(&test_settings()?, auth, &format!("{base}/v2/"))?;

    let w_a = WorkerId::try_from("wrk-aaaaaaaaaaaaaaaaaaaa")?;
    match compute.find(&w_a).await {
        ComputeLookup::Found(m) => {
            assert_eq!(m.state(), MachineState::Running);
            assert!(m.execution_id().ends_with("/executions/ex-run"));
        }
        other => return Err(format!("expected Found, got {other:?}").into()),
    }
    let w_missing = WorkerId::try_from("wrk-bbbbbbbbbbbbbbbbbbbb")?;
    assert!(matches!(
        compute.find(&w_missing).await,
        ComputeLookup::NotThere { .. }
    ));

    compute
        .cancel(&format!("{}/executions/ex-run", job_path(1)))
        .await;
    compute
        .cancel(&format!(
            "{}/other-proj/locations/us-central1/jobs/demo-l4-1/executions/ex-run",
            "projects"
        ))
        .await;
    compute.cancel("other/job/executions/ex-run").await;
    assert_eq!(cancelled.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn cloudrun_handles_never_ran_cancelled_while_waiting_and_unlabelled_find() -> TestResult {
    let mut router = Router::new().route(
        &format!("/v2/{}/executions", job_path(1)),
        get(|| async {
            Json(json!({
                "executions": [
                    {
                        "name": format!("{}/executions/ex-cancel-wait", job_path(1)),
                        "labels": { DEPLOYMENT_LABEL: "demo" },
                        "createTime": "2026-12-30T09:00:00Z",
                        "conditions": [
                            {"type": "Started", "state": "CONDITION_SUCCEEDED", "lastTransitionTime": "2026-12-30T09:02:00Z"},
                            {"type": "Completed", "state": "CONDITION_FAILED", "lastTransitionTime": "2026-12-30T09:01:00Z"}
                        ],
                        "template": {"containers": [{"env": [{"name": "BRENDER_WORKER_ID", "value": "wrk-dddddddddddddddddddd"}]}]}
                    },
                    {
                        "name": format!("{}/executions/ex-unlabelled", job_path(1)),
                        "labels": {},
                        "createTime": "2026-12-30T09:00:00Z",
                        "conditions": [],
                        "template": {"containers": [{"env": [{"name": "BRENDER_WORKER_ID", "value": "wrk-eeeeeeeeeeeeeeeeeeee"}]}]}
                    }
                ]
            }))
        }),
    );
    for slot in 2..=4 {
        router = router.route(
            &format!("/v2/{}/executions", job_path(slot)),
            get(|| async { Json(json!({})) }),
        );
    }
    let base = serve(metadata_routes(router)).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let compute = CloudRunCompute::with_api_base(&test_settings()?, auth, &format!("{base}/v2/"))?;

    let w_cancel = WorkerId::try_from("wrk-dddddddddddddddddddd")?;
    match compute.find(&w_cancel).await {
        ComputeLookup::Found(m) => {
            assert_eq!(m.state(), MachineState::Ended);
            assert_eq!(m.started_at(), None);
            assert_eq!(m.ended_at(), Some("2026-12-30T09:01:00Z".parse()?));
        }
        other => return Err(format!("expected Found, got {other:?}").into()),
    }

    let w_unlabelled = WorkerId::try_from("wrk-eeeeeeeeeeeeeeeeeeee")?;
    assert!(matches!(
        compute.find(&w_unlabelled).await,
        ComputeLookup::CouldNotLook {
            saw_a_machine: true,
            ..
        }
    ));
    Ok(())
}

#[tokio::test]
async fn cloudrun_rejects_explicit_null_fields_and_returns_could_not_look_on_first_page_err()
-> TestResult {
    let mode = Arc::new(Mutex::new("null_execs".to_owned()));
    let mut router = Router::new().route(
        &format!("/v2/{}/executions", job_path(1)),
        get(|State(m): State<Arc<Mutex<String>>>| async move {
            match m.lock().await.as_str() {
                "null_execs" => (StatusCode::OK, Json(json!({"executions": null}))),
                "null_token" => (StatusCode::OK, Json(json!({"nextPageToken": null}))),
                _ => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({}))),
            }
        }),
    );
    for slot in 2..=4 {
        router = router.route(
            &format!("/v2/{}/executions", job_path(slot)),
            get(|| async { Json(json!({})) }),
        );
    }
    let base = serve(metadata_routes(router.with_state(mode.clone()))).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let compute = CloudRunCompute::with_api_base(&test_settings()?, auth, &format!("{base}/v2/"))?;

    assert!(matches!(
        compute.list_active().await,
        Err(ListError::CouldNotLook(msg)) if msg.contains("InvalidPage")
    ));

    *mode.lock().await = "null_token".into();
    let w = WorkerId::try_from("wrk-aaaaaaaaaaaaaaaaaaaa")?;
    assert!(matches!(
        compute.find(&w).await,
        ComputeLookup::CouldNotLook {
            saw_a_machine: false,
            ..
        }
    ));

    *mode.lock().await = "err500".into();
    assert!(matches!(
        compute.list_active().await,
        Err(ListError::CouldNotLook(msg)) if msg.contains("HTTP 500")
    ));
    Ok(())
}

fn slot_execution_json(slot: u8) -> Value {
    let wid = format!("wrk-{slot}aaaaaaaaaaaaaaaaaaa");
    let exec_name = format!("{}/executions/ex-slot-{slot}", job_path(slot));
    json!({
        "executions": [{
            "name": exec_name,
            "labels": { DEPLOYMENT_LABEL: "demo" },
            "createTime": "2026-06-01T00:00:00Z",
            "conditions": [{
                "type": "Started",
                "state": "CONDITION_SUCCEEDED",
                "lastTransitionTime": "2026-06-01T00:00:05Z"
            }],
            "template": {
                "containers": [{ "env": [{"name": "BRENDER_WORKER_ID", "value": wid}] }]
            }
        }]
    })
}

#[tokio::test]
async fn cloudrun_list_active_fans_out_slots_concurrently_and_preserves_partial_machines()
-> TestResult {
    let barrier = Arc::new(tokio::sync::Barrier::new(4));
    let mut router = Router::new();
    for slot in 1..=4u8 {
        let gate = Arc::clone(&barrier);
        let path = format!("/v2/{}/executions", job_path(slot));
        router = router.route(
            &path,
            get(move || {
                let gate = Arc::clone(&gate);
                async move {
                    if tokio::time::timeout(Duration::from_secs(3), gate.wait())
                        .await
                        .is_err()
                    {
                        return (StatusCode::GATEWAY_TIMEOUT, Json(json!({})));
                    }
                    if slot == 3 {
                        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
                    }
                    (StatusCode::OK, Json(slot_execution_json(slot)))
                }
            }),
        );
    }
    let base = serve(metadata_routes(router)).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let compute = CloudRunCompute::with_api_base(&test_settings()?, auth, &format!("{base}/v2/"))?;
    match compute.list_active().await {
        Err(ListError::Partial { machines, message }) => {
            assert!(message.contains("HTTP 500"));
            let ids: Vec<&str> = machines.iter().map(Machine::execution_id).collect();
            assert_eq!(ids.len(), 3);
            assert!(ids.iter().any(|id| id.ends_with("/ex-slot-1")));
            assert!(ids.iter().any(|id| id.ends_with("/ex-slot-2")));
            assert!(ids.iter().any(|id| id.ends_with("/ex-slot-4")));
        }
        other => return Err(format!("expected Partial with 3 machines, got {other:?}").into()),
    }
    Ok(())
}
