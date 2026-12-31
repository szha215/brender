use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use brender_core::{
    ledger,
    models::{
        ApiKey, BillDay, BillLine, Chunk, Command, Controls, Correction, Decision, HostState, Job,
        LedgerEntry, Outcome, PeriodTotals, Pool, Project, Record, Session, UtcTime, Work, Worker,
        WorkerState,
    },
    scheduler::Snapshot,
    settings::{Backend, Settings},
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::Mutex;

use crate::google_auth::GoogleAuth;
use crate::http::{read_bounded, shared_cloud_client, validate_endpoint};

pub mod codec;
pub mod ops;
pub mod query;
pub mod records;

use codec::{FsDocument, decode_body, encode_row, field_i64, field_str};
use query::{
    COLLECTION, StructuredQuery, query_bill_days, query_commands, query_due_cleanups,
    query_of_kind, query_open_records, query_paged, query_paged_days,
};
pub use records::{DueCleanup, Page, RecordMeta};
use records::{ONLY, doc_id, microseconds, page_token, parse_page_token, row_of};

pub const DEFAULT_API_BASE: &str = "https://firestore.googleapis.com/v1";
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
const ONE_TRY_TIMEOUT: Duration = Duration::from_secs(2);
const PATIENCE_DURATION: Duration = Duration::from_secs(30);
const INITIAL_PAUSE: Duration = Duration::from_millis(50);
const MAX_PAUSE: Duration = Duration::from_secs(2);
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum FirestoreError {
    #[error("invalid Firestore configuration: {0}")]
    Config(String),
    #[error("invalid pagination cursor")]
    BadPage,
    #[error("Firestore unavailable: {0}")]
    Unavailable(String),
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum CommitPolicy {
    Idempotent,
    NoRetryAfterCommit,
}

#[derive(Debug)]
pub(crate) enum TxErr {
    Aborted,
    Transient(String),
    Fatal(FirestoreError),
}

impl From<FirestoreError> for TxErr {
    fn from(value: FirestoreError) -> Self {
        match value {
            FirestoreError::Unavailable(msg) => Self::Transient(msg),
            other => Self::Fatal(other),
        }
    }
}

#[derive(Clone)]
pub struct FirestoreState {
    settings: Arc<Settings>,
    documents_root: String,
    api_base: String,
    auth: GoogleAuth,
    http: Client,
    write_queue: Arc<Mutex<()>>,
    patience: Duration,
    initial_pause: Duration,
    max_pause: Duration,
}

#[derive(Clone, Debug)]
pub struct PoolsView {
    pub controls: Controls,
    pub day: PeriodTotals,
    pub month: PeriodTotals,
    pub pools: Vec<Pool>,
    pub hosts: Vec<HostState>,
    pub project: Option<Project>,
}

pub struct FsTx {
    store: FirestoreState,
    tx_id: String,
}

impl FsTx {
    #[must_use]
    pub fn document_name(&self, kind: &str, key: &str) -> String {
        self.store.document_name(kind, key)
    }

    pub async fn get<R: RecordMeta>(&self, key: &str) -> Result<Option<R>, FirestoreError> {
        let mut results = self.get_many::<R>(&[key]).await?;
        Ok(results.pop().flatten())
    }

    pub async fn get_many<R: RecordMeta>(
        &self,
        keys: &[&str],
    ) -> Result<Vec<Option<R>>, FirestoreError> {
        self.store
            .load_typed(keys, Some(&self.tx_id))
            .await
            .map_err(tx_err_to_fs)
    }

    pub async fn batch_get_raw(
        &self,
        doc_names: &[String],
    ) -> Result<BTreeMap<String, Option<FsDocument>>, FirestoreError> {
        self.store
            .batch_get_raw(doc_names, Some(&self.tx_id))
            .await
            .map_err(tx_err_to_fs)
    }

    pub async fn periods(
        &self,
        day: &str,
        month: &str,
    ) -> Result<(PeriodTotals, PeriodTotals), FirestoreError> {
        let mut found = self.get_many::<PeriodTotals>(&[day, month]).await?;
        let second = found
            .pop()
            .flatten()
            .unwrap_or_else(|| PeriodTotals::new(month.to_owned()));
        let first = found
            .pop()
            .flatten()
            .unwrap_or_else(|| PeriodTotals::new(day.to_owned()));
        Ok((first, second))
    }

    pub async fn query_raw(
        &self,
        structured: &StructuredQuery,
    ) -> Result<Vec<FsDocument>, FirestoreError> {
        self.store
            .run_query_raw(structured, Some(&self.tx_id), false)
            .await
            .map_err(tx_err_to_fs)
    }
}

#[derive(Deserialize)]
struct BeginTxResponse {
    transaction: String,
}

#[derive(Deserialize)]
struct BatchGetEntry {
    found: Option<FsDocument>,
    missing: Option<String>,
}

#[derive(Deserialize)]
struct RunQueryEntry {
    document: Option<FsDocument>,
    error: Option<Value>,
}

#[derive(Serialize)]
struct CommitRequest<'a> {
    transaction: &'a str,
    writes: Vec<WriteOp>,
}

#[derive(Serialize)]
struct WriteOp {
    update: UpdateDoc,
}

#[derive(Serialize)]
struct UpdateDoc {
    name: String,
    fields: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct ApiErrorEnvelope {
    error: Option<ApiErrorInner>,
}

#[derive(Deserialize)]
struct ApiErrorInner {
    status: Option<String>,
}

impl FirestoreState {
    pub fn new(settings: Arc<Settings>, auth: GoogleAuth) -> Result<Self, FirestoreError> {
        Self::with_api_base(settings, auth, DEFAULT_API_BASE)
    }

    pub fn with_api_base(
        settings: Arc<Settings>,
        auth: GoogleAuth,
        api_base: &str,
    ) -> Result<Self, FirestoreError> {
        let project = settings
            .gcp_project
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                FirestoreError::Config(
                    "gcp_project and a firestore_database of our own are needed".into(),
                )
            })?;
        let db = settings
            .firestore_database
            .as_deref()
            .filter(|s| !s.is_empty() && *s != "(default)")
            .ok_or_else(|| {
                FirestoreError::Config(
                    "gcp_project and a firestore_database of our own are needed".into(),
                )
            })?;
        validate_endpoint(api_base, false).map_err(|e| FirestoreError::Config(e.to_string()))?;
        let http = shared_cloud_client().map_err(|e| FirestoreError::Config(e.to_string()))?;
        let database = format!("{}/{project}/databases/{db}", "projects");
        let documents_root = format!("{database}/documents");
        Ok(Self {
            settings,
            documents_root,
            api_base: api_base.trim_end_matches('/').to_owned(),
            auth,
            http,
            write_queue: Arc::new(Mutex::new(())),
            patience: PATIENCE_DURATION,
            initial_pause: INITIAL_PAUSE,
            max_pause: MAX_PAUSE,
        })
    }

    #[must_use]
    pub fn with_retry_timing(
        mut self,
        patience: Duration,
        initial_pause: Duration,
        max_pause: Duration,
    ) -> Self {
        self.patience = patience;
        self.initial_pause = initial_pause;
        self.max_pause = max_pause;
        self
    }

    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    #[must_use]
    pub fn document_name(&self, kind: &str, key: &str) -> String {
        format!("{}/{COLLECTION}/{}", self.documents_root, doc_id(kind, key))
    }

    pub(crate) async fn transact<T, F, Fut>(
        &self,
        policy: CommitPolicy,
        mut work: F,
    ) -> Result<Outcome<T>, FirestoreError>
    where
        F: FnMut(FsTx) -> Fut,
        Fut: Future<Output = Result<Decision<T>, FirestoreError>>,
    {
        let deadline = Instant::now() + self.patience;
        let mut pause = self.initial_pause;
        loop {
            let guard = tokio::time::timeout(self.patience, self.write_queue.lock())
                .await
                .map_err(|_| FirestoreError::Unavailable("too many changes are waiting".into()))?;
            let attempt = self.transact_once(policy, &mut work).await;
            drop(guard);
            match attempt {
                Ok(outcome) => return Ok(outcome),
                Err(TxErr::Fatal(err)) => return Err(err),
                Err(TxErr::Aborted | TxErr::Transient(_)) => {
                    if Instant::now() > deadline {
                        return Err(FirestoreError::Unavailable(
                            "Firestore gave no clear answer".into(),
                        ));
                    }
                    sleep_jitter(pause).await;
                    pause = (pause * 2).min(self.max_pause);
                }
            }
        }
    }

    async fn transact_once<T, F, Fut>(
        &self,
        policy: CommitPolicy,
        work: &mut F,
    ) -> Result<Outcome<T>, TxErr>
    where
        F: FnMut(FsTx) -> Fut,
        Fut: Future<Output = Result<Decision<T>, FirestoreError>>,
    {
        let tx_id = self.begin_transaction(false).await?;
        let tx = FsTx {
            store: self.clone(),
            tx_id: tx_id.clone(),
        };
        let decision = match work(tx).await {
            Ok(decision) => decision,
            Err(err) => {
                self.rollback_quietly(&tx_id).await;
                return Err(TxErr::from(err));
            }
        };
        let writes = if matches!(decision.outcome, Outcome::Refused(_)) {
            Vec::new()
        } else {
            match self.encode_writes(&decision.writes) {
                Ok(w) => w,
                Err(err) => {
                    self.rollback_quietly(&tx_id).await;
                    return Err(TxErr::Fatal(err));
                }
            }
        };
        match self.commit_transaction(&tx_id, writes).await {
            Ok(()) => Ok(decision.outcome),
            Err(TxErr::Aborted) => {
                self.rollback_quietly(&tx_id).await;
                Err(TxErr::Aborted)
            }
            Err(err) => {
                self.rollback_quietly(&tx_id).await;
                if policy == CommitPolicy::NoRetryAfterCommit
                    && !matches!(decision.outcome, Outcome::Refused(_))
                {
                    return Err(TxErr::Fatal(FirestoreError::Unavailable(
                        "nobody knows if the change was saved".into(),
                    )));
                }
                Err(err)
            }
        }
    }

    pub(crate) async fn read_tx<T, F, Fut>(&self, mut work: F) -> Result<T, FirestoreError>
    where
        F: FnMut(FsTx) -> Fut,
        Fut: Future<Output = Result<T, FirestoreError>>,
    {
        let deadline = Instant::now() + self.patience;
        let mut pause = self.initial_pause;
        loop {
            match self.read_tx_once(&mut work).await {
                Ok(value) => return Ok(value),
                Err(TxErr::Fatal(err)) => return Err(err),
                Err(TxErr::Aborted | TxErr::Transient(_)) => {
                    if Instant::now() > deadline {
                        return Err(FirestoreError::Unavailable(
                            "Firestore gave no clear answer".into(),
                        ));
                    }
                    sleep_jitter(pause).await;
                    pause = (pause * 2).min(self.max_pause);
                }
            }
        }
    }

    async fn read_tx_once<T, F, Fut>(&self, work: &mut F) -> Result<T, TxErr>
    where
        F: FnMut(FsTx) -> Fut,
        Fut: Future<Output = Result<T, FirestoreError>>,
    {
        let tx_id = self.begin_transaction(true).await?;
        let tx = FsTx {
            store: self.clone(),
            tx_id,
        };
        work(tx).await.map_err(TxErr::from)
    }

    async fn repeat<T, F, Fut>(&self, mut attempt: F) -> Result<T, FirestoreError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, TxErr>>,
    {
        let deadline = Instant::now() + self.patience;
        let mut pause = self.initial_pause;
        loop {
            match attempt().await {
                Ok(value) => return Ok(value),
                Err(TxErr::Fatal(err)) => return Err(err),
                Err(TxErr::Aborted | TxErr::Transient(_)) => {
                    if Instant::now() > deadline {
                        return Err(FirestoreError::Unavailable(
                            "Firestore gave no clear answer".into(),
                        ));
                    }
                    sleep_jitter(pause).await;
                    pause = (pause * 2).min(self.max_pause);
                }
            }
        }
    }

    pub async fn get_record<R: RecordMeta>(&self, key: &str) -> Result<Option<R>, FirestoreError> {
        let mut found = self
            .repeat(|| async { self.load_typed::<R>(&[key], None).await })
            .await?;
        Ok(found.pop().flatten())
    }

    pub async fn get_records<R: RecordMeta>(
        &self,
        keys: &[&str],
    ) -> Result<Vec<Option<R>>, FirestoreError> {
        self.repeat(|| async { self.load_typed::<R>(keys, None).await })
            .await
    }

    async fn load_typed<R: RecordMeta>(
        &self,
        keys: &[&str],
        tx_id: Option<&str>,
    ) -> Result<Vec<Option<R>>, TxErr> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let doc_names: Vec<String> = keys
            .iter()
            .map(|key| self.document_name(R::KIND, key))
            .collect();
        let found = self.batch_get_raw(&doc_names, tx_id).await?;
        let mut out = Vec::with_capacity(doc_names.len());
        for name in &doc_names {
            match found.get(name) {
                Some(Some(doc)) => out.push(Some(decode_body(doc).map_err(TxErr::Fatal)?)),
                Some(None) => out.push(None),
                None => return Err(TxErr::Transient("an answer is missing".into())),
            }
        }
        Ok(out)
    }

    fn encode_writes(&self, records: &[Record]) -> Result<Vec<WriteOp>, FirestoreError> {
        let mut writes = Vec::with_capacity(records.len());
        for record in records {
            let row = row_of(record)?;
            let name = self.document_name(row.kind, &row.key);
            let fields = encode_row(row)?;
            writes.push(WriteOp {
                update: UpdateDoc { name, fields },
            });
        }
        Ok(writes)
    }

    async fn bearer(&self) -> Result<String, TxErr> {
        self.auth
            .access_token()
            .await
            .map(|s| s.expose().clone())
            .map_err(|_| TxErr::Transient("AuthError".into()))
    }

    async fn begin_transaction(&self, read_only: bool) -> Result<String, TxErr> {
        let options = if read_only {
            json!({"options": {"readOnly": {}}})
        } else {
            json!({"options": {"readWrite": {}}})
        };
        let url = format!("{}/{}:beginTransaction", self.api_base, self.documents_root);
        let raw = self.post_json(&url, &options, false).await?;
        let parsed: BeginTxResponse = serde_json::from_slice(&raw)
            .map_err(|_| TxErr::Transient("InvalidBeginTransaction".into()))?;
        if parsed.transaction.is_empty() {
            return Err(TxErr::Transient("EmptyTransactionId".into()));
        }
        Ok(parsed.transaction)
    }

    async fn commit_transaction(&self, tx_id: &str, writes: Vec<WriteOp>) -> Result<(), TxErr> {
        let url = format!("{}/{}:commit", self.api_base, self.documents_root);
        let body = CommitRequest {
            transaction: tx_id,
            writes,
        };
        let _ = self.post_json(&url, &body, false).await?;
        Ok(())
    }

    async fn rollback_quietly(&self, tx_id: &str) {
        let url = format!("{}/{}:rollback", self.api_base, self.documents_root);
        let _ = self
            .post_json(&url, &json!({"transaction": tx_id}), true)
            .await;
    }

    async fn batch_get_raw(
        &self,
        doc_names: &[String],
        tx_id: Option<&str>,
    ) -> Result<BTreeMap<String, Option<FsDocument>>, TxErr> {
        let url = format!("{}/{}:batchGet", self.api_base, self.documents_root);
        let mut body = serde_json::Map::new();
        body.insert(
            "documents".into(),
            Value::Array(doc_names.iter().cloned().map(Value::String).collect()),
        );
        if let Some(tx) = tx_id {
            body.insert("transaction".into(), Value::String(tx.to_owned()));
        }
        let raw = self.post_json(&url, &Value::Object(body), false).await?;
        let entries: Vec<BatchGetEntry> =
            serde_json::from_slice(&raw).map_err(|_| TxErr::Transient("InvalidBatchGet".into()))?;
        let mut found = BTreeMap::new();
        for entry in entries {
            if let Some(doc) = entry.found {
                found.insert(doc.name.clone(), Some(doc));
            } else if let Some(missing) = entry.missing {
                found.insert(missing, None);
            }
        }
        let unique: std::collections::BTreeSet<&str> =
            doc_names.iter().map(String::as_str).collect();
        if unique.iter().any(|name| !found.contains_key(*name)) {
            return Err(TxErr::Transient("an answer is missing".into()));
        }
        Ok(found)
    }

    async fn run_query_raw(
        &self,
        structured: &StructuredQuery,
        tx_id: Option<&str>,
        one_try: bool,
    ) -> Result<Vec<FsDocument>, TxErr> {
        let url = format!("{}/{}:runQuery", self.api_base, self.documents_root);
        let mut body = serde_json::Map::new();
        body.insert(
            "structuredQuery".into(),
            serde_json::to_value(structured)
                .map_err(|_| TxErr::Fatal(FirestoreError::Unavailable("query encode".into())))?,
        );
        if let Some(tx) = tx_id {
            body.insert("transaction".into(), Value::String(tx.to_owned()));
        }
        let raw = self.post_json(&url, &Value::Object(body), one_try).await?;
        let entries: Vec<RunQueryEntry> =
            serde_json::from_slice(&raw).map_err(|_| TxErr::Transient("InvalidRunQuery".into()))?;
        let mut docs = Vec::new();
        for entry in entries {
            if let Some(err_val) = entry.error {
                let status = err_val
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("Error");
                if status == "ABORTED" {
                    return Err(TxErr::Aborted);
                }
                return Err(TxErr::Transient(format!("RunQuery {status}")));
            }
            if let Some(doc) = entry.document {
                docs.push(doc);
            }
        }
        Ok(docs)
    }

    async fn post_json<B: Serialize>(
        &self,
        url: &str,
        body: &B,
        one_try: bool,
    ) -> Result<Vec<u8>, TxErr> {
        let token = self.bearer().await?;
        let timeout = if one_try {
            ONE_TRY_TIMEOUT
        } else {
            CALL_TIMEOUT
        };
        let resp = self
            .http
            .post(url)
            .timeout(timeout)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(|err| TxErr::Transient(classify_reqwest(&err).into()))?;
        let status = resp.status();
        let raw = read_bounded(resp, MAX_RESPONSE_BYTES)
            .await
            .map_err(|kind| TxErr::Transient(kind.into()))?;
        if status.is_success() {
            return Ok(raw);
        }
        if is_aborted_response(status.as_u16(), &raw) {
            return Err(TxErr::Aborted);
        }
        Err(TxErr::Transient(format!("HTTP {}", status.as_u16())))
    }

    async fn list_query<R: RecordMeta>(
        &self,
        structured: &StructuredQuery,
    ) -> Result<Vec<R>, FirestoreError> {
        self.repeat(|| async {
            let docs = self.run_query_raw(structured, None, false).await?;
            docs.iter()
                .map(|doc| decode_body(doc).map_err(TxErr::Fatal))
                .collect()
        })
        .await
    }

    pub async fn list_projects(&self) -> Result<Vec<Project>, FirestoreError> {
        let q = query_of_kind(Project::KIND, None, None);
        let mut items: Vec<Project> = self.list_query(&q).await?;
        items.sort_by(|a, b| a.project_id.cmp(&b.project_id));
        Ok(items)
    }

    pub async fn list_keys(&self, project_id: Option<&str>) -> Result<Vec<ApiKey>, FirestoreError> {
        let q = query_of_kind(ApiKey::KIND, project_id, None);
        let mut items: Vec<ApiKey> = self.list_query(&q).await?;
        items.sort_by(|a, b| a.key_id.cmp(&b.key_id));
        Ok(items)
    }

    pub async fn list_jobs(
        &self,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
    ) -> Result<Page<Job>, FirestoreError> {
        let cursor = page
            .map(|tok| parse_page_token(Job::KIND, tok))
            .transpose()?;
        let cursor_ref = cursor.as_ref().map(|(p, k)| (*p, k.as_str()));
        let q = query_paged(Job::KIND, project_id, cursor_ref, limit);
        let items: Vec<Job> = self.list_query(&q).await?;
        Ok(finish_page(items, limit, |job| {
            page_token(Job::KIND, microseconds(job.created_at), &job.job_id)
        }))
    }

    pub async fn list_sessions(
        &self,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
    ) -> Result<Page<Session>, FirestoreError> {
        let cursor = page
            .map(|tok| parse_page_token(Session::KIND, tok))
            .transpose()?;
        let cursor_ref = cursor.as_ref().map(|(p, k)| (*p, k.as_str()));
        let q = query_paged(Session::KIND, project_id, cursor_ref, limit);
        let items: Vec<Session> = self.list_query(&q).await?;
        Ok(finish_page(items, limit, |session| {
            page_token(
                Session::KIND,
                microseconds(session.created_at),
                &session.session_id,
            )
        }))
    }

    pub async fn list_commands(
        &self,
        session_id: &str,
        after_sequence: u64,
        limit: usize,
        one_try: bool,
    ) -> Result<Vec<Command>, FirestoreError> {
        let after = i64::try_from(after_sequence).unwrap_or(i64::MAX);
        let q = query_commands(session_id, after, limit);
        if !one_try {
            return self.list_query(&q).await;
        }
        let docs = self
            .run_query_raw(&q, None, true)
            .await
            .map_err(tx_err_to_fs)?;
        docs.iter().map(decode_body).collect()
    }

    pub async fn read_costs(
        &self,
        owner_id: &str,
    ) -> Result<(Vec<LedgerEntry>, Vec<Correction>), FirestoreError> {
        let entries_q = query_of_kind(LedgerEntry::KIND, None, Some(owner_id));
        let corrs_q = query_of_kind(Correction::KIND, None, Some(owner_id));
        self.read_tx(|tx| {
            let entries_q = entries_q.clone();
            let corrs_q = corrs_q.clone();
            async move {
                let (entry_docs, corr_docs) =
                    tokio::try_join!(tx.query_raw(&entries_q), tx.query_raw(&corrs_q))?;
                Ok((
                    oldest_first::<LedgerEntry>(&entry_docs)?,
                    oldest_first::<Correction>(&corr_docs)?,
                ))
            }
        })
        .await
    }

    pub async fn list_ledger(
        &self,
        first_day: &str,
        last_day: &str,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
    ) -> Result<Page<LedgerEntry>, FirestoreError> {
        let cursor = page
            .map(|tok| parse_page_token(LedgerEntry::KIND, tok))
            .transpose()?;
        let cursor_ref = cursor.as_ref().map(|(p, k)| (*p, k.as_str()));
        let q = query_paged_days(
            LedgerEntry::KIND,
            first_day,
            last_day,
            project_id,
            cursor_ref,
            limit,
        );
        let items: Vec<LedgerEntry> = self.list_query(&q).await?;
        Ok(finish_page(items, limit, |e| {
            page_token(LedgerEntry::KIND, microseconds(e.launched_at), &e.worker_id)
        }))
    }

    pub async fn list_corrections(
        &self,
        first_day: &str,
        last_day: &str,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
    ) -> Result<Page<Correction>, FirestoreError> {
        let cursor = page
            .map(|tok| parse_page_token(Correction::KIND, tok))
            .transpose()?;
        let cursor_ref = cursor.as_ref().map(|(p, k)| (*p, k.as_str()));
        let q = query_paged_days(
            Correction::KIND,
            first_day,
            last_day,
            project_id,
            cursor_ref,
            limit,
        );
        let items: Vec<Correction> = self.list_query(&q).await?;
        Ok(finish_page(items, limit, |c| {
            page_token(
                Correction::KIND,
                microseconds(c.made_at),
                &format!("{}/{}", c.worker_id, c.number),
            )
        }))
    }

    pub async fn list_bill_lines(
        &self,
        first_day: &str,
        last_day: &str,
    ) -> Result<Vec<BillLine>, FirestoreError> {
        let first = self.document_name(BillDay::KIND, first_day);
        let last = self.document_name(BillDay::KIND, last_day);
        let q = query_bill_days(&first, &last);
        let days: Vec<BillDay> = self.list_query(&q).await?;
        Ok(days.into_iter().flat_map(|day| day.lines).collect())
    }

    pub async fn list_due_cleanups(
        &self,
        now: UtcTime,
        limit: usize,
    ) -> Result<Vec<DueCleanup>, FirestoreError> {
        let q = query_due_cleanups(microseconds(now), limit);
        let docs = self
            .repeat(|| async { self.run_query_raw(&q, None, false).await })
            .await?;
        let mut out = Vec::with_capacity(docs.len());
        for doc in &docs {
            match field_str(doc, "kind") {
                Some("Job") => out.push(DueCleanup::Job(Box::new(decode_body(doc)?))),
                Some("Session") => out.push(DueCleanup::Session(Box::new(decode_body(doc)?))),
                Some("Scene") => out.push(DueCleanup::Scene(Box::new(decode_body(doc)?))),
                _ => {}
            }
        }
        Ok(out)
    }

    pub async fn read_pools_view(
        &self,
        now: UtcTime,
        project_id: Option<&str>,
    ) -> Result<PoolsView, FirestoreError> {
        let (day_key, month_key) = ledger::periods_of(now, &self.settings.time_zone)
            .map_err(|_| FirestoreError::Config("invalid time_zone".into()))?;
        let pool_ids: Vec<String> = self
            .settings
            .pools
            .iter()
            .map(|p| p.pool_id.clone())
            .collect();
        let metal_ids: Vec<String> = self
            .settings
            .pools
            .iter()
            .filter(|p| p.backend == Backend::Metal)
            .map(|p| p.pool_id.clone())
            .collect();
        let mut doc_names =
            base_snapshot_doc_names(self, &day_key, &month_key, &pool_ids, &metal_ids);
        let project_doc = project_id.map(|id| self.document_name(Project::KIND, id));
        if let Some(ref name) = project_doc {
            doc_names.push(name.clone());
        }
        let docs = self
            .repeat(|| async { self.batch_get_raw(&doc_names, None).await })
            .await?;
        let base =
            decode_base_snapshot_docs(self, &docs, &day_key, &month_key, &pool_ids, &metal_ids)?;
        let project = match project_doc {
            Some(name) => decode_optional_doc(&docs, &name)?,
            None => None,
        };
        Ok(PoolsView {
            controls: base.controls,
            day: base.day,
            month: base.month,
            pools: base.pools,
            hosts: base.hosts,
            project,
        })
    }

    pub async fn scheduler_snapshot(&self, now: UtcTime) -> Result<Snapshot, FirestoreError> {
        let (day_key, month_key) = ledger::periods_of(now, &self.settings.time_zone)
            .map_err(|_| FirestoreError::Config("invalid time_zone".into()))?;
        let pool_ids: Vec<String> = self
            .settings
            .pools
            .iter()
            .map(|p| p.pool_id.clone())
            .collect();
        let metal_ids: Vec<String> = self
            .settings
            .pools
            .iter()
            .filter(|p| p.backend == Backend::Metal)
            .map(|p| p.pool_id.clone())
            .collect();
        let open_q = query_open_records();
        self.read_tx(|tx| {
            let day_key = day_key.clone();
            let month_key = month_key.clone();
            let pool_ids = pool_ids.clone();
            let metal_ids = metal_ids.clone();
            let open_q = open_q.clone();
            async move {
                load_snapshot_in_tx(&tx, &day_key, &month_key, &pool_ids, &metal_ids, &open_q).await
            }
        })
        .await
    }
}

