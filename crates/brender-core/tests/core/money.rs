use super::*;
use brender_core::{
    limits::{grant_time, reservation},
    settings::{Backend, Usd},
};

#[test]
fn exact_decimals_cloud_guards_and_bundled_calendar() -> Test {
    let s = settings()?;
    assert_eq!(
        i64::from(s.unit_prices("paid")?.gpu_nano_usd_per_second),
        1_000_000
    );
    let exact = Settings::from_toml(&format!("daily_limit_usd=9000000.000000001\n{CONFIG}"))?;
    assert_eq!(i64::from(exact.daily_limit_usd.0), 9_000_000_000_000_001);
    for (input, reason) in [
        (CONFIG.replace("3.6", "0.0000000001"), "precision"),
        (CONFIG.replace("3.6", "-1"), "untagged"),
        (CONFIG.replace("localhost", "remote.invalid"), "HTTPS"),
        (
            CONFIG.replacen("backend=\"fake\"", "backend=\"cloudrun\"", 1),
            "cloud",
        ),
        (
            CONFIG.replacen("gpu=\"test\"", "gpu=\"NVIDIA L4\"", 1),
            "invalid or duplicate pool",
        ),
        (
            CONFIG.replacen("gpu=\"test\"", "gpu=\"123-gpu\"", 1),
            "invalid or duplicate pool",
        ),
        (format!("time_zone='Unknown/Zone'\n{CONFIG}"), "time zone"),
    ] {
        let err = Settings::from_toml(&input)
            .err()
            .ok_or("unsafe settings accepted")?;
        assert!(err.message().contains(reason), "{}", err.message());
    }
    let now = "2024-03-01T07:59:59Z".parse()?;
    assert_eq!(
        ledger::periods_of(now, "America/Los_Angeles")?,
        ("2024-02-29".into(), "2024-02".into())
    );
    assert_eq!(
        ledger::periods_of(now, "Pacific/Auckland")?,
        ("2024-03-01".into(), "2024-03".into())
    );
    Ok(())
}

#[test]
fn rounding_per_component_and_overflow_are_checked() -> Test {
    let mut new_pool = UnitPrices {
        gpu_nano_usd_per_second: 1.try_into()?,
        cpu_nano_usd_per_second: 3.try_into()?,
        memory_nano_usd_per_second: 9.try_into()?,
        minimum_billed_ms: 0,
        billed_step_ms: 100,
    };
    assert_eq!(
        new_pool.cost(2, 4, 1001)?,
        Cost {
            gpu_nano_usd: 2,
            cpu_nano_usd: 7,
            memory_nano_usd: 40
        }
    );
    assert_eq!(new_pool.cost(2, 4, u64::MAX), Err(Refusal::Overflow));
    new_pool.billed_step_ms = 0;
    assert_eq!(new_pool.cost(1, 1, 1), Err(Refusal::InvalidSettings));
    new_pool.billed_step_ms = 1;
    new_pool.cpu_nano_usd_per_second = i64::MAX.try_into()?;
    assert_eq!(new_pool.cost(u64::MAX, 1, u64::MAX), Err(Refusal::Overflow));
    let max = PeriodTotals {
        settled_nano_usd: i64::MAX.try_into()?,
        ..PeriodTotals::default()
    };
    assert_eq!(
        ledger::reserve(
            &max,
            Cost {
                gpu_nano_usd: 1,
                ..Cost::default()
            }
        ),
        Err(Refusal::Overflow)
    );
    Ok(())
}

#[test]
fn forced_stop_is_reserved_on_all_backends_and_ec2_adds_start_window() -> Test {
    let mut s = settings()?;
    for (backend, expected) in [
        (Backend::Fake, 540),
        (Backend::Container, 540),
        (Backend::CloudRun, 540),
        (Backend::Ec2, 1440),
    ] {
        s.pools.first_mut().ok_or("pool")?.backend = backend;
        let new_pool = s.pool("paid").ok_or("pool")?;
        assert_eq!(
            reservation(&s, new_pool, WorkerKind::Render, 300)?.total_nano_usd()?,
            expected * 1_000_000
        );
        assert_eq!(
            reservation(&s, new_pool, WorkerKind::Session, 300)?.total_nano_usd()?,
            (expected + 120) * 1_000_000
        );
        assert_eq!(
            reservation(&s, new_pool, WorkerKind::Render, u64::MAX),
            Err(Refusal::Overflow)
        );
    }
    s.start_deadline_seconds = 1200;
    assert_eq!(
        reservation(&s, s.pool("paid").ok_or("pool")?, WorkerKind::Render, 300)?
            .total_nano_usd()?,
        1_740_000_000
    );
    s.forced_stop_seconds = u64::MAX;
    assert_eq!(
        reservation(&s, s.pool("free").ok_or("pool")?, WorkerKind::Session, 1),
        Err(Refusal::Overflow)
    );
    Ok(())
}

