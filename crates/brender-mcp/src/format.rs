use std::{fmt::Write, sync::LazyLock};

use brender_client::{
    ClientConfig, ClientError, SkippedEntry, StopOutcome, StopWarning, protocol_compatibility_hint,
    session_ended,
};
use brender_protocol::{
    client::{CommandAnswer, CommandSummary, LimitLeft, PoolsAnswer, SessionAnswer, SessionState},
    redact::{format_refusal, printable, redact_text},
    types::{NanoUsd, OperationId, Positive, SessionId, UtcTime},
    wire::{CommandKind, FailureReason},
};
use regex_lite::Regex;
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Value, json};

const OUTPUT_HEAD_CHARS: usize = 2_000;
const OUTPUT_TAIL_CHARS: usize = 6_000;

const NANOS_PER_USD: i128 = 1_000_000_000;
const SECONDS_PER_MINUTE: i64 = 60;
const SECONDS_PER_HOUR: i128 = 3600;
const IDLE_NOTICE_SECONDS: i64 = 120;

type Pattern = LazyLock<Result<Regex, regex_lite::Error>>;
static PROGRESS: Pattern = LazyLock::new(|| {
    Regex::new(
        r"^Fra:\d+\s+Mem:[^|]*\|.*(?:Sample\s+\d+/\d+|Synchronizing|Syncing|Path Tracing Tile)",
    )
});
static DIAGNOSTIC: Pattern =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:error|warning|traceback|exception|fatal)\b"));

pub fn text(message: impl AsRef<str>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(redact_text(message.as_ref()))])
}

pub fn failure(message: &str) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(redact_text(message))])
}

pub fn error(error: ClientError) -> String {
    match error {
        ClientError::Refused(answer) => {
            let mut message = format_refusal(&answer);
            if let Some(seconds) = answer
                .possible_seconds
                .filter(|s| i64::from(*s) >= SECONDS_PER_MINUTE)
            {
                let _ = write!(
                    message,
                    ". Try start_session(minutes={})",
                    i64::from(seconds) / SECONDS_PER_MINUTE
                );
            }
            message
        }
        ClientError::Unauthorized => "[unauthorized] API key rejected".into(),
        ClientError::Forbidden => "[forbidden] permission denied".into(),
        ClientError::NotFound => "[not_found] resource not found".into(),
        ClientError::Unavailable | ClientError::DeadlineExceeded => {
            "[unavailable] service unavailable or deadline exceeded".into()
        }
        ClientError::DestinationExists => {
            "Destination exists. Choose another or pass overwrite=true".into()
        }
        other => other.to_string(),
    }
}

fn usd(nano: i128) -> Value {
    let whole = nano / NANOS_PER_USD;
    let fraction = nano % NANOS_PER_USD;
    format!("{whole}.{fraction:09}")
        .parse()
        .unwrap_or(Value::Null)
}

fn limit(left: &LimitLeft) -> Value {
    json!({
        "limit_usd": usd(i64::from(left.limit_nano_usd).into()),
        "left_usd": usd(i64::from(left.left_nano_usd).into()),
        "next_at": left.next_at
    })
}

pub fn pools(
    answer: &PoolsAnswer,
    config: &ClientConfig,
    worker_protocols: Option<&[Positive]>,
) -> CallToolResult {
    let limits = answer
        .limits_left
        .as_ref()
        .map(|l| json!({"day": limit(&l.day), "month": limit(&l.month)}));
    let pools: Vec<_> = answer
        .pools
        .iter()
        .map(|pool| {
            let rate = i128::from(i64::from(pool.price_nano_usd_per_second));
            json!({
                "pool": pool.pool,
                "provider": pool.provider,
                "region": redact_text(&pool.region),
                "gpu": redact_text(&pool.gpu),
                "status": pool.status,
                "usd_per_hour": usd(rate * SECONDS_PER_HOUR),
                "allow_auto": pool.allow_auto,
                "max_workers": pool.max_workers
            })
        })
        .collect();
    let mut targets = serde_json::Map::new();
    for (name, entries) in &config.targets {
        let safe = entries
            .iter()
            .map(|entry| Value::String(redact_text(entry)));
        targets.insert(redact_text(name), Value::Array(safe.collect()));
    }
    let mut result = json!({
        "targets": targets,
        "paused": answer.paused,
        "default_pool_order": answer.default_pool_order,
        "limits_left": limits,
        "pools": pools,
        "worker_protocols": worker_protocols,
        "project_rule": config.matched_project_rule
    });
    if let Some(fields) = result.as_object_mut() {
        if let Some(default) = &config.default_target {
            fields.insert("default_target".into(), Value::String(redact_text(default)));
        }
        let compatibility_hint = match worker_protocols {
            Some(protocols) => protocol_compatibility_hint(protocols),
            None => Some("Could not verify server worker protocols (/v1/health failed)."),
        };
        if let Some(hint) = compatibility_hint {
            fields.insert("compatibility_hint".into(), Value::String(hint.into()));
        }
    }
    CallToolResult::success(vec![ContentBlock::text(result.to_string())])
}