fn base_snapshot_doc_names(
    store: &FirestoreState,
    day_key: &str,
    month_key: &str,
    pool_ids: &[String],
    metal_ids: &[String],
) -> Vec<String> {
    let mut names = Vec::with_capacity(3 + pool_ids.len() + metal_ids.len());
    names.push(store.document_name(Controls::KIND, ONLY));
    names.push(store.document_name(PeriodTotals::KIND, day_key));
    names.push(store.document_name(PeriodTotals::KIND, month_key));
    for id in pool_ids {
        names.push(store.document_name(Pool::KIND, id));
    }
    for id in metal_ids {
        names.push(store.document_name(HostState::KIND, id));
    }
    names
}

fn decode_optional_doc<R: RecordMeta>(
    docs: &BTreeMap<String, Option<FsDocument>>,
    name: &str,
) -> Result<Option<R>, FirestoreError> {
    match docs.get(name) {
        Some(Some(doc)) => Ok(Some(decode_body(doc)?)),
        Some(None) => Ok(None),
        None => Err(FirestoreError::Unavailable("an answer is missing".into())),
    }
}

struct BaseSnapshotDocs {
    controls: Controls,
    day: PeriodTotals,
    month: PeriodTotals,
    pools: Vec<Pool>,
    hosts: Vec<HostState>,
}

