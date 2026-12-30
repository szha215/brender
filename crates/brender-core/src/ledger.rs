use crate::{
    models::{
        Checked, Correction, Cost, Decision, EndEvidence, Ended, LedgerEntry, MoneyState, NanoUsd,
        PeriodTotals, Pool, Refusal, UnitPrices, UtcTime, Worker, WorkerState, add, count, done,
        nano, refused, repeated,
    },
    transitions::pools,
};
use jiff::tz::TimeZoneDatabase;

impl UnitPrices {
    pub fn cost(&self, cpu: u64, memory_gib: u64, run_ms: u64) -> Checked<Cost> {
        let step = self.billed_step_ms;
        if step == 0 || cpu == 0 || memory_gib == 0 {
            return Err(Refusal::InvalidSettings);
        }
        let billed = run_ms
            .div_ceil(step)
            .checked_mul(step)
            .ok_or(Refusal::Overflow)?
            .max(self.minimum_billed_ms);
        let price = |unit: NanoUsd, units: u64| -> Checked<i64> {
            let rate = u128::try_from(i64::from(unit)).map_err(|_| Refusal::Overflow)?;
            let scaled = rate
                .checked_mul(u128::from(units))
                .and_then(|v| v.checked_mul(u128::from(billed)))
                .ok_or(Refusal::Overflow)?;
            i64::try_from(scaled.div_ceil(1000)).map_err(|_| Refusal::Overflow)
        };
        let cost = Cost {
            gpu_nano_usd: price(self.gpu_nano_usd_per_second, 1)?,
            cpu_nano_usd: price(self.cpu_nano_usd_per_second, cpu)?,
            memory_nano_usd: price(self.memory_nano_usd_per_second, memory_gib)?,
        };
        cost.total_nano_usd()?;
        Ok(cost)
    }
}
impl Cost {
    pub fn total_nano_usd(self) -> Checked<i64> {
        self.gpu_nano_usd
            .checked_add(self.cpu_nano_usd)
            .and_then(|v| v.checked_add(self.memory_nano_usd))
            .ok_or(Refusal::Overflow)
    }
    fn combine(self, other: Self, f: fn(i64, i64) -> Option<i64>) -> Checked<Self> {
        Ok(Self {
            gpu_nano_usd: f(self.gpu_nano_usd, other.gpu_nano_usd).ok_or(Refusal::Overflow)?,
            cpu_nano_usd: f(self.cpu_nano_usd, other.cpu_nano_usd).ok_or(Refusal::Overflow)?,
            memory_nano_usd: f(self.memory_nano_usd, other.memory_nano_usd)
                .ok_or(Refusal::Overflow)?,
        })
    }
    fn positive(self) -> Checked<i64> {
        if self
            .gpu_nano_usd
            .min(self.cpu_nano_usd)
            .min(self.memory_nano_usd)
            < 0
        {
            return Err(Refusal::Mismatch);
        }
        self.total_nano_usd()
    }
}
pub fn periods_of(now: UtcTime, time_zone: &str) -> Checked<(String, String)> {
    let zone = TimeZoneDatabase::bundled()
        .get(time_zone)
        .map_err(|_| Refusal::InvalidSettings)?;
    let date = zone.to_datetime(now).date();
    Ok((
        date.to_string(),
        format!("{:04}-{:02}", date.year(), date.month()),
    ))
}
impl PeriodTotals {
    pub fn committed_nano_usd(&self) -> Checked<i64> {
        i64::from(self.reserved_nano_usd)
            .checked_add(i64::from(self.settled_nano_usd))
            .ok_or(Refusal::Overflow)
    }
    fn adjust(&self, delta: i64) -> Checked<Self> {
        let settled_nano_usd = nano(
            i64::from(self.settled_nano_usd)
                .checked_add(delta)
                .ok_or(Refusal::Overflow)?,
        )?;
        let updated = Self {
            settled_nano_usd,
            ..self.clone()
        };
        updated.committed_nano_usd()?;
        Ok(updated)
    }
}
pub fn reserve(totals: &PeriodTotals, amount: Cost) -> Checked<PeriodTotals> {
    let reserved_nano_usd = nano(
        i64::from(totals.reserved_nano_usd)
            .checked_add(amount.positive()?)
            .ok_or(Refusal::Overflow)?,
    )?;
    let updated = PeriodTotals {
        reserved_nano_usd,
        ..totals.clone()
    };
    updated.committed_nano_usd()?;
    Ok(updated)
}
pub fn settle(totals: &PeriodTotals, entry: &LedgerEntry, cost: Cost) -> Checked<PeriodTotals> {
    let reserved_nano_usd = nano(
        i64::from(totals.reserved_nano_usd)
            .checked_sub(entry.reserved.positive()?)
            .ok_or(Refusal::Overflow)?,
    )?;
    PeriodTotals {
        reserved_nano_usd,
        ..totals.clone()
    }
    .adjust(cost.positive()?)
}
pub struct Account<'a> {
    pub worker: &'a Worker,
    pub entry: &'a LedgerEntry,
    pub day: &'a PeriodTotals,
    pub month: &'a PeriodTotals,
    pub pool: &'a Pool,
}
impl Account<'_> {
    pub(crate) fn valid(&self) -> bool {
        let e = self.entry;
        e.worker_id == self.worker.worker_id
            && e.work == self.worker.work
            && self.worker.pool_id == self.pool.pool_id
            && e.pool_id == self.pool.pool_id
            && self.day.period == e.day
            && self.month.period == e.month
    }
}
fn actual(entry: &LedgerEntry, ended: &Ended) -> Checked<Cost> {
    let ns = ended
        .ended_at
        .as_nanosecond()
        .checked_sub(ended.started_at.as_nanosecond())
        .ok_or(Refusal::Overflow)?;
    let duration = u128::try_from(ns).map_err(|_| Refusal::Mismatch)?;
    entry.prices.cost(
        entry.cpu,
        entry.memory_gib,
        u64::try_from(duration.div_ceil(1_000_000)).map_err(|_| Refusal::Overflow)?,
    )
}
fn seen(w: &Worker) -> bool {
    w.execution_id.is_some() || w.expected_at.is_some()
}
fn charge(
    w: &Worker,
    e: &LedgerEntry,
    evidence: &EndEvidence,
    now: UtcTime,
) -> Checked<(MoneyState, Cost)> {
    match evidence {
        EndEvidence::Ended(end) => Ok((MoneyState::Settled, actual(e, end)?)),
        EndEvidence::EndedWithoutStart if w.registered_at.is_none() => Ok((
            MoneyState::NeverStarted,
            e.prices.cost(e.cpu, e.memory_gib, 0)?,
        )),
        EndEvidence::NotThere { looked_at, .. } if *looked_at <= w.latest_end_at => {
            Err(Refusal::TooEarly)
        }
        EndEvidence::NotThere {
            may_be_forgotten, ..
        } if w.registered_at.is_none()
            && !seen(w)
            && (!may_be_forgotten || w.not_found_at.is_some()) =>
        {
            Ok((MoneyState::NeverStarted, Cost::default()))
        }
        EndEvidence::NotThere { .. } => Ok((MoneyState::Unconfirmed, e.reserved)),
        _ if now <= w.latest_end_at => Err(Refusal::TooEarly),
        _ => Ok((MoneyState::Unconfirmed, e.reserved)),
    }
}
fn to_confirm(pool: &mut Pool, id: &str) {
    if !pool.to_confirm.iter().any(|v| v == id) {
        pool.to_confirm.push(id.into());
    }
    while pool.to_confirm.len() > 50 {
        pool.to_confirm.remove(0);
    }
}
pub fn decide_settle_worker(
    account: &Account<'_>,
    evidence: &EndEvidence,
    now: UtcTime,
) -> Decision<LedgerEntry> {
    if !account.valid() {
        return refused(Refusal::Mismatch);
    }
    let (w, e) = (account.worker, account.entry);
    if w.state == WorkerState::Settled {
        return repeated(e.clone());
    }
    if w.at_work() || e.money != MoneyState::Reserved || w.end_reason.is_none() {
        return refused(Refusal::WrongState);
    }
    let (money, cost) = check!(charge(w, e, evidence, now));
    let mut settled = LedgerEntry {
        money,
        cost: Some(cost),
        settled_at: Some(now),
        execution_id: w.execution_id.clone(),
        phases: w.phases.clone(),
        frames_done: w.frames_done,
        frames_lost: w.frames_lost,
        end_reason: w.end_reason,
        ..e.clone()
    };
    if let EndEvidence::Ended(end) = evidence {
        settled.started_at = Some(end.started_at);
        settled.ended_at = Some(end.ended_at);
        settled.provider_times.clone_from(&end.provider_times);
    }
    let mut pool = pools::without_worker(account.pool.clone(), w);
    if w.registered_at.is_some() {
        pools::launches_work(&mut pool);
    }
    if money == MoneyState::Unconfirmed {
        to_confirm(&mut pool, &w.worker_id);
    }
    let mut worker = Worker {
        state: WorkerState::Settled,
        ..w.clone()
    };
    if matches!(
        evidence,
        EndEvidence::CouldNotLook {
            saw_a_machine: true,
            ..
        }
    ) {
        worker.expected_at = Some(now.max(worker.expected_at.unwrap_or(now)));
    }
    done(
        settled.clone(),
        vec![
            worker.into(),
            settled.into(),
            check!(settle(account.day, e, cost)).into(),
            check!(settle(account.month, e, cost)).into(),
            pool.into(),
        ],
    )
}
pub fn decide_expect_correction(
    worker: &Worker,
    pool: &Pool,
    execution_id: &str,
    now: UtcTime,
) -> Decision<Pool> {
    if worker.state != WorkerState::Settled {
        return refused(Refusal::WrongState);
    }
    let mut expected = worker.clone();
    expected
        .execution_id
        .get_or_insert_with(|| execution_id.into());
    expected.expected_at = Some(now.max(expected.expected_at.unwrap_or(now)));
    let mut listed = pool.clone();
    to_confirm(&mut listed, &worker.worker_id);
    if listed == *pool && expected == *worker {
        return repeated(listed);
    }
    done(listed.clone(), vec![listed.into(), expected.into()])
}
fn corrected(
    w: &Worker,
    e: &LedgerEntry,
    earlier: &[Correction],
    evidence: &EndEvidence,
    before: Cost,
) -> Checked<(Cost, Option<Ended>)> {
    let known = std::iter::once((e.started_at, e.ended_at))
        .chain(earlier.iter().map(|c| (c.started_at, c.ended_at)));
    if let EndEvidence::Ended(end) = evidence
        && !known
            .clone()
            .any(|p| p == (Some(end.started_at), Some(end.ended_at)))
    {
        return Ok((actual(e, end)?, Some(end.clone())));
    }
    if w.registered_at.is_some() || known.clone().any(|p| p.0.is_some()) {
        return Ok((before, None));
    }
    let cost = match evidence {
        EndEvidence::EndedWithoutStart => e.prices.cost(e.cpu, e.memory_gib, 0)?,
        EndEvidence::NotThere {
            may_be_forgotten: false,
            ..
        } if !seen(w) && before == e.reserved => Cost::default(),
        _ if seen(w) && before == Cost::default() => e.reserved,
        _ => before,
    };
    Ok((cost, None))
}
pub fn decide_correct_settlement(
    account: &Account<'_>,
    earlier: &[Correction],
    evidence: &EndEvidence,
    now: UtcTime,
) -> Decision<Option<Correction>> {
    let (w, e) = (account.worker, account.entry);
    let Some(initial) = e.cost else {
        return refused(Refusal::WrongState);
    };
    if w.state != WorkerState::Settled {
        return refused(Refusal::WrongState);
    }
    if !account.valid()
        || check!(count(earlier.len())) != w.corrections
        || earlier
            .iter()
            .zip(1..)
            .any(|(c, n)| c.worker_id != w.worker_id || c.number != n)
    {
        return refused(Refusal::Mismatch);
    }
    let before = check!(prior_cost(w, earlier, evidence, initial));
    let (cost, times) = check!(corrected(w, e, earlier, evidence, before));
    let mut pool = account.pool.clone();
    pool.to_confirm.retain(|id| *id != w.worker_id);
    if cost == before && times.is_none() {
        let mut d = repeated(None);
        d.writes.push(pool.into());
        return d;
    }
    let change = check!(cost.combine(before, i64::checked_sub));
    let delta = check!(change.total_nano_usd());
    let number = check!(add(w.corrections, 1));
    let line = Correction {
        worker_id: w.worker_id.clone(),
        work: e.work.clone(),
        number,
        project_id: e.project_id.clone(),
        day: e.day.clone(),
        month: e.month.clone(),
        made_at: now,
        started_at: times.as_ref().map(|t| t.started_at),
        ended_at: times.as_ref().map(|t| t.ended_at),
        provider_times: times.map_or_default(|t| t.provider_times),
        change,
    };
    done(
        Some(line.clone()),
        vec![
            line.into(),
            Worker {
                corrections: number,
                ..w.clone()
            }
            .into(),
            check!(account.day.adjust(delta)).into(),
            check!(account.month.adjust(delta)).into(),
            pool.into(),
        ],
    )
}
pub use crate::limits::{decide_set_limits, decide_set_paused};

fn prior_cost(
    w: &Worker,
    earlier: &[Correction],
    evidence: &EndEvidence,
    initial: Cost,
) -> Checked<Cost> {
    let deadline = w
        .latest_end_at
        .max(w.expected_at.unwrap_or(w.latest_end_at));
    if matches!(evidence, EndEvidence::CouldNotLook { .. })
        || matches!(evidence,EndEvidence::NotThere{looked_at,..} if *looked_at<=deadline)
    {
        return Err(Refusal::TooEarly);
    }
    earlier
        .iter()
        .try_fold(initial, |cost, c| cost.combine(c.change, i64::checked_add))
}
