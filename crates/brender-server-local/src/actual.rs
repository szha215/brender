use std::collections::{BTreeMap, BTreeSet};

use brender_cloud::decimal::FixedDecimal;
use brender_core::{
    models::{BillLine, BillPart, Correction, Cost, LedgerEntry, UtcTime},
    settings::{Backend, Settings},
};
use brender_protocol::client::{ActualReport, ActualRow, BillAmount};
use jiff::{
    Span,
    civil::{Date, DateTime},
    tz::{TimeZone, TimeZoneDatabase},
};

use crate::{
    error::{ApiError, ServerError, ServerResult},
    routes::spend::collect_all_workers,
    services::Services,
};

const MORE_DAYS_TO_READ: u64 = 32;
const TOGETHER: &str = "GPU, CPU and memory together";
const SHORTEST_REACH_SECONDS: i64 = 86_400;

pub async fn store_bill(services: &Services) -> ServerResult<usize> {
    if services.settings.billing_export_table.is_none() {
        return Ok(0);
    }
    let Some(bill_reader) = services.billing.clone() else {
        return Err(ServerError::StoreUnavailable(
            "billing export reader is not configured".into(),
        ));
    };
    let now = services.now();
    let zone = load_zone(&services.settings.bill_time_zone)?;
    let today = zone.to_datetime(now).date();
    let back_days = i64::try_from(
        services
            .settings
            .bill_final_after_days
            .saturating_add(MORE_DAYS_TO_READ),
    )
    .unwrap_or(35);
    let first_day = today
        .checked_sub(Span::new().days(back_days))
        .map_err(|_| ServerError::StoreUnavailable("date underflow".into()))?;
    let start_ts = midnight(first_day, &zone)?;
    let fetched = bill_reader
        .read_bill_days(start_ts, now)
        .await
        .map_err(|e| ServerError::StoreUnavailable(e.to_string()))?;
    let first_str = first_day.to_string();
    let today_str = today.to_string();
    services
        .blocking(move |svc| persist_bill_days(&svc, &first_str, &today_str, fetched))
        .await
}

fn persist_bill_days(
    services: &Services,
    first_day: &str,
    today: &str,
    fetched: BTreeMap<String, Vec<BillLine>>,
) -> ServerResult<usize> {
    let existing = services.state.list_bill_lines(first_day, today)?;
    let mut stored_by_day: BTreeMap<String, Vec<BillLine>> = BTreeMap::new();
    for line in existing {
        stored_by_day
            .entry(line.day.clone())
            .or_default()
            .push(line);
    }
    let mut refused = BTreeSet::new();
    for (day, prev_lines) in &stored_by_day {
        let new_lines: &[BillLine] = fetched.get(day).map_or(&[], Vec::as_slice);
        if lost_rows(prev_lines, new_lines) {
            refused.insert(day.clone());
        }
    }
    let count = fetched.len();
    for (day, lines) in fetched {
        if refused.contains(&day) {
            continue;
        }
        if services.state.replace_bill_day(day.clone(), lines).is_err() {
            refused.insert(day);
        }
    }
    if !refused.is_empty() {
        return Err(ServerError::StoreUnavailable(
            "one or more bill days could not be stored".into(),
        ));
    }
    Ok(count)
}

fn lost_rows(previous: &[BillLine], current: &[BillLine]) -> bool {
    let prev = count_rows(previous);
    let curr = count_rows(current);
    prev.into_iter()
        .any(|(key, count)| curr.get(&key).copied().unwrap_or(0) < count)
}

fn count_rows(lines: &[BillLine]) -> BTreeMap<(String, bool), u64> {
    let mut out: BTreeMap<(String, bool), u64> = BTreeMap::new();
    for line in lines {
        let all = out.entry((line.item.clone(), false)).or_insert(0);
        *all = all.saturating_add(line.rows);
        if !line.project_wide {
            let scoped = out.entry((line.item.clone(), true)).or_insert(0);
            *scoped = scoped.saturating_add(line.rows);
        }
    }
    out
}

