use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use brender_cloud::ec2::{
    AwsCredentials, DEPLOYMENT_TAG, Ec2Compute, Ec2Endpoints, SigV4Request, sign_aws_v4,
};
use brender_cloud::ports::{
    Compute, ComputeLookup, LaunchOutcome, LaunchRequest, ListError, MachineState,
};
use brender_core::models::UtcTime;
use brender_core::settings::Settings;
use brender_protocol::types::{ImageDigest, Secret, WorkerId};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use url::Url;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Clone)]
struct Ec2LaunchMock {
    sts_calls: Arc<AtomicUsize>,
    mode: Arc<Mutex<String>>,
    run_requests: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
}

#[derive(Clone)]
struct Ec2ListMock {
    sts_calls: Arc<AtomicUsize>,
    terminated: Arc<Mutex<Vec<String>>>,
    fail_page2: Arc<AtomicUsize>,
}

fn ec2_settings() -> Result<Settings, Box<dyn std::error::Error>> {
    let toml = r#"
deployment_name = "demo"
public_url = "https://api.example.test"
state_backend = "sqlite"
blob_backend = "localfs"
sqlite_path = "/tmp/state.db"
blob_folder = "/tmp/blobs"
aws_role_arn = "arn:aws:iam::123456789012:role/brender-svc"

[aws_subnets]
us-east-1 = ["subnet-aaaa1111", "subnet-bbbb2222"]

[aws_security_group]
us-east-1 = "sg-cccc3333"

[[pools]]
pool_id = "g5"
backend = "ec2"
region = "us-east-1"
gpu = "nvidia-a10g"
cpu = 4
memory_gib = 16
max_workers = 2
enabled = false
machine_type = "g5.xlarge"
usd_per_hour = "1.0614"
"#;
    Ok(Settings::from_toml(toml)?)
}

