use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use brender_core::models::{BillLine, BillPart, UtcTime};
use brender_core::settings::Settings;
use brender_protocol::types::PoolId;
use jiff::tz::{TimeZone, TimeZoneDatabase};
use regex_lite::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::decimal::FixedDecimal;
use crate::google_auth::GoogleAuth;
use crate::hex::uri_encode;
use crate::http::{build_client, read_json_bounded, validate_endpoint};
use crate::ports::{BillReader, BoxFuture, CloudError};

pub const DEPLOYMENT_LABEL: &str = "brender-deployment";
pub const POOL_LABEL: &str = "brender-pool";
pub const DEFAULT_API_BASE: &str = "https://bigquery.googleapis.com/bigquery/v2";
const MOST_SECONDS: u64 = 30;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(MOST_SECONDS);
const MAX_BIGQUERY_PAGE_BYTES: usize = 32 * 1024 * 1024;
const INITIAL_POLL_BACKOFF: Duration = Duration::from_millis(50);
const MAX_POLL_BACKOFF: Duration = Duration::from_millis(500);
const UNLABELLED_SERVICES: &[&str] = &[
    "App Engine",
    "Cloud Build",
    "Cloud Firestore",
    "Cloud Scheduler",
];
const DATABASE_SERVICES: &[&str] = &["App Engine", "Cloud Firestore"];

