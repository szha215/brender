use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use brender_cloud::billing::{BigQueryBilling, DEPLOYMENT_LABEL, POOL_LABEL};
use brender_cloud::google_auth::GoogleAuth;
use brender_cloud::ports::{BillReader, CloudError};
use brender_core::models::{BillPart, UtcTime};
use brender_core::settings::Settings;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn billing_settings(
    gcp_proj: &str,
    export_proj: &str,
) -> Result<Settings, Box<dyn std::error::Error>> {
    let toml = r#"
deployment_name = "demo"
public_url = "https://api.example.test"
state_backend = "sqlite"
blob_backend = "localfs"
sqlite_path = "/tmp/state.db"
blob_folder = "/tmp/blobs"
bill_time_zone = "America/Los_Angeles"
bill_max_scan_bytes = 50000000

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
    settings.gcp_project = Some(gcp_proj.into());
    settings.firestore_database = Some("demo-db".into());
    settings.billing_export_project = Some(export_proj.into());
    settings.billing_export_dataset = Some("billing_ds".into());
    settings.billing_export_table = Some("billing_view".into());
    Ok(settings)
}

async fn serve(app: Router) -> Result<String, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(format!("http://{addr}"))
}

fn billing_schema(include_project_col: bool) -> Value {
    let mut fields = vec![
        json!({"name": "service", "type": "RECORD", "fields": [{"name": "description", "type": "STRING"}]}),
        json!({"name": "sku", "type": "RECORD", "fields": [{"name": "description", "type": "STRING"}]}),
        json!({"name": "usage_start_time", "type": "TIMESTAMP"}),
        json!({"name": "export_time", "type": "TIMESTAMP"}),
        json!({"name": "currency", "type": "STRING"}),
        json!({"name": "currency_conversion_rate", "type": "FLOAT"}),
        json!({"name": "cost", "type": "FLOAT"}),
        json!({"name": "cost_at_list", "type": "FLOAT"}),
        json!({"name": "cost_type", "type": "STRING"}),
        json!({"name": "resource", "type": "RECORD", "fields": [{"name": "name", "type": "STRING"}]}),
        json!({"name": "labels", "type": "RECORD", "mode": "REPEATED", "fields": [{"name": "key", "type": "STRING"}, {"name": "value", "type": "STRING"}]}),
        json!({"name": "credits", "type": "RECORD", "mode": "REPEATED", "fields": [{"name": "amount", "type": "FLOAT"}]}),
    ];
    if include_project_col {
        fields.push(json!({"name": "project", "type": "RECORD", "fields": [{"name": "id", "type": "STRING"}]}));
    }
    json!({"fields": fields})
}

struct RowSpec<'a> {
    service: &'a str,
    sku: &'a str,
    usage_start: &'a str,
    export_time: &'a str,
    currency: &'a str,
    rate: Option<&'a str>,
    cost: &'a str,
    cost_at_list: Option<&'a str>,
    cost_type: &'a str,
    resource_name: Option<&'a str>,
    labels: &'a [(&'a str, &'a str)],
    credits: &'a [&'a str],
}

fn make_row(spec: &RowSpec<'_>) -> Value {
    let labels: Vec<Value> = spec
        .labels
        .iter()
        .map(|(k, v)| json!({"v": {"f": [{"v": k}, {"v": v}]}}))
        .collect();
    let credits: Vec<Value> = spec
        .credits
        .iter()
        .map(|a| json!({"v": {"f": [{"v": a}]}}))
        .collect();
    let resource = spec
        .resource_name
        .map_or(Value::Null, |n| json!({"f": [{"v": n}]}));
    json!({
        "f": [
            {"v": {"f": [{"v": spec.service}]}},
            {"v": {"f": [{"v": spec.sku}]}},
            {"v": spec.usage_start},
            {"v": spec.export_time},
            {"v": spec.currency},
            {"v": spec.rate},
            {"v": spec.cost},
            {"v": spec.cost_at_list},
            {"v": spec.cost_type},
            {"v": resource},
            {"v": labels},
            {"v": credits},
        ]
    })
}