fn launch_req(worker: &str, token: &str) -> Result<LaunchRequest, Box<dyn std::error::Error>> {
    Ok(LaunchRequest {
        worker_id: WorkerId::try_from(worker)?,
        pool_id: "g5".into(),
        image_slot: 1,
        image_digest: ImageDigest::try_from(format!("sha256:{}", "b".repeat(64)).as_str())?,
        timeout_seconds: 1200,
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

fn parse_form(body: &str) -> BTreeMap<String, String> {
    form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect()
}

fn sts_xml(expiration: &str, seq: usize) -> String {
    format!(
        "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult><Credentials>\
         <AccessKeyId>ASIAKEY{seq}</AccessKeyId>\
         <SecretAccessKey>SECRET{seq}</SecretAccessKey>\
         <SessionToken>SESS{seq}</SessionToken>\
         <Expiration>{expiration}</Expiration>\
         </Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>"
    )
}

fn ami_xml() -> &'static str {
    "<DescribeImagesResponse><imagesSet><item>\
     <imageId>ami-11112222</imageId>\
     <blockDeviceMapping><item><deviceName>/dev/xvda</deviceName><ebs><volumeSize>50</volumeSize></ebs></item></blockDeviceMapping>\
     </item></imagesSet></DescribeImagesResponse>"
}

#[test]
fn sigv4_matches_official_aws_test_vector() -> TestResult {
    let url = Url::parse("https://iam.amazonaws.com/?Action=ListUsers&Version=2010-05-08")?;
    let creds = AwsCredentials {
        access_key_id: "AKIDEXAMPLE".into(),
        secret_access_key: Secret::new("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into()),
        session_token: None,
    };
    let now: UtcTime = "2015-08-30T12:36:00Z".parse()?;
    let signed = sign_aws_v4(&SigV4Request {
        method: "GET",
        url: &url,
        payload: b"",
        content_type: Some("application/x-www-form-urlencoded; charset=utf-8"),
        creds: &creds,
        region: "us-east-1",
        service: "iam",
        now,
    })?;
    assert_eq!(
        signed.signature,
        "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
    );
    assert_eq!(signed.signed_headers, "content-type;host;x-amz-date");
    assert!(!format!("{creds:?}").contains("wJalrXUtnFEMI"));
    Ok(())
}

async fn handle_meta_identity(headers: HeaderMap) -> (StatusCode, String) {
    if headers.get("Metadata-Flavor").and_then(|v| v.to_str().ok()) != Some("Google") {
        return (StatusCode::FORBIDDEN, String::new());
    }
    (StatusCode::OK, "gcp-oidc-jwt".to_owned())
}

async fn handle_launch_sts(State(st): State<Ec2LaunchMock>, body: String) -> (StatusCode, String) {
    let seq = st.sts_calls.fetch_add(1, Ordering::SeqCst) + 1;
    let form = parse_form(&body);
    assert_eq!(
        form.get("Action").map(String::as_str),
        Some("AssumeRoleWithWebIdentity")
    );
    (StatusCode::OK, sts_xml("2099-01-01T00:00:00Z", seq))
}

async fn handle_launch_ec2(
    State(st): State<Ec2LaunchMock>,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, String) {
    assert!(headers.contains_key("authorization"));
    assert!(headers.contains_key("x-amz-security-token"));
    let form = parse_form(&body);
    match form.get("Action").map(String::as_str) {
        Some("DescribeImages") => (StatusCode::OK, ami_xml().to_owned()),
        Some("RunInstances") => {
            let subnet = form
                .get("NetworkInterface.1.SubnetId")
                .cloned()
                .unwrap_or_default();
            st.run_requests.lock().await.push(form);
            let current = st.mode.lock().await.clone();
            match current.as_str() {
                "failover" if subnet == "subnet-aaaa1111" => (
                    StatusCode::BAD_REQUEST,
                    "<Response><Errors><Error><Code>InsufficientInstanceCapacity</Code></Error></Errors></Response>".into(),
                ),
                "vcpu_limit" => (
                    StatusCode::BAD_REQUEST,
                    "<Response><Errors><Error><Code>VcpuLimitExceeded</Code></Error></Errors></Response>".into(),
                ),
                "err_500" => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "<Response><Errors><Error><Code>InternalError</Code><Message>brt_ec2_canary</Message></Error></Errors></Response>".into(),
                ),
                _ => (
                    StatusCode::OK,
                    "<RunInstancesResponse><instancesSet><item><instanceId>i-0123456789abcdef0</instanceId></item></instancesSet></RunInstancesResponse>".into(),
                ),
            }
        }
        _ => (StatusCode::BAD_REQUEST, "<Response/>".into()),
    }
}

#[tokio::test]
async fn ec2_launch_verifies_user_data_imdsv2_failover_refusals_and_redaction() -> TestResult {
    let state = Ec2LaunchMock {
        sts_calls: Arc::new(AtomicUsize::new(0)),
        mode: Arc::new(Mutex::new("failover".to_owned())),
        run_requests: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/identity",
            get(handle_meta_identity),
        )
        .route("/sts/", post(handle_launch_sts))
        .route("/ec2/", post(handle_launch_ec2))
        .with_state(state.clone());
    let base = serve(app).await?;
    let endpoints = Ec2Endpoints {
        metadata_base: base.clone(),
        sts_endpoint: format!("{base}/sts"),
        ec2_endpoint: format!("{base}/ec2"),
    };
    let compute = Ec2Compute::with_endpoints(&ec2_settings()?, "us-east-1", &endpoints)?;
    assert_eq!(compute.forgets_after(), Some(Duration::from_mins(15)));

    let req = launch_req("wrk-aaaaaaaaaaaaaaaaaaaa", "brt_ec2_canary")?;
    assert_eq!(
        compute.launch(&req).await,
        LaunchOutcome::Accepted("i-0123456789abcdef0".into())
    );
    let calls = state.run_requests.lock().await.clone();
    assert_eq!(calls.len(), 2);
    verify_run_params(calls.get(1).ok_or("missing second call")?)?;

    *state.mode.lock().await = "vcpu_limit".into();
    assert_eq!(
        compute.launch(&req).await,
        LaunchOutcome::NotAccepted {
            message: "EC2 refused the start: VcpuLimitExceeded".into(),
            allowance_full: true,
        }
    );

    *state.mode.lock().await = "err_500".into();
    let unclear = compute.launch(&req).await;
    match &unclear {
        LaunchOutcome::Unclear(msg) => {
            assert!(!msg.contains("brt_ec2_canary"));
            assert!(!format!("{unclear:?}").contains("brt_ec2_canary"));
        }
        other => return Err(format!("expected Unclear, got {other:?}").into()),
    }
    assert_eq!(state.sts_calls.load(Ordering::SeqCst), 1);
    Ok(())
}

fn verify_run_params(params: &BTreeMap<String, String>) -> TestResult {
    assert_eq!(
        params.get("ClientToken").map(String::as_str),
        Some("demo-wrk-aaaaaaaaaaaaaaaaaaaa-1")
    );
    assert_eq!(
        params
            .get("InstanceInitiatedShutdownBehavior")
            .map(String::as_str),
        Some("terminate")
    );
    assert_eq!(
        params.get("MetadataOptions.HttpTokens").map(String::as_str),
        Some("required")
    );
    assert_eq!(
        params
            .get("MetadataOptions.HttpPutResponseHopLimit")
            .map(String::as_str),
        Some("1")
    );
    let raw_ud = STANDARD.decode(params.get("UserData").ok_or("missing UserData")?.as_bytes())?;
    assert_eq!(
        String::from_utf8(raw_ud)?,
        "BRENDER_WORKER_ID=wrk-aaaaaaaaaaaaaaaaaaaa\nBRENDER_START_TOKEN=brt_ec2_canary\nBRENDER_API_URL=https://api.example.test\nBRENDER_HARD_STOP_SECONDS=1200\n"
    );
    Ok(())
}

async fn handle_list_sts(State(st): State<Ec2ListMock>) -> (StatusCode, String) {
    let seq = st.sts_calls.fetch_add(1, Ordering::SeqCst) + 1;
    let exp = UtcTime::now()
        .checked_add(Duration::from_secs(300))
        .map_or_else(|_| "2099-01-01T00:00:00Z".into(), |t| t.to_string());
    (StatusCode::OK, sts_xml(&exp, seq))
}

async fn handle_list_ec2(State(st): State<Ec2ListMock>, body: String) -> (StatusCode, String) {
    let form = parse_form(&body);
    match form.get("Action").map(String::as_str) {
        Some("TerminateInstances") => {
            if let Some(id) = form.get("InstanceId.1") {
                st.terminated.lock().await.push(id.clone());
            }
            (StatusCode::OK, "<TerminateInstancesResponse/>".to_owned())
        }
        Some("DescribeInstances") => describe_instances_mock(&st, &form),
        _ => (StatusCode::BAD_REQUEST, "<Response/>".into()),
    }
}

fn describe_instances_mock(
    st: &Ec2ListMock,
    form: &BTreeMap<String, String>,
) -> (StatusCode, String) {
    match form.get("Filter.1.Name").map(String::as_str) {
        Some("client-token") => return (StatusCode::OK, never_ran_instance_xml().into()),
        Some("instance-id") => return (StatusCode::OK, running_instance_xml()),
        _ => {}
    }
    if form.get("Filter.2.Name").map(String::as_str) == Some("tag:brender-worker") {
        return (
            StatusCode::OK,
            "<DescribeInstancesResponse><reservationSet/></DescribeInstancesResponse>".into(),
        );
    }
    if form.get("NextToken").map(String::as_str) == Some("p2") {
        if st.fail_page2.load(Ordering::SeqCst) == 1 {
            return (StatusCode::INTERNAL_SERVER_ERROR, "<Response/>".into());
        }
        return (StatusCode::OK, shutting_down_page_xml());
    }
    (StatusCode::OK, active_page_one_xml())
}

fn never_ran_instance_xml() -> &'static str {
    "<DescribeInstancesResponse><reservationSet><item><instancesSet><item>\
     <instanceId>i-never</instanceId><instanceType>g5.xlarge</instanceType>\
     <launchTime>2026-12-30T10:00:00Z</launchTime>\
     <instanceState><name>terminated</name></instanceState>\
     <stateReason><code>Server.InsufficientInstanceCapacity</code></stateReason>\
     <reason>Server.InsufficientInstanceCapacity (2026-12-30 10:00:15 GMT)</reason>\
     </item></instancesSet></item></reservationSet></DescribeInstancesResponse>"
}

fn running_instance_xml() -> String {
    format!(
        "<DescribeInstancesResponse><reservationSet><item><instancesSet><item>\
         <instanceId>i-run</instanceId><instanceType>g5.xlarge</instanceType>\
         <launchTime>2026-12-30T10:00:00Z</launchTime>\
         <instanceState><name>running</name></instanceState>\
         <tagSet><item><key>{DEPLOYMENT_TAG}</key><value>demo</value></item></tagSet>\
         </item></instancesSet></item></reservationSet></DescribeInstancesResponse>"
    )
}

fn shutting_down_page_xml() -> String {
    format!(
        "<DescribeInstancesResponse><reservationSet><item><instancesSet><item>\
         <instanceId>i-shut</instanceId><instanceType>g5.xlarge</instanceType>\
         <launchTime>2026-12-30T09:00:00Z</launchTime>\
         <instanceState><name>shutting-down</name></instanceState>\
         <reason>User initiated (2026-12-30 09:30:00 UTC)</reason>\
         <tagSet><item><key>{DEPLOYMENT_TAG}</key><value>demo</value></item></tagSet>\
         </item></instancesSet></item></reservationSet></DescribeInstancesResponse>"
    )
}

fn active_page_one_xml() -> String {
    format!(
        "<DescribeInstancesResponse><nextToken>p2</nextToken><reservationSet><item><instancesSet>\
         <item><instanceId>i-run</instanceId><instanceType>g5.xlarge</instanceType>\
         <launchTime>2026-12-30T10:00:00Z</launchTime>\
         <instanceState><name>running</name></instanceState>\
         <tagSet><item><key>{DEPLOYMENT_TAG}</key><value>demo</value></item>\
         <item><key>brender-pool</key><value>g5</value></item></tagSet></item>\
         <item><instanceId>i-stopped</instanceId><instanceType>g5.xlarge</instanceType>\
         <launchTime>2026-12-30T10:01:00Z</launchTime>\
         <instanceState><name>stopped</name></instanceState>\
         <tagSet><item><key>{DEPLOYMENT_TAG}</key><value>demo</value></item></tagSet></item>\
         </instancesSet></item></reservationSet></DescribeInstancesResponse>"
    )
}

#[tokio::test]
async fn ec2_list_active_find_cancel_and_sts_renewal() -> TestResult {
    let state = Ec2ListMock {
        sts_calls: Arc::new(AtomicUsize::new(0)),
        terminated: Arc::new(Mutex::new(Vec::new())),
        fail_page2: Arc::new(AtomicUsize::new(0)),
    };
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/identity",
            get(|| async { "gcp-oidc-jwt" }),
        )
        .route("/sts/", post(handle_list_sts))
        .route("/ec2/", post(handle_list_ec2))
        .with_state(state.clone());
    let base = serve(app).await?;
    let endpoints = Ec2Endpoints {
        metadata_base: base.clone(),
        sts_endpoint: format!("{base}/sts"),
        ec2_endpoint: format!("{base}/ec2"),
    };
    let compute = Ec2Compute::with_endpoints(&ec2_settings()?, "us-east-1", &endpoints)?;

    let listing = compute.list_active().await.map_err(|e| format!("{e:?}"))?;
    assert_eq!(listing.machines.len(), 2);
    assert_eq!(listing.shutting_down.len(), 1);
    let shut = listing
        .shutting_down
        .first()
        .ok_or("missing shutting_down")?;
    assert_eq!(shut.state(), MachineState::Ended);
    assert_eq!(shut.pool_id(), "g5");
    assert_eq!(shut.ended_at(), Some("2026-12-30T09:30:00Z".parse()?));
    assert!(
        state
            .terminated
            .lock()
            .await
            .contains(&"i-stopped".to_owned())
    );
    assert!(state.sts_calls.load(Ordering::SeqCst) >= 2);

    let worker = WorkerId::try_from("wrk-aaaaaaaaaaaaaaaaaaaa")?;
    match compute.find(&worker).await {
        ComputeLookup::Found(m) => {
            assert_eq!(m.state(), MachineState::Ended);
            assert_eq!(m.started_at(), None);
            assert_eq!(m.ended_at(), Some("2026-12-30T10:00:15Z".parse()?));
        }
        other => return Err(format!("expected Found, got {other:?}").into()),
    }

    compute.cancel("i-run").await;
    assert!(state.terminated.lock().await.contains(&"i-run".to_owned()));

    state.fail_page2.store(1, Ordering::SeqCst);
    match compute.list_active().await {
        Err(ListError::Partial { machines, .. }) => assert_eq!(machines.len(), 2),
        other => return Err(format!("expected Partial, got {other:?}").into()),
    }
    Ok(())
}