#[derive(Clone)]
pub struct BigQueryBilling {
    gcp_project: String,
    deployment_name: String,
    firestore_database: Option<String>,
    table: String,
    bill_time_zone: TimeZone,
    max_scan_bytes: u64,
    api_base: String,
    auth: GoogleAuth,
    http: Client,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QueryRequest<'a> {
    query: String,
    use_legacy_sql: bool,
    maximum_bytes_billed: String,
    timeout_ms: u64,
    parameter_mode: &'static str,
    query_parameters: [QueryParameter<'a>; 2],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QueryParameter<'a> {
    name: &'static str,
    parameter_type: ParameterType<'a>,
    parameter_value: ParameterValue,
}

#[derive(Serialize)]
struct ParameterType<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
}

#[derive(Serialize)]
struct ParameterValue {
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobReference {
    job_id: Option<String>,
    location: Option<String>,
}

#[derive(Deserialize, Clone)]
struct TableFieldSchema {
    name: String,
    #[serde(rename = "type")]
    field_type: Option<String>,
    mode: Option<String>,
    #[serde(default)]
    fields: Vec<TableFieldSchema>,
}

#[derive(Deserialize)]
struct TableSchema {
    #[serde(default)]
    fields: Vec<TableFieldSchema>,
}

#[derive(Deserialize)]
struct TableCell {
    v: Option<Value>,
}

#[derive(Deserialize)]
struct TableRow {
    #[serde(default)]
    f: Vec<TableCell>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueryResponse {
    job_reference: Option<JobReference>,
    job_complete: Option<bool>,
    schema: Option<TableSchema>,
    #[serde(default)]
    rows: Vec<TableRow>,
    page_token: Option<String>,
    #[serde(default)]
    errors: Vec<Value>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct LineGroup {
    day: String,
    item: String,
    part_rank: u8,
    pool_id: Option<String>,
    project_wide: bool,
    currency: String,
    per_usd: Option<String>,
}

struct GroupAccumulator {
    part: BillPart,
    listed: FixedDecimal,
    cost: FixedDecimal,
    credit: FixedDecimal,
    rows: u64,
}

impl BigQueryBilling {
    pub fn new(settings: &Settings, auth: GoogleAuth) -> Result<Self, CloudError> {
        Self::with_api_base(settings, auth, DEFAULT_API_BASE)
    }

    pub fn with_api_base(
        settings: &Settings,
        auth: GoogleAuth,
        api_base: &str,
    ) -> Result<Self, CloudError> {
        let gcp_project = settings
            .gcp_project
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CloudError::Config("gcp_project is needed".into()))?;
        let (Some(exp_proj), Some(exp_ds), Some(exp_tbl)) = (
            settings.billing_export_project.as_deref(),
            settings.billing_export_dataset.as_deref(),
            settings.billing_export_table.as_deref(),
        ) else {
            return Err(CloudError::Config(
                "the place of the billing export is not a table name".into(),
            ));
        };
        let table = format!("{exp_proj}.{exp_ds}.{exp_tbl}");
        if !is_valid_table(&table) {
            return Err(CloudError::Config(
                "the place of the billing export is not a table name".into(),
            ));
        }
        let bill_time_zone = TimeZoneDatabase::bundled()
            .get(&settings.bill_time_zone)
            .map_err(|_| CloudError::Config("unknown bill_time_zone".into()))?;
        validate_endpoint(api_base, false)?;
        let http = build_client(CONNECT_TIMEOUT, REQUEST_TIMEOUT)?;
        Ok(Self {
            gcp_project: gcp_project.to_owned(),
            deployment_name: settings.deployment_name.clone(),
            firestore_database: settings.firestore_database.clone(),
            table,
            bill_time_zone,
            max_scan_bytes: settings.bill_max_scan_bytes,
            api_base: api_base.trim_end_matches('/').to_owned(),
            auth,
            http,
        })
    }

    async fn read_impl(
        &self,
        start: UtcTime,
        read_at: UtcTime,
    ) -> Result<BTreeMap<String, Vec<BillLine>>, CloudError> {
        let deadline = Instant::now() + Duration::from_secs(MOST_SECONDS);
        let first = self.start_query(start, read_at, deadline).await?;
        let completed = self.poll_until_complete(first, deadline).await?;
        let (schema, raw_rows) = self.paginate_results(completed, deadline).await?;
        if schema.iter().any(|field| field.name == "project") {
            return Err(CloudError::BillUnavailable(
                "this is the export itself and not the view of one project".into(),
            ));
        }
        let mut decoded = Vec::with_capacity(raw_rows.len());
        for row in raw_rows {
            decoded.push(decode_row(&schema, &row)?);
        }
        aggregate_rows(
            &decoded,
            &self.deployment_name,
            self.firestore_database.as_deref(),
            &self.bill_time_zone,
            read_at,
        )
    }

    async fn bearer_with_deadline(
        &self,
        deadline: Instant,
    ) -> Result<brender_protocol::types::SecretString, CloudError> {
        let remaining = remaining_budget(deadline)?;
        tokio::time::timeout(remaining, self.auth.access_token())
            .await
            .map_err(|_| CloudError::BillUnavailable("Timeout".into()))?
            .map_err(|_| CloudError::BillUnavailable("AuthError".into()))
    }

    fn build_query_request(
        &self,
        start: UtcTime,
        read_at: UtcTime,
        remaining: Duration,
    ) -> QueryRequest<'static> {
        let query = format!(
            "SELECT * FROM `{}` WHERE usage_start_time >= @start AND usage_start_time < @end",
            self.table
        );
        let timeout_ms = u64::try_from(remaining.as_millis())
            .unwrap_or(MOST_SECONDS * 1000)
            .clamp(1, MOST_SECONDS * 1000);
        QueryRequest {
            query,
            use_legacy_sql: false,
            maximum_bytes_billed: self.max_scan_bytes.to_string(),
            timeout_ms,
            parameter_mode: "NAMED",
            query_parameters: [
                QueryParameter {
                    name: "start",
                    parameter_type: ParameterType { kind: "TIMESTAMP" },
                    parameter_value: ParameterValue {
                        value: format_bq_timestamp(start),
                    },
                },
                QueryParameter {
                    name: "end",
                    parameter_type: ParameterType { kind: "TIMESTAMP" },
                    parameter_value: ParameterValue {
                        value: format_bq_timestamp(read_at),
                    },
                },
            ],
        }
    }

    async fn start_query(
        &self,
        start: UtcTime,
        read_at: UtcTime,
        deadline: Instant,
    ) -> Result<QueryResponse, CloudError> {
        let token = self.bearer_with_deadline(deadline).await?;
        let remaining = remaining_budget(deadline)?;
        let body = self.build_query_request(start, read_at, remaining);
        let url = format!(
            "{}/{}/{}/queries",
            self.api_base,
            "projects",
            uri_encode(&self.gcp_project, true)
        );
        let resp = self
            .http
            .post(url)
            .timeout(remaining)
            .bearer_auth(token.expose())
            .json(&body)
            .send()
            .await
            .map_err(|err| CloudError::BillUnavailable(classify_reqwest_error(&err).into()))?;
        read_query_response(resp, deadline).await
    }

