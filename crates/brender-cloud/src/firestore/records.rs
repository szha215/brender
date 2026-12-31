use brender_core::models::{
    ApiKey, BillDay, Chunk, ChunkState, Command, Controls, Correction, HostState, Job, JobSpec,
    KeyRole, LedgerEntry, PeriodTotals, Pool, Project, Record, Scene, Session, TickTurn, UtcTime,
    Worker, WorkerState,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::FirestoreError;

pub const ONLY: &str = "only";

#[derive(Clone, Debug)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_page: Option<String>,
}

#[derive(Clone, Debug)]
pub enum DueCleanup {
    Job(Box<Job>),
    Session(Box<Session>),
    Scene(Box<Scene>),
}

pub trait RecordMeta: Serialize + DeserializeOwned {
    const KIND: &'static str;
}

macro_rules! impl_record_meta {
    ($($ty:ty => $name:literal),+ $(,)?) => {
        $(
            impl RecordMeta for $ty {
                const KIND: &'static str = $name;
            }
        )+
    };
}

impl_record_meta!(
    Project => "Project",
    ApiKey => "ApiKey",
    Controls => "Controls",
    PeriodTotals => "PeriodTotals",
    Pool => "Pool",
    Scene => "Scene",
    Job => "Job",
    JobSpec => "JobSpec",
    Chunk => "Chunk",
    Session => "Session",
    Command => "Command",
    Worker => "Worker",
    LedgerEntry => "LedgerEntry",
    Correction => "Correction",
    BillDay => "BillDay",
    HostState => "HostState",
    TickTurn => "TickTurn",
);

pub struct IndexedRow {
    pub kind: &'static str,
    pub key: String,
    pub project: Option<String>,
    pub owner: Option<String>,
    pub position: Option<i64>,
    pub day: Option<String>,
    pub is_open: bool,
    pub due: Option<i64>,
    pub body: Value,
}

#[must_use]
pub fn doc_id(kind: &str, key: &str) -> String {
    format!("{kind}:{}", key.replace('/', ":"))
}

#[must_use]
pub fn microseconds(moment: UtcTime) -> i64 {
    moment.as_microsecond()
}

fn due_us(cleanup_at: Option<UtcTime>) -> Option<i64> {
    cleanup_at.map(microseconds)
}

fn json_body<T: Serialize>(value: &T) -> Result<Value, FirestoreError> {
    serde_json::to_value(value)
        .map_err(|_| FirestoreError::Unavailable("could not serialize record".into()))
}

pub fn row_of(record: &Record) -> Result<IndexedRow, FirestoreError> {
    match record {
        Record::Project(r) => Ok(plain_row(
            Project::KIND,
            r.project_id.clone(),
            json_body(r)?,
        )),
        Record::Controls(r) => Ok(plain_row(Controls::KIND, ONLY.into(), json_body(r)?)),
        Record::TickTurn(r) => Ok(plain_row(TickTurn::KIND, ONLY.into(), json_body(r)?)),
        Record::PeriodTotals(r) => Ok(plain_row(
            PeriodTotals::KIND,
            r.period.clone(),
            json_body(r)?,
        )),
        Record::Pool(r) => Ok(plain_row(Pool::KIND, r.pool_id.clone(), json_body(r)?)),
        Record::HostState(r) => Ok(plain_row(HostState::KIND, r.pool_id.clone(), json_body(r)?)),
        Record::BillDay(r) => Ok(plain_row(BillDay::KIND, r.day.clone(), json_body(r)?)),
        Record::JobSpec(r) => Ok(plain_row(JobSpec::KIND, r.job_id.clone(), json_body(r)?)),
        _ => indexed_row(record),
    }
}

fn indexed_row(record: &Record) -> Result<IndexedRow, FirestoreError> {
    match record {
        Record::ApiKey(r) => {
            let mut row = plain_row(ApiKey::KIND, r.key_id.clone(), json_body(r)?);
            if let KeyRole::Project { project_id, .. } = &r.role {
                row.project = Some(project_id.clone());
            }
            Ok(row)
        }
        Record::Scene(r) => {
            let mut row = plain_row(
                Scene::KIND,
                format!("{}/{}", r.project_id, r.sha256),
                json_body(r)?,
            );
            row.project = Some(r.project_id.clone());
            row.due = due_us(r.cleanup_at);
            Ok(row)
        }
        Record::Job(r) => Ok(open_work_row(
            Job::KIND,
            r.job_id.clone(),
            r.project_id.clone(),
            r.created_at,
            !r.state.ended(),
            r.cleanup_at,
            json_body(r)?,
        )),
        Record::Session(r) => Ok(open_work_row(
            Session::KIND,
            r.session_id.clone(),
            r.project_id.clone(),
            r.created_at,
            !r.ended(),
            r.cleanup_at,
            json_body(r)?,
        )),
        Record::Worker(r) => Ok(open_work_row(
            Worker::KIND,
            r.worker_id.clone(),
            r.project_id.clone(),
            r.launched_at,
            r.state != WorkerState::Settled,
            None,
            json_body(r)?,
        )),
        other => detail_row(other),
    }
}

