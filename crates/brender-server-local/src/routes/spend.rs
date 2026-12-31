use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{Query, State},
    http::HeaderMap,
};
use brender_core::{
    ledger,
    models::{Correction, Cost, LedgerEntry, MoneyState, Refusal, Scope, Work},
};
use brender_protocol::{
    client::{ActualReport, SpendGroup, SpendLines, SpendReport, SpendRow},
    types::{Count, NanoUsd},
};
use jiff::{civil::Date, tz::TimeZoneDatabase};
use serde::Deserialize;

use crate::{
    actual::build_actual_report,
    auth::{Caller, admin_key, project_or_admin_key},
    error::{ApiError, ServerResult},
    money::{limits_left, period_limit, read_money},
    services::Services,
};

const MOST_DAYS: i64 = 366;
const PAGE_LINES: usize = 500;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpendQuery {
    pub first_day: Option<String>,
    pub last_day: Option<String>,
    #[serde(default)]
    pub group_by: SpendGroup,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinesQuery {
    pub first_day: Option<String>,
    pub last_day: Option<String>,
    pub page: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaysQuery {
    pub first_day: Option<String>,
    pub last_day: Option<String>,
}

pub async fn read_actual(
    State(services): State<Services>,
    headers: HeaderMap,
    Query(query): Query<DaysQuery>,
) -> ServerResult<Json<ActualReport>> {
    let _ = admin_key(&services, &headers).await?;
    let report = services
        .blocking(move |svc| {
            let (first_day, last_day) =
                resolve_days(&svc, query.first_day.as_deref(), query.last_day.as_deref())?;
            build_actual_report(&svc, &first_day, &last_day)
        })
        .await?;
    Ok(Json(report))
}

pub async fn read_spend(
    State(services): State<Services>,
    headers: HeaderMap,
    Query(query): Query<SpendQuery>,
) -> ServerResult<Json<SpendReport>> {
    let caller =
        project_or_admin_key(&services, &headers, &[Scope::Render, Scope::Session]).await?;
    let report = services
        .blocking(move |svc| build_spend_report(&svc, &caller, &query))
        .await?;
    Ok(Json(report))
}

pub async fn read_lines(
    State(services): State<Services>,
    headers: HeaderMap,
    Query(query): Query<LinesQuery>,
) -> ServerResult<Json<SpendLines>> {
    let caller =
        project_or_admin_key(&services, &headers, &[Scope::Render, Scope::Session]).await?;
    let lines = services
        .blocking(move |svc| build_spend_lines(&svc, &caller, &query))
        .await?;
    Ok(Json(lines))
}

fn today_day(services: &Services) -> ServerResult<String> {
    let zone = TimeZoneDatabase::bundled()
        .get(&services.settings.time_zone)
        .map_err(|_| ApiError::unavailable())?;
    Ok(zone.to_datetime(services.now()).date().to_string())
}

fn resolve_days(
    services: &Services,
    first: Option<&str>,
    last: Option<&str>,
) -> ServerResult<(String, String)> {
    let last_day = match last {
        Some(day) => day.to_owned(),
        None => today_day(services)?,
    };
    let first_day = match first {
        Some(day) => day.to_owned(),
        None => format!("{}-01", last_day.get(..7).unwrap_or(&last_day)),
    };
    check_days(&first_day, &last_day)?;
    Ok((first_day, last_day))
}

fn check_days(first: &str, last: &str) -> ServerResult<()> {
    let start: Date = first
        .parse()
        .map_err(|_| ApiError::invalid_request("invalid first_day"))?;
    let end: Date = last
        .parse()
        .map_err(|_| ApiError::invalid_request("invalid last_day"))?;
    let span = i64::from(
        end.since(start)
            .map_err(|_| ApiError::invalid_request("invalid days"))?
            .get_days(),
    ) + 1;
    if !(1..=MOST_DAYS).contains(&span) || first < "2000" || last >= "2100" {
        return Err(ApiError::invalid_request(format!(
            "first_day is not after last_day, and they span at most {MOST_DAYS} days of this century"
        ))
        .into());
    }
    Ok(())
}

fn build_spend_report(
    services: &Services,
    caller: &Caller,
    query: &SpendQuery,
) -> ServerResult<SpendReport> {
    let (first_day, last_day) = resolve_days(
        services,
        query.first_day.as_deref(),
        query.last_day.as_deref(),
    )?;
    let mut rows = collect_grouped_rows(services, caller, &first_day, &last_day, query.group_by)?;
    if !matches!(query.group_by, SpendGroup::Day | SpendGroup::Month) {
        rows.sort_by(|a, b| {
            (b.cost_nano_usd, i64::from(b.reserved_nano_usd))
                .cmp(&(a.cost_nano_usd, i64::from(a.reserved_nano_usd)))
                .then_with(|| a.group.cmp(&b.group))
        });
    }
    let total = sum_rows("total".into(), &rows)?;
    let (today, this_month, left) = if caller.project_id().is_some() {
        let money = read_money(services)?;
        (None, None, limits_left(&services.settings, Some(&money)))
    } else {
        let (day_key, month_key) =
            ledger::periods_of(services.now(), &services.settings.time_zone)?;
        let controls = services.state.read_controls()?;
        let (day, month) = services.state.read_totals(&day_key, &month_key)?;
        (
            Some(period_limit(&day, controls.daily_limit_nano_usd)),
            Some(period_limit(&month, controls.monthly_limit_nano_usd)),
            None,
        )
    };
    Ok(SpendReport {
        first_day,
        last_day,
        group_by: query.group_by,
        rows,
        total,
        today,
        this_month,
        limits_left: left,
    })
}

fn collect_grouped_rows(
    services: &Services,
    caller: &Caller,
    first_day: &str,
    last_day: &str,
    group_by: SpendGroup,
) -> ServerResult<Vec<SpendRow>> {
    let (mut entries, corrections) =
        collect_all(services, first_day, last_day, caller.project_id())?;
    let mut by_worker: BTreeMap<String, Vec<Correction>> = BTreeMap::new();
    for c in corrections {
        by_worker.entry(c.worker_id.clone()).or_default().push(c);
    }
    for list in by_worker.values_mut() {
        list.sort_by_key(|c| c.number);
    }
    let known: std::collections::BTreeSet<String> =
        entries.iter().map(|e| e.worker_id.clone()).collect();
    for wid in by_worker.keys() {
        if !known.contains(wid)
            && let Some(entry) = services.state.read_ledger_entry(wid)?
            && caller
                .project_id()
                .is_none_or(|pid| pid == entry.project_id)
        {
            entries.push(entry);
        }
    }
    let mut groups: BTreeMap<String, Vec<SpendRow>> = BTreeMap::new();
    for entry in &entries {
        let corrs = by_worker.remove(&entry.worker_id).unwrap_or_default();
        let row = worker_row(entry, &corrs)?;
        groups
            .entry(group_key(entry, group_by))
            .or_default()
            .push(row);
    }
    if !by_worker.is_empty() {
        return Err(crate::error::ServerError::StoreUnavailable(
            "corrections without a ledger entry".into(),
        ));
    }
    groups
        .into_iter()
        .map(|(name, list)| sum_rows(name, &list))
        .collect()
}

pub(crate) fn collect_all_workers(
    services: &Services,
    first_day: &str,
    last_day: &str,
    project_id: Option<&str>,
) -> ServerResult<(Vec<LedgerEntry>, Vec<Correction>)> {
    collect_all(services, first_day, last_day, project_id)
}

fn collect_all(
    services: &Services,
    first_day: &str,
    last_day: &str,
    project_id: Option<&str>,
) -> ServerResult<(Vec<LedgerEntry>, Vec<Correction>)> {
    let mut corrections = Vec::new();
    let mut cursor = None;
    loop {
        let page = services.state.list_corrections(
            first_day,
            last_day,
            project_id,
            cursor.as_deref(),
            PAGE_LINES,
        )?;
        corrections.extend(page.items);
        cursor = page.next_page;
        if cursor.is_none() {
            break;
        }
    }
    let mut entries = Vec::new();
    let mut cursor = None;
    loop {
        let page = services.state.list_ledger(
            first_day,
            last_day,
            project_id,
            cursor.as_deref(),
            PAGE_LINES,
        )?;
        entries.extend(page.items);
        cursor = page.next_page;
        if cursor.is_none() {
            break;
        }
    }
    Ok((entries, corrections))
}

fn group_key(entry: &LedgerEntry, group: SpendGroup) -> String {
    match group {
        SpendGroup::Day => entry.day.clone(),
        SpendGroup::Month => entry.month.clone(),
        SpendGroup::Project => entry.project_id.clone(),
        SpendGroup::Job => match &entry.work {
            Work::Job(id) => id.clone(),
            Work::Session(_) => String::new(),
        },
        SpendGroup::Session => match &entry.work {
            Work::Session(id) => id.clone(),
            Work::Job(_) => String::new(),
        },
        SpendGroup::Label => entry.label.clone().unwrap_or_default(),
        SpendGroup::Pool => entry.pool_id.clone(),
        SpendGroup::Gpu => entry.gpu.clone(),
    }
}

fn overflow_err() -> crate::error::ServerError {
    ApiError::refusal(Refusal::Overflow, "spend total overflow").into()
}

fn checked_add(a: i64, b: i64) -> ServerResult<i64> {
    a.checked_add(b).ok_or_else(overflow_err)
}

fn non_neg_nano(value: i64) -> ServerResult<NanoUsd> {
    NanoUsd::try_from(value.max(0)).map_err(|_| overflow_err())
}

fn non_neg_count(value: i64) -> ServerResult<Count> {
    Count::try_from(value.max(0)).map_err(|_| overflow_err())
}

fn worker_real_time(
    entry: &LedgerEntry,
    corrs: &[Correction],
) -> Option<(brender_core::models::UtcTime, brender_core::models::UtcTime)> {
    for corr in corrs.iter().rev() {
        if let (Some(start), Some(end)) = (corr.started_at, corr.ended_at) {
            return Some((start, end));
        }
    }
    entry.started_at.zip(entry.ended_at)
}

fn phase_share_nano_usd(
    entry: &LedgerEntry,
    corrs: &[Correction],
    total: i64,
    phase_ms: brender_core::models::Milliseconds,
) -> ServerResult<NanoUsd> {
    let phase_i64 = i64::from(phase_ms);
    if entry.money != MoneyState::Settled || phase_i64 <= 0 || total <= 0 {
        return Ok(NanoUsd::default());
    }
    let Some((started_at, ended_at)) = worker_real_time(entry, corrs) else {
        return Ok(NanoUsd::default());
    };
    let diff_us = i128::from(ended_at.as_microsecond())
        .checked_sub(i128::from(started_at.as_microsecond()))
        .ok_or_else(overflow_err)?;
    if diff_us <= 0 {
        return Ok(NanoUsd::default());
    }
    let real_ms = diff_us.checked_add(999).ok_or_else(overflow_err)? / 1000;
    let p = &entry.phases;
    let reported_ms = i128::from(i64::from(p.starting_ms))
        .checked_add(i128::from(i64::from(p.loading_ms)))
        .and_then(|v| v.checked_add(i128::from(i64::from(p.rendering_ms))))
        .and_then(|v| v.checked_add(i128::from(i64::from(p.uploading_ms))))
        .and_then(|v| v.checked_add(i128::from(i64::from(p.idle_ms))))
        .ok_or_else(overflow_err)?;
    let denom = real_ms.max(reported_ms);
    let share = i128::from(total)
        .checked_mul(i128::from(phase_i64))
        .ok_or_else(overflow_err)?
        / denom;
    let share_i64 = i64::try_from(share).map_err(|_| overflow_err())?;
    non_neg_nano(share_i64)
}

fn worker_row(entry: &LedgerEntry, corrs: &[Correction]) -> ServerResult<SpendRow> {
    let mut cost = entry.cost.unwrap_or_default();
    for c in corrs {
        cost = Cost {
            gpu_nano_usd: checked_add(cost.gpu_nano_usd, c.change.gpu_nano_usd)?,
            cpu_nano_usd: checked_add(cost.cpu_nano_usd, c.change.cpu_nano_usd)?,
            memory_nano_usd: checked_add(cost.memory_nano_usd, c.change.memory_nano_usd)?,
        };
    }
    let total = cost.total_nano_usd().map_err(|_| overflow_err())?;
    let is_job = matches!(entry.work, Work::Job(_));
    let open = entry.money == MoneyState::Reserved;
    let lost = is_job && !open && entry.frames_done == 0;
    let unconfirmed = entry.money == MoneyState::Unconfirmed && corrs.is_empty();
    let reserved = if open {
        non_neg_nano(
            entry
                .reserved
                .total_nano_usd()
                .map_err(|_| overflow_err())?,
        )?
    } else {
        NanoUsd::default()
    };
    let done = i64::try_from(entry.frames_done).map_err(|_| overflow_err())?;
    let failed = i64::try_from(entry.frames_lost).map_err(|_| overflow_err())?;
    Ok(SpendRow {
        group: entry.worker_id.clone(),
        cost_nano_usd: total,
        render_cost_nano_usd: if is_job { total } else { 0 },
        gpu_nano_usd: cost.gpu_nano_usd,
        cpu_nano_usd: cost.cpu_nano_usd,
        memory_nano_usd: cost.memory_nano_usd,
        reserved_nano_usd: reserved,
        unconfirmed_nano_usd: if unconfirmed {
            non_neg_nano(total)?
        } else {
            NanoUsd::default()
        },
        workers: non_neg_count(1)?,
        frames_done: non_neg_count(done)?,
        frames_lost: non_neg_count(failed)?,
        starting_nano_usd: phase_share_nano_usd(entry, corrs, total, entry.phases.starting_ms)?,
        loading_nano_usd: phase_share_nano_usd(entry, corrs, total, entry.phases.loading_ms)?,
        idle_nano_usd: phase_share_nano_usd(entry, corrs, total, entry.phases.idle_ms)?,
        lost_work_nano_usd: if lost {
            non_neg_nano(total)?
        } else {
            NanoUsd::default()
        },
        rendering_nano_usd: Some(phase_share_nano_usd(
            entry,
            corrs,
            total,
            entry.phases.rendering_ms,
        )?),
    })
}

fn sum_rows(group: String, rows: &[SpendRow]) -> ServerResult<SpendRow> {
    let (mut cost, mut render, mut gpu, mut cpu, mut mem) = (0i64, 0i64, 0i64, 0i64, 0i64);
    let (mut res, mut unc, mut wrk, mut done, mut lost, mut lw) =
        (0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
    let (mut start, mut load, mut idle, mut rend) = (0i64, 0i64, 0i64, 0i64);
    for r in rows {
        cost = checked_add(cost, r.cost_nano_usd)?;
        render = checked_add(render, r.render_cost_nano_usd)?;
        gpu = checked_add(gpu, r.gpu_nano_usd)?;
        cpu = checked_add(cpu, r.cpu_nano_usd)?;
        mem = checked_add(mem, r.memory_nano_usd)?;
        res = checked_add(res, i64::from(r.reserved_nano_usd))?;
        unc = checked_add(unc, i64::from(r.unconfirmed_nano_usd))?;
        wrk = checked_add(wrk, i64::from(r.workers))?;
        done = checked_add(done, i64::from(r.frames_done))?;
        lost = checked_add(lost, i64::from(r.frames_lost))?;
        start = checked_add(start, i64::from(r.starting_nano_usd))?;
        load = checked_add(load, i64::from(r.loading_nano_usd))?;
        idle = checked_add(idle, i64::from(r.idle_nano_usd))?;
        lw = checked_add(lw, i64::from(r.lost_work_nano_usd))?;
        rend = checked_add(rend, i64::from(r.rendering_nano_usd.unwrap_or_default()))?;
    }
    Ok(SpendRow {
        group,
        cost_nano_usd: cost,
        render_cost_nano_usd: render,
        gpu_nano_usd: gpu,
        cpu_nano_usd: cpu,
        memory_nano_usd: mem,
        reserved_nano_usd: non_neg_nano(res)?,
        unconfirmed_nano_usd: non_neg_nano(unc)?,
        workers: non_neg_count(wrk)?,
        frames_done: non_neg_count(done)?,
        frames_lost: non_neg_count(lost)?,
        starting_nano_usd: non_neg_nano(start)?,
        loading_nano_usd: non_neg_nano(load)?,
        idle_nano_usd: non_neg_nano(idle)?,
        lost_work_nano_usd: non_neg_nano(lw)?,
        rendering_nano_usd: Some(non_neg_nano(rend)?),
    })
}

fn encode_spend_lines(
    entries_raw: Vec<LedgerEntry>,
    corrs_raw: Vec<Correction>,
    hide_exec: bool,
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let entries = entries_raw
        .into_iter()
        .map(|mut e| {
            if hide_exec {
                e.execution_id = None;
            }
            serde_json::to_value(e).unwrap_or_default()
        })
        .collect();
    let corrections = corrs_raw
        .into_iter()
        .map(|c| serde_json::to_value(c).unwrap_or_default())
        .collect();
    (entries, corrections)
}

fn build_spend_lines(
    services: &Services,
    caller: &Caller,
    query: &LinesQuery,
) -> ServerResult<SpendLines> {
    let (first_day, last_day, kind, place) = match &query.page {
        None => {
            let (first, last) = resolve_days(
                services,
                query.first_day.as_deref(),
                query.last_day.as_deref(),
            )?;
            (first, last, "corrections".to_owned(), None)
        }
        Some(raw) => parse_lines_page(raw, query)?,
    };
    let (entries_raw, corrs_raw, next_kind, next_place) = if kind == "corrections" {
        let page = services.state.list_corrections(
            &first_day,
            &last_day,
            caller.project_id(),
            place.as_deref(),
            PAGE_LINES,
        )?;
        let nk = if page.next_page.is_some() {
            "corrections"
        } else {
            "entries"
        };
        (Vec::new(), page.items, nk, page.next_page)
    } else {
        let page = services.state.list_ledger(
            &first_day,
            &last_day,
            caller.project_id(),
            place.as_deref(),
            PAGE_LINES,
        )?;
        (page.items, Vec::new(), "entries", page.next_page)
    };
    let (entries, corrections) =
        encode_spend_lines(entries_raw, corrs_raw, caller.project_id().is_some());
    let next_page = (kind != "entries" || next_place.is_some()).then(|| {
        format!(
            "{first_day}:{last_day}:{next_kind}:{}",
            next_place.as_deref().unwrap_or("")
        )
    });
    Ok(SpendLines {
        entries,
        corrections,
        next_page,
    })
}

fn parse_lines_page(
    raw: &str,
    query: &LinesQuery,
) -> ServerResult<(String, String, String, Option<String>)> {
    let mut parts = raw.splitn(4, ':');
    let (Some(first), Some(last), Some(kind), Some(place)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ApiError::invalid_request(
            "page is the next_page of an earlier answer for these days",
        )
        .into());
    };
    check_days(first, last)?;
    if !matches!(kind, "corrections" | "entries")
        || query.first_day.as_deref().is_some_and(|d| d != first)
        || query.last_day.as_deref().is_some_and(|d| d != last)
    {
        return Err(ApiError::invalid_request(
            "page is the next_page of an earlier answer for these days",
        )
        .into());
    }
    Ok((
        first.to_owned(),
        last.to_owned(),
        kind.to_owned(),
        (!place.is_empty()).then(|| place.to_owned()),
    ))
}
