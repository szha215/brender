use std::{collections::HashSet, fmt::Write, path::Path, time::Duration};

use brender_client::{
    ClientError, Placed, Placement, SettleMode, SkippedEntry, WaitOutcome, session_ended,
};
use brender_protocol::{
    client::{Provider, SessionAnswer, SessionRequest, SessionState},
    types::{Gpu, Label, OperationId, PoolId, Positive, Region, SessionId, Sha256},
};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::time::Instant;

use super::{Answer, Context, Server, TOOL_BUDGET, random_id};
use crate::format;

const DEFAULT_MINUTES: i64 = 30;
const MIN_WAIT_SECONDS: i64 = 5;
const MAX_WAIT_SECONDS: i64 = 120;
const MAX_KEY_BYTES: usize = 128;
const RECENT_SAVED_COMMANDS: i64 = 5;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Start {
    scene: Option<String>,
    scene_path: Option<String>,
    target: Option<String>,
    pool: Option<PoolId>,
    provider: Option<Provider>,
    region: Option<Region>,
    gpu: Option<Gpu>,
    minutes: Option<Positive>,
    #[serde(default)]
    allow_scripts: bool,
    wait_seconds: Option<i64>,
    idempotency_key: Option<String>,
    label: Option<Label>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Stop {
    session_id: SessionId,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Status {
    session_id: Option<SessionId>,
    command_id: Option<OperationId>,
}

pub(super) fn is_blend_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("blend"))
}

impl Server {
    async fn placement(&self, args: &Start) -> Result<(Placement, Vec<SkippedEntry>), String> {
        let filter = Placement::filter(args.provider, args.region.clone(), args.gpu.clone());
        if args.target.is_some() && (args.pool.is_some() || filter.is_some()) {
            return Err("Use target or explicit placement fields".into());
        }
        match (&args.pool, filter) {
            (Some(_), Some(_)) => Err("pool conflicts with placement filters".into()),
            (Some(pool), None) => Ok((Placement::Pool(pool.clone()), Vec::new())),
            (None, Some(filter)) => Ok((filter, Vec::new())),
            (None, None) if args.target.is_none() && self.config.default_target.is_none() => {
                Ok((Placement::Auto, Vec::new()))
            }
            (None, None) => {
                let pools = self.api.list_pools().await.map_err(format::error)?;
                let resolved = self
                    .config
                    .resolve_target(args.target.as_deref(), &pools)
                    .map_err(format::error)?;
                Ok((resolved.placement, resolved.skipped))
            }
        }
    }

    async fn scene_hash(&self, value: &str) -> Result<Sha256, String> {
        if value == "blank" {
            return Ok(self
                .transfers
                .upload_scene_bytes(brender_client::BLANK_CYCLES_BLEND)
                .await
                .map_err(format::error)?
                .sha256);
        }
        if let Ok(hash) = value.parse() {
            return Ok(hash);
        }
        let path = Path::new(value);
        if !is_blend_path(path) {
            return Err("Use a regular .blend file or a stored scene SHA-256".into());
        }
        let metadata = tokio::fs::symlink_metadata(path)
            .await
            .map_err(|e| format::error(e.into()))?;
        if !metadata.is_file() {
            return Err("Scene must be a regular .blend file".into());
        }
        Ok(self
            .transfers
            .upload_scene(path)
            .await
            .map_err(format::error)?
            .sha256)
    }

    async fn prepare_start(
        &self,
        args: Start,
    ) -> Result<(SessionRequest, Vec<SkippedEntry>), String> {
        let ((Some(scene), None) | (None, Some(scene))) = (&args.scene, &args.scene_path) else {
            return Err("Give exactly one of scene or scene_path".into());
        };
        let (placement, skipped) = self.placement(&args).await?;
        let mut request = SessionRequest {
            scene_sha256: self.scene_hash(scene).await?,
            minutes: Some(args.minutes.unwrap_or(DEFAULT_MINUTES.try_into()?)),
            allow_scripts: args.allow_scripts,
            label: args.label,
            pool: None,
            provider: None,
            region: None,
            gpu: None,
        };
        request.set_placement(placement)?;
        Ok((request, skipped))
    }

