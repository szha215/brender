use crate::models::{
    Checked, Controls, Cost, Decision, NanoUsd, PeriodTotals, Refusal, RefusalDetail, Seconds,
    WorkerKind, add, nano, repeated, write,
};
use crate::settings::{Backend, PoolSettings, Settings};
pub const EC2_FIRST_STOP_SECONDS: Seconds = 900;
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grant {
    pub time_limit_seconds: Seconds,
    pub reserved: Cost,
}

#[must_use]
pub fn allowance_seconds(settings: &Settings, kind: WorkerKind) -> Seconds {
    match kind {
        WorkerKind::Render => settings.render_allowance_seconds,
        WorkerKind::Session => settings.session_allowance_seconds,
    }
}
#[must_use]
pub fn start_window_seconds(settings: &Settings, pool: &PoolSettings) -> Seconds {
    if pool.backend == Backend::Ec2 {
        EC2_FIRST_STOP_SECONDS.max(settings.start_deadline_seconds)
    } else {
        settings.start_deadline_seconds
    }
}
pub fn reservation(
    settings: &Settings,
    pool: &PoolSettings,
    kind: WorkerKind,
    time_limit_seconds: Seconds,
) -> Checked<Cost> {
    let mut seconds = add(
        add(time_limit_seconds, allowance_seconds(settings, kind))?,
        settings.forced_stop_seconds,
    )?;
    if pool.backend == Backend::Ec2 {
        seconds = add(seconds, start_window_seconds(settings, pool))?;
    }
    settings.unit_prices(&pool.pool_id)?.cost(
        pool.cpu,
        pool.memory_gib,
        seconds.checked_mul(1000).ok_or(Refusal::Overflow)?,
    )
}

pub fn grant_time(
    settings: &Settings,
    controls: &Controls,
    day: &PeriodTotals,
    month: &PeriodTotals,
    pool: &PoolSettings,
    kind: WorkerKind,
    minimum_seconds: Seconds,
) -> Result<Grant, RefusalDetail> {
    let (minimum, longest) = match kind {
        WorkerKind::Session => (minimum_seconds, minimum_seconds),
        WorkerKind::Render => (
            minimum_seconds
                .max(settings.minimum_time_limit_seconds)
                .min(settings.render_time_limit_seconds),
            settings.render_time_limit_seconds,
        ),
    };
    if minimum == 0 {
        return Err(Refusal::InvalidSettings.into());
    }
    let cost = |s| reservation(settings, pool, kind, s);
    let full = cost(longest)?;
    if full.total_nano_usd()? == 0 {
        return Ok(Grant {
            time_limit_seconds: longest,
            reserved: full,
        });
    }
    let monthly = affordable(longest, controls.monthly_limit_nano_usd, month, cost)?;
    let possible = monthly.min(affordable(
        longest,
        controls.daily_limit_nano_usd,
        day,
        cost,
    )?);
    let needed = nano(cost(minimum)?.total_nano_usd()?)?;
    let (reason, message) = if needed
        > controls
            .daily_limit_nano_usd
            .min(controls.monthly_limit_nano_usd)
    {
        (
            Refusal::LimitTooSmall,
            "even a day or month with nothing spent could not pay for this",
        )
    } else if monthly < minimum {
        (
            Refusal::MonthlyLimit,
            "the monthly limit has too little left",
        )
    } else if possible < minimum {
        (Refusal::DailyLimit, "the daily limit has too little left")
    } else {
        return Ok(Grant {
            time_limit_seconds: possible,
            reserved: cost(possible)?,
        });
    };
    Err(RefusalDetail {
        reason,
        message: message.into(),
        possible_seconds: Some(possible),
        needed_nano_usd: (reason == Refusal::LimitTooSmall).then_some(needed),
    })
}

pub fn decide_set_limits(old: Controls, daily: NanoUsd, monthly: NanoUsd) -> Decision<Controls> {
    let new = Controls {
        daily_limit_nano_usd: daily,
        monthly_limit_nano_usd: monthly,
        ..old
    };
    if new == old {
        repeated(old)
    } else {
        write(new)
    }
}
pub fn decide_set_paused(old: Controls, paused: bool, stop_workers: bool) -> Decision<Controls> {
    let new = Controls {
        paused,
        stop_workers: paused && (stop_workers || old.stop_workers),
        ..old
    };
    if new == old {
        repeated(old)
    } else {
        write(new)
    }
}

fn affordable(
    longest: Seconds,
    limit: NanoUsd,
    totals: &PeriodTotals,
    cost: impl Fn(Seconds) -> Checked<Cost>,
) -> Checked<u64> {
    let room = i64::from(limit)
        .checked_sub(totals.committed_nano_usd()?)
        .ok_or(Refusal::Overflow)?;
    let (mut low, mut high) = (0, longest);
    while low < high {
        let mid = add(
            low,
            high.checked_sub(low).ok_or(Refusal::Overflow)?.div_ceil(2),
        )?;
        if cost(mid)?.total_nano_usd()? <= room {
            low = mid;
        } else {
            high = mid.checked_sub(1).ok_or(Refusal::Overflow)?;
        }
    }
    Ok(low)
}
