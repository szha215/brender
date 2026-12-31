use super::*;
fn accept_launch(a: &Account<'_>, job: &Job, s: &Settings) -> Test<Worker> {
    value(workers::decide_worker_launched(
        a,
        workers::Owner::Job(job, None),
        workers::LaunchResult::Accepted("exec-1".into()),
        s,
        at(2),
    ))
}
#[test]
fn priority_budget_and_pause_are_checked_in_plan_and_again_at_reservation() -> Test {
    let s = settings()?;
    let mut snap = snapshot(&s)?;
    queue(&s, &mut snap, "free")?;
    queue(&s, &mut snap, "paid")?;
    let plan = plan_tick(&s, &snap, at(2))?;
    assert_eq!(plan, plan_tick(&s, &snap, at(2))?);
    let [Action::Launch(first), Action::Launch(second)] = plan.actions.as_slice() else {
        return Err("expected two pools".into());
    };
    assert_eq!((&*first.pool_id, &*second.pool_id), ("paid", "free"));
    snap.controls = Controls::default();
    snap.day.settled_nano_usd = 1.try_into()?;
    snap.month.settled_nano_usd = 2.try_into()?;
    let plan = plan_tick(&s, &snap, at(2))?;
    assert!(plan.actions.iter().any(
        |a| matches!(a,Action::Launch(l) if l.pool_id=="free"&&l.grant.reserved==Cost::default())
    ));
    assert!(
        !plan
            .actions
            .iter()
            .any(|a| matches!(a,Action::Launch(l) if l.pool_id=="paid"))
    );
    assert_eq!(
        brender_core::scheduler::select_pool(&s, &snap, &[], WorkerKind::Render, 300, at(2))?
            .pool_id,
        "free"
    );
    rejects(
        &reserve(&s, &snap, first.work.clone(), "paid-worker")?,
        Refusal::LimitTooSmall,
    );
    let id = tokens::new_worker_id([5; 13]);
    let free = reserve(&s, &snap, second.work.clone(), &id)?;
    let a = reserved(&free)?;
    assert_eq!(a.entry.reserved, Cost::default());
    snap.workers.push(a.worker.clone());
    snap.controls = value(ledger::decide_set_paused(snap.controls, true, true))?;
    let actions = plan_tick(&s, &snap, at(2))?.actions;
    assert!(!actions.contains(&Action::Stop(id.clone())));
    assert!(!actions.iter().any(|a| matches!(a, Action::Launch(_))));
    snap.workers = vec![accept_launch(&a, snap.jobs.first().ok_or("job")?, &s)?];
    assert!(
        plan_tick(&s, &snap, at(2))?
            .actions
            .contains(&Action::Stop(id))
    );
    rejects(
        &reserve(&s, &snap, second.work.clone(), "other")?,
        Refusal::Paused,
    );
    Ok(())
}