async fn handle_refusal_mode_ec2(
    State(m): State<Arc<Mutex<String>>>,
    body: String,
) -> (StatusCode, String) {
    let form = parse_form(&body);
    match form.get("Action").map(String::as_str) {
        Some("DescribeImages") => (StatusCode::OK, ami_xml().to_owned()),
        Some("RunInstances") => {
            let code = match m.lock().await.as_str() {
                "instance_limit" => "InstanceLimitExceeded",
                "unknown_code" => "SecretLeakCodeXYZ",
                _ => "Unsupported",
            };
            (
                StatusCode::BAD_REQUEST,
                format!("<Response><Errors><Error><Code>{code}</Code></Error></Errors></Response>"),
            )
        }
        _ => (StatusCode::BAD_REQUEST, "<Response/>".into()),
    }
}

#[tokio::test]
async fn ec2_exhausted_subnets_and_instance_limit_have_allowance_full_false() -> TestResult {
    let mode = Arc::new(Mutex::new("unsupported".to_owned()));
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/identity",
            get(|| async { "gcp-oidc-jwt" }),
        )
        .route(
            "/sts/",
            post(|| async { (StatusCode::OK, sts_xml("2099-01-01T00:00:00Z", 1)) }),
        )
        .route("/ec2/", post(handle_refusal_mode_ec2))
        .with_state(mode.clone());
    let base = serve(app).await?;
    let bad = Ec2Endpoints {
        metadata_base: base.clone(),
        sts_endpoint: "http://sts.example.test".into(),
        ec2_endpoint: format!("{base}/ec2"),
    };
    assert!(matches!(
        Ec2Compute::with_endpoints(&ec2_settings()?, "us-east-1", &bad),
        Err(brender_cloud::ports::CloudError::Config(_))
    ));
    let endpoints = Ec2Endpoints {
        metadata_base: base.clone(),
        sts_endpoint: format!("{base}/sts"),
        ec2_endpoint: format!("{base}/ec2"),
    };
    let compute = Ec2Compute::with_endpoints(&ec2_settings()?, "us-east-1", &endpoints)?;
    let req = launch_req("wrk-aaaaaaaaaaaaaaaaaaaa", "brt_tok")?;
    assert_eq!(
        compute.launch(&req).await,
        LaunchOutcome::NotAccepted {
            message: "no machine is free in any zone".into(),
            allowance_full: false,
        }
    );
    *mode.lock().await = "instance_limit".into();
    assert_eq!(
        compute.launch(&req).await,
        LaunchOutcome::NotAccepted {
            message: "EC2 refused the start: InstanceLimitExceeded".into(),
            allowance_full: false,
        }
    );
    *mode.lock().await = "unknown_code".into();
    match compute.launch(&req).await {
        LaunchOutcome::Unclear(msg) => {
            assert!(msg.contains("UnknownAwsError"));
            assert!(!msg.contains("SecretLeakCodeXYZ"));
        }
        other => return Err(format!("expected Unclear, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn sigv4_redacts_debug_and_preserves_literal_plus_in_query() -> TestResult {
    let creds = AwsCredentials {
        access_key_id: "AKIDEXAMPLE".into(),
        secret_access_key: Secret::new("super-secret-aws-key".into()),
        session_token: Some(Secret::new("super-secret-session-tok".into())),
    };
    let url_plus = Url::parse(
        "https://alice:secretpass@ec2.us-east-1.amazonaws.com/?Filter=a+b&Token=canary_q_tok",
    )?;
    let url_enc = Url::parse(
        "https://alice:secretpass@ec2.us-east-1.amazonaws.com/?Filter=a%2Bb&Token=canary_q_tok",
    )?;
    let now: UtcTime = "2026-12-30T12:00:00Z".parse()?;
    let req_plus = SigV4Request {
        method: "GET",
        url: &url_plus,
        payload: b"canary-payload-secret",
        content_type: None,
        creds: &creds,
        region: "us-east-1",
        service: "ec2",
        now,
    };
    let req_enc = SigV4Request {
        url: &url_enc,
        ..req_plus.clone()
    };
    let dbg_req = format!("{req_plus:?}");
    assert!(!dbg_req.contains("canary-payload-secret"));
    assert!(!dbg_req.contains("super-secret-aws-key"));
    assert!(!dbg_req.contains("super-secret-session-tok"));
    assert!(!dbg_req.contains("secretpass"));
    assert!(!dbg_req.contains("canary_q_tok"));

    let h_plus = sign_aws_v4(&req_plus)?;
    let h_enc = sign_aws_v4(&req_enc)?;
    assert_eq!(h_plus.canonical_request_hash, h_enc.canonical_request_hash);
    assert_eq!(h_plus.signature, h_enc.signature);

    let dbg_hdr = format!("{h_plus:?}");
    assert!(!dbg_hdr.contains(&h_plus.signature));
    assert!(!dbg_hdr.contains("super-secret-session-tok"));
    Ok(())
}

#[tokio::test]
async fn ec2_find_streams_pages_rejects_bad_root_and_preserves_saw_a_machine() -> TestResult {
    let mode = Arc::new(Mutex::new("page2_fail".to_owned()));
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/identity",
            get(|| async { "gcp-oidc-jwt" }),
        )
        .route(
            "/sts/",
            post(|| async { (StatusCode::OK, sts_xml("2099-01-01T00:00:00Z", 1)) }),
        )
        .route(
            "/ec2/",
            post(|State(m): State<Arc<Mutex<String>>>, body: String| async move {
                let form = parse_form(&body);
                let current = m.lock().await.clone();
                if current == "bad_root" {
                    return (StatusCode::OK, "<Response/>".to_owned());
                }
                if form.get("NextToken").map(String::as_str) == Some("p2") {
                    return (StatusCode::INTERNAL_SERVER_ERROR, "<Response/>".to_owned());
                }
                (
                    StatusCode::OK,
                    format!(
                        "<DescribeInstancesResponse attr=\"ü\"><nextToken>p2</nextToken>\
                         <reservationSet><item><instancesSet><item>\
                         <instanceId>i-seen</instanceId><instanceType>g5.xlarge</instanceType>\
                         <launchTime>2026-12-30T10:00:00Z</launchTime>\
                         <instanceState><name>running</name></instanceState>\
                         <tagSet><item><key>{DEPLOYMENT_TAG}</key><value>demo</value></item></tagSet>\
                         </item></instancesSet></item></reservationSet></DescribeInstancesResponse>"
                    ),
                )
            }),
        )
        .with_state(mode.clone());
    let base = serve(app).await?;
    let endpoints = Ec2Endpoints {
        metadata_base: base.clone(),
        sts_endpoint: format!("{base}/sts"),
        ec2_endpoint: format!("{base}/ec2"),
    };
    let compute = Ec2Compute::with_endpoints(&ec2_settings()?, "us-east-1", &endpoints)?;
    let w = WorkerId::try_from("wrk-aaaaaaaaaaaaaaaaaaaa")?;

    assert!(matches!(
        compute.find(&w).await,
        ComputeLookup::CouldNotLook {
            saw_a_machine: true,
            ..
        }
    ));

    *mode.lock().await = "bad_root".into();
    assert!(matches!(
        compute.find(&w).await,
        ComputeLookup::CouldNotLook {
            saw_a_machine: false,
            ..
        }
    ));
    Ok(())
}

async fn handle_hardening_ec2(
    State((terms, m)): State<(Arc<AtomicUsize>, Arc<Mutex<String>>)>,
    body: String,
) -> (StatusCode, String) {
    let form = parse_form(&body);
    match form.get("Action").map(String::as_str) {
        Some("TerminateInstances") => {
            terms.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, "<TerminateInstancesResponse/>".to_owned())
        }
        Some("DescribeImages") => (
            StatusCode::OK,
            "<DescribeImagesResponse><imagesSet><item><imageId>ami-1</imageId>\
             <blockDeviceMapping><item><ebs/></item></blockDeviceMapping>\
             </item></imagesSet></DescribeImagesResponse>"
                .to_owned(),
        ),
        Some("DescribeInstances") => hardening_describe_xml(&m.lock().await, &form),
        _ => (StatusCode::BAD_REQUEST, "<Response/>".into()),
    }
}