pub fn build_actual_report(
    services: &Services,
    first_day: &str,
    last_day: &str,
) -> ServerResult<ActualReport> {
    let settings = &services.settings;
    let now = services.now();
    if settings.billing_export_table.is_none() {
        let not_read = ec2_pool_ids(settings, &[]);
        return Ok(ActualReport {
            available: false,
            time_zone: settings.bill_time_zone.clone(),
            rows: Vec::new(),
            unconfirmed: Vec::new(),
            overdue: Vec::new(),
            not_read,
        });
    }
    let (launch_first, launch_last) = launch_days(first_day, last_day, settings)?;
    let (mut entries, corrections) =
        collect_all_workers(services, &launch_first, &launch_last, None)?;
    load_missing_correction_entries(services, &mut entries, &corrections)?;
    let lines = services.state.list_bill_lines(first_day, last_day)?;
    compute_actual_report(
        &entries,
        &corrections,
        &lines,
        first_day,
        last_day,
        settings,
        now,
    )
}

fn load_missing_correction_entries(
    services: &Services,
    entries: &mut Vec<LedgerEntry>,
    corrections: &[Correction],
) -> ServerResult<()> {
    let mut seen: BTreeSet<String> = entries.iter().map(|e| e.worker_id.clone()).collect();
    for corr in corrections {
        if seen.insert(corr.worker_id.clone())
            && let Some(entry) = services.state.read_ledger_entry(&corr.worker_id)?
        {
            entries.push(entry);
        }
    }
    Ok(())
}

pub fn compute_actual_report(
    entries: &[LedgerEntry],
    corrections: &[Correction],
    lines: &[BillLine],
    first_day: &str,
    last_day: &str,
    settings: &Settings,
    now: UtcTime,
) -> ServerResult<ActualReport> {
    let zone = load_zone(&settings.bill_time_zone)?;
    let not_read = ec2_pool_ids(settings, entries);
    if settings.billing_export_table.is_none() {
        return Ok(ActualReport {
            available: false,
            time_zone: settings.bill_time_zone.clone(),
            rows: Vec::new(),
            unconfirmed: Vec::new(),
            overdue: Vec::new(),
            not_read,
        });
    }
    let summed = summed_pools(settings, entries);
    let (ledger_map, unconfirmed) =
        accumulate_ledger(entries, corrections, first_day, last_day, &summed, &zone)?;
    let (compared, others, read_on) = partition_bill_lines(lines, &summed, &zone);
    let rows = assemble_actual_rows(&ledger_map, &compared, &others, &read_on, settings)?;
    let overdue = compute_overdue(first_day, last_day, &read_on, settings, now, &zone)?;
    Ok(ActualReport {
        available: true,
        time_zone: settings.bill_time_zone.clone(),
        rows,
        unconfirmed,
        overdue,
        not_read,
    })
}

fn load_zone(name: &str) -> ServerResult<TimeZone> {
    TimeZoneDatabase::bundled()
        .get(name)
        .map_err(|_| ApiError::unavailable().into())
}

fn midnight(day: Date, zone: &TimeZone) -> ServerResult<UtcTime> {
    let dt = DateTime::new(day.year(), day.month(), day.day(), 0, 0, 0, 0)
        .map_err(|_| ApiError::unavailable())?;
    zone.to_ambiguous_zoned_datetime(dt)
        .compatible()
        .map(|z| z.timestamp())
        .map_err(|_| ApiError::unavailable().into())
}

fn launch_days(
    first_day: &str,
    last_day: &str,
    settings: &Settings,
) -> ServerResult<(String, String)> {
    let bill_zone = load_zone(&settings.bill_time_zone)?;
    let limit_zone = load_zone(&settings.time_zone)?;
    let start_date: Date = first_day
        .parse()
        .map_err(|_| ApiError::invalid_request("invalid first_day"))?;
    let end_date: Date = last_day
        .parse()
        .map_err(|_| ApiError::invalid_request("invalid last_day"))?;
    let next_end = end_date
        .tomorrow()
        .map_err(|_| ApiError::invalid_request("invalid last_day"))?;
    let start = midnight(start_date, &bill_zone)?;
    let end = midnight(next_end, &bill_zone)?;
    let render_life = settings
        .render_time_limit_seconds
        .saturating_add(settings.render_allowance_seconds);
    let session_life = settings
        .max_session_minutes
        .saturating_mul(60)
        .saturating_add(settings.session_allowance_seconds);
    let longest_sec = i64::try_from(
        settings
            .start_deadline_seconds
            .saturating_add(render_life.max(session_life))
            .saturating_add(settings.forced_stop_seconds),
    )
    .unwrap_or(SHORTEST_REACH_SECONDS)
    .max(SHORTEST_REACH_SECONDS);
    let first_ts = UtcTime::from_second(start.as_second().saturating_sub(longest_sec))
        .map_err(|_| ApiError::unavailable())?;
    let first_out = limit_zone.to_datetime(first_ts).date().to_string();
    let last_out = limit_zone.to_datetime(end).date().to_string();
    Ok((first_out, last_out))
}