fn leased(s: &Settings) -> Test<(Snapshot, Worker, Job, Chunk)> {
    let mut snap = snapshot(s)?;
    queue(s, &mut snap, "paid")?;
    let job = snap.jobs.first().ok_or("job")?;
    let decision = reserve(
        s,
        &snap,
        Work::Job(job.job_id.clone()),
        &tokens::new_worker_id([3; 13]),
    )?;
    let a = reserved(&decision)?;
    let worker = value(register(&a, workers::Owner::Job(job, None)))?;
    let decision = chunks::decide_claim_chunk(
        worker,
        job.clone(),
        None,
        snap.chunks.first().cloned(),
        chunks::ClaimRequest {
            claim_id: "first",
            previous: None,
            now: at(4),
        },
        s,
    );
    let [
        Record::Worker(worker),
        Record::Job(batch),
        Record::Chunk(chunk),
    ] = decision.writes.as_slice()
    else {
        return Err("claim".into());
    };
    snap.workers.push(worker.clone());
    snap.jobs = vec![batch.clone()];
    snap.chunks = vec![chunk.clone()];
    *snap.pools.first_mut().ok_or("pool")? = a.pool.clone();
    snap.day = a.day.clone();
    snap.month = a.month.clone();
    Ok((snap, worker.clone(), batch.clone(), chunk.clone()))
}
fn call(worker: &Worker, i: i64) -> Test<chunks::FrameCall<'_>> {
    Ok(chunks::FrameCall {
        worker_id: &worker.worker_id,
        lease: chunks::LeaseId { index: 0, epoch: 1 },
        frame: i.try_into()?,
        now: at(6),
    })
}
fn commit(i: i64) -> Test<chunks::Commit> {
    Ok(chunks::Commit {
        attempt_id: format!("frame-{i}"),
        stored: StoredObject {
            key: format!("frames/{i}"),
            ..object()
        },
        render_ms: 30_000.try_into()?,
        next_frame: Some((i + 1).try_into()?),
        parts: None,
    })
}
#[test]
fn frame_two_unlocks_scale_out_and_fleet_exposes_only_visible_work() -> Test {
    use brender_protocol::client::fleet::{ActiveWork, WorkerActivityState};
    let s = settings()?;
    let (mut snap, worker, batch, mut chunk) = leased(&s)?;
    for i in 1..=2 {
        let result = value(chunks::decide_commit_frame(
            &batch,
            chunk,
            call(&worker, i)?,
            commit(i)?,
            &s,
        ))?;
        assert_eq!(result.scale_out, i == 2);
        chunk = result.chunk;
        snap.chunks = vec![chunk.clone()];
        let plan = plan_tick(&s, &snap, at(7))?;
        let launches = plan
            .actions
            .iter()
            .filter(|a| matches!(a, Action::Launch(_)))
            .count();
        assert_eq!(launches, if i == 1 { 0 } else { 2 });
    }
    let f = pools::fleet_snapshot(&s, &snap, at(7), Some(PROJECT))?;
    let row = f.workers.first().ok_or("activity")?;
    assert_eq!(row.state, WorkerActivityState::Rendering);
    assert!(
        matches!(&row.work,Some(ActiveWork::Job{frames_done,current_frame:Some(frame),..}) if i64::from(*frames_done)==2&&i64::from(*frame)==3)
    );
    let text = serde_json::to_string(&f)?;
    assert!(!text.contains(worker.start_token_hash.expose()));
    assert_eq!(
        pools::fleet_snapshot(&s, &snap, at(7), Some("other"))?
            .workers
            .len(),
        0
    );
    snap.unreadable.insert("paid".into());
    assert_eq!(
        pools::fleet_snapshot(&s, &snap, at(7), None),
        Err(Refusal::ProviderProblem)
    );
    Ok(())
}
#[test]
fn expired_epoch_cannot_renew_upload_fail_or_commit_after_reclaim() -> Test {
    let s = settings()?;
    let (_, worker, batch, chunk) = leased(&s)?;
    let old = call(&worker, 1)?;
    let delayed = chunks::FrameCall { now: at(94), ..old };
    rejects(
        &chunks::decide_frame_upload(&batch, &chunk, delayed),
        Refusal::LeaseExpired,
    );
    let decision = chunks::decide_expire_lease(worker.clone(), batch, chunk, old.lease, &s, at(94));
    let [
        Record::Worker(free),
        Record::Job(job),
        Record::Chunk(pending),
    ] = decision.writes.as_slice()
    else {
        return Err("expire".into());
    };
    assert_eq!(job.pending_chunks.first(), Some(&0));
    let claimed = reclaim(free, job, pending, &s);
    let [
        Record::Worker(active),
        Record::Job(job),
        Record::Chunk(chunk),
    ] = claimed.writes.as_slice()
    else {
        return Err("reclaim".into());
    };
    assert_eq!(chunk.epoch, 2);
    let stale = chunks::FrameCall { now: at(96), ..old };
    rejects(
        &chunks::decide_frame_upload(job, chunk, stale),
        Refusal::LeaseLost,
    );
    rejects(
        &chunks::decide_commit_frame(job, chunk.clone(), stale, commit(1)?, &s),
        Refusal::LeaseLost,
    );
    rejects(
        &chunks::decide_report_frame_failure(
            job,
            chunk.clone(),
            stale,
            "old".into(),
            "failure",
            &s,
        ),
        Refusal::LeaseLost,
    );
    let heartbeat = workers::decide_heartbeat(
        active.clone(),
        workers::Owner::Job(job, Some(chunk)),
        &Phases::default(),
        Some((old.lease, Some(stale.frame))),
        &s,
        at(96),
    );
    rejects(&heartbeat, Refusal::LeaseLost);
    Ok(())
}
#[test]
fn loss_charges_only_open_current_frame_then_defers_the_chunk() -> Test {
    let s = settings()?;
    let (snap, worker, batch, chunk) = leased(&s)?;
    let first = call(&worker, 1)?;
    let updated = workers::decide_heartbeat(
        worker.clone(),
        workers::Owner::Job(&batch, Some(&chunk)),
        &Phases::default(),
        Some((first.lease, Some(first.frame))),
        &s,
        at(10),
    );
    let [Record::Worker(worker), Record::Chunk(chunk)] = updated.writes.as_slice() else {
        return Err("heartbeat".into());
    };
    let pool = snap.pool("paid")?;
    let lose = |time| {
        workers::decide_mark_worker_lost(
            worker.clone(),
            workers::Owner::Job(&batch, Some(chunk)),
            pool.clone(),
            false,
            &s,
            at(time),
        )
    };
    rejects(&lose(99), Refusal::TooEarly);
    let decision = lose(100);
    let [
        Record::Worker(expired),
        Record::Chunk(chunk),
        Record::Job(job),
    ] = decision.writes.as_slice()
    else {
        return Err("lost".into());
    };
    assert_eq!(expired.frames_lost, 1);
    assert_eq!(job.pending_chunks.last(), Some(&0));
    assert_eq!(chunk.frames.iter().map(|f| f.charged).sum::<u64>(), 1);
    assert_eq!(chunk.frames.first().map(|f| f.charged), Some(1));
    Ok(())
}
fn session() -> Session {
    Session {
        session_id: tokens::session_id_for(PROJECT, "interactive"),
        project_id: PROJECT.into(),
        key_id: "a".repeat(12),
        label: None,
        request_hash: "c".repeat(64),
        scene_sha256: scene().sha256,
        allow_scripts: false,
        minutes: 10,
        pool_id: "paid".into(),
        pool_reason: String::new(),
        image: image(),
        api_url: "http://localhost".into(),
        state: SessionState::Waiting,
        created_at: at(0),
        worker_id: None,
        limit_at: None,
        generation: 1,
        last_sequence: 0,
        last_started: 0,
        idle_since: None,
        pending: vec![],
        running: None,
        last_save: None,
        stop_asked: false,
        end_reason: None,
        message: String::new(),
        failure: None,
        possible_minutes: None,
        ended_at: None,
        cleanup_at: None,
    }
}
fn running(s: &Settings) -> Test<(Session, Command)> {
    let mut snap = snapshot(s)?;
    let created = sessions::decide_create_session(
        None,
        session(),
        Some(&scene()),
        snap.pool("paid")?.clone(),
        s,
        false,
    );
    let [Record::Session(v), Record::Scene(input), Record::Pool(pool)] = created.writes.as_slice()
    else {
        return Err("create".into());
    };
    snap.sessions.push(v.clone());
    *snap.pools.first_mut().ok_or("pool")? = pool.clone();
    let launch = reserve(s, &snap, Work::Session(v.session_id.clone()), "worker")?;
    let Some(Record::Session(start)) = launch.writes.last() else {
        return Err("reserve".into());
    };
    let owner = workers::Owner::Session(sessions::SessionParts {
        session: start,
        commands: &[],
        scene: input,
    });
    let registered = register(&reserved(&launch)?, owner);
    let Some(Record::Session(start)) = registered.writes.last() else {
        return Err("register".into());
    };
    let call = sessions::Call {
        worker_id: "worker",
        generation: 1,
    };
    let ready = value(sessions::decide_session_ready(start.clone(), call, at(5)))?;
    let submission = sessions::Submission {
        command_id: "exec".into(),
        request_hash: "d".repeat(64),
        generation: 1,
        kind: CommandKind::Run,
        code: "print(1)".into(),
        preview: None,
        timeout_seconds: 10,
    };
    let queued = sessions::decide_enqueue_command(ready, None, submission, s, at(6));
    let [Record::Command(command), Record::Session(v)] = queued.writes.as_slice() else {
        return Err("enqueue".into());
    };
    let started = sessions::decide_next_command(v.clone(), Some(command.clone()), call, at(7));
    let [Record::Command(command), Record::Session(v)] = started.writes.as_slice() else {
        return Err("start".into());
    };
    Ok((v.clone(), command.clone()))
}
#[test]
fn interrupted_generation_fences_every_worker_write_even_with_a_reused_id() -> Test {
    let s = settings()?;
    let (v, command) = running(&s)?;
    let call = sessions::Call {
        worker_id: "worker",
        generation: 1,
    };
    let v = &interrupted(v, &command, call)?;
    rejects(
        &sessions::decide_next_command(v.clone(), Some(command.clone()), call, at(9)),
        Refusal::OldGeneration,
    );
    rejects(
        &sessions::decide_picture_upload(v, call, "exec"),
        Refusal::OldGeneration,
    );
    rejects(
        &sessions::decide_finish_command(
            v.clone(),
            command,
            call,
            true,
            CommandResult::default(),
            at(9),
        ),
        Refusal::OldGeneration,
    );
    rejects(
        &sessions::decide_save_upload(v, call),
        Refusal::OldGeneration,
    );
    let save = Save {
        scene_sha256: scene().sha256,
        save_id: Some("save".into()),
        saved_at: at(9),
        last_sequence: 1,
    };
    rejects(
        &sessions::decide_commit_save(v.clone(), scene(), call, save, None, &s, at(9)),
        Refusal::OldGeneration,
    );
    let ready = value(sessions::decide_session_ready(
        v.clone(),
        sessions::Call {
            generation: 2,
            ..call
        },
        at(9),
    ))?;
    assert_eq!(ready.state, SessionState::Ready);
    assert!(ready.running.is_none() && ready.pending.is_empty());
    Ok(())
}
#[test]
fn scene_deletion_requires_both_deadlines_and_matching_storage_ack() -> Test {
    let s = settings()?;
    let upload = value(scenes::decide_start_scene_upload(None, scene(), &s, at(0)))?;
    rejects(
        &scenes::decide_confirm_scene(
            upload.clone(),
            StoredObject {
                size: 3,
                ..object()
            },
            &s,
            at(1),
        ),
        Refusal::ObjectMismatch,
    );
    let ready = value(scenes::decide_confirm_scene(upload, object(), &s, at(1)))?;
    let marked = value(scenes::decide_mark_scene(
        ready.clone(),
        &s,
        ready.cleanup_at.ok_or("cleanup")?,
    ))?;
    rejects(
        &scenes::decide_delete_scene(marked.clone(), at(5)),
        Refusal::TooEarly,
    );
    let deleted = value(scenes::decide_delete_scene(
        marked.clone(),
        marked.cleanup_at.ok_or("cleanup")?,
    ))?;
    rejects(
        &scenes::decide_start_scene_upload(Some(&deleted), scene(), &s, at(10_000_000)),
        Refusal::TooEarly,
    );
    rejects(
        &scenes::decide_scene_object_deleted(deleted.clone(), "other"),
        Refusal::WrongState,
    );
    let cleared = value(scenes::decide_scene_object_deleted(deleted, &object().key))?;
    assert_eq!(cleared.cleanup_at, None);
    Ok(())
}