fn hardening_describe_xml(mode: &str, form: &BTreeMap<String, String>) -> (StatusCode, String) {
    match mode {
        "bad_prefix" => (
            StatusCode::OK,
            "<a:DescribeInstancesResponse><reservationSet/></b:DescribeInstancesResponse>".into(),
        ),
        "null_char" => (
            StatusCode::OK,
            "<DescribeInstancesResponse><reservationSet>&#0;</reservationSet></DescribeInstancesResponse>".into(),
        ),
        "invalid_worker_tag" => {
            if form.get("Filter.1.Name").map(String::as_str) == Some("client-token") {
                (
                    StatusCode::OK,
                    "<DescribeInstancesResponse><reservationSet><item><instancesSet><item>\
                     <instanceId>i-badtag</instanceId><instanceType>g5.xlarge</instanceType>\
                     <launchTime>2026-12-30T10:00:00Z</launchTime>\
                     <instanceState><name>running</name></instanceState>\
                     <tagSet><item><key>brender-deployment</key><value>demo</value></item>\
                     <item><key>brender-worker</key><value>NOT-A-WORKER</value></item></tagSet>\
                     </item></instancesSet></item></reservationSet></DescribeInstancesResponse>"
                        .into(),
                )
            } else {
                (
                    StatusCode::OK,
                    "<DescribeInstancesResponse><reservationSet/></DescribeInstancesResponse>".into(),
                )
            }
        }
        _ => (
            StatusCode::OK,
            "<DescribeInstancesResponse><reservationSet><item><instancesSet><item>\
             <instanceId>i-foreign</instanceId><instanceType>g5.xlarge</instanceType>\
             <launchTime>2026-12-30T10:00:00Z</launchTime>\
             <instanceState><name>stopped</name></instanceState>\
             <tagSet><item><key>brender-deployment</key><value>other</value></item></tagSet>\
             </item></instancesSet></item></reservationSet></DescribeInstancesResponse>"
                .into(),
        ),
    }
}