fn ec2_pool_ids(settings: &Settings, entries: &[LedgerEntry]) -> Vec<String> {
    let mut out = Vec::new();
    for pool in &settings.pools {
        if pool.backend == Backend::Ec2 && !out.contains(&pool.pool_id) {
            out.push(pool.pool_id.clone());
        }
    }
    for entry in entries {
        if is_aws_region(&entry.region) && !out.contains(&entry.pool_id) {
            out.push(entry.pool_id.clone());
        }
    }
    out
}

fn is_aws_region(region: &str) -> bool {
    region
        .rsplit_once('-')
        .is_some_and(|(_, tail)| !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()))
}

fn is_one_price(entry: &LedgerEntry) -> bool {
    i64::from(entry.prices.cpu_nano_usd_per_second) == 0
        && i64::from(entry.prices.memory_nano_usd_per_second) == 0
}

fn is_free(entry: &LedgerEntry) -> bool {
    i64::from(entry.prices.gpu_nano_usd_per_second) == 0 && is_one_price(entry)
}

fn summed_pools(settings: &Settings, entries: &[LedgerEntry]) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for pool in &settings.pools {
        if pool.usd_per_hour.is_some() {
            set.insert(pool.pool_id.clone());
        }
    }
    for entry in entries {
        if is_one_price(entry) {
            set.insert(entry.pool_id.clone());
        }
    }
    set
}

fn as_part(pool: &str, part: BillPart, summed: &BTreeSet<String>) -> BillPart {
    if summed.contains(pool) {
        BillPart::Other
    } else {
        part
    }
}

fn part_rank(part: BillPart) -> u8 {
    match part {
        BillPart::Gpu => 0,
        BillPart::Cpu => 1,
        BillPart::Memory => 2,
        BillPart::Other => 3,
    }
}

type ComparedKey = (String, String, u8);
type OtherKey = (String, bool, String, String);
type PartitionedBill<'a> = (
    BTreeMap<ComparedKey, Vec<&'a BillLine>>,
    BTreeMap<OtherKey, Vec<&'a BillLine>>,
    BTreeMap<String, Date>,
);

fn accumulate_ledger(
    entries: &[LedgerEntry],
    corrections: &[Correction],
    first_day: &str,
    last_day: &str,
    summed: &BTreeSet<String>,
    zone: &TimeZone,
) -> ServerResult<(BTreeMap<ComparedKey, i64>, Vec<String>)> {
    let mut by_worker: BTreeMap<&str, Vec<&Correction>> = BTreeMap::new();
    for corr in corrections {
        by_worker
            .entry(corr.worker_id.as_str())
            .or_default()
            .push(corr);
    }
    for list in by_worker.values_mut() {
        list.sort_by_key(|c| c.number);
    }
    let mut ledger_map: BTreeMap<ComparedKey, i64> = BTreeMap::new();
    let mut unconfirmed = Vec::new();
    for entry in entries {
        let corrs = by_worker
            .remove(entry.worker_id.as_str())
            .unwrap_or_default();
        if is_aws_region(&entry.region) || is_free(entry) {
            continue;
        }
        let cost = total_worker_cost(entry, &corrs)?;
        let Some((started, ended)) = worker_real_time(entry, &corrs) else {
            let launch_day = zone.to_datetime(entry.launched_at).date().to_string();
            let total = cost.total_nano_usd().map_err(|_| ApiError::unavailable())?;
            if total != 0 && launch_day.as_str() <= last_day {
                unconfirmed.push(entry.worker_id.clone());
            }
            continue;
        };
        for (day, share) in split_by_day(cost, started, ended, zone)? {
            if day.as_str() >= first_day && day.as_str() <= last_day {
                add_day_cost(&mut ledger_map, &day, &entry.pool_id, share, summed)?;
            }
        }
    }
    if !by_worker.is_empty() {
        return Err(ServerError::StoreUnavailable(
            "corrections without a ledger entry".into(),
        ));
    }
    Ok((ledger_map, unconfirmed))
}