fn reclaim(free: &Worker, job: &Job, pending: &Chunk, s: &Settings) -> Decision<chunks::Claim> {
    chunks::decide_claim_chunk(
        free.clone(),
        job.clone(),
        None,
        Some(pending.clone()),
        chunks::ClaimRequest {
            claim_id: "again",
            previous: None,
            now: at(95),
        },
        s,
    )
}
fn interrupted(v: Session, command: &Command, call: sessions::Call<'_>) -> Test<Session> {
    let stopped = sessions::decide_interrupt_command(
        v,
        std::slice::from_ref(command),
        call,
        Some("exec"),
        CommandResult::default(),
        at(8),
    );
    let [Record::Session(v), Record::Command(cancelled)] = stopped.writes.as_slice() else {
        return Err("interrupt".into());
    };
    assert_eq!(
        (v.generation, cancelled.state),
        (2, CommandState::Interrupted)
    );
    Ok(v.clone())
}

#[test]
fn retry_rechunks_only_missing_frames_and_rejects_partial_history() -> Test {
    let s = settings()?;
    let (mut snap, worker, mut job, chunk) = leased(&s)?;
    let result = value(chunks::decide_commit_frame(
        &job,
        chunk,
        call(&worker, 1)?,
        commit(1)?,
        &s,
    ))?;
    let mut original = spec("paid")?;
    let mut history = jobs::chunks_of(&original)?;
    *history.first_mut().ok_or("chunk")? = result.chunk;
    job.state = JobState::Cancelled;
    job.frames_done = 1;
    original.retry_of = Some(job.job_id.clone());
    original.job_id = tokens::job_id_for(PROJECT, "new");
    let pool = snap.pools.remove(0);
    let retry = |chunks: &[Chunk]| {
        jobs::decide_retry_job(
            &job,
            chunks,
            None,
            original.clone(),
            Some(&scene()),
            pool.clone(),
            &s,
        )
    };
    rejects(&retry(&[]), Refusal::IncompleteSnapshot);
    let d = retry(&history);
    let [Record::Job(new), Record::JobSpec(spec), _, _] = d.writes.as_slice() else {
        return Err("retry writes".into());
    };
    assert_eq!(new.frames_total, 89);
    assert_eq!(spec.frames.first(), Some(&2.try_into()?));
    assert_eq!(spec.retry_of.as_ref(), Some(&job.job_id));
    Ok(())
}