#[tokio::test]
async fn ec2_blocks_foreign_stopped_terminate_incomplete_ami_and_malformed_xml() -> TestResult {
    let terminated = Arc::new(AtomicUsize::new(0));
    let mode = Arc::new(Mutex::new("foreign_stopped".to_owned()));
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/identity",
            get(|| async { "gcp-oidc-jwt" }),
        )
        .route(
            "/sts/",
            post(|| async { (StatusCode::OK, sts_xml("2099-01-01T00:00:00Z", 1)) }),
        )
        .route("/ec2/", post(handle_hardening_ec2))
        .with_state((terminated.clone(), mode.clone()));
    let base = serve(app).await?;
    let endpoints = Ec2Endpoints {
        metadata_base: base.clone(),
        sts_endpoint: format!("{base}/sts"),
        ec2_endpoint: format!("{base}/ec2"),
    };
    let compute = Ec2Compute::with_endpoints(&ec2_settings()?, "us-east-1", &endpoints)?;

    assert!(matches!(
        compute.list_active().await,
        Err(ListError::CouldNotLook(msg)) if msg.contains("without our tag")
    ));
    assert_eq!(terminated.load(Ordering::SeqCst), 0);

    let req = launch_req("wrk-aaaaaaaaaaaaaaaaaaaa", "brt_tok")?;
    assert!(matches!(
        compute.launch(&req).await,
        LaunchOutcome::NotAccepted {
            allowance_full: false,
            ..
        }
    ));

    *mode.lock().await = "invalid_worker_tag".into();
    match compute.find(&req.worker_id).await {
        ComputeLookup::Found(m) => assert_eq!(m.worker_id(), None),
        other => return Err(format!("expected Found, got {other:?}").into()),
    }

    *mode.lock().await = "bad_prefix".into();
    assert!(matches!(
        compute.list_active().await,
        Err(ListError::CouldNotLook(msg)) if msg.contains("XmlParseError")
    ));
    *mode.lock().await = "null_char".into();
    assert!(matches!(
        compute.list_active().await,
        Err(ListError::CouldNotLook(msg)) if msg.contains("XmlParseError")
    ));
    Ok(())
}