fn decode_base_snapshot_docs(
    store: &FirestoreState,
    docs: &BTreeMap<String, Option<FsDocument>>,
    day_key: &str,
    month_key: &str,
    pool_ids: &[String],
    metal_ids: &[String],
) -> Result<BaseSnapshotDocs, FirestoreError> {
    let controls_name = store.document_name(Controls::KIND, ONLY);
    let controls: Controls = decode_optional_doc(docs, &controls_name)?
        .ok_or_else(|| FirestoreError::Unavailable("deployment not initialized".into()))?;
    let day: PeriodTotals =
        decode_optional_doc(docs, &store.document_name(PeriodTotals::KIND, day_key))?
            .unwrap_or_else(|| PeriodTotals::new(day_key.to_owned()));
    let month: PeriodTotals =
        decode_optional_doc(docs, &store.document_name(PeriodTotals::KIND, month_key))?
            .unwrap_or_else(|| PeriodTotals::new(month_key.to_owned()));
    let mut pools = Vec::with_capacity(pool_ids.len());
    for id in pool_ids {
        if let Some(pool) = decode_optional_doc::<Pool>(docs, &store.document_name(Pool::KIND, id))?
        {
            pools.push(pool);
        }
    }
    let mut hosts = Vec::with_capacity(metal_ids.len());
    for id in metal_ids {
        if let Some(host) =
            decode_optional_doc::<HostState>(docs, &store.document_name(HostState::KIND, id))?
        {
            hosts.push(host);
        }
    }
    Ok(BaseSnapshotDocs {
        controls,
        day,
        month,
        pools,
        hosts,
    })
}