fn add_day_cost(
    ledger_map: &mut BTreeMap<ComparedKey, i64>,
    day: &str,
    pool: &str,
    share: Cost,
    summed: &BTreeSet<String>,
) -> ServerResult<()> {
    let parts = [
        (BillPart::Gpu, share.gpu_nano_usd),
        (BillPart::Cpu, share.cpu_nano_usd),
        (BillPart::Memory, share.memory_nano_usd),
    ];
    for (part, amount) in parts {
        let mapped = as_part(pool, part, summed);
        let key = (day.to_owned(), pool.to_owned(), part_rank(mapped));
        let slot = ledger_map.entry(key).or_insert(0);
        *slot = slot.checked_add(amount).ok_or_else(ApiError::unavailable)?;
    }
    Ok(())
}

fn total_worker_cost(entry: &LedgerEntry, corrs: &[&Correction]) -> ServerResult<Cost> {
    let mut cost = entry.cost.unwrap_or_default();
    for c in corrs {
        cost = Cost {
            gpu_nano_usd: cost
                .gpu_nano_usd
                .checked_add(c.change.gpu_nano_usd)
                .ok_or_else(ApiError::unavailable)?,
            cpu_nano_usd: cost
                .cpu_nano_usd
                .checked_add(c.change.cpu_nano_usd)
                .ok_or_else(ApiError::unavailable)?,
            memory_nano_usd: cost
                .memory_nano_usd
                .checked_add(c.change.memory_nano_usd)
                .ok_or_else(ApiError::unavailable)?,
        };
    }
    Ok(cost)
}

fn worker_real_time(entry: &LedgerEntry, corrs: &[&Correction]) -> Option<(UtcTime, UtcTime)> {
    for corr in corrs.iter().rev() {
        if let (Some(start), Some(end)) = (corr.started_at, corr.ended_at) {
            return Some((start, end));
        }
    }
    entry.started_at.zip(entry.ended_at)
}

fn split_by_day(
    cost: Cost,
    started_at: UtcTime,
    ended_at: UtcTime,
    zone: &TimeZone,
) -> ServerResult<Vec<(String, Cost)>> {
    let mut day = zone.to_datetime(started_at).date();
    let end_minus =
        UtcTime::from_microsecond(ended_at.as_microsecond().saturating_sub(1)).unwrap_or(ended_at);
    let last_day = day.max(zone.to_datetime(end_minus).date());
    let whole_us = i128::from(ended_at.as_microsecond())
        .checked_sub(i128::from(started_at.as_microsecond()))
        .ok_or_else(ApiError::unavailable)?;
    let whole = (
        i128::from(cost.gpu_nano_usd),
        i128::from(cost.cpu_nano_usd),
        i128::from(cost.memory_nano_usd),
    );
    let mut left = whole;
    let mut out = Vec::new();
    while day < last_day {
        let next_day = day.tomorrow().map_err(|_| ApiError::unavailable())?;
        let day_start = started_at.max(midnight(day, zone)?);
        let day_end = midnight(next_day, zone)?;
        let used_us = i128::from(day_end.as_microsecond())
            .checked_sub(i128::from(day_start.as_microsecond()))
            .ok_or_else(ApiError::unavailable)?;
        let share = if whole_us > 0 {
            (
                whole
                    .0
                    .checked_mul(used_us)
                    .ok_or_else(ApiError::unavailable)?
                    .div_euclid(whole_us),
                whole
                    .1
                    .checked_mul(used_us)
                    .ok_or_else(ApiError::unavailable)?
                    .div_euclid(whole_us),
                whole
                    .2
                    .checked_mul(used_us)
                    .ok_or_else(ApiError::unavailable)?
                    .div_euclid(whole_us),
            )
        } else {
            (0, 0, 0)
        };
        left = (
            left.0
                .checked_sub(share.0)
                .ok_or_else(ApiError::unavailable)?,
            left.1
                .checked_sub(share.1)
                .ok_or_else(ApiError::unavailable)?,
            left.2
                .checked_sub(share.2)
                .ok_or_else(ApiError::unavailable)?,
        );
        out.push((day.to_string(), cost_from_i128(share)?));
        day = next_day;
    }
    out.push((day.to_string(), cost_from_i128(left)?));
    Ok(out)
}

fn cost_from_i128(parts: (i128, i128, i128)) -> ServerResult<Cost> {
    Ok(Cost {
        gpu_nano_usd: i64::try_from(parts.0).map_err(|_| ApiError::unavailable())?,
        cpu_nano_usd: i64::try_from(parts.1).map_err(|_| ApiError::unavailable())?,
        memory_nano_usd: i64::try_from(parts.2).map_err(|_| ApiError::unavailable())?,
    })
}