fn partial_reservation_xml() -> &'static str {
    "<DescribeInstancesResponse><reservationSet>\
     <item><instancesSet><item>\
     <instanceId>i-good</instanceId><instanceType>g5.xlarge</instanceType>\
     <launchTime>2026-12-30T10:00:00Z</launchTime>\
     <instanceState><name>running</name></instanceState>\
     <tagSet><item><key>brender-deployment</key><value>demo</value></item></tagSet>\
     </item></instancesSet></item>\
     <item><reservationId>r-broken-no-instances-set</reservationId></item>\
     </reservationSet></DescribeInstancesResponse>"
}

fn terminated_without_launch_time_xml() -> &'static str {
    "<DescribeInstancesResponse><reservationSet><item><instancesSet>\
     <item><instanceId>i-term-nolaunch</instanceId><instanceType>g5.xlarge</instanceType>\
     <instanceState><name>terminated</name></instanceState>\
     <tagSet><item><key>brender-deployment</key><value>demo</value></item></tagSet></item>\
     <item><instanceId>i-live</instanceId><instanceType>g5.xlarge</instanceType>\
     <launchTime>2026-12-30T10:00:00Z</launchTime>\
     <instanceState><name>running</name></instanceState>\
     <tagSet><item><key>brender-deployment</key><value>demo</value></item></tagSet></item>\
     </instancesSet></item></reservationSet></DescribeInstancesResponse>"
}