fn normalize_lines(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "\n")
}

fn collapse(output: &str) -> String {
    let (Ok(progress), Ok(diagnostic)) = (PROGRESS.as_ref(), DIAGNOSTIC.as_ref()) else {
        return output.to_owned();
    };
    let mut kept = Vec::new();
    let mut pending = None;
    let lines = printable(&normalize_lines(output));
    for line in lines.lines() {
        if progress.is_match(line) && !diagnostic.is_match(line) {
            pending = Some(line);
        } else {
            kept.extend(pending.take());
            kept.push(line);
        }
    }
    kept.extend(pending);
    kept.join("\n")
}

fn foreign(message: &mut String, value: &str) {
    for line in value.split('\n') {
        message.push_str("\n  | ");
        message.push_str(line);
    }
}

fn output(message: &mut String, value: &str, hint: &str) {
    let safe = redact_text(&normalize_lines(value));
    let count = safe.chars().count();
    if count <= OUTPUT_HEAD_CHARS + OUTPUT_TAIL_CHARS {
        foreign(message, &safe);
        return;
    }
    foreign(
        message,
        &safe.chars().take(OUTPUT_HEAD_CHARS).collect::<String>(),
    );
    let _ = write!(
        message,
        "\n[... {} chars omitted{hint}]",
        count - OUTPUT_HEAD_CHARS - OUTPUT_TAIL_CHARS
    );
    foreign(
        message,
        &safe
            .chars()
            .skip(count - OUTPUT_TAIL_CHARS)
            .collect::<String>(),
    );
}

pub fn lookup(id: &SessionId, command: &OperationId) -> String {
    format!("session_status(session_id='{id}', command_id='{command}')")
}

pub fn command(id: &SessionId, answer: &CommandAnswer) -> String {
    let cid = &answer.command_id;
    let state = answer.state;
    let mut message = format!(
        "command {cid} #{}: {state} (generation {})",
        answer.sequence, answer.generation
    );
    if let Some(seconds) = answer
        .idle_before_seconds
        .map(i64::from)
        .filter(|&s| s > IDLE_NOTICE_SECONDS)
    {
        let _ = write!(
            message,
            "\nthe machine waited {} minutes before this",
            seconds / SECONDS_PER_MINUTE
        );
    }
    if let Some(hash) = &answer.scene_sha256 {
        let _ = write!(message, "\nsaved scene: {hash}");
    }
    let hint = format!("; run `brender session result {id} {cid}` for full output");
    if !answer.output.is_empty() {
        if answer.kind == CommandKind::Save {
            message.push_str("\nNOT everything is in this save:");
            output(&mut message, &answer.output, &hint);
        } else {
            message.push_str("\nprinted:");
            output(&mut message, &collapse(&answer.output), &hint);
        }
    }
    if !answer.error.is_empty() {
        message.push_str("\nerror:");
        output(&mut message, &answer.error, &hint);
    }
    message
}

fn session_header(s: &SessionAnswer) -> String {
    let state = s.state;
    let mut message = format!(
        "session_id: {}\n{state}, pool {}, generation {}",
        s.session_id, s.pool, s.generation
    );
    if let Some(reason) = s.waiting {
        let _ = write!(message, "\nwaiting: {reason}");
        if !s.waiting_detail.is_empty() {
            output(&mut message, &s.waiting_detail, "");
        }
    }
    if s.stop_asked && s.ended_at.is_none() {
        message.push_str("\nstopping, takes no more commands");
    } else if matches!(s.state, SessionState::Waiting | SessionState::Starting) {
        let _ = write!(
            message,
            "\nCheck session_status(session_id='{}')",
            s.session_id
        );
    }
    if let Some(minutes) = s.possible_minutes.filter(|m| i64::from(*m) > 0) {
        let _ = write!(message, "\nTry start_session(minutes={minutes})");
    }
    if let Some(save) = &s.last_save {
        let _ = write!(message, "\nlast save: {}", save.scene_sha256);
    }
    if let Some(failure) = &s.failure {
        let _ = write!(message, "\n{}", failure.reason);
        match failure.reason {
            FailureReason::ScriptsBlocked => {
                message.push_str(". Only for trusted files, pass allow_scripts=true");
            }
            FailureReason::FilesMissing => {
                message.push_str(". Pack missing assets and call start_session again");
            }
            _ => {}
        }
        output(&mut message, &failure.message, "");
    }
    message
}

pub fn session(s: &SessionAnswer) -> String {
    let mut message = session_header(s);
    if !s.message.is_empty() {
        output(&mut message, &s.message, "");
    }
    message
}

fn append_commands(message: &mut String, commands: &[CommandSummary]) {
    for command in commands {
        let _ = write!(
            message,
            "\n#{}  {}  {}",
            command.sequence, command.state, command.command_id
        );
    }
}