    async fn poll_until_complete(
        &self,
        first: QueryResponse,
        deadline: Instant,
    ) -> Result<QueryResponse, CloudError> {
        if first.job_complete == Some(true) {
            return Ok(first);
        }
        let job_id = first
            .job_reference
            .as_ref()
            .and_then(|r| r.job_id.clone())
            .ok_or_else(|| CloudError::BillUnavailable("MissingJobReference".into()))?;
        let location = first
            .job_reference
            .as_ref()
            .and_then(|r| r.location.clone());
        let mut backoff = INITIAL_POLL_BACKOFF;
        loop {
            let page = self
                .fetch_query_results(&job_id, location.as_deref(), "", deadline)
                .await?;
            if page.job_complete == Some(true) {
                return Ok(QueryResponse {
                    job_reference: page.job_reference.or(first.job_reference),
                    ..page
                });
            }
            let wait = backoff.min(remaining_budget(deadline)?);
            tokio::time::sleep(wait).await;
            backoff = (backoff.saturating_mul(2)).min(MAX_POLL_BACKOFF);
        }
    }

    async fn paginate_results(
        &self,
        completed: QueryResponse,
        deadline: Instant,
    ) -> Result<(Vec<TableFieldSchema>, Vec<TableRow>), CloudError> {
        let job_id = completed
            .job_reference
            .as_ref()
            .and_then(|r| r.job_id.clone());
        let location = completed
            .job_reference
            .as_ref()
            .and_then(|r| r.location.clone());
        let mut schema = completed.schema.map(|s| s.fields);
        let mut rows = completed.rows;
        let mut page_token = completed.page_token.unwrap_or_default();
        let mut seen_tokens = BTreeSet::new();
        while !page_token.is_empty() {
            let Some(ref id) = job_id else {
                return Err(CloudError::BillUnavailable("MissingJobReference".into()));
            };
            if !seen_tokens.insert(page_token.clone()) {
                return Err(CloudError::BillUnavailable("PaginationLoop".into()));
            }
            let page = self
                .fetch_query_results(id, location.as_deref(), &page_token, deadline)
                .await?;
            if page.job_complete != Some(true) {
                return Err(CloudError::BillUnavailable("IncompletePage".into()));
            }
            if schema.is_none() {
                schema = page.schema.map(|s| s.fields);
            }
            rows.extend(page.rows);
            page_token = page.page_token.unwrap_or_default();
        }
        let fields = schema.ok_or_else(|| CloudError::BillUnavailable("MissingSchema".into()))?;
        Ok((fields, rows))
    }

    async fn fetch_query_results(
        &self,
        job_id: &str,
        location: Option<&str>,
        page_token: &str,
        deadline: Instant,
    ) -> Result<QueryResponse, CloudError> {
        let token = self.bearer_with_deadline(deadline).await?;
        let remaining = remaining_budget(deadline)?;
        let timeout_ms = u64::try_from(remaining.as_millis())
            .unwrap_or(MOST_SECONDS * 1000)
            .clamp(1, MOST_SECONDS * 1000);
        let mut url = format!(
            "{}/{}/{}/queries/{}?timeoutMs={timeout_ms}",
            self.api_base,
            "projects",
            uri_encode(&self.gcp_project, true),
            uri_encode(job_id, true)
        );
        if let Some(loc) = location
            && !loc.is_empty()
        {
            url.push_str("&location=");
            url.push_str(&uri_encode(loc, true));
        }
        if !page_token.is_empty() {
            url.push_str("&pageToken=");
            url.push_str(&uri_encode(page_token, true));
        }
        let resp = self
            .http
            .get(url)
            .timeout(remaining)
            .bearer_auth(token.expose())
            .send()
            .await
            .map_err(|err| CloudError::BillUnavailable(classify_reqwest_error(&err).into()))?;
        read_query_response(resp, deadline).await
    }
}

fn remaining_budget(deadline: Instant) -> Result<Duration, CloudError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| CloudError::BillUnavailable("Timeout".into()))
}

async fn read_query_response(
    resp: reqwest::Response,
    deadline: Instant,
) -> Result<QueryResponse, CloudError> {
    if !resp.status().is_success() {
        return Err(CloudError::BillUnavailable(format!(
            "HTTP {}",
            resp.status().as_u16()
        )));
    }
    let remaining = remaining_budget(deadline)?;
    let parsed: QueryResponse =
        tokio::time::timeout(remaining, read_json_bounded(resp, MAX_BIGQUERY_PAGE_BYTES))
            .await
            .map_err(|_| CloudError::BillUnavailable("Timeout".into()))?
            .map_err(|kind| CloudError::BillUnavailable(kind.into()))?;
    if !parsed.errors.is_empty() {
        return Err(CloudError::BillUnavailable("QueryError".into()));
    }
    Ok(parsed)
}

