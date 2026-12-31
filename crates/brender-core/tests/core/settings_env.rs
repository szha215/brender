use std::collections::BTreeMap;

use brender_core::settings::{Backend, BlobBackend, Settings, StateBackend};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn base_cloud_env() -> BTreeMap<String, String> {
    let mut env = BTreeMap::from([
        ("BRENDER_SERVER_DEPLOYMENT_NAME".into(), "demo".into()),
        (
            "BRENDER_SERVER_PUBLIC_URL".into(),
            "https://api.example.test".into(),
        ),
        ("BRENDER_SERVER_STATE_BACKEND".into(), "firestore".into()),
        ("BRENDER_SERVER_BLOB_BACKEND".into(), "gcs".into()),
        ("BRENDER_SERVER_GCP_PROJECT".into(), "demo-gcp".into()),
        (
            "BRENDER_SERVER_FIRESTORE_DATABASE".into(),
            "demo-state".into(),
        ),
        ("BRENDER_SERVER_BUCKET".into(), "demo-bucket".into()),
        (
            "BRENDER_SERVER_WORKER_SERVICE_ACCOUNT".into(),
            "worker@example.test".into(),
        ),
        (
            "BRENDER_SERVER_TICK_SERVICE_ACCOUNT".into(),
            "tick@example.test".into(),
        ),
        (
            "BRENDER_SERVER_FIRST_ADMIN_KEY_ID".into(),
            "abcdefgh2345".into(),
        ),
        ("BRENDER_SERVER_FIRST_ADMIN_KEY_HASH".into(), "a".repeat(64)),
        ("BRENDER_SERVER_DAILY_LIMIT_USD".into(), "50.25".into()),
        ("BRENDER_SERVER_MONTHLY_LIMIT_USD".into(), "250".into()),
        ("BRENDER_SERVER_TIME_ZONE".into(), "UTC".into()),
        (
            "BRENDER_SERVER_BILL_TIME_ZONE".into(),
            "America/Los_Angeles".into(),
        ),
        ("BRENDER_SERVER_LEASE_SECONDS".into(), "120".into()),
        ("BRENDER_SERVER_HEARTBEAT_SECONDS".into(), "30".into()),
        ("UNRELATED_ENV".into(), "ignored".into()),
    ]);
    add_billing_and_aws_env(&mut env);
    env
}

fn add_billing_and_aws_env(env: &mut BTreeMap<String, String>) {
    let extra = [
        ("BRENDER_SERVER_BILLING_EXPORT_PROJECT", "demo-gcp"),
        ("BRENDER_SERVER_BILLING_EXPORT_DATASET", "billing"),
        ("BRENDER_SERVER_BILLING_EXPORT_TABLE", "view"),
        ("BRENDER_SERVER_BILL_GAP_USD", "2.5"),
        (
            "BRENDER_SERVER_AWS_ROLE_ARN",
            "arn:aws:iam::123456789012:role/demo-api",
        ),
        (
            "BRENDER_SERVER_AWS_SUBNETS",
            r#"{"us-east-1":["subnet-aaaa1111","subnet-bbbb2222"]}"#,
        ),
        (
            "BRENDER_SERVER_AWS_SECURITY_GROUP",
            r#"{"us-east-1":"sg-cccc3333"}"#,
        ),
        ("BRENDER_SERVER_AWS_VCPUS", r#"{"us-east-1":16}"#),
        (
            "BRENDER_SERVER_POOLS",
            r#"[
                {"pool_id":"l4","backend":"cloudrun","region":"us-central1","gpu":"nvidia-l4","cpu":4,"memory_gib":16,"max_workers":3,"enabled":true},
                {"pool_id":"g5","backend":"ec2","region":"us-east-1","gpu":"nvidia-a10g","cpu":4,"memory_gib":16,"max_workers":2,"enabled":true,"machine_type":"g5.xlarge","usd_per_hour":"1.0614"},
                {"pool_id":"mac-1","backend":"metal","region":"local","gpu":"metal","cpu":8,"memory_gib":16,"max_workers":1,"enabled":true}
            ]"#,
        ),
    ];
    for (k, v) in extra {
        env.insert(k.into(), v.into());
    }
}