fn page_one_rows() -> Vec<Value> {
    vec![
        make_row(&RowSpec {
            service: "Cloud Run",
            sku: "NVIDIA L4 GPU time",
            usage_start: "1767168000",
            export_time: "2026-12-31T10:00:00Z",
            currency: "USD",
            rate: Some("1"),
            cost: "0.1",
            cost_at_list: Some("0.10000000000000000001"),
            cost_type: "regular",
            resource_name: None,
            labels: &[(DEPLOYMENT_LABEL, "demo"), (POOL_LABEL, "l4")],
            credits: &["-0.02", "-0.03"],
        }),
        make_row(&RowSpec {
            service: "Cloud Run",
            sku: "NVIDIA L4 GPU time",
            usage_start: "2025-12-31T08:05:00Z",
            export_time: "2026-12-31T12:00:00Z",
            currency: "USD",
            rate: Some("1"),
            cost: "0.2",
            cost_at_list: Some("0.20000000000000000002"),
            cost_type: "regular",
            resource_name: None,
            labels: &[(DEPLOYMENT_LABEL, "demo"), (POOL_LABEL, "l4")],
            credits: &[],
        }),
        make_row(&RowSpec {
            service: "Cloud Run",
            sku: "Foreign deployment GPU",
            usage_start: "2025-12-31T08:05:00Z",
            export_time: "2026-12-31T12:00:00Z",
            currency: "USD",
            rate: Some("1"),
            cost: "99.0",
            cost_at_list: Some("99.0"),
            cost_type: "regular",
            resource_name: None,
            labels: &[(DEPLOYMENT_LABEL, "other")],
            credits: &[],
        }),
    ]
}

fn page_two_rows() -> Vec<Value> {
    vec![
        make_row(&RowSpec {
            service: "Cloud Firestore",
            sku: "Document Reads",
            usage_start: "2025-12-31T08:10:00Z",
            export_time: "2026-12-31T11:00:00Z",
            currency: "USD",
            rate: Some("1"),
            cost: "0.05",
            cost_at_list: Some("0.05"),
            cost_type: "regular",
            resource_name: Some("databases/demo-db"),
            labels: &[],
            credits: &[],
        }),
        make_row(&RowSpec {
            service: "Cloud Build",
            sku: "Build time",
            usage_start: "2025-12-31T08:10:00Z",
            export_time: "2026-12-31T11:00:00Z",
            currency: "NZD",
            rate: Some("1.65"),
            cost: "1.25",
            cost_at_list: None,
            cost_type: "regular",
            resource_name: None,
            labels: &[],
            credits: &[],
        }),
        make_row(&RowSpec {
            service: "Cloud Run",
            sku: "Sales Tax",
            usage_start: "2025-12-31T08:10:00Z",
            export_time: "2026-12-31T11:00:00Z",
            currency: "USD",
            rate: Some("1"),
            cost: "0.07",
            cost_at_list: None,
            cost_type: "tax",
            resource_name: None,
            labels: &[(DEPLOYMENT_LABEL, "demo"), (POOL_LABEL, "l4")],
            credits: &[],
        }),
    ]
}

fn assert_query_request(req: &Value) -> TestResult {
    assert_eq!(req.get("useLegacySql"), Some(&json!(false)));
    assert_eq!(req.get("maximumBytesBilled"), Some(&json!("50000000")));
    let timeout_ms = req
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .ok_or("missing timeoutMs")?;
    assert!((1..=30_000).contains(&timeout_ms));
    let params = req
        .get("queryParameters")
        .and_then(Value::as_array)
        .ok_or("missing queryParameters")?;
    assert_eq!(
        params.first().and_then(|v| v.get("name")),
        Some(&json!("start"))
    );
    assert_eq!(
        params
            .first()
            .and_then(|v| v.get("parameterValue"))
            .and_then(|v| v.get("value")),
        Some(&json!("2025-12-30T00:00:00.123456Z"))
    );
    assert_eq!(
        params.get(1).and_then(|v| v.get("name")),
        Some(&json!("end"))
    );
    assert_eq!(
        params
            .get(1)
            .and_then(|v| v.get("parameterValue"))
            .and_then(|v| v.get("value")),
        Some(&json!("2026-12-31T23:00:00.987654Z"))
    );
    Ok(())
}