#[test]
fn tick_turn_fences_old_rounds_and_coalesces_overlapping_requests() -> Test {
    let s = settings()?;
    let turn = value(tick::decide_begin_tick(
        TickTurn::default(),
        "one",
        &s,
        at(0),
    ))?;
    let queued = value(tick::decide_begin_tick(turn, "two", &s, at(1)))?;
    assert!(queued.run_again && tick::has_turn(&queued, "one", at(2)));
    let next = value(tick::decide_end_tick(queued, "one", 0, true, &s, at(3)))?;
    assert_eq!(next.round, 1);
    let stale = tick::decide_end_tick(next.clone(), "one", 0, false, &s, at(5));
    assert_eq!(stale.writes.len(), 0);
    assert!(!tick::has_turn(&next, "one", at(123)));
    let replacement = value(tick::decide_begin_tick(next, "two", &s, at(123)))?;
    assert!(tick::has_turn(&replacement, "two", at(124)));
    let mut snap = snapshot(&s)?;
    queue(&s, &mut snap, "paid")?;
    let launch = workers::Launch {
        tick_id: "one",
        worker_id: "worker",
        work: Work::Job(spec("paid")?.job_id),
        start_token_hash: SecretString::new(tokens::hash_secret("secret")),
        minimum_seconds: 300,
    };
    rejects(
        &workers::decide_reserve_worker(&s, &snap, &replacement, launch, at(124)),
        Refusal::TurnLost,
    );
    Ok(())
}

#[test]
fn shared_allowance_and_budget_are_consumed_during_planning() -> Test {
    let mut s = settings()?;
    for pool in &mut s.pools {
        pool.usd_per_hour = Some(brender_core::settings::Usd(3_600_000_000_i64.try_into()?));
    }
    let mut snap = snapshot(&s)?;
    queue(&s, &mut snap, "paid")?;
    queue(&s, &mut snap, "free")?;
    snap.controls.daily_limit_nano_usd = 3_840_000_000_i64.try_into()?;
    let plan = plan_tick(&s, &snap, at(5))?;
    assert!(
        matches!(plan.actions.as_slice(),[Action::Launch(l),Action::SetWaiting{reason:Some(WaitingReason::DailyLimit),..}] if l.pool_id=="paid")
    );
    for pool in &mut s.pools {
        pool.backend = brender_core::settings::Backend::Ec2;
    }
    s.aws_vcpus.insert("local".into(), 4);
    snap.controls.daily_limit_nano_usd = s.daily_limit_usd.0;
    let plan = plan_tick(&s, &snap, at(5))?;
    assert!(
        matches!(plan.actions.as_slice(),[Action::Launch(l),Action::SetWaiting{reason:Some(WaitingReason::WaitingForCapacity),..}] if l.pool_id=="paid")
    );
    Ok(())
}
#[test]
fn rejected_launch_releases_both_reservations_and_exponential_backoff_blocks_relaunch() -> Test {
    let s = settings()?;
    let mut snap = snapshot(&s)?;
    queue(&s, &mut snap, "paid")?;
    let job = snap.jobs.first().ok_or("job")?;
    let launch = reserve(&s, &snap, Work::Job(job.job_id.clone()), "worker")?;
    let a = reserved(&launch)?;
    let reject = workers::LaunchResult::NotAccepted {
        message: "capacity".into(),
        allowance_full: false,
    };
    let failure =
        workers::decide_worker_launched(&a, workers::Owner::Job(job, None), reject, &s, at(3));
    let [
        Record::Worker(worker),
        Record::LedgerEntry(entry),
        Record::PeriodTotals(day),
        Record::PeriodTotals(month),
        Record::Pool(pool),
    ] = failure.writes.as_slice()
    else {
        return Err("launch refusal".into());
    };
    assert_eq!(worker.end_reason, Some(EndReason::LaunchRefused));
    assert_eq!(entry.cost, Some(Cost::default()));
    assert_eq!(day.committed_nano_usd()?, 0);
    assert_eq!(month.committed_nano_usd()?, 0);
    let mut next = pools::launch_failed(pool.clone(), "retry", &s, at(63), true)?;
    assert_eq!(next.backoff_until, Some(at(183)));
    *snap.pools.first_mut().ok_or("pool")? = next.clone();
    rejects(
        &reserve(&s, &snap, Work::Job(job.job_id.clone()), "other")?,
        Refusal::ProviderProblem,
    );
    pools::launches_work(&mut next);
    assert!(!next.backoff(&s, at(64)));
    assert_eq!(next.launch_failures, 0);
    Ok(())
}
#[test]
fn stale_or_mismatched_metal_hosts_both_block_reservations_and_fleet_shows_offline() -> Test {
    use brender_protocol::client::fleet::HostStatus;
    let mut s = settings()?;
    let p = s.pools.last_mut().ok_or("pool")?;
    p.backend = brender_core::settings::Backend::Metal;
    p.gpu = "metal".into();
    let mut snap = snapshot(&s)?;
    queue(&s, &mut snap, "free")?;
    let work = Work::Job(spec("free")?.job_id);
    rejects(
        &reserve(&s, &snap, work.clone(), "worker")?,
        Refusal::HostOffline,
    );
    let h = snap.hosts.first_mut().ok_or("host")?;
    h.session_id = Some("live".into());
    h.seen_at = Some(at(1));
    h.worker_protocol = Some(4);
    h.blender_version = Some("4.0.0".into());
    rejects(
        &reserve(&s, &snap, work.clone(), "worker")?,
        Refusal::NoImage,
    );
    snap.hosts.first_mut().ok_or("host")?.blender_version = Some("5.3.1".into());
    let launch = reserve(&s, &snap, work, "worker")?;
    assert_eq!(reserved(&launch)?.entry.reserved, Cost::default());
    let status = |time| -> Test<HostStatus> {
        Ok(pools::fleet_snapshot(&s, &snap, at(time), None)?
            .hosts
            .first()
            .ok_or("host")?
            .status)
    };
    assert_eq!(status(151)?, HostStatus::Online);
    assert_eq!(status(152)?, HostStatus::Offline);
    Ok(())
}