#[test]
fn settings_from_env_map_parses_full_cloud_hybrid_terraform_contract() -> TestResult {
    let env = base_cloud_env();
    let settings = Settings::from_env_map(&env)?;
    assert_eq!(settings.deployment_name, "demo");
    assert_eq!(settings.state_backend, StateBackend::Firestore);
    assert_eq!(settings.blob_backend, BlobBackend::Gcs);
    assert_eq!(settings.gcp_project.as_deref(), Some("demo-gcp"));
    assert_eq!(settings.firestore_database.as_deref(), Some("demo-state"));
    assert_eq!(settings.bucket.as_deref(), Some("demo-bucket"));
    assert_eq!(i64::from(settings.daily_limit_usd.0), 50_250_000_000);
    assert_eq!(i64::from(settings.monthly_limit_usd.0), 250_000_000_000);
    assert_eq!(i64::from(settings.bill_gap_usd.0), 2_500_000_000);
    assert_eq!(settings.lease_seconds, 120);
    assert_eq!(settings.pools.len(), 3);
    assert_eq!(settings.pool("g5").map(|p| p.backend), Some(Backend::Ec2));
    assert_eq!(
        settings.pool("mac-1").map(|p| p.backend),
        Some(Backend::Metal)
    );
    assert_eq!(settings.aws_vcpus.get("us-east-1"), Some(&16));
    Ok(())
}

#[test]
fn settings_from_toml_and_env_map_applies_env_overrides() -> TestResult {
    let base_toml = r#"
deployment_name = "localdemo"
public_url = "http://127.0.0.1:8680"
state_backend = "sqlite"
blob_backend = "localfs"
sqlite_path = "/tmp/state.sqlite3"
blob_folder = "/tmp/blobs"
daily_limit_usd = 10.5

[[pools]]
pool_id = "mac-1"
backend = "metal"
region = "local"
gpu = "metal"
cpu = 8
memory_gib = 16
max_workers = 1
enabled = true
"#;
    let overrides = BTreeMap::from([
        ("BRENDER_SERVER_DAILY_LIMIT_USD", "75.5"),
        ("BRENDER_SERVER_LEASE_SECONDS", "150"),
    ]);
    let settings = Settings::from_toml_and_env_map(Some(base_toml), &overrides)?;
    assert_eq!(settings.deployment_name, "localdemo");
    assert_eq!(i64::from(settings.daily_limit_usd.0), 75_500_000_000);
    assert_eq!(settings.lease_seconds, 150);
    Ok(())
}

#[test]
fn settings_from_env_map_rejects_bad_json_bad_int_default_db_and_unknown_fields() -> TestResult {
    let mut bad_json = base_cloud_env();
    bad_json.insert("BRENDER_SERVER_POOLS".into(), "{not json".into());
    match Settings::from_env_map(&bad_json) {
        Err(err) => assert!(err.0.contains("BRENDER_SERVER_POOLS")),
        Ok(_) => return Err("expected invalid JSON error".into()),
    }

    let mut bad_int = base_cloud_env();
    bad_int.insert("BRENDER_SERVER_LEASE_SECONDS".into(), "abc".into());
    match Settings::from_env_map(&bad_int) {
        Err(err) => assert!(err.0.contains("BRENDER_SERVER_LEASE_SECONDS")),
        Ok(_) => return Err("expected invalid integer error".into()),
    }

    let mut default_db = base_cloud_env();
    default_db.insert(
        "BRENDER_SERVER_FIRESTORE_DATABASE".into(),
        "(default)".into(),
    );
    match Settings::from_env_map(&default_db) {
        Err(err) => assert!(err.0.contains("state or blob store")),
        Ok(_) => return Err("expected default db rejection".into()),
    }

    let mut unknown = base_cloud_env();
    unknown.insert(
        "BRENDER_SERVER_NOT_A_FIELD".into(),
        "br_secret_canary".into(),
    );
    match Settings::from_env_map(&unknown) {
        Err(err) => {
            assert!(err.0.contains("unknown field"));
            assert!(!err.0.contains("br_secret_canary"));
        }
        Ok(_) => return Err("expected unknown field rejection".into()),
    }
    Ok(())
}
