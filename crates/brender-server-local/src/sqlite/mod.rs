use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

use brender_core::{
    ledger,
    models::{
        ApiKey, BillDay, BillLine, Chunk, Command, Controls, Correction, Decision, HostState, Job,
        LedgerEntry, Outcome, PeriodTotals, Pool, Project, Record, Scene, Session, UtcTime, Work,
        Worker, WorkerState,
    },
    scheduler::Snapshot,
    settings::{Backend, Settings},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

pub mod ops;
pub mod records;
pub mod setup;

use records::{ONLY, RecordMeta, microseconds, page_token, parse_page_token, row_of};

use crate::error::{ServerError, ServerResult};

const WAIT_TIMEOUT_MS: u64 = 30_000;
const ONE_TRY_TIMEOUT_MS: u64 = 2_000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS records (
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    project TEXT,
    owner TEXT,
    position INTEGER,
    day TEXT,
    is_open INTEGER NOT NULL,
    due INTEGER,
    body TEXT NOT NULL,
    PRIMARY KEY (kind, key)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS in_order ON records (kind, position, key);
CREATE INDEX IF NOT EXISTS of_owner ON records (owner, kind) WHERE owner IS NOT NULL;
CREATE INDEX IF NOT EXISTS still_open ON records (kind) WHERE is_open;
CREATE INDEX IF NOT EXISTS due_soon ON records (due) WHERE due IS NOT NULL;
";

const SAVE_SQL: &str = "INSERT OR REPLACE INTO records VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)";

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

#[derive(Clone)]
pub struct SqliteState {
    settings: Arc<Settings>,
    path: PathBuf,
}

pub struct Tx<'a> {
    conn: &'a Connection,
}

impl Tx<'_> {
    pub fn get<R: RecordMeta>(&self, key: &str) -> ServerResult<Option<R>> {
        load_one(self.conn, key)
    }

    pub fn periods(&self, day: &str, month: &str) -> ServerResult<(PeriodTotals, PeriodTotals)> {
        let first = self
            .get::<PeriodTotals>(day)?
            .unwrap_or_else(|| PeriodTotals::new(day.to_owned()));
        let second = self
            .get::<PeriodTotals>(month)?
            .unwrap_or_else(|| PeriodTotals::new(month.to_owned()));
        Ok((first, second))
    }

    pub fn select_open<R: RecordMeta>(&self) -> ServerResult<Vec<R>> {
        select_rows(
            self.conn,
            "SELECT body FROM records WHERE kind = ?1 AND is_open = 1 ORDER BY position, key",
            params![R::KIND],
        )
    }
}

impl SqliteState {
    pub fn open(settings: Arc<Settings>, path: PathBuf) -> ServerResult<Self> {
        Self::open_with_mode(settings, path, false)
    }

    pub fn open_with_mode(
        settings: Arc<Settings>,
        path: PathBuf,
        create: bool,
    ) -> ServerResult<Self> {
        let state = Self { settings, path };
        let conn = state.connect_with_flags(WAIT_TIMEOUT_MS, create)?;
        set_file_mode_0600(&state.path)?;
        if create {
            conn.execute_batch(SCHEMA).map_err(map_db_err)?;
        }
        let journal: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .map_err(map_db_err)?;
        if journal.eq_ignore_ascii_case("wal") {
            return Err(ServerError::Config(
                "SQLite WAL mode is not supported".into(),
            ));
        }
        Ok(state)
    }

    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    #[must_use]
    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    pub fn connect(&self, busy_timeout_ms: u64) -> ServerResult<Connection> {
        self.connect_with_flags(busy_timeout_ms, false)
    }