impl BillReader for BigQueryBilling {
    fn read_bill_days(
        &self,
        start: UtcTime,
        read_at: UtcTime,
    ) -> BoxFuture<'_, Result<BTreeMap<String, Vec<BillLine>>, CloudError>> {
        Box::pin(self.read_impl(start, read_at))
    }
}

fn format_bq_timestamp(ts: UtcTime) -> String {
    let dt = TimeZone::UTC.to_datetime(ts);
    let micros = ts.subsec_nanosecond().max(0) / 1_000;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        micros
    )
}

fn is_valid_table(table: &str) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]+\.[A-Za-z0-9_]+\.[A-Za-z0-9_]+$").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(table))
}

fn decode_row(
    fields: &[TableFieldSchema],
    row: &TableRow,
) -> Result<BTreeMap<String, Value>, CloudError> {
    if row.f.len() != fields.len() {
        return Err(CloudError::BillUnavailable("RowColumnMismatch".into()));
    }
    let mut map = BTreeMap::new();
    for (field, cell) in fields.iter().zip(&row.f) {
        let val = decode_cell(field, cell.v.as_ref())?;
        map.insert(field.name.clone(), val);
    }
    Ok(map)
}

fn decode_cell(field: &TableFieldSchema, raw: Option<&Value>) -> Result<Value, CloudError> {
    let Some(val) = raw else {
        return Ok(Value::Null);
    };
    if val.is_null() {
        return Ok(Value::Null);
    }
    let repeated = field
        .mode
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case("REPEATED"));
    if repeated {
        let items = val
            .as_array()
            .ok_or_else(|| CloudError::BillUnavailable("InvalidRepeatedField".into()))?;
        let mut out = Vec::with_capacity(items.len());
        let scalar_field = TableFieldSchema {
            name: field.name.clone(),
            field_type: field.field_type.clone(),
            mode: Some("NULLABLE".into()),
            fields: field.fields.clone(),
        };
        for item in items {
            let inner = item.get("v");
            out.push(decode_cell(&scalar_field, inner)?);
        }
        return Ok(Value::Array(out));
    }
    let is_record = field
        .field_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("RECORD") || t.eq_ignore_ascii_case("STRUCT"));
    if is_record {
        let cells = val
            .get("f")
            .and_then(Value::as_array)
            .ok_or_else(|| CloudError::BillUnavailable("InvalidRecordField".into()))?;
        if cells.len() != field.fields.len() {
            return Err(CloudError::BillUnavailable("RecordColumnMismatch".into()));
        }
        let mut obj = serde_json::Map::new();
        for (sub_field, sub_cell) in field.fields.iter().zip(cells) {
            let decoded = decode_cell(sub_field, sub_cell.get("v"))?;
            obj.insert(sub_field.name.clone(), decoded);
        }
        return Ok(Value::Object(obj));
    }
    Ok(val.clone())
}

fn aggregate_rows(
    rows: &[BTreeMap<String, Value>],
    deployment_name: &str,
    firestore_database: Option<&str>,
    zone: &TimeZone,
    read_at: UtcTime,
) -> Result<BTreeMap<String, Vec<BillLine>>, CloudError> {
    let effective_read_at = compute_effective_read_at(rows, read_at)?;
    let mut groups: BTreeMap<LineGroup, GroupAccumulator> = BTreeMap::new();
    for row in rows {
        process_row(row, deployment_name, firestore_database, zone, &mut groups)?;
    }
    let mut days: BTreeMap<String, Vec<BillLine>> = BTreeMap::new();
    for (group, acc) in groups {
        let line = BillLine {
            day: group.day.clone(),
            item: group.item,
            part: acc.part,
            pool_id: group.pool_id,
            project_wide: group.project_wide,
            currency: group.currency,
            per_usd: group.per_usd,
            list_amount: acc.listed.format_trimmed(),
            cost_amount: acc.cost.format_trimmed(),
            credit_amount: acc.credit.format_trimmed(),
            rows: acc.rows,
            read_at: Some(effective_read_at),
        };
        days.entry(group.day).or_default().push(line);
    }
    Ok(days)
}