#[test]
fn worker_maintenance_does_not_abandon_on_failed_lookup_or_preempt_inflight_work_twice() -> Test {
    let s = settings()?;
    let mut snap = snapshot(&s)?;
    queue(&s, &mut snap, "paid")?;
    let work = Work::Job(spec("paid")?.job_id);
    let d = reserve(&s, &snap, work, "worker")?;
    let a = reserved(&d)?;
    snap.workers.push(a.worker.clone());
    *snap.pools.first_mut().ok_or("pool")? = a.pool.clone();
    let id = a.worker.worker_id.clone();
    snap.evidence.insert(
        id.clone(),
        EndEvidence::CouldNotLook {
            reason: "offline".into(),
            saw_a_machine: false,
        },
    );
    let plan = plan_tick(&s, &snap, at(200))?;
    assert!(plan.actions.contains(&Action::LookUp(id.clone())));
    assert!(!plan.actions.contains(&Action::Abandon(id.clone())));
    snap.evidence.insert(
        id.clone(),
        EndEvidence::NotThere {
            looked_at: at(200),
            may_be_forgotten: false,
        },
    );
    assert!(
        plan_tick(&s, &snap, at(200))?
            .actions
            .contains(&Action::Abandon(id.clone()))
    );
    let (mut snap, worker, _, _) = leased(&s)?;
    assert_eq!(
        plan_tick(&s, &snap, at(100))?.actions,
        vec![Action::MarkLost(worker.worker_id.clone())]
    );
    snap.controls = value(ledger::decide_set_paused(snap.controls, true, true))?;
    assert_eq!(
        plan_tick(&s, &snap, at(50))?.actions,
        vec![Action::Stop(worker.worker_id.clone())]
    );
    assert_eq!(
        plan_tick(&s, &snap, at(100))?.actions,
        vec![Action::MarkLost(worker.worker_id)]
    );
    Ok(())
}
#[test]
fn session_save_finish_and_stop_preserve_the_last_durable_sequence() -> Test {
    let s = settings()?;
    let (v, command) = running(&s)?;
    let call = sessions::Call {
        worker_id: "worker",
        generation: 1,
    };
    let save = Save {
        scene_sha256: scene().sha256,
        save_id: Some("snapshot".into()),
        saved_at: at(8),
        last_sequence: 1,
    };
    let saved = value(sessions::decide_commit_save(
        v,
        scene(),
        call,
        save,
        None,
        &s,
        at(8),
    ))?;
    let finished = sessions::decide_finish_command(
        saved,
        command,
        call,
        true,
        CommandResult::default(),
        at(9),
    );
    let [Record::Command(cmd), Record::Session(ready)] = finished.writes.as_slice() else {
        return Err("finish writes".into());
    };
    assert_eq!(cmd.state, CommandState::Done);
    assert_eq!(ready.idle_since, Some(at(9)));
    let snap = snapshot(&s)?;
    let stopped = value(sessions::decide_stop_session(
        sessions::SessionParts {
            session: ready,
            commands: &[],
            scene: &scene(),
        },
        None,
        snap.pool("paid")?.clone(),
        &s,
        at(10),
    ))?;
    assert_eq!(stopped.last_save.as_ref().map(|v| v.last_sequence), Some(1));
    assert_eq!(
        value(sessions::decide_next_command(stopped, None, call, at(11)))?,
        sessions::Next::StopAsked
    );
    Ok(())
}

#[test]
fn cancelled_leased_job_progresses_to_settlement() -> Test {
    let s = settings()?;
    let (mut snap, worker, job, chunk) = leased(&s)?;
    let cancelled = value(jobs::decide_cancel_job(job))?;
    snap.jobs = vec![cancelled.clone()];
    assert_eq!(
        plan_tick(&s, &snap, at(50))?.actions,
        vec![Action::Stop(worker.worker_id.clone())]
    );
    let mut fresh_heartbeat = snap.clone();
    fresh_heartbeat
        .workers
        .first_mut()
        .ok_or("worker")?
        .last_seen_at = Some(at(90));
    assert_eq!(
        plan_tick(&s, &fresh_heartbeat, at(94))?.actions,
        vec![
            Action::ExpireLease {
                job_id: cancelled.job_id.clone(),
                index: 0,
                epoch: 1,
            },
            Action::Stop(worker.worker_id.clone()),
        ]
    );
    assert_eq!(
        plan_tick(&s, &snap, at(100))?.actions,
        vec![Action::MarkLost(worker.worker_id.clone())]
    );
    let lost = workers::decide_mark_worker_lost(
        worker.clone(),
        workers::Owner::Job(&cancelled, Some(&chunk)),
        snap.pool("paid")?.clone(),
        false,
        &s,
        at(100),
    );
    let [Record::Worker(lost_w), Record::Chunk(c), Record::Job(j)] = lost.writes.as_slice() else {
        return Err("mark lost".into());
    };
    snap.workers = vec![lost_w.clone()];
    snap.chunks = vec![c.clone()];
    snap.jobs = vec![j.clone()];
    let settle_plan = plan_tick(&s, &snap, at(101))?.actions;
    assert!(settle_plan.contains(&Action::Settle(worker.worker_id)));
    assert!(settle_plan.contains(&Action::FinishJob(cancelled.job_id)));
    Ok(())
}