fn status_json(session: &SessionAnswer, since: Option<usize>) -> Value {
    let now = UtcTime::now();
    let idle_seconds = session
        .idle_since
        .map(|at| now.duration_since(at).as_secs().max(0));
    let remaining_seconds = match (session.limit_at, session.idle_ends_at) {
        (Some(limit), Some(idle)) => {
            let left_limit = limit.duration_since(now).as_secs().max(0);
            let left_idle = idle.duration_since(now).as_secs().max(0);
            Some(left_limit.min(left_idle))
        }
        (Some(at), None) | (None, Some(at)) => Some(at.duration_since(now).as_secs().max(0)),
        (None, None) => None,
    };
    let nano = |n: NanoUsd| i128::from(i64::from(n));
    let cost = &session.cost;
    let total =
        nano(cost.settled_nano_usd) + nano(cost.unsettled_estimate_nano_usd.unwrap_or_default());
    json!({
        "session": session.session_id,
        "pool": session.pool,
        "state": session.state,
        "generation": session.generation,
        "worker_protocol": session.image.worker_protocol,
        "limit_at": session.limit_at,
        "idle_since": session.idle_since,
        "idle_seconds": idle_seconds,
        "ends_by_itself_at": session.idle_ends_at,
        "remaining_seconds": remaining_seconds,
        "cost_usd": usd(total),
        "reserved_usd": usd(nano(cost.reserved_nano_usd)),
        "commands_since_save": since,
        "last_save": session.last_save.as_ref().map(|save| &save.scene_sha256),
        "waiting": session.waiting,
        "waiting_detail": redact_text(&session.waiting_detail)
    })
}

fn with_status_json(human: &str, session: &SessionAnswer, since: Option<usize>) -> CallToolResult {
    let mut full = redact_text(human);
    let _ = write!(full, "\n{}", status_json(session, since));
    CallToolResult::success(vec![ContentBlock::text(full)])
}

pub fn started(s: &SessionAnswer, skipped: &[SkippedEntry]) -> CallToolResult {
    let mut message = session(s);
    for entry in skipped {
        let _ = write!(message, "\nskipped {entry}");
    }
    let mut result = with_status_json(&message, s, None);
    result.is_error = Some(session_ended(s.state));
    result
}

pub fn status(
    s: &SessionAnswer,
    history: Result<Vec<CommandSummary>, ClientError>,
    saved: i64,
) -> CallToolResult {
    let mut message = session(s);
    let since = match history {
        Ok(commands) => {
            append_commands(&mut message, &commands);
            Some(
                commands
                    .iter()
                    .filter(|c| i64::from(c.sequence) > saved)
                    .count(),
            )
        }
        Err(e) => {
            let _ = write!(message, "\nCommand history unverified. {}", error(e));
            None
        }
    };
    with_status_json(&message, s, since)
}

pub fn stop_uncertain(id: &SessionId, cause: ClientError) -> String {
    format!(
        "{}. Session {id} may still be billing. Please retry stop_session(session_id='{id}').",
        error(cause)
    )
}

pub fn stop(outcome: StopOutcome) -> CallToolResult {
    match outcome {
        StopOutcome::Stopping { session: s, error } => {
            let mut message = session(&s);
            message.push_str("\nStill stopping.");
            if let Some(cause) = error {
                let _ = write!(message, "\n{}", stop_uncertain(&s.session_id, cause));
                return failure(&message);
            }
            message.push_str(" The service may continue billing. Check session_status.");
            text(message)
        }
        StopOutcome::EndedUnverified {
            session: s,
            error: cause,
        } => failure(&format!(
            "{}\nChanges unverified. {}",
            session(&s),
            error(cause)
        )),
        StopOutcome::Ended {
            session,
            commands_since_save,
            lost_changes,
            warnings,
        } => {
            let mut message = session_header(&session);
            append_commands(&mut message, &commands_since_save);
            if !lost_changes.is_empty() {
                message.push_str("\nLOST: commands ran after the last save");
                let _ = write!(message, " ({} affected)", lost_changes.len());
            } else if warnings.is_empty() && session.state == SessionState::Ended {
                message.push_str("\nNo unsaved commands reported");
            }
            for warning in warnings {
                match warning {
                    StopWarning::Trusted(line) => {
                        let _ = write!(message, "\n{line}");
                    }
                    StopWarning::FinalSaveMessage(value) => {
                        message.push_str("\nfinal save reported:");
                        output(&mut message, &value, "");
                    }
                    StopWarning::PackingOutput(value) => {
                        message.push_str("\nNOT everything is in this save:");
                        output(&mut message, &value, "");
                    }
                }
            }
            let mut result = text(message);
            result.is_error =
                Some(!lost_changes.is_empty() || session.state != SessionState::Ended);
            result
        }
    }
}