async fn load_snapshot_in_tx(
    tx: &FsTx,
    day_key: &str,
    month_key: &str,
    pool_ids: &[String],
    metal_ids: &[String],
    open_q: &StructuredQuery,
) -> Result<Snapshot, FirestoreError> {
    let base_names = base_snapshot_doc_names(&tx.store, day_key, month_key, pool_ids, metal_ids);
    let (base_docs, open_docs) =
        tokio::try_join!(tx.batch_get_raw(&base_names), tx.query_raw(open_q))?;
    let base = decode_base_snapshot_docs(
        &tx.store, &base_docs, day_key, month_key, pool_ids, metal_ids,
    )?;
    let mut jobs: Vec<Job> = oldest_first(&open_docs)?;
    let mut sessions: Vec<Session> = oldest_first(&open_docs)?;
    let mut workers: Vec<Worker> = oldest_first(&open_docs)?;
    let chunks: Vec<Chunk> = oldest_first(&open_docs)?;
    load_extra_snapshot_records(tx, &base.pools, &mut workers, &mut jobs, &mut sessions).await?;
    Ok(Snapshot {
        controls: base.controls,
        day: base.day,
        month: base.month,
        pools: base.pools,
        hosts: base.hosts,
        workers,
        jobs,
        specs: Vec::new(),
        chunks,
        sessions,
        scenes: Vec::new(),
        unreadable: BTreeSet::default(),
        shutting_down_overlap: BTreeMap::default(),
        evidence: BTreeMap::default(),
    })
}

