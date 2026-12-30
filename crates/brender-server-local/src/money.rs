use brender_core::{
    ledger,
    models::{Controls, LedgerEntry, MoneyState, NanoUsd, PeriodTotals, Refusal, UtcTime},
    settings::Settings,
};
use brender_protocol::client::{
    LEFT_STEP_NANO_USD, LimitLeft, LimitWarning, LimitsLeft, PeriodLimit, WorkCost,
};
use jiff::tz::TimeZoneDatabase;

use crate::{
    error::{ApiError, ServerResult},
    services::Services,
};

pub struct Money {
    pub now: UtcTime,
    pub controls: Controls,
    pub day: PeriodTotals,
    pub month: PeriodTotals,
}

pub fn read_money(services: &Services) -> ServerResult<Money> {
    let now = services.now();
    let controls = services.state.read_controls()?;
    let (day_key, month_key) = ledger::periods_of(now, &services.settings.time_zone)?;
    let (day, month) = services.state.read_totals(&day_key, &month_key)?;
    Ok(Money {
        now,
        controls,
        day,
        month,
    })
}

#[must_use]
pub fn period_limit(totals: &PeriodTotals, limit: NanoUsd) -> PeriodLimit {
    PeriodLimit {
        period: totals.period.clone(),
        limit_nano_usd: limit,
        settled_nano_usd: totals.settled_nano_usd,
        reserved_nano_usd: totals.reserved_nano_usd,
    }
}

#[must_use]
pub fn limits_left(settings: &Settings, money: Option<&Money>) -> Option<LimitsLeft> {
    let money = money?;
    let zone = TimeZoneDatabase::bundled().get(&settings.time_zone).ok()?;
    let today = zone.to_datetime(money.now).date();
    let tomorrow = today.tomorrow().ok()?;
    let next_month_first = if today.month() == 12 {
        jiff::civil::Date::new(today.year().checked_add(1)?, 1, 1).ok()?
    } else {
        jiff::civil::Date::new(today.year(), today.month().checked_add(1)?, 1).ok()?
    };
    let next_day_at = zone
        .to_ambiguous_zoned_datetime(tomorrow.at(0, 0, 0, 0))
        .compatible()
        .ok()?
        .timestamp();
    let next_month_at = zone
        .to_ambiguous_zoned_datetime(next_month_first.at(0, 0, 0, 0))
        .compatible()
        .ok()?
        .timestamp();
    Some(LimitsLeft {
        day: step_left(
            money.controls.daily_limit_nano_usd,
            money.day.committed_nano_usd().ok()?,
            next_day_at,
        ),
        month: step_left(
            money.controls.monthly_limit_nano_usd,
            money.month.committed_nano_usd().ok()?,
            next_month_at,
        ),
    })
}

fn step_left(limit: NanoUsd, committed: i64, next_at: UtcTime) -> LimitLeft {
    let room = i64::from(limit).saturating_sub(committed).max(0);
    let stepped = (room / LEFT_STEP_NANO_USD).saturating_mul(LEFT_STEP_NANO_USD);
    LimitLeft {
        limit_nano_usd: limit,
        left_nano_usd: NanoUsd::try_from(stepped).unwrap_or_default(),
        next_at,
    }
}

#[must_use]
pub fn price_per_second(settings: &Settings, pool_id: &str) -> Option<i64> {
    let pool = settings.pool(pool_id)?;
    let prices = settings.unit_prices(pool_id).ok()?;
    let cpu = i64::try_from(pool.cpu).ok()?;
    let mem = i64::try_from(pool.memory_gib).ok()?;
    i64::from(prices.gpu_nano_usd_per_second)
        .checked_add(i64::from(prices.cpu_nano_usd_per_second).checked_mul(cpu)?)?
        .checked_add(i64::from(prices.memory_nano_usd_per_second).checked_mul(mem)?)
}

fn cost_overflow() -> crate::error::ServerError {
    ApiError::refusal(Refusal::Overflow, "cost total overflow").into()
}

fn checked_cost_add(a: i64, b: i64) -> ServerResult<i64> {
    a.checked_add(b).ok_or_else(cost_overflow)
}

fn checked_nano(value: i64) -> ServerResult<NanoUsd> {
    NanoUsd::try_from(value.max(0)).map_err(|_| cost_overflow())
}