fn malformed_duplicate_terminated_xml() -> &'static str {
    "<DescribeInstancesResponse><reservationSet><item><instancesSet>\
     <item><instanceId>i-live</instanceId><instanceType>g5.xlarge</instanceType>\
     <launchTime>2026-12-30T10:00:00Z</launchTime>\
     <instanceState><name>running</name></instanceState>\
     <tagSet><item><key>brender-deployment</key><value>demo</value></item></tagSet></item>\
     <item><instanceId>i-live</instanceId><instanceType>g5.xlarge</instanceType>\
     <instanceState><name>terminated</name></instanceState>\
     <tagSet><item><key>brender-deployment</key><value>demo</value></item></tagSet></item>\
     </instancesSet></item></reservationSet></DescribeInstancesResponse>"
}

fn invalid_launch_time_xml() -> &'static str {
    "<DescribeInstancesResponse><reservationSet><item><instancesSet>\
     <item><instanceId>i-bad-ts</instanceId><instanceType>g5.xlarge</instanceType>\
     <launchTime>not-a-timestamp</launchTime>\
     <instanceState><name>running</name></instanceState>\
     <tagSet><item><key>brender-deployment</key><value>demo</value></item>\
     <item><key>brender-worker</key><value>wrk-aaaaaaaaaaaaaaaaaaaa</value></item></tagSet></item>\
     </instancesSet></item></reservationSet></DescribeInstancesResponse>"
}

#[derive(Clone)]
struct Round3Mock {
    mode: Arc<Mutex<String>>,
    terms: Arc<Mutex<Vec<String>>>,
}