    pub(super) async fn start(&self, mut args: Start, ctx: &Context) -> Answer {
        let budget = args.wait_seconds.map_or(TOOL_BUDGET, |s| {
            Duration::from_secs(s.clamp(MIN_WAIT_SECONDS, MAX_WAIT_SECONDS).unsigned_abs())
        });
        let supplied = args.idempotency_key.take();
        let key = match &supplied {
            Some(key)
                if (1..=MAX_KEY_BYTES).contains(&key.len())
                    && key.bytes().all(|b| b.is_ascii_graphic()) =>
            {
                key.clone()
            }
            Some(_) => {
                return Err(format!(
                    "idempotency_key requires 1 to {MAX_KEY_BYTES} visible ASCII characters"
                ));
            }
            None => random_id()?.to_string(),
        };
        let cancelled = async {
            tokio::select! {
                () = ctx.ct.cancelled() => (),
                () = self.shutdown.cancelled() => (),
            }
        };
        tokio::pin!(cancelled);
        let (request, skipped) = tokio::select! {
            biased;
            () = &mut cancelled => return Err("Cancelled before start".into()),
            result = self.prepare_start(args) => result?,
        };
        let _start = supplied.is_none().then(|| self.auto_starts.token());
        if ctx.ct.is_cancelled() || self.shutdown.is_cancelled() {
            return Err("Cancelled before start".into());
        }
        let until = Instant::now() + budget;
        let session = self.api.start_session(&request, &key).await.map_err(|error| {
            if error.is_outcome_unknown() {
                format!("A session may be billing. Check session_status() or retry with idempotency_key='{key}'")
            } else {
                format::error(error)
            }
        })?;
        let id = session.session_id.clone();
        tokio::select! {
            biased;
            () = cancelled => {
                if supplied.is_none() {
                    self.api.stop_session(&id).await.map_err(|e| format::stop_uncertain(&id, e))?;
                }
                Err(format!("Start cancelled. Check session_status(session_id='{id}')"))
            }
            result = self.await_open(session, until, &skipped) => result,
        }
    }

    async fn await_open(
        &self,
        initial: SessionAnswer,
        until: Instant,
        skipped: &[SkippedEntry],
    ) -> Answer {
        let id = &initial.session_id;
        let latest = if matches!(
            initial.state,
            SessionState::Waiting | SessionState::Starting
        ) || initial.stop_asked
        {
            let remaining = until.saturating_duration_since(Instant::now());
            match self
                .api
                .wait_for_session(id, SettleMode::UntilOpen, remaining, |_| {})
                .await
            {
                Ok(WaitOutcome::Finished(s) | WaitOutcome::StillRunning(s)) => s,
                Err(ClientError::DeadlineExceeded) => initial,
                Err(e) => {
                    return Err(format!(
                        "session_id: {id}\n{}. Check session_status.",
                        format::error(e)
                    ));
                }
            }
        } else {
            initial
        };
        let mut message = format::session(&latest);
        for entry in skipped {
            let _ = write!(message, "\nskipped {entry}");
        }
        let mut result = format::text(message);
        result.is_error = Some(session_ended(latest.state));
        Ok(result)
    }

    async fn open_sessions(&self) -> Answer {
        let mut lines = Vec::new();
        let mut seen = HashSet::new();
        let mut page = None;
        let start = Instant::now();
        loop {
            let api = self
                .api
                .with_deadline(TOOL_BUDGET.saturating_sub(start.elapsed()));
            let list = match api.list_sessions(None, page.as_deref()).await {
                Ok(list) => list,
                Err(e) if page.is_some() => {
                    lines.push(format!("Session list incomplete. {}", format::error(e)));
                    break;
                }
                Err(e) => return Err(format::error(e)),
            };
            for item in list.sessions {
                if !session_ended(item.state) {
                    lines.push(format!(
                        "{} {}, pool {}",
                        item.session_id, item.state, item.pool
                    ));
                }
            }
            let Some(next) = list.next_page else { break };
            if !seen.insert(next.clone()) {
                lines.push("Session list incomplete. Pagination cycle detected.".into());
                break;
            }
            page = Some(next);
        }
        if lines.is_empty() {
            lines.push("no open session".into());
        }
        Ok(format::text(lines.join("\n")))
    }

    pub(super) async fn status(&self, args: Status) -> Answer {
        match (args.session_id, args.command_id) {
            (None, None) => self.open_sessions().await,
            (None, Some(_)) => Err("Give the session_id of the command too".into()),
            (Some(id), Some(command)) => self.command_status(&id, &command).await,
            (Some(id), None) => self.inspect(&id).await,
        }
    }

    async fn inspect(&self, id: &SessionId) -> Answer {
        let start = Instant::now();
        let session = match self
            .api
            .wait_for_session(id, SettleMode::UntilOpen, TOOL_BUDGET, |_| {})
            .await
            .map_err(format::error)?
        {
            WaitOutcome::Finished(session) | WaitOutcome::StillRunning(session) => session,
        };
        let saved = session
            .last_save
            .as_ref()
            .map_or(0, |s| i64::from(s.last_sequence));
        let after = (saved - RECENT_SAVED_COMMANDS).max(0).try_into()?;
        let remaining = TOOL_BUDGET.saturating_sub(start.elapsed());
        let history = tokio::time::timeout(
            remaining,
            self.api.with_deadline(remaining).list_commands(id, after),
        )
        .await
        .unwrap_or(Err(ClientError::DeadlineExceeded));
        Ok(format::status(&session, history, saved))
    }

    pub(super) async fn stop(&self, args: Stop) -> Answer {
        let id = &args.session_id;
        match self.api.stop_and_reconcile(id, TOOL_BUDGET).await {
            Ok(outcome) => Ok(format::stop(outcome)),
            Err(error) if error.is_outcome_unknown() => Err(format::stop_uncertain(id, error)),
            Err(error) => Err(format::error(error)),
        }
    }
}