#[test]
fn launching_worker_under_cancel_or_pause_reaches_start_timeout() -> Test {
    let s = settings()?;
    let mut snap = snapshot(&s)?;
    queue(&s, &mut snap, "paid")?;
    let job = snap.jobs.first().ok_or("job")?.clone();
    let r = reserve(&s, &snap, Work::Job(job.job_id.clone()), "launching")?;
    let a = reserved(&r)?;
    snap.workers.push(a.worker.clone());
    snap.controls = value(ledger::decide_set_paused(snap.controls, true, true))?;
    assert_eq!(plan_tick(&s, &snap, at(5))?.actions, []);
    let job_id = job.job_id.clone();
    snap.jobs = vec![value(jobs::decide_cancel_job(job))?];
    assert_eq!(
        plan_tick(&s, &snap, at(5))?.actions,
        vec![Action::FinishJob(job_id.clone())]
    );
    assert_eq!(
        plan_tick(&s, &snap, a.worker.start_deadline_at)?.actions,
        vec![
            Action::StartTimeout("launching".into()),
            Action::FinishJob(job_id),
        ]
    );
    Ok(())
}

fn open_session(s: &Settings, wid: &str) -> Test<(Snapshot, Worker, Session)> {
    let mut snap = snapshot(s)?;
    let created = sessions::decide_create_session(
        None,
        session(),
        Some(&scene()),
        snap.pool("paid")?.clone(),
        s,
        false,
    );
    let [Record::Session(v), Record::Scene(input), Record::Pool(pool)] = created.writes.as_slice()
    else {
        return Err("create".into());
    };
    snap.sessions.push(v.clone());
    snap.scenes.push(input.clone());
    *snap.pools.first_mut().ok_or("pool")? = pool.clone();
    let launch = reserve(s, &snap, Work::Session(v.session_id.clone()), wid)?;
    let a = reserved(&launch)?;
    let Some(Record::Session(starting)) = launch.writes.last() else {
        return Err("starting".into());
    };
    let reg = register(
        &a,
        workers::Owner::Session(sessions::SessionParts {
            session: starting,
            commands: &[],
            scene: input,
        }),
    );
    let [Record::Worker(active), _, Record::Session(started)] = reg.writes.as_slice() else {
        return Err("register".into());
    };
    let ready = value(sessions::decide_session_ready(
        started.clone(),
        sessions::Call {
            worker_id: wid,
            generation: 1,
        },
        at(5),
    ))?;
    snap.sessions = vec![ready.clone()];
    snap.workers = vec![active.clone()];
    *snap.pools.first_mut().ok_or("pool")? = a.pool.clone();
    Ok((snap, active.clone(), ready))
}

#[test]
fn session_stop_asked_allows_graceful_save_until_hard_limit_or_forced_pause() -> Test {
    use brender_protocol::client::fleet::WorkerActivityState;
    let s = settings()?;
    let wid = tokens::new_worker_id([8; 13]);
    let (mut snap, active, ready) = open_session(&s, &wid)?;
    let asked = value(sessions::decide_stop_session(
        sessions::SessionParts {
            session: &ready,
            commands: &[],
            scene: snap.scenes.first().ok_or("scene")?,
        },
        Some(&active),
        snap.pool("paid")?.clone(),
        &s,
        at(6),
    ))?;
    assert!(asked.stop_asked && asked.open());
    snap.sessions = vec![asked];
    assert_eq!(plan_tick(&s, &snap, at(10))?.actions, []);
    let fleet = pools::fleet_snapshot(&s, &snap, at(10), None)?;
    assert_eq!(
        fleet.workers.first().map(|w| w.state),
        Some(WorkerActivityState::Stopping)
    );
    let mut hard = snap.clone();
    hard.workers.first_mut().ok_or("w")?.last_seen_at =
        Some(at(active.latest_end_at.as_second() - 5));
    assert_eq!(
        plan_tick(&s, &hard, active.latest_end_at)?.actions,
        vec![Action::Stop(wid.clone())]
    );
    assert_eq!(
        plan_tick(&s, &snap, at(100))?.actions,
        vec![Action::MarkLost(wid.clone())]
    );
    snap.controls = value(ledger::decide_set_paused(snap.controls, true, true))?;
    assert_eq!(
        plan_tick(&s, &snap, at(10))?.actions,
        vec![Action::Stop(wid)]
    );
    Ok(())
}

#[test]
fn chunk_commit_replay_succeeds_after_expiry_and_reclaim() -> Test {
    let s = settings()?;
    let (_, worker, batch, chunk) = leased(&s)?;
    let c1 = call(&worker, 1)?;
    let committed = value(chunks::decide_commit_frame(
        &batch,
        chunk,
        c1,
        commit(1)?,
        &s,
    ))?;
    let late = chunks::FrameCall { now: at(200), ..c1 };
    let replay = chunks::decide_commit_frame(&batch, committed.chunk.clone(), late, commit(1)?, &s);
    assert_eq!(replay.writes.len(), 0);
    assert!(matches!(
        replay.outcome,
        Outcome::Done {
            value: chunks::FrameCommitted {
                scale_out: false,
                ..
            },
            repeated: true
        }
    ));
    let mut reclaimed = committed.chunk.clone();
    reclaimed.epoch = 2;
    let replay_reclaimed = chunks::decide_commit_frame(&batch, reclaimed, late, commit(1)?, &s);
    assert_eq!(replay_reclaimed.writes.len(), 0);
    assert!(matches!(
        replay_reclaimed.outcome,
        Outcome::Done { repeated: true, .. }
    ));
    let wrong_obj = chunks::Commit {
        stored: StoredObject {
            key: "frames/other".into(),
            ..object()
        },
        ..commit(1)?
    };
    rejects(
        &chunks::decide_commit_frame(&batch, committed.chunk, late, wrong_obj, &s),
        Refusal::Mismatch,
    );
    Ok(())
}