fn detail_row(record: &Record) -> Result<IndexedRow, FirestoreError> {
    match record {
        Record::Chunk(r) => {
            let mut row = plain_row(
                Chunk::KIND,
                format!("{}/{}", r.job_id, r.index),
                json_body(r)?,
            );
            row.position = Some(i64::try_from(r.index).unwrap_or(i64::MAX));
            row.is_open = r.state == ChunkState::Leased;
            Ok(row)
        }
        Record::Command(r) => {
            let mut row = plain_row(
                Command::KIND,
                format!("{}/{}", r.session_id, r.command_id),
                json_body(r)?,
            );
            row.owner = Some(r.session_id.clone());
            row.position = Some(i64::try_from(r.sequence).unwrap_or(i64::MAX));
            Ok(row)
        }
        Record::LedgerEntry(r) => Ok(ledger_row(
            LedgerEntry::KIND,
            r.worker_id.clone(),
            &r.project_id,
            r.work.id(),
            r.launched_at,
            &r.day,
            json_body(r)?,
        )),
        Record::Correction(r) => Ok(ledger_row(
            Correction::KIND,
            format!("{}/{}", r.worker_id, r.number),
            &r.project_id,
            r.work.id(),
            r.made_at,
            &r.day,
            json_body(r)?,
        )),
        _ => Err(FirestoreError::Unavailable("unexpected record".into())),
    }
}

fn open_work_row(
    kind: &'static str,
    key: String,
    project: String,
    at: UtcTime,
    is_open: bool,
    cleanup_at: Option<UtcTime>,
    body: Value,
) -> IndexedRow {
    IndexedRow {
        kind,
        key,
        project: Some(project),
        owner: None,
        position: Some(microseconds(at)),
        day: None,
        is_open,
        due: due_us(cleanup_at),
        body,
    }
}

fn ledger_row(
    kind: &'static str,
    key: String,
    project: &str,
    owner: &str,
    at: UtcTime,
    day: &str,
    body: Value,
) -> IndexedRow {
    IndexedRow {
        kind,
        key,
        project: Some(project.to_owned()),
        owner: Some(owner.to_owned()),
        position: Some(microseconds(at)),
        day: Some(day.to_owned()),
        is_open: false,
        due: None,
        body,
    }
}

fn plain_row(kind: &'static str, key: String, body: Value) -> IndexedRow {
    IndexedRow {
        kind,
        key,
        project: None,
        owner: None,
        position: None,
        day: None,
        is_open: false,
        due: None,
        body,
    }
}

#[must_use]
pub fn page_token(kind: &str, position: i64, key: &str) -> String {
    let place = serde_json::to_vec(&(kind, position, key)).unwrap_or_default();
    let digest = Sha256::digest(&place);
    let mut raw = Vec::with_capacity(5 + place.len());
    raw.extend_from_slice(digest.get(..5).unwrap_or(&[]));
    raw.extend_from_slice(&place);
    b32_encode(&raw)
}

pub fn parse_page_token(expected_kind: &str, token: &str) -> Result<(i64, String), FirestoreError> {
    let raw = b32_decode(token).ok_or(FirestoreError::BadPage)?;
    if raw.len() < 6 {
        return Err(FirestoreError::BadPage);
    }
    let place = raw.get(5..).ok_or(FirestoreError::BadPage)?;
    let (kind, position, key): (String, i64, String) =
        serde_json::from_slice(place).map_err(|_| FirestoreError::BadPage)?;
    if kind != expected_kind || key.len() > 200 || token != page_token(&kind, position, &key) {
        return Err(FirestoreError::BadPage);
    }
    Ok((position, key))
}

const B32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

fn b32_encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for &byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let idx = ((buffer >> bits) & 0x1f) as usize;
            if let Some(&ch) = B32_ALPHABET.get(idx) {
                out.push(char::from(ch));
            }
        }
    }
    if bits > 0 {
        let idx = ((buffer << (5 - bits)) & 0x1f) as usize;
        if let Some(&ch) = B32_ALPHABET.get(idx) {
            out.push(char::from(ch));
        }
    }
    out
}

fn b32_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for byte in input.bytes() {
        let val = match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'2'..=b'7' => u32::from(byte - b'2' + 26),
            _ => return None,
        };
        buffer = (buffer << 5) | val;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}
