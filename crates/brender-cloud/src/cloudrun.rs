use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use std::time::Duration;

use brender_core::models::{ProviderTimes, UtcTime};
use brender_core::settings::{Backend, Settings};
use brender_protocol::types::WorkerId;
use futures_util::stream::{self, StreamExt as _};
use regex_lite::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::google_auth::GoogleAuth;
use crate::http::{read_bounded, shared_cloud_client, validate_endpoint};
use crate::ports::{
    BoxFuture, CloudError, Compute, ComputeLookup, LaunchOutcome, LaunchRequest, ListError,
    Listing, Machine, MachineFields, MachineState, what_matters_first,
};

pub const DEPLOYMENT_LABEL: &str = "brender-deployment";
pub const DEFAULT_API_BASE: &str = "https://run.googleapis.com/v2/";
pub const EXECUTIONS_FIELDS: &str = "nextPageToken,executions(name,labels,createTime,startTime,completionTime,conditions(type,state,lastTransitionTime),template(containers(env(name,value))))";
const IMAGE_SLOTS: u8 = 4;
const SLOT_LIST_CONCURRENCY: usize = 12;
const PAGE_SIZE: &str = "1000";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CLOUDRUN_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const CONDITION_SUCCEEDED: &str = "CONDITION_SUCCEEDED";
const CONDITION_FAILED: &str = "CONDITION_FAILED";
const CONDITION_RECONCILING: &str = "CONDITION_RECONCILING";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnvVar {
    name: String,
    #[serde(default)]
    value: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ExecutionContainer {
    #[serde(default)]
    env: Vec<EnvVar>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ExecutionTask {
    #[serde(default)]
    containers: Vec<ExecutionContainer>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobContainer {
    #[serde(default)]
    image: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobTask {
    #[serde(default)]
    containers: Vec<JobContainer>,
    #[serde(default = "default_max_retries")]
    max_retries: i64,
}

fn default_max_retries() -> i64 {
    3
}

impl Default for JobTask {
    fn default() -> Self {
        Self {
            containers: Vec::new(),
            max_retries: default_max_retries(),
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct JobTemplate {
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    template: JobTask,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct JobDoc {
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    template: JobTemplate,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConditionDoc {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    state: String,
    last_transition_time: Option<UtcTime>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecutionDoc {
    name: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    template: ExecutionTask,
    #[serde(default)]
    conditions: Vec<ConditionDoc>,
    create_time: UtcTime,
    start_time: Option<UtcTime>,
    completion_time: Option<UtcTime>,
}

impl ExecutionDoc {
    fn condition(&self, kind: &str) -> Option<&ConditionDoc> {
        self.conditions.iter().find(|cond| cond.kind == kind)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecutionsPage {
    executions: Option<Vec<ExecutionDoc>>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct OperationMetadata {
    name: String,
}

#[derive(Deserialize)]
struct RunOperation {
    metadata: OperationMetadata,
}

#[derive(Serialize)]
struct EnvOverride<'a> {
    name: &'static str,
    value: &'a str,
}

#[derive(Serialize)]
struct ContainerOverride<'a> {
    env: [EnvOverride<'a>; 3],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RunOverrides<'a> {
    container_overrides: [ContainerOverride<'a>; 1],
    task_count: u8,
    timeout: String,
}

#[derive(Serialize)]
struct RunBody<'a> {
    overrides: RunOverrides<'a>,
}

struct SlotActiveOutcome {
    machines: BTreeMap<String, Machine>,
    over: Vec<(String, String, ExecutionDoc)>,
    error: Option<String>,
}

struct SlotFindOutcome {
    found: BTreeMap<String, Machine>,
    saw: bool,
    error: Option<String>,
}

#[derive(Clone)]
pub struct CloudRunCompute {
    deployment: String,
    api_base: String,
    auth: GoogleAuth,
    http: Client,
    jobs: BTreeMap<(String, u8), String>,
}

impl CloudRunCompute {
    pub fn new(settings: &Settings, auth: GoogleAuth) -> Result<Self, CloudError> {
        Self::with_api_base(settings, auth, DEFAULT_API_BASE)
    }

    pub fn with_api_base(
        settings: &Settings,
        auth: GoogleAuth,
        api_base: &str,
    ) -> Result<Self, CloudError> {
        let project = settings
            .gcp_project
            .as_deref()
            .filter(|p| !p.is_empty())
            .ok_or_else(|| CloudError::Config("gcp_project is needed".into()))?;
        validate_endpoint(api_base, false)?;
        let http = shared_cloud_client()?;
        let mut jobs = BTreeMap::new();
        for pool in &settings.pools {
            if pool.backend != Backend::CloudRun {
                continue;
            }
            for slot in 1..=IMAGE_SLOTS {
                let job = format!(
                    "{}/{}/locations/{}/jobs/{}-{}-{slot}",
                    "projects", project, pool.region, settings.deployment_name, pool.pool_id
                );
                jobs.insert((pool.pool_id.clone(), slot), job);
            }
        }
        let normalized = format!("{}/", api_base.trim_end_matches('/'));
        Ok(Self {
            deployment: settings.deployment_name.clone(),
            api_base: normalized,
            auth,
            http,
            jobs,
        })
    }

    async fn launch_impl(&self, request: &LaunchRequest) -> LaunchOutcome {
        let Some(job) = self
            .jobs
            .get(&(request.pool_id.clone(), request.image_slot))
        else {
            return LaunchOutcome::NotAccepted {
                message: format!(
                    "no job for slot {} of pool {}",
                    request.image_slot, request.pool_id
                ),
                allowance_full: false,
            };
        };
        match self.slot_problem(job, request.image_digest.as_ref()).await {
            Ok(Some(problem)) => {
                return LaunchOutcome::NotAccepted {
                    message: problem,
                    allowance_full: false,
                };
            }
            Err(err) => {
                return LaunchOutcome::NotAccepted {
                    message: format!("the image slot could not be read: {err}"),
                    allowance_full: false,
                };
            }
            Ok(None) => {}
        }
        self.send_run(job, request).await
    }

    async fn send_run(&self, job: &str, request: &LaunchRequest) -> LaunchOutcome {
        let Ok(token) = self.auth.access_token().await else {
            return LaunchOutcome::NotAccepted {
                message: "Cloud Run authentication failed before start: AuthError".into(),
                allowance_full: false,
            };
        };
        let body = build_run_body(request);
        let url = format!("{}{job}:run", self.api_base);
        let resp = match self
            .http
            .post(url)
            .timeout(REQUEST_TIMEOUT)
            .bearer_auth(token.expose())
            .json(&body)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                return LaunchOutcome::Unclear(format!(
                    "no clear answer to the start: {}",
                    classify_reqwest_error(&err)
                ));
            }
        };
        parse_run_response(job, resp).await
    }

    async fn slot_problem(&self, job: &str, digest: &str) -> Result<Option<String>, String> {
        let token = self
            .auth
            .access_token()
            .await
            .map_err(|_| "AuthError".to_owned())?;
        let url = format!("{}{job}", self.api_base);
        let resp = self
            .http
            .get(url)
            .timeout(REQUEST_TIMEOUT)
            .bearer_auth(token.expose())
            .send()
            .await
            .map_err(|err| classify_reqwest_error(&err).to_owned())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let raw = read_bounded(resp, MAX_CLOUDRUN_RESPONSE_BYTES)
            .await
            .map_err(ToOwned::to_owned)?;
        let slot: JobDoc = serde_json::from_slice(&raw).map_err(|_| "InvalidJson".to_owned())?;
        if !(self.is_ours(&slot.labels) && self.is_ours(&slot.template.labels)) {
            return Ok(Some(format!(
                "the job or its template lacks the label {DEPLOYMENT_LABEL} of this deployment"
            )));
        }
        let containers = &slot.template.template.containers;
        let expected_suffix = format!("@{digest}");
        let valid_image = containers.len() == 1
            && containers
                .first()
                .is_some_and(|c| c.image.ends_with(&expected_suffix));
        if !valid_image {
            return Ok(Some("the slot does not hold the pinned image".into()));
        }
        if slot.template.template.max_retries != 0 {
            return Ok(Some("the job would start a failed container again".into()));
        }
        Ok(None)
    }

    async fn list_active_impl(&self) -> Result<Listing, ListError> {
        let looked_at = UtcTime::now();
        let futs: Vec<_> = self
            .jobs
            .iter()
            .map(|((pool_id, _), job)| self.collect_one_slot_active(pool_id, job))
            .collect();
        let outcomes: Vec<SlotActiveOutcome> = stream::iter(futs)
            .buffered(SLOT_LIST_CONCURRENCY)
            .collect()
            .await;
        let mut machines: BTreeMap<String, Machine> = BTreeMap::new();
        let mut over: Vec<(String, String, ExecutionDoc)> = Vec::new();
        let mut first_error: Option<String> = None;
        for outcome in outcomes {
            machines.extend(outcome.machines);
            over.extend(outcome.over);
            if first_error.is_none() {
                first_error = outcome.error;
            }
        }
        if let Some(err) = first_error {
            return Err(self.build_list_error(err, machines, over));
        }
        Ok(Listing {
            machines: machines.into_values().collect(),
            looked_at,
            shutting_down: Vec::new(),
        })
    }

    async fn collect_one_slot_active(&self, pool_id: &str, job: &str) -> SlotActiveOutcome {
        let mut machines = BTreeMap::new();
        let mut over = Vec::new();
        let error = self
            .collect_slot_active(pool_id, job, &mut machines, &mut over)
            .await
            .err();
        SlotActiveOutcome {
            machines,
            over,
            error,
        }
    }

    async fn collect_slot_active(
        &self,
        pool_id: &str,
        job: &str,
        machines: &mut BTreeMap<String, Machine>,
        over: &mut Vec<(String, String, ExecutionDoc)>,
    ) -> Result<(), String> {
        let mut token = String::new();
        let mut seen = BTreeSet::new();
        loop {
            let page = self.fetch_executions_page(job, &token).await?;
            for exec in page.executions.unwrap_or_default() {
                let exec_id = normalize_execution_id(job, &exec.name)?;
                if is_over(&exec) {
                    over.push((pool_id.to_owned(), exec_id, exec));
                    continue;
                }
                if !self.is_ours(&exec.labels) {
                    return Err(self.unlabelled(&exec_id));
                }
                let machine = parse_machine(pool_id, &exec_id, &exec)?;
                machines.insert(exec_id, machine);
            }
            let next = page.next_page_token.unwrap_or_default();
            if next.is_empty() {
                return Ok(());
            }
            if !seen.insert(next.clone()) {
                return Err("incomplete list: ValueError".into());
            }
            token = next;
        }
    }

    async fn find_impl(&self, worker_id: &WorkerId) -> ComputeLookup {
        let looked_at = UtcTime::now();
        let futs: Vec<_> = self
            .jobs
            .iter()
            .map(|((pool_id, _), job)| self.scan_one_slot_for_worker(pool_id, job, worker_id))
            .collect();
        let outcomes: Vec<SlotFindOutcome> = stream::iter(futs)
            .buffered(SLOT_LIST_CONCURRENCY)
            .collect()
            .await;
        let mut found: BTreeMap<String, Machine> = BTreeMap::new();
        let mut saw = false;
        let mut first_error: Option<String> = None;
        for outcome in outcomes {
            found.extend(outcome.found);
            saw |= outcome.saw;
            if first_error.is_none() {
                first_error = outcome.error;
            }
        }
        if let Some(reason) = first_error {
            return ComputeLookup::CouldNotLook {
                reason,
                saw_a_machine: saw,
            };
        }
        if let Some(best) = found.into_values().min_by_key(what_matters_first) {
            return ComputeLookup::Found(best);
        }
        ComputeLookup::NotThere { looked_at }
    }

    async fn scan_one_slot_for_worker(
        &self,
        pool_id: &str,
        job: &str,
        worker_id: &WorkerId,
    ) -> SlotFindOutcome {
        let mut found = BTreeMap::new();
        let mut saw = false;
        let error = self
            .scan_slot_for_worker(pool_id, job, worker_id, &mut found, &mut saw)
            .await
            .err();
        SlotFindOutcome { found, saw, error }
    }

    async fn scan_slot_for_worker(
        &self,
        pool_id: &str,
        job: &str,
        worker_id: &WorkerId,
        found: &mut BTreeMap<String, Machine>,
        saw: &mut bool,
    ) -> Result<(), String> {
        let mut token = String::new();
        let mut seen = BTreeSet::new();
        loop {
            let page = self.fetch_executions_page(job, &token).await?;
            for exec in page.executions.unwrap_or_default() {
                let exec_id = normalize_execution_id(job, &exec.name)?;
                if extract_worker_id(&exec).as_ref() != Some(worker_id) {
                    continue;
                }
                *saw = true;
                if !self.is_ours(&exec.labels) {
                    return Err(self.unlabelled(&exec_id));
                }
                let machine = parse_machine(pool_id, &exec_id, &exec)?;
                found.insert(exec_id, machine);
            }
            let next = page.next_page_token.unwrap_or_default();
            if next.is_empty() {
                return Ok(());
            }
            if !seen.insert(next.clone()) {
                return Err("incomplete list: ValueError".into());
            }
            token = next;
        }
    }

    async fn fetch_executions_page(
        &self,
        job: &str,
        page_token: &str,
    ) -> Result<ExecutionsPage, String> {
        let token = self
            .auth
            .access_token()
            .await
            .map_err(|_| "incomplete list: AuthError".to_owned())?;
        let url = format!("{}{job}/executions", self.api_base);
        let mut query: Vec<(&str, &str)> =
            vec![("pageSize", PAGE_SIZE), ("fields", EXECUTIONS_FIELDS)];
        if !page_token.is_empty() {
            query.push(("pageToken", page_token));
        }
        let resp = self
            .http
            .get(url)
            .timeout(REQUEST_TIMEOUT)
            .bearer_auth(token.expose())
            .query(&query)
            .send()
            .await
            .map_err(|err| format!("incomplete list: {}", classify_reqwest_error(&err)))?;
        if !resp.status().is_success() {
            return Err(format!("incomplete list: HTTP {}", resp.status().as_u16()));
        }
        let raw = read_bounded(resp, MAX_CLOUDRUN_RESPONSE_BYTES)
            .await
            .map_err(|kind| format!("incomplete list: {kind}"))?;
        parse_executions_page(&raw)
    }

    async fn cancel_impl(&self, execution_id: &str) {
        let is_ours = self.jobs.values().any(|job| {
            execution_id
                .strip_prefix(job)
                .and_then(|rest| rest.strip_prefix("/executions/"))
                .is_some_and(valid_execution_suffix)
        });
        if !is_ours {
            eprintln!("brender-cloud: cloudrun cancel skipped: unknown execution target");
            return;
        }
        let Ok(token) = self.auth.access_token().await else {
            eprintln!("brender-cloud: cloudrun cancel failed: AuthError");
            return;
        };
        let url = format!("{}{execution_id}:cancel", self.api_base);
        match self
            .http
            .post(url)
            .timeout(REQUEST_TIMEOUT)
            .bearer_auth(token.expose())
            .json(&serde_json::json!({}))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                eprintln!(
                    "brender-cloud: cloudrun cancel failed: HTTP {}",
                    resp.status().as_u16()
                );
            }
            Err(err) => {
                eprintln!(
                    "brender-cloud: cloudrun cancel failed: {}",
                    classify_reqwest_error(&err)
                );
            }
        }
    }

    fn build_list_error(
        &self,
        message: String,
        machines: BTreeMap<String, Machine>,
        over: Vec<(String, String, ExecutionDoc)>,
    ) -> ListError {
        let mut seen: Vec<Machine> = machines.into_values().collect();
        for (pool_id, exec_id, exec) in over {
            if self.is_ours(&exec.labels)
                && let Ok(machine) = parse_machine(&pool_id, &exec_id, &exec)
            {
                seen.push(machine);
            }
        }
        if seen.is_empty() {
            ListError::CouldNotLook(message)
        } else {
            ListError::Partial {
                machines: seen,
                message,
            }
        }
    }

    fn is_ours(&self, labels: &BTreeMap<String, String>) -> bool {
        labels
            .get(DEPLOYMENT_LABEL)
            .is_some_and(|v| v == &self.deployment)
    }

    fn unlabelled(&self, execution_id: &str) -> String {
        let _ = &self.deployment;
        format!("without the label {DEPLOYMENT_LABEL} of this deployment: {execution_id}")
    }
}

impl Compute for CloudRunCompute {
    fn forgets_after(&self) -> Option<Duration> {
        None
    }

    fn launch<'a>(&'a self, request: &'a LaunchRequest) -> BoxFuture<'a, LaunchOutcome> {
        Box::pin(self.launch_impl(request))
    }

    fn list_active(&self) -> BoxFuture<'_, Result<Listing, ListError>> {
        Box::pin(self.list_active_impl())
    }

    fn find<'a>(&'a self, worker_id: &'a WorkerId) -> BoxFuture<'a, ComputeLookup> {
        Box::pin(self.find_impl(worker_id))
    }

    fn cancel<'a>(&'a self, execution_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(self.cancel_impl(execution_id))
    }
}

fn parse_executions_page(raw: &[u8]) -> Result<ExecutionsPage, String> {
    let raw_val: serde_json::Value =
        serde_json::from_slice(raw).map_err(|_| "incomplete list: InvalidJson".to_owned())?;
    let Some(obj) = raw_val.as_object() else {
        return Err("incomplete list: InvalidPage".into());
    };
    if obj
        .get("executions")
        .is_some_and(serde_json::Value::is_null)
        || obj
            .get("nextPageToken")
            .is_some_and(serde_json::Value::is_null)
    {
        return Err("incomplete list: InvalidPage".into());
    }
    let is_empty = obj.is_empty();
    let page: ExecutionsPage =
        serde_json::from_value(raw_val).map_err(|_| "incomplete list: InvalidPage".to_owned())?;
    let has_known = page.executions.is_some() || page.next_page_token.is_some();
    if !has_known && !is_empty {
        return Err("incomplete list: ValueError".into());
    }
    Ok(page)
}

fn valid_execution_suffix(suffix: &str) -> bool {
    static SUFFIX_RE: OnceLock<Option<Regex>> = OnceLock::new();
    SUFFIX_RE
        .get_or_init(|| Regex::new(r"^[a-z0-9-]+$").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(suffix))
}

fn normalize_execution_id(job: &str, name: &str) -> Result<String, String> {
    let mut job_parts = job.splitn(3, '/');
    let _ = job_parts.next();
    let _ = job_parts.next();
    let place = job_parts
        .next()
        .ok_or_else(|| "incomplete list: InvalidJob".to_owned())?;
    let mut name_parts = name.splitn(3, '/');
    let first = name_parts.next();
    let second = name_parts.next();
    let rest = name_parts.next();
    if first != Some("projects") || second.is_none_or(str::is_empty) {
        return Err("incomplete list: ValueError".into());
    }
    let expected_prefix = format!("{place}/executions/");
    let suffix = rest
        .and_then(|r| r.strip_prefix(&expected_prefix))
        .filter(|s| valid_execution_suffix(s))
        .ok_or_else(|| "incomplete list: ValueError".to_owned())?;
    Ok(format!("{job}/executions/{suffix}"))
}

fn extract_worker_id(execution: &ExecutionDoc) -> Option<WorkerId> {
    for container in &execution.template.containers {
        for var in &container.env {
            if var.name == "BRENDER_WORKER_ID" {
                return WorkerId::try_from(var.value.as_str()).ok();
            }
        }
    }
    None
}

fn is_over(execution: &ExecutionDoc) -> bool {
    execution
        .condition("Completed")
        .is_some_and(|c| matches!(c.state.as_str(), CONDITION_SUCCEEDED | CONDITION_FAILED))
}

fn parse_machine(
    pool_id: &str,
    execution_id: &str,
    execution: &ExecutionDoc,
) -> Result<Machine, String> {
    let started_cond = execution.condition("Started");
    let completed_cond = execution.condition("Completed");
    let mut started_at = match started_cond {
        Some(cond) if cond.state == CONDITION_SUCCEEDED => Some(condition_moment(cond)?),
        _ => None,
    };
    let mut ended_at = None;
    let mut state = if started_at.is_some() {
        MachineState::Running
    } else {
        MachineState::Pending
    };
    if is_over(execution) {
        let completed_at = condition_moment_opt(completed_cond)?;
        ended_at = Some(completed_at);
        state = MachineState::Ended;
        if let Some(cond) = started_cond
            && cond.state == CONDITION_RECONCILING
            && condition_moment(cond)? >= completed_at
        {
            started_at = Some(match execution.start_time {
                Some(start) if start <= completed_at => start,
                _ => execution.create_time,
            });
        } else if started_at.is_none()
            && started_cond.is_none_or(|cond| cond.state != CONDITION_FAILED)
        {
            return Err("incomplete list: ValueError".into());
        } else if started_at.is_some_and(|start| start > completed_at) {
            started_at = None;
        }
    }
    let provider_times = collect_provider_times(execution, started_cond, completed_cond);
    Machine::new(MachineFields {
        execution_id: execution_id.to_owned(),
        worker_id: extract_worker_id(execution),
        pool_id: pool_id.to_owned(),
        state,
        created_at: execution.create_time,
        started_at,
        ended_at,
        provider_times,
    })
    .map_err(|_| "incomplete list: ValueError".to_owned())
}

fn collect_provider_times(
    execution: &ExecutionDoc,
    started: Option<&ConditionDoc>,
    completed: Option<&ConditionDoc>,
) -> ProviderTimes {
    let mut times = ProviderTimes::new();
    times.insert("createTime".into(), execution.create_time);
    if let Some(t) = execution.start_time {
        times.insert("startTime".into(), t);
    }
    if let Some(t) = execution.completion_time {
        times.insert("completionTime".into(), t);
    }
    if let Some(t) = started.and_then(|c| c.last_transition_time) {
        times.insert("Started".into(), t);
    }
    if let Some(t) = completed.and_then(|c| c.last_transition_time) {
        times.insert("Completed".into(), t);
    }
    times
}

fn condition_moment_opt(cond: Option<&ConditionDoc>) -> Result<UtcTime, String> {
    cond.ok_or_else(|| "incomplete list: ValueError".to_owned())
        .and_then(condition_moment)
}

fn condition_moment(cond: &ConditionDoc) -> Result<UtcTime, String> {
    cond.last_transition_time
        .ok_or_else(|| "incomplete list: ValueError".to_owned())
}

fn build_run_body(request: &LaunchRequest) -> RunBody<'_> {
    RunBody {
        overrides: RunOverrides {
            container_overrides: [ContainerOverride {
                env: [
                    EnvOverride {
                        name: "BRENDER_WORKER_ID",
                        value: request.worker_id.as_ref(),
                    },
                    EnvOverride {
                        name: "BRENDER_START_TOKEN",
                        value: request.start_token.expose(),
                    },
                    EnvOverride {
                        name: "BRENDER_API_URL",
                        value: &request.api_url,
                    },
                ],
            }],
            task_count: 1,
            timeout: format!("{}s", request.timeout_seconds),
        },
    }
}

async fn parse_run_response(job: &str, resp: reqwest::Response) -> LaunchOutcome {
    let status = resp.status().as_u16();
    if matches!(status, 400 | 401 | 403 | 404 | 429) {
        return LaunchOutcome::NotAccepted {
            message: format!("Cloud Run refused the start: HTTP {status}"),
            allowance_full: false,
        };
    }
    if !resp.status().is_success() {
        return LaunchOutcome::Unclear(format!("no clear answer to the start: HTTP {status}"));
    }
    let Ok(raw) = read_bounded(resp, MAX_CLOUDRUN_RESPONSE_BYTES).await else {
        return LaunchOutcome::Unclear("no clear answer to the start: BodyReadError".into());
    };
    let Ok(op) = serde_json::from_slice::<RunOperation>(&raw) else {
        return LaunchOutcome::Unclear("no clear answer to the start: InvalidJson".into());
    };
    match normalize_execution_id(job, &op.metadata.name) {
        Ok(exec_id) => LaunchOutcome::Accepted(exec_id),
        Err(_) => LaunchOutcome::Unclear("no clear answer to the start: InvalidExecution".into()),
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