#[test]
fn grant_uses_whole_seconds_and_distinguishes_budget_failures() -> Test {
    let s = settings()?;
    let new_pool = s.pool("paid").ok_or("pool")?;
    let ask = |limit: i64, daily: i64, monthly: i64| -> Test<_> {
        let c = Controls {
            daily_limit_nano_usd: limit.try_into()?,
            monthly_limit_nano_usd: limit.try_into()?,
            ..Controls::default()
        };
        let day = PeriodTotals {
            settled_nano_usd: daily.try_into()?,
            ..PeriodTotals::default()
        };
        let month = PeriodTotals {
            reserved_nano_usd: monthly.try_into()?,
            ..PeriodTotals::default()
        };
        Ok(grant_time(
            &s,
            &c,
            &day,
            &month,
            new_pool,
            WorkerKind::Render,
            1,
        ))
    };
    assert_eq!(ask(541_999_999, 0, 0)??.time_limit_seconds, 301);
    for (limit, day, month, reason) in [
        (539_999_999, 0, 0, Refusal::LimitTooSmall),
        (540_000_000, 1, 1, Refusal::MonthlyLimit),
        (540_000_000, 1, 0, Refusal::DailyLimit),
    ] {
        let err = ask(limit, day, month)?.err().ok_or("grant")?;
        assert_eq!(err.reason, reason);
        assert_eq!(err.possible_seconds, Some(299));
        assert_eq!(
            err.needed_nano_usd.map(i64::from),
            (reason == Refusal::LimitTooSmall).then_some(540_000_000)
        );
    }
    Ok(())
}
fn ended(start: i64, end: i64) -> EndEvidence {
    EndEvidence::Ended(Ended {
        started_at: at(start),
        ended_at: at(end),
        provider_times: ProviderTimes::new(),
    })
}
fn settle_one(
    a: &Account<'_>,
    s: &Settings,
    job: &Job,
    evidence: &EndEvidence,
) -> Test<Decision<LedgerEntry>> {
    let w = value(register(a, workers::Owner::Job(job, None)))?;
    let end = workers::End {
        reason: EndReason::NoWork,
        report: WorkerReport::default(),
        machine_ended: false,
    };
    let w = value(workers::decide_end_worker(
        w,
        workers::Owner::Job(job, None),
        a.pool.clone(),
        &end,
        s,
        at(10),
    ))?;
    let account = Account { worker: &w, ..*a };
    if matches!(evidence, EndEvidence::CouldNotLook { .. }) {
        rejects(
            &ledger::decide_settle_worker(&account, evidence, w.latest_end_at),
            Refusal::TooEarly,
        );
    }
    Ok(ledger::decide_settle_worker(&account, evidence, at(20000)))
}
fn settled(settlement: &Decision<LedgerEntry>) -> Test<(Account<'_>, i64)> {
    let [
        Record::Worker(w),
        Record::LedgerEntry(e),
        Record::PeriodTotals(day),
        Record::PeriodTotals(month),
        Record::Pool(pool),
    ] = settlement.writes.as_slice()
    else {
        return Err("settlement writes".into());
    };
    assert_eq!(w.state, WorkerState::Settled);
    assert!(!pool.open(&w.worker_id));
    let cost = e.cost.ok_or("cost")?.total_nano_usd()?;
    for totals in [day, month] {
        assert_eq!(i64::from(totals.reserved_nano_usd), 0);
        assert_eq!(i64::from(totals.settled_nano_usd), cost);
    }
    let account = Account {
        worker: w,
        entry: e,
        day,
        month,
        pool,
    };
    Ok((account, cost))
}
fn corrected_total(settlement: &Decision<LedgerEntry>, duration: i64) -> Test<i64> {
    let (account, cost) = settled(settlement)?;
    let e = account.entry;
    let evidence = ended(2, duration + 2);
    let correction = ledger::decide_correct_settlement(&account, &[], &evidence, at(30000));
    let [
        Record::Correction(c),
        Record::Worker(updated),
        Record::PeriodTotals(new_day),
        Record::PeriodTotals(new_month),
        Record::Pool(new_pool),
    ] = correction.writes.as_slice()
    else {
        return Err("correction writes".into());
    };
    let amount = cost
        .checked_add(c.change.total_nano_usd()?)
        .ok_or("overflow")?;
    for totals in [new_day, new_month] {
        assert_eq!(totals.reserved_nano_usd, NanoUsd::default());
        assert_eq!(i64::from(totals.settled_nano_usd), amount);
    }
    let account = Account {
        worker: updated,
        entry: e,
        day: new_day,
        month: new_month,
        pool: new_pool,
    };
    let again =
        ledger::decide_correct_settlement(&account, std::slice::from_ref(c), &evidence, at(30001));
    assert!(matches!(
        again.outcome,
        Outcome::Done {
            value: None,
            repeated: true
        }
    ));
    assert!(again.writes.iter().all(|v| matches!(v, Record::Pool(_))));
    Ok(amount)
}