    fn connect_with_flags(&self, busy_timeout_ms: u64, create: bool) -> ServerResult<Connection> {
        let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        if create {
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
        let conn = Connection::open_with_flags(&self.path, flags).map_err(map_db_err)?;
        conn.execute_batch(&format!(
            "PRAGMA busy_timeout = {busy_timeout_ms}; PRAGMA secure_delete = ON;"
        ))
        .map_err(map_db_err)?;
        Ok(conn)
    }

    pub fn reading<T>(&self, work: impl FnOnce(&Tx<'_>) -> ServerResult<T>) -> ServerResult<T> {
        let conn = self.connect(WAIT_TIMEOUT_MS)?;
        conn.execute_batch("BEGIN").map_err(map_db_err)?;
        let tx = Tx { conn: &conn };
        let result = work(&tx);
        match result {
            Ok(value) => {
                conn.execute_batch("COMMIT").map_err(map_db_err)?;
                Ok(value)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    pub fn transact<T>(
        &self,
        work: impl FnOnce(&Tx<'_>) -> ServerResult<Decision<T>>,
    ) -> ServerResult<Outcome<T>> {
        let conn = self.connect(WAIT_TIMEOUT_MS)?;
        conn.execute_batch("BEGIN IMMEDIATE").map_err(map_db_err)?;
        let tx = Tx { conn: &conn };
        let decision = match work(&tx) {
            Ok(decision) => decision,
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(err);
            }
        };
        if !decision.writes.is_empty()
            && !matches!(decision.outcome, Outcome::Refused(_))
            && let Err(err) = save_records(&conn, &decision.writes)
        {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(err);
        }
        if let Err(err) = conn.execute_batch("COMMIT").map_err(map_db_err) {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(err);
        }
        Ok(decision.outcome)
    }

    pub fn get_record<R: RecordMeta>(&self, key: &str) -> ServerResult<Option<R>> {
        self.reading(|tx| tx.get(key))
    }

    pub fn list_projects(&self) -> ServerResult<Vec<Project>> {
        let conn = self.connect(WAIT_TIMEOUT_MS)?;
        select_rows(
            &conn,
            "SELECT body FROM records WHERE kind = ?1 ORDER BY key",
            params![Project::KIND],
        )
    }

    pub fn list_keys(&self, project_id: Option<&str>) -> ServerResult<Vec<ApiKey>> {
        let conn = self.connect(WAIT_TIMEOUT_MS)?;
        select_rows(
            &conn,
            "SELECT body FROM records WHERE kind = ?1 AND (?2 IS NULL OR project = ?2) ORDER BY key",
            params![ApiKey::KIND, project_id],
        )
    }

    pub fn list_jobs(
        &self,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
    ) -> ServerResult<Page<Job>> {
        self.page_by_project(project_id, page, limit, |job: &Job| {
            page_token(Job::KIND, microseconds(job.created_at), &job.job_id)
        })
    }

    pub fn list_sessions(
        &self,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
    ) -> ServerResult<Page<Session>> {
        self.page_by_project(project_id, page, limit, |session: &Session| {
            page_token(
                Session::KIND,
                microseconds(session.created_at),
                &session.session_id,
            )
        })
    }

    pub fn list_commands(
        &self,
        session_id: &str,
        after_sequence: u64,
        limit: usize,
        one_try: bool,
    ) -> ServerResult<Vec<Command>> {
        let timeout = if one_try {
            ONE_TRY_TIMEOUT_MS
        } else {
            WAIT_TIMEOUT_MS
        };
        let conn = self.connect(timeout)?;
        let after = i64::try_from(after_sequence).unwrap_or(i64::MAX);
        let lim = i64::try_from(limit).unwrap_or(20);
        select_rows(
            &conn,
            "SELECT body FROM records WHERE kind = ?1 AND owner = ?2 AND position > ?3 ORDER BY position LIMIT ?4",
            params![Command::KIND, session_id, after, lim],
        )
    }

    pub fn read_costs(&self, owner_id: &str) -> ServerResult<(Vec<LedgerEntry>, Vec<Correction>)> {
        self.reading(|tx| {
            let entries = select_rows(
                tx.conn,
                "SELECT body FROM records WHERE kind = ?1 AND owner = ?2 ORDER BY position, key",
                params![LedgerEntry::KIND, owner_id],
            )?;
            let corrections = select_rows(
                tx.conn,
                "SELECT body FROM records WHERE kind = ?1 AND owner = ?2 ORDER BY position, key",
                params![Correction::KIND, owner_id],
            )?;
            Ok((entries, corrections))
        })
    }

    pub fn list_ledger(
        &self,
        first_day: &str,
        last_day: &str,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
    ) -> ServerResult<Page<LedgerEntry>> {
        self.page_by_days(
            first_day,
            last_day,
            project_id,
            page,
            limit,
            |e: &LedgerEntry| {
                page_token(LedgerEntry::KIND, microseconds(e.launched_at), &e.worker_id)
            },
        )
    }

    pub fn list_corrections(
        &self,
        first_day: &str,
        last_day: &str,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
    ) -> ServerResult<Page<Correction>> {
        self.page_by_days(
            first_day,
            last_day,
            project_id,
            page,
            limit,
            |c: &Correction| {
                page_token(
                    Correction::KIND,
                    microseconds(c.made_at),
                    &format!("{}/{}", c.worker_id, c.number),
                )
            },
        )
    }

    pub fn list_bill_lines(&self, first_day: &str, last_day: &str) -> ServerResult<Vec<BillLine>> {
        let conn = self.connect(WAIT_TIMEOUT_MS)?;
        let days: Vec<BillDay> = select_rows(
            &conn,
            "SELECT body FROM records WHERE kind = ?1 AND key BETWEEN ?2 AND ?3 ORDER BY key",
            params![BillDay::KIND, first_day, last_day],
        )?;
        Ok(days.into_iter().flat_map(|day| day.lines).collect())
    }

    pub fn list_due_cleanups(&self, now: UtcTime, limit: usize) -> ServerResult<Vec<DueCleanup>> {
        self.reading(|tx| {
            let lim = i64::try_from(limit).unwrap_or(50);
            let mut stmt = tx
                .conn
                .prepare("SELECT kind, body FROM records WHERE due <= ?1 ORDER BY due, kind, key LIMIT ?2")
                .map_err(map_db_err)?;
            let mut rows = stmt
                .query(params![microseconds(now), lim])
                .map_err(map_db_err)?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(map_db_err)? {
                let kind: String = row.get(0).map_err(map_db_err)?;
                let body: String = row.get(1).map_err(map_db_err)?;
                match kind.as_str() {
                    "Job" => out.push(DueCleanup::Job(Box::new(parse_body(&body)?))),
                    "Session" => out.push(DueCleanup::Session(Box::new(parse_body(&body)?))),
                    "Scene" => out.push(DueCleanup::Scene(Box::new(parse_body(&body)?))),
                    _ => {}
                }
            }
            Ok(out)
        })
    }

    pub fn read_pools_view(
        &self,
        now: UtcTime,
        project_id: Option<&str>,
    ) -> ServerResult<brender_cloud::firestore::PoolsView> {
        let (day_key, month_key) = ledger::periods_of(now, &self.settings.time_zone)?;
        self.reading(|tx| {
            let controls = tx.get::<Controls>(ONLY)?.ok_or_else(|| {
                ServerError::StoreUnavailable("deployment not initialized".into())
            })?;
            let (day, month) = tx.periods(&day_key, &month_key)?;
            let mut pools = Vec::new();
            let mut hosts = Vec::new();
            for p in &self.settings.pools {
                if let Some(pool) = tx.get::<Pool>(&p.pool_id)? {
                    pools.push(pool);
                }
                if p.backend == Backend::Metal
                    && let Some(host) = tx.get::<HostState>(&p.pool_id)?
                {
                    hosts.push(host);
                }
            }
            let project = match project_id {
                Some(id) => tx.get::<Project>(id)?,
                None => None,
            };
            Ok(brender_cloud::firestore::PoolsView {
                controls,
                day,
                month,
                pools,
                hosts,
                project,
            })
        })
    }

    pub fn scheduler_snapshot(&self, now: UtcTime) -> ServerResult<Snapshot> {
        let (day_key, month_key) = ledger::periods_of(now, &self.settings.time_zone)?;
        self.reading(|tx| {
            let controls = tx.get::<Controls>(ONLY)?.ok_or_else(|| {
                ServerError::StoreUnavailable("deployment not initialized".into())
            })?;
            let (day, month) = tx.periods(&day_key, &month_key)?;
            let mut pools = Vec::new();
            let mut hosts = Vec::new();
            for p in &self.settings.pools {
                if let Some(pool) = tx.get::<Pool>(&p.pool_id)? {
                    pools.push(pool);
                }
                if p.backend == Backend::Metal
                    && let Some(host) = tx.get::<HostState>(&p.pool_id)?
                {
                    hosts.push(host);
                }
            }
            let mut jobs: Vec<Job> = tx.select_open()?;
            let mut sessions: Vec<Session> = tx.select_open()?;
            let mut workers: Vec<Worker> = tx.select_open()?;
            let chunks: Vec<Chunk> = tx.select_open()?;
            load_extra_snapshot_records(tx, &pools, &mut workers, &mut jobs, &mut sessions)?;
            Ok(Snapshot {
                controls,
                day,
                month,
                pools,
                hosts,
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
        })
    }

    fn page_by_project<R: RecordMeta>(
        &self,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
        make_token: impl Fn(&R) -> String,
    ) -> ServerResult<Page<R>> {
        let lim = i64::try_from(limit.saturating_add(1)).unwrap_or(101);
        let items: Vec<R> = self.reading(|tx| match page {
            Some(cursor) => {
                let (pos, key) = parse_page_token(R::KIND, cursor)?;
                select_rows(
                    tx.conn,
                    "SELECT body FROM records WHERE kind = ?1 AND (?2 IS NULL OR project = ?2) AND (position, key) < (?3, ?4) ORDER BY position DESC, key DESC LIMIT ?5",
                    params![R::KIND, project_id, pos, key, lim],
                )
            }
            None => select_rows(
                tx.conn,
                "SELECT body FROM records WHERE kind = ?1 AND (?2 IS NULL OR project = ?2) ORDER BY position DESC, key DESC LIMIT ?3",
                params![R::KIND, project_id, lim],
            ),
        })?;
        Ok(finish_page(items, limit, make_token))
    }

    fn page_by_days<R: RecordMeta>(
        &self,
        first_day: &str,
        last_day: &str,
        project_id: Option<&str>,
        page: Option<&str>,
        limit: usize,
        make_token: impl Fn(&R) -> String,
    ) -> ServerResult<Page<R>> {
        let lim = i64::try_from(limit.saturating_add(1)).unwrap_or(501);
        let items: Vec<R> = self.reading(|tx| match page {
            Some(cursor) => {
                let (pos, key) = parse_page_token(R::KIND, cursor)?;
                select_rows(
                    tx.conn,
                    "SELECT body FROM records WHERE kind = ?1 AND day BETWEEN ?2 AND ?3 AND (?4 IS NULL OR project = ?4) AND (position, key) < (?5, ?6) ORDER BY position DESC, key DESC LIMIT ?7",
                    params![R::KIND, first_day, last_day, project_id, pos, key, lim],
                )
            }
            None => select_rows(
                tx.conn,
                "SELECT body FROM records WHERE kind = ?1 AND day BETWEEN ?2 AND ?3 AND (?4 IS NULL OR project = ?4) ORDER BY position DESC, key DESC LIMIT ?5",
                params![R::KIND, first_day, last_day, project_id, lim],
            ),
        })?;
        Ok(finish_page(items, limit, make_token))
    }
}

fn load_extra_snapshot_records(
    tx: &Tx<'_>,
    pools: &[Pool],
    workers: &mut Vec<Worker>,
    jobs: &mut Vec<Job>,
    sessions: &mut Vec<Session>,
) -> ServerResult<()> {
    let known_workers: BTreeSet<String> = workers.iter().map(|w| w.worker_id.clone()).collect();
    let to_confirm: BTreeSet<&str> = pools
        .iter()
        .flat_map(|p| p.to_confirm.iter().map(String::as_str))
        .filter(|id| !known_workers.contains(*id))
        .collect();
    for id in to_confirm {
        if let Some(worker) = tx.get::<Worker>(id)? {
            workers.push(worker);
        }
    }
    let known_jobs: BTreeSet<String> = jobs.iter().map(|j| j.job_id.clone()).collect();
    let known_sessions: BTreeSet<String> = sessions.iter().map(|s| s.session_id.clone()).collect();
    let mut missing_jobs = BTreeSet::new();
    let mut missing_sessions = BTreeSet::new();
    for w in workers.iter().filter(|w| w.state != WorkerState::Settled) {
        match &w.work {
            Work::Job(id) if !known_jobs.contains(id) => {
                missing_jobs.insert(id.clone());
            }
            Work::Session(id) if !known_sessions.contains(id) => {
                missing_sessions.insert(id.clone());
            }
            _ => {}
        }
    }
    for id in missing_jobs {
        if let Some(job) = tx.get::<Job>(&id)? {
            jobs.push(job);
        }
    }
    for id in missing_sessions {
        if let Some(session) = tx.get::<Session>(&id)? {
            sessions.push(session);
        }
    }
    Ok(())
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

fn save_records(conn: &Connection, records: &[Record]) -> ServerResult<()> {
    let mut stmt = conn.prepare(SAVE_SQL).map_err(map_db_err)?;
    for record in records {
        let row = row_of(record)?;
        stmt.execute(params![
            row.kind,
            row.key,
            row.project,
            row.owner,
            row.position,
            row.day,
            row.is_open,
            row.due,
            row.body,
        ])
        .map_err(map_db_err)?;
    }
    Ok(())
}

fn load_one<R: RecordMeta>(conn: &Connection, key: &str) -> ServerResult<Option<R>> {
    let mut stmt = conn
        .prepare("SELECT body FROM records WHERE kind = ?1 AND key = ?2")
        .map_err(map_db_err)?;
    let found: Option<String> = stmt
        .query_row(params![R::KIND, key], |row| row.get(0))
        .optional()
        .map_err(map_db_err)?;
    found.as_deref().map(parse_body).transpose()
}

fn select_rows<R: RecordMeta>(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> ServerResult<Vec<R>> {
    let mut stmt = conn.prepare(sql).map_err(map_db_err)?;
    let mut rows = stmt.query(params).map_err(map_db_err)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(map_db_err)? {
        let body: String = row.get(0).map_err(map_db_err)?;
        out.push(parse_body(&body)?);
    }
    Ok(out)
}

fn parse_body<R: RecordMeta>(body: &str) -> ServerResult<R> {
    serde_json::from_str(body).map_err(|e| ServerError::StoreUnavailable(e.to_string()))
}

fn map_db_err(err: rusqlite::Error) -> ServerError {
    let msg = err.to_string();
    drop(err);
    ServerError::StoreUnavailable(msg)
}

fn set_file_mode_0600(path: &std::path::Path) -> ServerResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| ServerError::Config(format!("chmod {}: {e}", path.display())))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