fn compute_effective_read_at(
    rows: &[BTreeMap<String, Value>],
    read_at: UtcTime,
) -> Result<UtcTime, CloudError> {
    let mut newest: Option<UtcTime> = None;
    for row in rows {
        let ts = parse_timestamp_value(row.get("export_time"))?;
        newest = Some(match newest {
            Some(prev) => prev.max(ts),
            None => ts,
        });
    }
    Ok(match newest {
        Some(latest) => read_at.min(latest),
        None => read_at,
    })
}

fn process_row(
    row: &BTreeMap<String, Value>,
    deployment_name: &str,
    firestore_database: Option<&str>,
    zone: &TimeZone,
    groups: &mut BTreeMap<LineGroup, GroupAccumulator>,
) -> Result<(), CloudError> {
    let service = nested_str(row, "service", "description")
        .ok_or_else(|| CloudError::BillUnavailable("MissingService".into()))?;
    let labels = extract_labels(row.get("labels"));
    let ours = labels
        .get(DEPLOYMENT_LABEL)
        .is_some_and(|v| v == deployment_name)
        || is_our_database(row, service, firestore_database);
    if !ours && !UNLABELLED_SERVICES.contains(&service) {
        return Ok(());
    }
    let pool = if ours {
        labels
            .get(POOL_LABEL)
            .and_then(|v| PoolId::try_from(v.as_str()).ok())
            .map(|p| p.to_string())
    } else {
        None
    };
    let (listed, part, item, rate) = classify_row(row, service, pool.as_deref())?;
    let usage_start = parse_timestamp_value(row.get("usage_start_time"))?;
    let day = zone.to_datetime(usage_start).date().to_string();
    let currency = row
        .get("currency")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudError::BillUnavailable("MissingCurrency".into()))?
        .to_owned();
    let cost = parse_decimal_value(row.get("cost"))?;
    let credit = sum_credits(row.get("credits"))?;
    let key = LineGroup {
        day,
        item,
        part_rank: part_rank(part),
        pool_id: pool,
        project_wide: !ours,
        currency,
        per_usd: rate,
    };
    let entry = groups.entry(key).or_insert_with(|| GroupAccumulator {
        part,
        listed: FixedDecimal::zero(),
        cost: FixedDecimal::zero(),
        credit: FixedDecimal::zero(),
        rows: 0,
    });
    entry.listed = entry.listed.add(&listed);
    entry.cost = entry.cost.add(&cost);
    entry.credit = entry.credit.add(&credit);
    entry.rows = entry.rows.saturating_add(1);
    Ok(())
}

fn classify_row(
    row: &BTreeMap<String, Value>,
    service: &str,
    pool: Option<&str>,
) -> Result<(FixedDecimal, BillPart, String, Option<String>), CloudError> {
    let sku_desc = nested_str(row, "sku", "description")
        .ok_or_else(|| CloudError::BillUnavailable("MissingSku".into()))?;
    let item = truncate_chars(&format!("{service}: {sku_desc}"), 200);
    let rate = parse_rate(row.get("currency_conversion_rate"));
    if row.get("cost_type").and_then(Value::as_str) == Some("tax") {
        let tax_item = truncate_chars(&format!("Tax: {item}"), 200);
        return Ok((FixedDecimal::zero(), BillPart::Other, tax_item, rate));
    }
    let part = if pool.is_some() {
        detect_bill_part(sku_desc)
    } else {
        BillPart::Other
    };
    match row.get("cost_at_list") {
        None | Some(Value::Null) => {
            let cost = parse_decimal_value(row.get("cost"))?;
            let no_list_item = truncate_chars(&format!("No list price: {item}"), 200);
            Ok((cost, part, no_list_item, None))
        }
        Some(val) => {
            let listed = parse_decimal_value(Some(val))?;
            Ok((listed, part, item, rate))
        }
    }
}

fn detect_bill_part(sku_desc: &str) -> BillPart {
    let lower = sku_desc.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|w| !w.is_empty())
        .collect();
    if words.contains(&"gpu") {
        BillPart::Gpu
    } else if words.contains(&"cpu") {
        BillPart::Cpu
    } else if words.contains(&"memory") {
        BillPart::Memory
    } else {
        BillPart::Other
    }
}

fn is_our_database(
    row: &BTreeMap<String, Value>,
    service: &str,
    firestore_database: Option<&str>,
) -> bool {
    if !DATABASE_SERVICES.contains(&service) {
        return false;
    }
    let Some(db) = firestore_database.filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(resource_name) = nested_str(row, "resource", "name") else {
        return false;
    };
    let segments: Vec<&str> = resource_name.split('/').collect();
    let Some(&last) = segments.last() else {
        return false;
    };
    if last != db {
        return false;
    }
    let prev = segments
        .len()
        .checked_sub(2)
        .and_then(|idx| segments.get(idx).copied());
    matches!(prev, None | Some("databases"))
}