#[test]
fn chunk_failure_replay_succeeds_after_expiry_and_enforces_retry_ceiling() -> Test {
    let s = settings()?;
    let (_, worker, batch, mut cur) = leased(&s)?;
    let c2 = call(&worker, 2)?;
    let late_fail = chunks::FrameCall { now: at(200), ..c2 };
    for attempt in 1..=3 {
        let res = value(chunks::decide_report_frame_failure(
            &batch,
            cur,
            c2,
            format!("fail-{attempt}"),
            "oom",
            &s,
        ))?;
        assert_eq!(res.may_try_again, attempt < 3);
        cur = res.chunk;
        let dup = chunks::decide_report_frame_failure(
            &batch,
            cur.clone(),
            late_fail,
            format!("fail-{attempt}"),
            "oom",
            &s,
        );
        assert_eq!(dup.writes.len(), 0);
        assert!(matches!(
            dup.outcome,
            Outcome::Done {
                value: chunks::FrameFailed { may_try_again, .. },
                repeated: true
            } if may_try_again == (attempt < 3)
        ));
    }
    rejects(
        &chunks::decide_report_frame_failure(&batch, cur, c2, "fail-4".into(), "oom", &s),
        Refusal::FrameClosed,
    );
    Ok(())
}

fn select_err(s: &Settings, snap: &Snapshot, order: &[String], now: UtcTime) -> Test<Refusal> {
    Ok(
        brender_core::scheduler::select_pool(s, snap, order, WorkerKind::Render, 300, now)
            .err()
            .ok_or("expected refusal")?
            .reason,
    )
}

#[test]
fn pool_routing_preserves_errors_explicit_order_and_single_slot_preference() -> Test {
    let mut s = settings()?;
    s.pools.first_mut().ok_or("paid")?.priority = 20;
    s.pools.last_mut().ok_or("free")?.priority = 10;
    let mut snap = snapshot(&s)?;
    queue(&s, &mut snap, "free")?;
    assert_eq!(
        brender_core::scheduler::select_pool(&s, &snap, &[], WorkerKind::Render, 300, at(2))?
            .pool_id,
        "paid"
    );
    snap.controls = Controls::default();
    assert_eq!(
        brender_core::scheduler::select_pool(&s, &snap, &[], WorkerKind::Render, 300, at(2))?
            .pool_id,
        "free"
    );
    snap.controls = Controls {
        daily_limit_nano_usd: s.daily_limit_usd.0,
        monthly_limit_nano_usd: s.monthly_limit_usd.0,
        ..Controls::default()
    };
    s.pools.first_mut().ok_or("paid")?.allow_auto = false;
    let paid_only = ["paid".into()];
    assert_eq!(
        brender_core::scheduler::select_pool(
            &s,
            &snap,
            &paid_only,
            WorkerKind::Render,
            300,
            at(2)
        )?
        .pool_id,
        "paid"
    );
    snap.unreadable.insert("paid".into());
    assert_eq!(
        pools::pool_status(&s, &snap, s.pool("paid").ok_or("paid")?, at(2)),
        Err(Refusal::ProviderProblem)
    );
    assert_eq!(
        select_err(&s, &snap, &paid_only, at(2))?,
        Refusal::ProviderProblem
    );
    snap.unreadable.clear();
    snap.pools.first_mut().ok_or("paid")?.default_slot = None;
    assert_eq!(select_err(&s, &snap, &paid_only, at(2))?, Refusal::NoImage);
    snap.pools.first_mut().ok_or("paid")?.enabled = Some(false);
    assert_eq!(
        select_err(&s, &snap, &paid_only, at(2))?,
        Refusal::PoolDisabled
    );
    Ok(())
}

#[test]
fn metal_missing_host_is_incomplete_and_changed_digest_resolves_waiting_session() -> Test {
    let mut s = settings()?;
    let p = s.pools.last_mut().ok_or("pool")?;
    p.backend = brender_core::settings::Backend::Metal;
    p.gpu = "metal".into();
    let mut snap = snapshot(&s)?;
    let mut metal_session = session();
    metal_session.pool_id = "free".into();
    let created = sessions::decide_create_session(
        None,
        metal_session,
        Some(&scene()),
        snap.pool("free")?.clone(),
        &s,
        false,
    );
    let [Record::Session(v), Record::Scene(input), Record::Pool(pool)] = created.writes.as_slice()
    else {
        return Err("create".into());
    };
    snap.sessions.push(v.clone());
    snap.scenes.push(input.clone());
    *snap.pools.last_mut().ok_or("free")? = pool.clone();
    let mut missing_host = snap.clone();
    missing_host.hosts.clear();
    assert_eq!(
        pools::pool_status(&s, &missing_host, s.pool("free").ok_or("free")?, at(2)),
        Err(Refusal::IncompleteSnapshot)
    );
    assert_eq!(
        plan_tick(&s, &missing_host, at(2)),
        Err(Refusal::IncompleteSnapshot)
    );
    missing_host.unreadable.insert("free".into());
    assert!(
        !plan_tick(&s, &missing_host, at(2))?
            .actions
            .iter()
            .any(|a| matches!(a, Action::RefuseSession { .. }))
    );
    let h = snap.hosts.first_mut().ok_or("host")?;
    h.session_id = Some("live".into());
    h.seen_at = Some(at(1));
    h.worker_protocol = Some(4);
    h.blender_version = Some("5.4.0".into());
    let plan = plan_tick(&s, &snap, at(2))?;
    assert!(!plan.actions.iter().any(|a| matches!(a, Action::Launch(_))));
    assert!(plan.actions.iter().any(|a| matches!(
        a,
        Action::RefuseSession { session_id, possible_minutes: 0, .. }
            if session_id == &v.session_id
    )));
    assert_eq!(
        select_err(&s, &snap, &["free".into()], at(500))?,
        Refusal::HostOffline
    );
    Ok(())
}