fn collect_missing_work_refs(
    workers: &[Worker],
    jobs: &[Job],
    sessions: &[Session],
) -> (Vec<String>, Vec<String>) {
    let known_jobs: BTreeSet<&str> = jobs.iter().map(|j| j.job_id.as_str()).collect();
    let known_sessions: BTreeSet<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
    let mut missing_jobs = BTreeSet::new();
    let mut missing_sessions = BTreeSet::new();
    for w in workers.iter().filter(|w| w.state != WorkerState::Settled) {
        match &w.work {
            Work::Job(id) if !known_jobs.contains(id.as_str()) => {
                missing_jobs.insert(id.clone());
            }
            Work::Session(id) if !known_sessions.contains(id.as_str()) => {
                missing_sessions.insert(id.clone());
            }
            _ => {}
        }
    }
    (
        missing_jobs.into_iter().collect(),
        missing_sessions.into_iter().collect(),
    )
}

async fn load_extra_snapshot_records(
    tx: &FsTx,
    pools: &[Pool],
    workers: &mut Vec<Worker>,
    jobs: &mut Vec<Job>,
    sessions: &mut Vec<Session>,
) -> Result<(), FirestoreError> {
    let known_workers: BTreeSet<&str> = workers.iter().map(|w| w.worker_id.as_str()).collect();
    let to_confirm: Vec<String> = pools
        .iter()
        .flat_map(|p| p.to_confirm.iter())
        .filter(|id| !known_workers.contains(id.as_str()))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let (missing_jobs, missing_sessions) = collect_missing_work_refs(workers, jobs, sessions);
    let added = fetch_extra_batch(
        tx,
        &to_confirm,
        &missing_jobs,
        &missing_sessions,
        jobs,
        sessions,
    )
    .await?;
    let (extra_jobs, extra_sessions) = collect_missing_work_refs(&added, jobs, sessions);
    workers.extend(added);
    if !extra_jobs.is_empty() || !extra_sessions.is_empty() {
        let _ = fetch_extra_batch(tx, &[], &extra_jobs, &extra_sessions, jobs, sessions).await?;
    }
    Ok(())
}