fn extract_labels(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(arr) = value.and_then(Value::as_array) else {
        return map;
    };
    for item in arr {
        if let (Some(k), Some(v)) = (
            item.get("key").and_then(Value::as_str),
            item.get("value").and_then(Value::as_str),
        ) {
            map.insert(k.to_owned(), v.to_owned());
        }
    }
    map
}

fn sum_credits(value: Option<&Value>) -> Result<FixedDecimal, CloudError> {
    let mut total = FixedDecimal::zero();
    let Some(arr) = value.and_then(Value::as_array) else {
        return Ok(total);
    };
    for item in arr {
        let amt = parse_decimal_value(item.get("amount"))?;
        total = total.add(&amt);
    }
    Ok(total)
}

fn parse_decimal_value(value: Option<&Value>) -> Result<FixedDecimal, CloudError> {
    let Some(val) = value else {
        return Err(CloudError::BillUnavailable("MissingAmount".into()));
    };
    match val {
        Value::String(s) => {
            FixedDecimal::parse(s).map_err(|_| CloudError::BillUnavailable("InvalidAmount".into()))
        }
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return FixedDecimal::parse(&i.to_string())
                    .map_err(|_| CloudError::BillUnavailable("InvalidAmount".into()));
            }
            if let Some(u) = n.as_u64() {
                return FixedDecimal::parse(&u.to_string())
                    .map_err(|_| CloudError::BillUnavailable("InvalidAmount".into()));
            }
            if !n.as_f64().is_some_and(f64::is_finite) {
                return Err(CloudError::BillUnavailable("InvalidAmount".into()));
            }
            FixedDecimal::parse(&n.to_string())
                .map_err(|_| CloudError::BillUnavailable("InvalidAmount".into()))
        }
        _ => Err(CloudError::BillUnavailable("InvalidAmount".into())),
    }
}

fn parse_rate(value: Option<&Value>) -> Option<String> {
    let dec = parse_decimal_value(value).ok()?;
    if !dec.is_positive() {
        return None;
    }
    let text = dec.format_trimmed();
    if text == "0" { None } else { Some(text) }
}

fn parse_timestamp_value(value: Option<&Value>) -> Result<UtcTime, CloudError> {
    let Some(val) = value else {
        return Err(CloudError::BillUnavailable("MissingTimestamp".into()));
    };
    let text = match val {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return Err(CloudError::BillUnavailable("InvalidTimestamp".into())),
    };
    if let Ok(ts) = text.parse::<UtcTime>() {
        return Ok(ts);
    }
    parse_epoch_seconds(&text).ok_or_else(|| CloudError::BillUnavailable("InvalidTimestamp".into()))
}

fn parse_epoch_seconds(text: &str) -> Option<UtcTime> {
    let dec = FixedDecimal::parse(text).ok()?;
    let trimmed = dec.format_trimmed();
    let (neg, unsigned) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.as_str()),
    };
    let (whole_str, frac_str) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let whole: i64 = whole_str.parse().ok()?;
    let mut nanos_str = frac_str.chars().take(9).collect::<String>();
    while nanos_str.len() < 9 {
        nanos_str.push('0');
    }
    let nanos: i32 = nanos_str.parse().ok()?;
    if neg {
        let secs = whole.checked_neg()?;
        if nanos == 0 {
            UtcTime::new(secs, 0).ok()
        } else {
            UtcTime::new(secs.checked_sub(1)?, 1_000_000_000 - nanos).ok()
        }
    } else {
        UtcTime::new(whole, nanos).ok()
    }
}

fn nested_str<'a>(row: &'a BTreeMap<String, Value>, outer: &str, inner: &str) -> Option<&'a str> {
    row.get(outer)?.get(inner)?.as_str()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn part_rank(part: BillPart) -> u8 {
    match part {
        BillPart::Gpu => 0,
        BillPart::Cpu => 1,
        BillPart::Memory => 2,
        BillPart::Other => 3,
    }
}

fn classify_reqwest_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "Timeout"
    } else if err.is_connect() {
        "ConnectError"
    } else {
        "TransportError"
    }
}