fn partition_bill_lines<'a>(
    lines: &'a [BillLine],
    summed: &BTreeSet<String>,
    zone: &TimeZone,
) -> PartitionedBill<'a> {
    let mut compared: BTreeMap<ComparedKey, Vec<&'a BillLine>> = BTreeMap::new();
    let mut others: BTreeMap<OtherKey, Vec<&'a BillLine>> = BTreeMap::new();
    let mut read_on: BTreeMap<String, Date> = BTreeMap::new();
    for line in lines {
        if let Some(ts) = line.read_at {
            read_on.insert(line.day.clone(), zone.to_datetime(ts).date());
        }
        if let Some(pool) = line.pool_id.as_deref()
            && line.part != BillPart::Other
            && !line.project_wide
        {
            let part = as_part(pool, line.part, summed);
            compared
                .entry((line.day.clone(), pool.to_owned(), part_rank(part)))
                .or_default()
                .push(line);
        } else {
            others
                .entry((
                    line.day.clone(),
                    line.project_wide,
                    line.pool_id.clone().unwrap_or_default(),
                    line.item.clone(),
                ))
                .or_default()
                .push(line);
        }
    }
    (compared, others, read_on)
}

fn assemble_actual_rows(
    ledger_map: &BTreeMap<ComparedKey, i64>,
    compared: &BTreeMap<ComparedKey, Vec<&BillLine>>,
    others: &BTreeMap<OtherKey, Vec<&BillLine>>,
    read_on: &BTreeMap<String, Date>,
    settings: &Settings,
) -> ServerResult<Vec<ActualRow>> {
    let mut keys: BTreeSet<&ComparedKey> = ledger_map.keys().collect();
    keys.extend(compared.keys());
    let mut rows = Vec::new();
    for key in keys {
        let (day, pool, rank) = key;
        let part = rank_to_part(*rank);
        let ours = ledger_map.get(key).copied().unwrap_or(0);
        let matched: &[&BillLine] = compared.get(key).map_or(&[], Vec::as_slice);
        let theirs_sum = sum_bill_nano_usd(matched)?;
        let theirs = if read_on.contains_key(day) {
            theirs_sum
        } else {
            None
        };
        let is_final = is_day_final(day, read_on, settings)?;
        let gap = is_final && theirs.is_some_and(|t| is_gap(ours, t, settings));
        rows.push(ActualRow {
            day: day.clone(),
            pool: Some(pool.clone()),
            part,
            item: (part == BillPart::Other).then(|| TOGETHER.to_owned()),
            project_wide: false,
            ledger_nano_usd: Some(ours),
            bill: summarize_amounts(matched)?,
            bill_nano_usd: theirs,
            is_final,
            gap,
        });
    }
    for ((day, project_wide, pool, item), listed) in others {
        rows.push(ActualRow {
            day: day.clone(),
            pool: (!pool.is_empty()).then(|| pool.clone()),
            part: BillPart::Other,
            item: Some(item.clone()),
            project_wide: *project_wide,
            ledger_nano_usd: None,
            bill: summarize_amounts(listed)?,
            bill_nano_usd: sum_bill_nano_usd(listed)?,
            is_final: is_day_final(day, read_on, settings)?,
            gap: false,
        });
    }
    rows.sort_by(|a, b| a.day.cmp(&b.day));
    Ok(rows)
}

fn rank_to_part(rank: u8) -> BillPart {
    match rank {
        0 => BillPart::Gpu,
        1 => BillPart::Cpu,
        2 => BillPart::Memory,
        _ => BillPart::Other,
    }
}

fn is_day_final(
    day: &str,
    read_on: &BTreeMap<String, Date>,
    settings: &Settings,
) -> ServerResult<bool> {
    let Some(&read_date) = read_on.get(day) else {
        return Ok(false);
    };
    let age = day_age(day, read_date)?;
    Ok(age >= i64::try_from(settings.bill_final_after_days).unwrap_or(i64::MAX))
}

fn day_age(day: &str, on: Date) -> ServerResult<i64> {
    let parsed: Date = day.parse().map_err(|_| ApiError::unavailable())?;
    let span = on.since(parsed).map_err(|_| ApiError::unavailable())?;
    Ok(i64::from(span.get_days()))
}