#[test]
fn seeded_launch_settle_correct_replay_conserves_both_periods() -> Test {
    let mut s = settings()?;
    let mut snap = snapshot(&s)?;
    queue(&s, &mut snap, "paid")?;
    let job = snap.jobs.first().ok_or("job")?;
    let mut seed = 0x3141_5926_5358_9793_u64;
    for n in 0..512_u64 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let rate = i64::try_from(seed % 1000 + 1)?;
        s.pools.first_mut().ok_or("pool")?.usd_per_hour = Some(Usd((rate * 3600).try_into()?));
        let id = tokens::new_worker_id([u8::try_from(n % 256)?; 13]);
        let launch = reserve(&s, &snap, Work::Job(job.job_id.clone()), &id)?;
        assert_eq!(
            launch,
            reserve(&s, &snap, Work::Job(job.job_id.clone()), &id)?
        );
        let a = reserved(&launch)?;
        let amount = a.entry.reserved.total_nano_usd()?;
        assert!(amount > 0);
        for totals in [a.day, a.month] {
            assert_eq!(i64::from(totals.reserved_nano_usd), amount);
        }
        let evidence = if n % 2 == 0 {
            EndEvidence::CouldNotLook {
                reason: "unavailable".into(),
                saw_a_machine: n % 4 == 0,
            }
        } else {
            ended(2, 63)
        };
        let settlement = settle_one(&a, &s, job, &evidence)?;
        if n % 2 == 0 {
            let e = value(settlement.clone())?;
            assert_eq!(e.money, MoneyState::Unconfirmed);
            assert_eq!(e.cost, Some(e.reserved));
        }
        let duration = i64::try_from(seed % 5000 + 100)?;
        assert_eq!(corrected_total(&settlement, duration)?, duration * rate);
    }
    Ok(())
}

#[test]
fn failed_lookup_after_a_prior_miss_never_erases_an_uncertain_charge() -> Test {
    let s = settings()?;
    let mut snap = snapshot(&s)?;
    queue(&s, &mut snap, "paid")?;
    let job = snap.jobs.first().ok_or("job")?;
    let launch = reserve(&s, &snap, Work::Job(job.job_id.clone()), "worker")?;
    let a = reserved(&launch)?;
    let miss = EndEvidence::NotThere {
        looked_at: at(200),
        may_be_forgotten: false,
    };
    let w = value(workers::decide_note_look(
        a.worker.clone(),
        &miss,
        &s,
        at(200),
    ))?;
    let failure = EndEvidence::CouldNotLook {
        reason: "offline".into(),
        saw_a_machine: false,
    };
    let owner = workers::Owner::Job(job, None);
    rejects(
        &workers::decide_abandon_worker(w.clone(), a.pool.clone(), owner, &failure, &s, at(200)),
        Refusal::ProviderProblem,
    );
    let abandoned = workers::decide_abandon_worker(w, a.pool.clone(), owner, &miss, &s, at(200));
    let [Record::Worker(worker), Record::Pool(pool)] = abandoned.writes.as_slice() else {
        return Err("abandon".into());
    };
    let account = Account { worker, pool, ..a };
    let e = value(ledger::decide_settle_worker(&account, &failure, at(10000)))?;
    assert_eq!(e.money, MoneyState::Unconfirmed);
    assert_eq!(e.cost, Some(e.reserved));
    let absent = EndEvidence::NotThere {
        looked_at: at(10000),
        may_be_forgotten: false,
    };
    let e = value(ledger::decide_settle_worker(&account, &absent, at(10000)))?;
    assert_eq!(e.money, MoneyState::NeverStarted);
    assert_eq!(e.cost, Some(Cost::default()));
    let e = value(ledger::decide_settle_worker(
        &account,
        &EndEvidence::EndedWithoutStart,
        at(200),
    ))?;
    assert_eq!(e.cost.ok_or("cost")?.total_nano_usd()?, 60_000_000);
    Ok(())
}

#[test]
fn period_totals_rejects_missing_amounts_and_initialises_explicitly() -> Test {
    for (json, missing) in [
        (r#"{"period":"2026-01-01"}"#, "reserved_nano_usd"),
        (
            r#"{"period":"2026-01-01","reserved_nano_usd":10}"#,
            "settled_nano_usd",
        ),
        (
            r#"{"period":"2026-01-01","settled_nano_usd":10}"#,
            "reserved_nano_usd",
        ),
    ] {
        let err = serde_json::from_str::<PeriodTotals>(json)
            .err()
            .ok_or("partial totals accepted")?;
        assert!(err.to_string().contains(missing), "{err}");
    }
    let fresh = PeriodTotals::new("2026-01-01".into());
    assert_eq!(fresh.committed_nano_usd()?, 0);
    let round_trip: PeriodTotals = serde_json::from_str(&serde_json::to_string(&fresh)?)?;
    assert_eq!(round_trip, fresh);
    Ok(())
}