#[test]
fn metal_session_scheduling_accepts_supported_patches_and_refuses_out_of_range() -> Test {
    let mut s = settings()?;
    let p = s.pools.last_mut().ok_or("pool")?;
    p.backend = brender_core::settings::Backend::Metal;
    p.gpu = "metal".into();
    let mut snap = snapshot(&s)?;
    let mut metal_session = session();
    metal_session.pool_id = "free".into();
    let created = sessions::decide_create_session(
        None,
        metal_session,
        Some(&scene()),
        snap.pool("free")?.clone(),
        &s,
        false,
    );
    let [Record::Session(v), Record::Scene(input), Record::Pool(pool)] = created.writes.as_slice()
    else {
        return Err("create".into());
    };
    snap.sessions.push(v.clone());
    snap.scenes.push(input.clone());
    *snap.pools.last_mut().ok_or("free")? = pool.clone();

    let h = snap.hosts.first_mut().ok_or("host")?;
    h.session_id = Some("live".into());
    h.seen_at = Some(at(1));
    h.worker_protocol = Some(4);

    for supported in ["5.3.2", "5.3.10"] {
        snap.hosts.first_mut().ok_or("host")?.blender_version = Some(supported.into());
        let plan = plan_tick(&s, &snap, at(2))?;
        assert!(plan.actions.iter().any(|a| matches!(a, Action::Launch(_))));
        assert!(
            !plan
                .actions
                .iter()
                .any(|a| matches!(a, Action::RefuseSession { .. }))
        );
    }
    for unsupported in ["5.3.0", "5.4.0"] {
        snap.hosts.first_mut().ok_or("host")?.blender_version = Some(unsupported.into());
        let plan = plan_tick(&s, &snap, at(2))?;
        assert!(!plan.actions.iter().any(|a| matches!(a, Action::Launch(_))));
        assert!(plan.actions.iter().any(|a| matches!(
            a,
            Action::RefuseSession { session_id, possible_minutes: 0, .. }
                if session_id == &v.session_id
        )));
    }
    Ok(())
}

#[test]
fn fleet_redacts_hex_secret_labels_on_jobs_and_sessions() -> Test {
    use brender_protocol::client::fleet::ActiveWork;
    let s = settings()?;
    let (mut snap, worker, _, _) = leased(&s)?;
    let job_secret = "a1b2c3d4".repeat(8);
    let session_secret = "DEADBEEF".repeat(8);
    snap.jobs.first_mut().ok_or("job")?.label = Some(job_secret.clone());
    let mut ses = session();
    ses.label = Some(format!("scene {session_secret}"));
    ses.state = SessionState::Ready;
    let swid = tokens::new_worker_id([9; 13]);
    ses.worker_id = Some(swid.clone());
    let mut sw = worker;
    sw.worker_id = swid;
    sw.work = Work::Session(ses.session_id.clone());
    sw.chunk_index = None;
    snap.sessions.push(ses);
    snap.workers.push(sw);
    let f = pools::fleet_snapshot(&s, &snap, at(7), None)?;
    let json = serde_json::to_string(&f)?;
    assert!(!json.contains(&job_secret));
    assert!(!json.contains(&session_secret));
    for row in &f.workers {
        match &row.work {
            Some(ActiveWork::Job { label, .. } | ActiveWork::Session { label, .. }) => {
                assert_eq!(*label, None);
            }
            None => return Err("missing work".into()),
        }
    }
    Ok(())
}

#[test]
fn fleet_rejects_inconsistent_chunk_lease_and_projects_idle_when_unassigned() -> Test {
    use brender_protocol::client::fleet::{ActiveWork, WorkerActivityState};
    let s = settings()?;
    let (snap, _, _, _) = leased(&s)?;
    let mut foreign = snap.clone();
    foreign
        .chunks
        .first_mut()
        .ok_or("chunk")?
        .lease
        .as_mut()
        .ok_or("lease")?
        .worker_id = tokens::new_worker_id([6; 13]);
    assert_eq!(
        pools::fleet_snapshot(&s, &foreign, at(7), None),
        Err(Refusal::Mismatch)
    );
    let mut missing = snap.clone();
    missing.chunks.clear();
    assert_eq!(
        pools::fleet_snapshot(&s, &missing, at(7), None),
        Err(Refusal::IncompleteSnapshot)
    );
    let mut unlisted = snap.clone();
    unlisted
        .jobs
        .first_mut()
        .ok_or("job")?
        .leased_chunks
        .clear();
    assert_eq!(
        pools::fleet_snapshot(&s, &unlisted, at(7), None),
        Err(Refusal::IncompleteSnapshot)
    );
    let mut idle = snap;
    idle.workers.first_mut().ok_or("worker")?.chunk_index = None;
    idle.jobs.first_mut().ok_or("job")?.leased_chunks.clear();
    idle.chunks.first_mut().ok_or("chunk")?.lease = None;
    let f_idle = pools::fleet_snapshot(&s, &idle, at(7), None)?;
    let row = f_idle.workers.first().ok_or("row")?;
    assert_eq!(row.state, WorkerActivityState::Idle);
    assert!(matches!(
        &row.work,
        Some(ActiveWork::Job {
            current_frame: None,
            ..
        })
    ));
    Ok(())
}