async fn fetch_extra_batch(
    tx: &FsTx,
    worker_ids: &[String],
    job_ids: &[String],
    session_ids: &[String],
    jobs: &mut Vec<Job>,
    sessions: &mut Vec<Session>,
) -> Result<Vec<Worker>, FirestoreError> {
    let mut doc_names = Vec::with_capacity(worker_ids.len() + job_ids.len() + session_ids.len());
    for id in worker_ids {
        doc_names.push(tx.document_name(Worker::KIND, id));
    }
    for id in job_ids {
        doc_names.push(tx.document_name(Job::KIND, id));
    }
    for id in session_ids {
        doc_names.push(tx.document_name(Session::KIND, id));
    }
    if doc_names.is_empty() {
        return Ok(Vec::new());
    }
    let docs = tx.batch_get_raw(&doc_names).await?;
    let mut added_workers = Vec::new();
    for id in worker_ids {
        if let Some(w) = decode_optional_doc::<Worker>(&docs, &tx.document_name(Worker::KIND, id))?
        {
            added_workers.push(w);
        }
    }
    for id in job_ids {
        if let Some(j) = decode_optional_doc::<Job>(&docs, &tx.document_name(Job::KIND, id))? {
            jobs.push(j);
        }
    }
    for id in session_ids {
        if let Some(s) =
            decode_optional_doc::<Session>(&docs, &tx.document_name(Session::KIND, id))?
        {
            sessions.push(s);
        }
    }
    Ok(added_workers)
}