fn is_gap(ours: i64, theirs: i64, settings: &Settings) -> bool {
    let diff = i128::from(ours).abs_diff(i128::from(theirs));
    let min_gap = u128::try_from(i64::from(settings.bill_gap_usd.0)).unwrap_or(0);
    let pct = u128::from(settings.bill_gap_percent);
    diff > min_gap
        && diff.saturating_mul(100) > u128::from(theirs.unsigned_abs()).saturating_mul(pct)
}

fn parse_bill_rate(rate_str: &str) -> ServerResult<FixedDecimal> {
    let rate = FixedDecimal::parse(rate_str)
        .map_err(|_| ServerError::StoreUnavailable("invalid stored bill per_usd".into()))?;
    if !rate.is_positive() {
        return Err(ServerError::StoreUnavailable(
            "invalid stored bill per_usd".into(),
        ));
    }
    Ok(rate)
}

fn sum_bill_nano_usd(lines: &[&BillLine]) -> ServerResult<Option<i64>> {
    let mut total = Some(0i64);
    for line in lines {
        let list = FixedDecimal::parse(&line.list_amount)
            .map_err(|_| ServerError::StoreUnavailable("invalid stored bill list_amount".into()))?;
        let Some(rate_str) = line.per_usd.as_deref() else {
            total = None;
            continue;
        };
        let rate = parse_bill_rate(rate_str)?;
        let nano = list
            .ratio_to_nano_usd(&rate)
            .ok_or_else(|| ServerError::StoreUnavailable("invalid bill rate or overflow".into()))?;
        if let Some(acc) = total {
            total = Some(
                acc.checked_add(nano)
                    .ok_or_else(|| ServerError::StoreUnavailable("bill total overflow".into()))?,
            );
        }
    }
    Ok(total)
}

fn summarize_amounts(lines: &[&BillLine]) -> ServerResult<Vec<BillAmount>> {
    let mut by_rate: BTreeMap<(&str, Option<&str>), Vec<&BillLine>> = BTreeMap::new();
    for line in lines {
        if let Some(rate_str) = line.per_usd.as_deref() {
            let _ = parse_bill_rate(rate_str)?;
        }
        by_rate
            .entry((line.currency.as_str(), line.per_usd.as_deref()))
            .or_default()
            .push(*line);
    }
    let mut out = Vec::with_capacity(by_rate.len());
    for ((currency, rate), group) in by_rate {
        let mut list_sum = FixedDecimal::zero();
        let mut credit_sum = FixedDecimal::zero();
        let mut pay_sum = FixedDecimal::zero();
        for line in group {
            let list = FixedDecimal::parse(&line.list_amount).map_err(|_| {
                ServerError::StoreUnavailable("invalid stored bill list_amount".into())
            })?;
            let credit = FixedDecimal::parse(&line.credit_amount).map_err(|_| {
                ServerError::StoreUnavailable("invalid stored bill credit_amount".into())
            })?;
            let cost = FixedDecimal::parse(&line.cost_amount).map_err(|_| {
                ServerError::StoreUnavailable("invalid stored bill cost_amount".into())
            })?;
            list_sum = list_sum.add(&list);
            credit_sum = credit_sum.add(&credit);
            pay_sum = pay_sum.add(&credit).add(&cost);
        }
        out.push(BillAmount {
            currency: currency.to_owned(),
            per_usd: rate.map(str::to_owned),
            list_amount: list_sum.format_trimmed(),
            credit_amount: credit_sum.format_trimmed(),
            to_pay_amount: pay_sum.format_trimmed(),
        });
    }
    Ok(out)
}

fn compute_overdue(
    first_day: &str,
    last_day: &str,
    read_on: &BTreeMap<String, Date>,
    settings: &Settings,
    now: UtcTime,
    zone: &TimeZone,
) -> ServerResult<Vec<String>> {
    let today = zone.to_datetime(now).date();
    let mut cursor: Date = first_day
        .parse()
        .map_err(|_| ApiError::invalid_request("invalid first_day"))?;
    let end: Date = last_day
        .parse()
        .map_err(|_| ApiError::invalid_request("invalid last_day"))?;
    let limit = i64::try_from(settings.bill_final_after_days.saturating_add(1)).unwrap_or(i64::MAX);
    let mut overdue = Vec::new();
    while cursor <= end {
        let day = cursor.to_string();
        if !is_day_final(&day, read_on, settings)? && day_age(&day, today)? > limit {
            overdue.push(day);
        }
        cursor = cursor.tomorrow().map_err(|_| ApiError::unavailable())?;
    }
    Ok(overdue)
}