fn assert_aggregated_lines(
    days: &BTreeMap<String, Vec<brender_core::models::BillLine>>,
) -> TestResult {
    let lines = days.get("2025-12-31").ok_or("missing LA bill day")?;
    assert_eq!(lines.len(), 4);
    let gpu = lines
        .iter()
        .find(|l| l.part == BillPart::Gpu)
        .ok_or("missing gpu line")?;
    assert_eq!(gpu.rows, 2);
    assert_eq!(gpu.cost_amount, "0.3");
    assert_eq!(gpu.list_amount, "0.30000000000000000003");
    assert_eq!(gpu.credit_amount, "-0.05");
    assert_eq!(gpu.pool_id.as_deref(), Some("l4"));
    assert!(!gpu.project_wide);
    assert_eq!(gpu.read_at, Some("2026-12-31T12:00:00Z".parse()?));

    let db_line = lines
        .iter()
        .find(|l| l.item.contains("Cloud Firestore"))
        .ok_or("missing db line")?;
    assert!(!db_line.project_wide);

    let build_line = lines
        .iter()
        .find(|l| l.item.starts_with("No list price: Cloud Build"))
        .ok_or("missing build line")?;
    assert!(build_line.project_wide);
    assert_eq!(build_line.per_usd, None);
    assert_eq!(build_line.list_amount, "1.25");

    let tax_line = lines
        .iter()
        .find(|l| l.item.starts_with("Tax: Cloud Run"))
        .ok_or("missing tax line")?;
    assert_eq!(tax_line.list_amount, "0");
    assert_eq!(tax_line.part, BillPart::Other);
    Ok(())
}

#[tokio::test]
async fn billing_paginates_verifies_params_and_aggregates_exact_decimals() -> TestResult {
    let captured_req = Arc::new(Mutex::new(Option::<Value>::None));
    let query_route = format!("/bigquery/v2/{}/bq-proj/queries", "projects");
    let results_route = format!("/bigquery/v2/{}/bq-proj/queries/job-99", "projects");
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(
            &query_route,
            post(
                |State(cap): State<Arc<Mutex<Option<Value>>>>, Json(body): Json<Value>| async move {
                    *cap.lock().await = Some(body);
                    Json(json!({
                        "jobReference": {"jobId": "job-99", "location": "US"},
                        "jobComplete": false
                    }))
                },
            ),
        )
        .route(
            &results_route,
            get(|Query(q): Query<BTreeMap<String, String>>| async move {
                if q.get("pageToken").map(String::as_str) == Some("tok2") {
                    Json(json!({"jobComplete": true, "rows": page_two_rows()}))
                } else {
                    Json(json!({
                        "jobComplete": true,
                        "schema": billing_schema(false),
                        "rows": page_one_rows(),
                        "pageToken": "tok2"
                    }))
                }
            }),
        )
        .with_state(captured_req.clone());
    let base = serve(app).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let reader = BigQueryBilling::with_api_base(
        &billing_settings("bq-proj", "export-proj")?,
        auth,
        &format!("{base}/bigquery/v2"),
    )?;

    let start: UtcTime = "2025-12-30T00:00:00.123456789Z".parse()?;
    let read_at: UtcTime = "2026-12-31T23:00:00.987654321Z".parse()?;
    let days = reader.read_bill_days(start, read_at).await?;

    let req = captured_req
        .lock()
        .await
        .clone()
        .ok_or("missing query req")?;
    assert_query_request(&req)?;
    assert_aggregated_lines(&days)
}