fn oldest_first<R: RecordMeta>(docs: &[FsDocument]) -> Result<Vec<R>, FirestoreError> {
    let mut matched: Vec<((i64, &str), &FsDocument)> = docs
        .iter()
        .filter(|doc| field_str(doc, "kind") == Some(R::KIND))
        .map(|doc| {
            let pos = field_i64(doc, "position").unwrap_or(0);
            let key = field_str(doc, "key").unwrap_or("");
            ((pos, key), doc)
        })
        .collect();
    matched.sort_by(|a, b| a.0.cmp(&b.0));
    matched
        .into_iter()
        .map(|(_, doc)| decode_body(doc))
        .collect()
}

fn finish_page<R>(mut items: Vec<R>, limit: usize, make_token: impl Fn(&R) -> String) -> Page<R> {
    if items.len() <= limit {
        return Page {
            items,
            next_page: None,
        };
    }
    items.truncate(limit);
    let next_page = items.last().map(make_token);
    Page { items, next_page }
}

fn is_aborted_response(status: u16, raw: &[u8]) -> bool {
    status == 409
        && serde_json::from_slice::<ApiErrorEnvelope>(raw)
            .ok()
            .and_then(|env| env.error)
            .and_then(|err| err.status)
            .is_some_and(|st| st == "ABORTED")
}

fn classify_reqwest(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "Timeout"
    } else if err.is_connect() {
        "ConnectError"
    } else {
        "TransportError"
    }
}

fn tx_err_to_fs(err: TxErr) -> FirestoreError {
    match err {
        TxErr::Fatal(fs) => fs,
        TxErr::Aborted => FirestoreError::Unavailable("Aborted".into()),
        TxErr::Transient(msg) => FirestoreError::Unavailable(msg),
    }
}

async fn sleep_jitter(pause: Duration) {
    let mut byte = [0u8; 1];
    let _ = aws_lc_rs::rand::SecureRandom::fill(&aws_lc_rs::rand::SystemRandom::new(), &mut byte);
    let sample = byte.first().copied().unwrap_or(0);
    let factor_milli = 500_u64 + (u64::from(sample) * 500) / 255;
    let delay_ms = u64::try_from(pause.as_millis()).unwrap_or(2000) * factor_milli / 1000;
    tokio::time::sleep(Duration::from_millis(delay_ms.max(1))).await;
}