async fn handle_round3_ec2(State(st): State<Round3Mock>, body: String) -> (StatusCode, String) {
    let form = parse_form(&body);
    if form.get("Action").map(String::as_str) == Some("TerminateInstances") {
        if let Some(id) = form.get("InstanceId.1") {
            st.terms.lock().await.push(id.clone());
        }
        return (StatusCode::OK, "<TerminateInstancesResponse/>".into());
    }
    let current = st.mode.lock().await.clone();
    match current.as_str() {
        "partial_res" => (StatusCode::OK, partial_reservation_xml().into()),
        "term_no_launch" => (StatusCode::OK, terminated_without_launch_time_xml().into()),
        "dup_term_no_launch" => (StatusCode::OK, malformed_duplicate_terminated_xml().into()),
        "bad_launch_ts" => (StatusCode::OK, invalid_launch_time_xml().into()),
        "dup_attr" => (
            StatusCode::OK,
            "<DescribeInstancesResponse a=\"1\" a=\"2\"><reservationSet/></DescribeInstancesResponse>"
                .into(),
        ),
        "attr_null_char" => (
            StatusCode::OK,
            "<DescribeInstancesResponse a=\"&#0;\"><reservationSet/></DescribeInstancesResponse>"
                .into(),
        ),
        "cancel_p2" => {
            if form.get("NextToken").map(String::as_str) == Some("p2") {
                (StatusCode::OK, running_instance_xml())
            } else {
                (
                    StatusCode::OK,
                    "<DescribeInstancesResponse><nextToken>p2</nextToken><reservationSet/></DescribeInstancesResponse>"
                        .into(),
                )
            }
        }
        _ => (StatusCode::BAD_REQUEST, "<Response/>".into()),
    }
}

#[tokio::test]
async fn ec2_preserves_partial_reservations_skips_terminated_without_launch_and_paginates_cancel()
-> TestResult {
    let state = Round3Mock {
        mode: Arc::new(Mutex::new("partial_res".to_owned())),
        terms: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/identity",
            get(|| async { "gcp-oidc-jwt" }),
        )
        .route(
            "/sts/",
            post(|| async { (StatusCode::OK, sts_xml("2099-01-01T00:00:00Z", 1)) }),
        )
        .route("/ec2/", post(handle_round3_ec2))
        .with_state(state.clone());
    let base = serve(app).await?;
    let endpoints = Ec2Endpoints {
        metadata_base: base.clone(),
        sts_endpoint: format!("{base}/sts"),
        ec2_endpoint: format!("{base}/ec2"),
    };
    let compute = Ec2Compute::with_endpoints(&ec2_settings()?, "us-east-1", &endpoints)?;

    assert!(matches!(
        compute.list_active().await,
        Err(ListError::Partial { machines, .. }) if machines.len() == 1
    ));
    let w = WorkerId::try_from("wrk-aaaaaaaaaaaaaaaaaaaa")?;
    assert!(matches!(
        compute.find(&w).await,
        ComputeLookup::CouldNotLook {
            saw_a_machine: true,
            ..
        }
    ));

    *state.mode.lock().await = "term_no_launch".into();
    let listing = compute.list_active().await.map_err(|e| format!("{e:?}"))?;
    assert_eq!(listing.machines.len(), 1);
    assert_malformed_launch_time_cases(&state, &compute, &w).await?;

    *state.mode.lock().await = "cancel_p2".into();
    compute.cancel("i-run").await;
    assert_eq!(state.terms.lock().await.as_slice(), &["i-run".to_owned()]);

    *state.mode.lock().await = "dup_attr".into();
    assert!(matches!(
        compute.list_active().await,
        Err(ListError::CouldNotLook(msg)) if msg.contains("XmlParseError")
    ));
    *state.mode.lock().await = "attr_null_char".into();
    assert!(matches!(
        compute.list_active().await,
        Err(ListError::CouldNotLook(msg)) if msg.contains("XmlParseError")
    ));
    Ok(())
}

async fn assert_malformed_launch_time_cases(
    state: &Round3Mock,
    compute: &Ec2Compute,
    w: &WorkerId,
) -> TestResult {
    *state.mode.lock().await = "dup_term_no_launch".into();
    let listing = compute.list_active().await.map_err(|e| format!("{e:?}"))?;
    assert_eq!(listing.machines.len(), 1);
    assert_eq!(
        listing
            .machines
            .first()
            .map(brender_cloud::ports::Machine::execution_id),
        Some("i-live")
    );

    *state.mode.lock().await = "bad_launch_ts".into();
    assert!(matches!(
        compute.find(w).await,
        ComputeLookup::CouldNotLook {
            reason,
            saw_a_machine: true,
        } if reason == "incomplete list: ValueError"
    ));
    Ok(())
}