pub fn cost_so_far(
    services: &Services,
    owner_id: &str,
    ended_at: Option<UtcTime>,
) -> ServerResult<WorkCost> {
    let (entries, corrections) = services.state.read_costs(owner_id)?;
    let mut settled: i64 = 0;
    let mut reserved: i64 = 0;
    let mut estimate: i64 = 0;
    let until = ended_at.unwrap_or_else(|| services.now());
    for entry in &entries {
        if let Some(cost) = entry.cost {
            let total = cost.total_nano_usd().map_err(|_| cost_overflow())?;
            settled = checked_cost_add(settled, total)?;
        }
        if entry.money == MoneyState::Reserved {
            let res = entry
                .reserved
                .total_nano_usd()
                .map_err(|_| cost_overflow())?;
            reserved = checked_cost_add(reserved, res)?;
            estimate = checked_cost_add(estimate, estimate_nano_usd(entry, until)?)?;
        }
    }
    for corr in &corrections {
        let delta = corr.change.total_nano_usd().map_err(|_| cost_overflow())?;
        settled = checked_cost_add(settled, delta)?;
    }
    Ok(WorkCost {
        settled_nano_usd: checked_nano(settled)?,
        reserved_nano_usd: checked_nano(reserved)?,
        unsettled_estimate_nano_usd: Some(checked_nano(estimate)?),
        forecast_nano_usd: None,
        warning: None,
    })
}

fn estimate_nano_usd(entry: &LedgerEntry, until: UtcTime) -> ServerResult<i64> {
    let Some(started) = entry.process_started_at else {
        return Ok(0);
    };
    let nanos = until
        .as_nanosecond()
        .saturating_sub(started.as_nanosecond())
        .max(0);
    let nanos_u128 = u128::try_from(nanos).map_err(|_| cost_overflow())?;
    let ms = u64::try_from(nanos_u128.div_ceil(1_000_000)).map_err(|_| cost_overflow())?;
    let cap = entry
        .reserved
        .total_nano_usd()
        .map_err(|_| cost_overflow())?;
    let Ok(cost) = entry
        .prices
        .cost(entry.cpu, entry.memory_gib, ms)
        .and_then(brender_core::models::Cost::total_nano_usd)
    else {
        return Ok(cap);
    };
    Ok(cost.min(cap))
}

#[must_use]
pub fn with_forecast(
    services: &Services,
    mut cost: WorkCost,
    pool_id: &str,
    open_frames: u64,
    render_ms: u64,
    timed: u64,
    money: Option<&Money>,
) -> WorkCost {
    let Some(per_second) = price_per_second(&services.settings, pool_id) else {
        return cost;
    };
    if timed < 2 {
        return cost;
    }
    let numerator = u128::from(open_frames)
        .saturating_mul(u128::from(render_ms))
        .saturating_mul(u128::try_from(per_second.max(0)).unwrap_or(0));
    let denom = u128::from(timed).saturating_mul(1000);
    let to_come = i64::try_from(numerator.div_ceil(denom)).unwrap_or(i64::MAX);
    let est = cost.unsettled_estimate_nano_usd.map_or(0, i64::from);
    let unused_reserved = i64::from(cost.reserved_nano_usd).saturating_sub(est);
    let more = to_come.saturating_sub(unused_reserved);
    let warning = if more > 0 {
        money.and_then(|m| {
            let month_left = i64::from(m.controls.monthly_limit_nano_usd)
                .saturating_sub(m.month.committed_nano_usd().unwrap_or(0));
            let day_left = i64::from(m.controls.daily_limit_nano_usd)
                .saturating_sub(m.day.committed_nano_usd().unwrap_or(0));
            if more > month_left {
                Some(LimitWarning::MoreThanLeftThisMonth)
            } else if more > day_left {
                Some(LimitWarning::MoreThanLeftToday)
            } else {
                None
            }
        })
    } else {
        None
    };
    let forecast = i64::from(cost.settled_nano_usd)
        .saturating_add(est)
        .saturating_add(to_come);
    cost.forecast_nano_usd = Some(NanoUsd::try_from(forecast.max(0)).unwrap_or_default());
    cost.warning = warning;
    cost
}