#[tokio::test]
async fn billing_rejects_unfiltered_project_column_and_redacts_errors() -> TestResult {
    let query_route = format!("/bigquery/v2/{}/secret-billing-proj/queries", "projects");
    let fail_mode = Arc::new(Mutex::new("project_col".to_owned()));
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(
            &query_route,
            post(|State(mode): State<Arc<Mutex<String>>>| async move {
                if *mode.lock().await == "project_col" {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "jobComplete": true,
                            "schema": billing_schema(true),
                            "rows": []
                        })),
                    )
                } else {
                    (
                        StatusCode::FORBIDDEN,
                        Json(json!({"error": {"message": "Access Denied: secret-billing-proj / secret-export-proj"}})),
                    )
                }
            }),
        )
        .with_state(fail_mode.clone());
    let base = serve(app).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let reader = BigQueryBilling::with_api_base(
        &billing_settings("secret-billing-proj", "secret-export-proj")?,
        auth,
        &format!("{base}/bigquery/v2"),
    )?;
    let t0: UtcTime = "2026-12-01T00:00:00Z".parse()?;
    let t1: UtcTime = "2026-12-02T00:00:00Z".parse()?;

    match reader.read_bill_days(t0, t1).await {
        Err(CloudError::BillUnavailable(msg)) => {
            assert_eq!(
                msg,
                "this is the export itself and not the view of one project"
            );
        }
        other => return Err(format!("expected BillUnavailable, got {other:?}").into()),
    }

    *fail_mode.lock().await = "http_403".into();
    match reader.read_bill_days(t0, t1).await {
        Err(CloudError::BillUnavailable(msg)) => {
            assert_eq!(msg, "HTTP 403");
            assert!(!msg.contains("secret-billing-proj"));
            assert!(!msg.contains("secret-export-proj"));
        }
        other => return Err(format!("expected BillUnavailable, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn billing_rejects_invalid_table_name_and_remote_http_endpoint() -> TestResult {
    let auth = GoogleAuth::metadata()?;
    let mut bad_table = billing_settings("bq-proj", "export-proj")?;
    bad_table.billing_export_table = Some("tbl; DROP TABLE x".into());
    assert!(matches!(
        BigQueryBilling::new(&bad_table, auth.clone()),
        Err(CloudError::Config(_))
    ));

    let good = billing_settings("bq-proj", "export-proj")?;
    assert!(matches!(
        BigQueryBilling::with_api_base(&good, auth, "http://bigquery.example.test/bigquery/v2"),
        Err(CloudError::Config(_))
    ));
    Ok(())
}

fn exact_i64_row_json() -> Value {
    json!({
        "f": [
            {"v": {"f": [{"v": "Cloud Run"}]}},
            {"v": {"f": [{"v": "NVIDIA L4 GPU"}]}},
            {"v": "2025-12-31T08:00:00Z"},
            {"v": "2026-12-31T10:00:00Z"},
            {"v": "USD"},
            {"v": 1},
            {"v": 9_007_199_254_740_993_i64},
            {"v": 9_007_199_254_740_993_i64},
            {"v": "regular"},
            {"v": null},
            {"v": [{"v": {"f": [{"v": DEPLOYMENT_LABEL}, {"v": "demo"}]}}, {"v": {"f": [{"v": POOL_LABEL}, {"v": "l4"}]}}]},
            {"v": []},
        ]
    })
}

async fn handle_edge_results(State(m): State<Arc<Mutex<String>>>) -> Json<Value> {
    let row = if *m.lock().await == "bad_exp" {
        make_row(&RowSpec {
            service: "Cloud Run",
            sku: "NVIDIA L4 GPU",
            usage_start: "2025-12-31T08:00:00Z",
            export_time: "2026-12-31T10:00:00Z",
            currency: "USD",
            rate: Some("1"),
            cost: "1e500",
            cost_at_list: Some("1"),
            cost_type: "regular",
            resource_name: None,
            labels: &[(DEPLOYMENT_LABEL, "demo"), (POOL_LABEL, "l4")],
            credits: &[],
        })
    } else {
        exact_i64_row_json()
    };
    Json(json!({
        "jobComplete": true,
        "schema": billing_schema(false),
        "rows": [row]
    }))
}

#[tokio::test]
async fn billing_handles_errors_missing_job_complete_exact_i64_and_exponent_bounds() -> TestResult {
    let mode = Arc::new(Mutex::new("errors".to_owned()));
    let query_route = format!("/bigquery/v2/{}/bq-proj/queries", "projects");
    let results_route = format!("/bigquery/v2/{}/bq-proj/queries/job-77", "projects");
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(
            &query_route,
            post(|State(m): State<Arc<Mutex<String>>>| async move {
                if *m.lock().await == "errors" {
                    Json(json!({
                        "jobComplete": true,
                        "errors": [{"reason": "invalidQuery", "message": "secret-project-leak"}]
                    }))
                } else {
                    Json(json!({"jobReference": {"jobId": "job-77"}}))
                }
            }),
        )
        .route(&results_route, get(handle_edge_results))
        .with_state(mode.clone());
    let base = serve(app).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let reader = BigQueryBilling::with_api_base(
        &billing_settings("bq-proj", "export-proj")?,
        auth,
        &format!("{base}/bigquery/v2"),
    )?;
    let t0: UtcTime = "2025-12-30T00:00:00Z".parse()?;
    let t1: UtcTime = "2026-12-31T23:00:00Z".parse()?;

    assert!(matches!(
        reader.read_bill_days(t0, t1).await,
        Err(CloudError::BillUnavailable(msg)) if msg == "QueryError"
    ));

    *mode.lock().await = "exact_i64".into();
    let days = reader.read_bill_days(t0, t1).await?;
    let line = days
        .get("2025-12-31")
        .and_then(|v| v.first())
        .ok_or("missing line")?;
    assert_eq!(line.cost_amount, "9007199254740993");
    assert_eq!(line.list_amount, "9007199254740993");

    *mode.lock().await = "bad_exp".into();
    assert!(matches!(
        reader.read_bill_days(t0, t1).await,
        Err(CloudError::BillUnavailable(msg)) if msg == "InvalidAmount"
    ));
    Ok(())
}

async fn handle_incomplete_or_neg_shift(
    State((m, _)): State<(Arc<Mutex<String>>, Arc<std::sync::atomic::AtomicUsize>)>,
) -> Json<Value> {
    let mode = m.lock().await.clone();
    if mode == "neg_shift" || mode == "neg_shift_e41" || mode == "round_e41" {
        let amount = match mode.as_str() {
            "neg_shift" => format!("{}e-1", "9".repeat(210)),
            "neg_shift_e41" => format!("{}e-41", "9".repeat(202)),
            _ => "6e-41".to_owned(),
        };
        return Json(json!({
            "jobComplete": true,
            "schema": billing_schema(false),
            "rows": [make_row(&RowSpec {
                service: "Cloud Run",
                sku: "NVIDIA L4 GPU",
                usage_start: "2025-12-31T08:00:00Z",
                export_time: "2026-12-31T10:00:00Z",
                currency: "USD",
                rate: Some("1"),
                cost: &amount,
                cost_at_list: Some("1"),
                cost_type: "regular",
                resource_name: None,
                labels: &[(DEPLOYMENT_LABEL, "demo"), (POOL_LABEL, "l4")],
                credits: &[],
            })]
        }));
    }
    Json(json!({
        "jobReference": {"jobId": "job-88"},
        "jobComplete": true,
        "schema": billing_schema(false),
        "rows": page_one_rows(),
        "pageToken": "tok2"
    }))
}

#[tokio::test]
async fn billing_rejects_incomplete_paginated_page_and_oversized_negative_shift_decimal()
-> TestResult {
    let mode = Arc::new(Mutex::new("incomplete_p2".to_owned()));
    let page_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let query_route = format!("/bigquery/v2/{}/bq-proj/queries", "projects");
    let results_route = format!("/bigquery/v2/{}/bq-proj/queries/job-88", "projects");
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|| async { Json(json!({"access_token": "tok", "expires_in": 3600})) }),
        )
        .route(&query_route, post(handle_incomplete_or_neg_shift))
        .route(
            &results_route,
            get(
                |State((_, calls)): State<(
                    Arc<Mutex<String>>,
                    Arc<std::sync::atomic::AtomicUsize>,
                )>| async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Json(json!({"rows": page_two_rows()}))
                },
            ),
        )
        .with_state((mode.clone(), page_calls.clone()));
    let base = serve(app).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    let reader = BigQueryBilling::with_api_base(
        &billing_settings("bq-proj", "export-proj")?,
        auth,
        &format!("{base}/bigquery/v2"),
    )?;
    let t0: UtcTime = "2025-12-30T00:00:00Z".parse()?;
    let t1: UtcTime = "2026-12-31T23:00:00Z".parse()?;

    assert!(matches!(
        reader.read_bill_days(t0, t1).await,
        Err(CloudError::BillUnavailable(msg)) if msg == "IncompletePage"
    ));
    assert_eq!(page_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    *mode.lock().await = "neg_shift".into();
    assert!(matches!(
        reader.read_bill_days(t0, t1).await,
        Err(CloudError::BillUnavailable(msg)) if msg == "InvalidAmount"
    ));

    *mode.lock().await = "neg_shift_e41".into();
    assert!(matches!(
        reader.read_bill_days(t0, t1).await,
        Err(CloudError::BillUnavailable(msg)) if msg == "InvalidAmount"
    ));

    *mode.lock().await = "round_e41".into();
    let days = reader.read_bill_days(t0, t1).await?;
    let line = days
        .get("2025-12-31")
        .and_then(|v| v.first())
        .ok_or("missing rounded e-41 line")?;
    assert_eq!(line.cost_amount, format!("0.{}1", "0".repeat(39)));
    Ok(())
}
