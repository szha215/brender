use super::*;
use host::{Auth, LaunchOrder, Poll};
#[test]
fn credential_and_image_vectors_are_domain_separated() -> Test {
    assert_eq!(
        tokens::job_id_for(PROJECT, "render-01"),
        "job-yswklxv3yjd2u2iaduja"
    );
    assert_eq!(
        tokens::session_id_for(PROJECT, "render-01"),
        "ses-yswklxv3yjd2u2iaduja"
    );
    let hash = tokens::hash_secret("example");
    assert_eq!(
        hash,
        "50d858e0985ecc7f60418aaf0cc5ab587f42c2570a884095a9e8ccacd0f6545c"
    );
    assert_eq!(
        tokens::view_hash(&hash),
        "840eb8244f5d266f4af0e4e1ca874a3c710adee3cb64c7ca936308de5e379894"
    );
    assert_eq!(
        tokens::host_hash("studio", &hash),
        "e5437b5491ff92a8812f60ed28916c1cb6ffaa0a58c244606d6742d89c4681e9"
    );
    assert_eq!(
        image().digest,
        "sha256:b417836c722732d675a2df731ccd8624858e29c77bd3bd969272e46d8013f235"
    );
    let id = tokens::new_worker_id([4; 13]);
    let secret = tokens::new_secret([9; 32]);
    let token = tokens::token_text(tokens::TokenKind::Start, &id, &secret);
    let claim = tokens::read_token(tokens::TokenKind::Start, token.expose()).ok_or("claim")?;
    assert_eq!(claim.id, id);
    assert!(tokens::same_hash(
        claim.secret_hash.expose(),
        &tokens::hash_secret(secret.expose())
    ));
    assert!(!format!("{token:?} {claim:?}").contains(secret.expose()));
    assert_eq!(
        tokens::read_token(tokens::TokenKind::Worker, token.expose()),
        None
    );
    assert_eq!(
        tokens::read_token(tokens::TokenKind::Start, &format!("{}\n", token.expose())),
        None
    );
    Ok(())
}
fn auth(id: &str) -> Auth<'_> {
    Auth {
        key_id: "key",
        key_hash: "hash",
        session_id: id,
        api_key: None,
    }
}
fn poll(previous: Option<&str>) -> Poll<'_> {
    Poll {
        paused: false,
        blender_version: "5.3.1",
        worker_protocol: 4,
        running_execution_id: None,
        previous_session_id: previous,
    }
}
fn updated<T>(d: Decision<T>) -> Test<HostState> {
    d.writes
        .into_iter()
        .find_map(|r| {
            if let Record::HostState(h) = r {
                Some(h)
            } else {
                None
            }
        })
        .ok_or_else(|| "host write missing".into())
}
fn order() -> LaunchOrder {
    LaunchOrder {
        worker_id: tokens::new_worker_id([1; 13]),
        pool_id: "studio".into(),
        image_slot: 1,
        image_digest: image().digest,
        timeout_seconds: 3600,
        api_url: "https://example.org".into(),
        start_token: SecretString::new("start-credential".into()),
    }
}
fn pending(s: &Settings) -> Test<HostState> {
    let mut h = HostState {
        pool_id: "studio".into(),
        ..HostState::default()
    };
    h.key_hashes
        .insert("key".into(), StoredHash::new("hash".into()));
    let h = updated(host::decide_host_poll(
        &h,
        auth("one"),
        poll(None),
        s,
        at(0),
    ))?;
    updated(host::decide_host_launch_order(
        h,
        order(),
        "exec".into(),
        None,
        s,
        at(1),
    ))
}
#[test]
fn cancel_before_take_archives_and_cancel_after_take_scrubs_the_token() -> Test {
    let s = settings()?;
    let h = pending(&s)?;
    let cancelled = updated(host::decide_host_cancel(h.clone(), "exec", at(2)))?;
    rejects(
        &host::decide_host_take(cancelled, auth("one"), "exec", None, &s, at(3)),
        Refusal::WrongState,
    );
    let running = updated(host::decide_host_take(
        h,
        auth("one"),
        "exec",
        None,
        &s,
        at(2),
    ))?;
    let retry = host::decide_host_take(running.clone(), auth("one"), "exec", None, &s, at(3));
    assert!(matches!(
        retry.outcome,
        Outcome::Done {
            value: Some(_),
            repeated: true
        }
    ));
    assert_eq!(retry.writes.len(), 0);
    let cancelled = updated(host::decide_host_cancel(running, "exec", at(4)))?;
    assert!(
        cancelled
            .order
            .as_ref()
            .is_some_and(|o| o.start_token.is_none() && o.cancel_requested)
    );
    rejects(
        &host::decide_host_take(cancelled.clone(), auth("one"), "exec", None, &s, at(5)),
        Refusal::WrongState,
    );
    let r = value(host::decide_host_poll(
        &cancelled,
        auth("one"),
        poll(None),
        &s,
        at(6),
    ))?;
    assert_eq!(r.cancel_execution_id.as_deref(), Some("exec"));
    Ok(())
}
#[test]
fn pickup_expiry_marks_offline_until_a_clean_poll_and_disconnect_fences_session() -> Test {
    let s = settings()?;
    let h = pending(&s)?;
    let late = updated(host::decide_host_take(
        h,
        auth("one"),
        "exec",
        None,
        &s,
        at(26),
    ))?;
    assert!(late.missed_pickup && late.order.is_none());
    assert_eq!(late.recent.first().map(|v| v.ended_at), Some(at(26)));
    assert!(!host::is_host_fresh(&late, at(27), &s));
    let stale = Poll {
        running_execution_id: Some("old"),
        ..poll(None)
    };
    let r = value(host::decide_host_poll(
        &late,
        auth("one"),
        stale,
        &s,
        at(28),
    ))?;
    assert_eq!(r.cancel_execution_id.as_deref(), Some("old"));
    let h = updated(host::decide_host_poll(
        &late,
        auth("one"),
        poll(None),
        &s,
        at(29),
    ))?;
    assert!(host::is_host_fresh(&h, at(179), &s));
    assert!(!host::is_host_fresh(&h, at(180), &s));
    rejects(
        &host::decide_host_poll(&h, auth("two"), poll(None), &s, at(30)),
        Refusal::HostConflict,
    );
    let h = value(host::decide_host_disconnect(h, auth("one"), at(30)))?;
    rejects(
        &host::decide_host_poll(&h, auth("one"), poll(None), &s, at(31)),
        Refusal::HostConflict,
    );
    Ok(())
}
#[test]
fn takeover_blocks_old_helper_and_late_end_report_is_idempotent() -> Test {
    let s = settings()?;
    let h = pending(&s)?;
    let running = updated(host::decide_host_take(
        h,
        auth("one"),
        "exec",
        None,
        &s,
        at(2),
    ))?;
    let h = updated(host::decide_host_poll(
        &running,
        auth("two"),
        poll(Some("one")),
        &s,
        at(3),
    ))?;
    assert!(h.order.as_ref().is_some_and(|o| o.start_token.is_none()));
    let finish =
        |h, id| host::decide_host_ended(h, auth(id), "exec", Some(at(6)), at(5), None, at(7));
    rejects(&finish(h.clone(), "one"), Refusal::HostConflict);
    let ended = updated(finish(h, "two"))?;
    let retry = finish(ended, "two");
    assert_eq!(retry.writes.len(), 0);
    assert_eq!(value(retry)?.ended_at, at(6));
    let timeout = updated(host::decide_host_list_active(&running, None, &s, at(3662)))?;
    assert_eq!(timeout.recent.first().map(|v| v.ended_at), Some(at(3662)));
    Ok(())
}
#[test]
fn host_key_revocation_removes_cached_access_and_rejects_a_revoked_record() -> Test {
    let key = ApiKey::new(
        tokens::new_key_id([1; 8]),
        KeyRole::Host("studio".into()),
        tokens::hash_secret("example"),
        at(0),
    );
    let h = updated(setup::decide_create_key(None, key.clone(), None))?;
    let a = Auth {
        key_id: &key.key_id,
        key_hash: key.secret_hash.expose(),
        session_id: "first",
        api_key: Some(&key),
    };
    assert!(host::authenticate_host(&h, a));
    let d = setup::decide_revoke_key(key.clone(), Some(&h), at(2));
    let revoked = value(d.clone())?;
    assert!(!host::authenticate_host(
        &h,
        Auth {
            api_key: Some(&revoked),
            ..a
        }
    ));
    assert!(!host::authenticate_host(
        &updated(d)?,
        Auth { api_key: None, ..a }
    ));
    Ok(())
}
fn assert_redacted<T: std::fmt::Debug + std::fmt::Display>(value: &T) {
    assert_eq!(format!("{value:?}"), "[redacted]");
    assert_eq!(format!("{value}"), "[redacted]");
}
#[test]
fn stored_credentials_survive_json_persistence_while_remaining_redacted() -> Test {
    let s = settings()?;
    let mut snap = snapshot(&s)?;
    queue(&s, &mut snap, "paid")?;
    let job = snap.jobs.first().ok_or("job")?;
    let launch = reserve(
        &s,
        &snap,
        Work::Job(job.job_id.clone()),
        &tokens::new_worker_id([7; 13]),
    )?;
    let a = reserved(&launch)?;
    let worker = value(register(&a, workers::Owner::Job(job, None)))?;
    let api_key = ApiKey::new(
        tokens::new_key_id([2; 8]),
        KeyRole::Host("studio".into()),
        tokens::hash_secret("api-secret"),
        at(0),
    );
    let host_state = pending(&s)?;
    let host_order = host_state.order.clone().ok_or("order")?;
    let w_back: Worker = serde_json::from_str(&serde_json::to_string(&worker)?)?;
    let k_back: ApiKey = serde_json::from_str(&serde_json::to_string(&api_key)?)?;
    let h_back: HostState = serde_json::from_str(&serde_json::to_string(&host_state)?)?;
    let o_back: HostOrder = serde_json::from_str(&serde_json::to_string(&host_order)?)?;
    assert_eq!(
        (&w_back, &k_back, &h_back, &o_back),
        (&worker, &api_key, &host_state, &host_order)
    );
    let start_h = &w_back.start_token_hash;
    let worker_h = w_back.worker_token_hash.as_ref().ok_or("worker hash")?;
    let key_h = &k_back.secret_hash;
    let host_h = h_back.key_hashes.get("key").ok_or("host hash")?;
    let start_tok = o_back.start_token.as_ref().ok_or("start token")?;
    assert_eq!(start_h.expose(), tokens::hash_secret("start"));
    assert_eq!(worker_h.expose(), tokens::hash_secret("worker"));
    assert_eq!(key_h.expose(), api_key.secret_hash.expose());
    assert_eq!(host_h.expose(), "hash");
    assert_eq!(start_tok.expose(), "start-credential");
    assert_redacted(start_h);
    assert_redacted(worker_h);
    assert_redacted(key_h);
    assert_redacted(host_h);
    assert_redacted(start_tok);
    let debug = format!("{w_back:?} {k_back:?} {h_back:?} {o_back:?}");
    for secret in [
        start_h.expose(),
        worker_h.expose(),
        key_h.expose(),
        "start-credential",
    ] {
        assert!(!debug.contains(secret));
    }
    let err = serde_json::from_str::<StoredHash>("\"[redacted]\"")
        .err()
        .ok_or("redacted hash accepted")?;
    assert!(err.to_string().contains("invalid stored credential"));
    Ok(())
}

fn metal_settings() -> Test<(Settings, brender_core::settings::PoolSettings)> {
    let mut s = settings()?;
    let metal = s.pools.last_mut().ok_or("pool")?;
    metal.backend = brender_core::settings::Backend::Metal;
    metal.gpu = "metal".into();
    let pool = metal.clone();
    Ok((s, pool))
}

fn metal_order() -> LaunchOrder {
    let mut req = order();
    req.pool_id = "free".into();
    req
}

fn metal_host_snapshot(s: &Settings, version: &'static str) -> Test<(Snapshot, Poll<'static>)> {
    let mut snap = snapshot(s)?;
    let h = snap.hosts.first_mut().ok_or("host")?;
    h.key_hashes
        .insert("key".into(), StoredHash::new("hash".into()));
    let host_poll = Poll {
        blender_version: version,
        ..poll(None)
    };
    *h = updated(host::decide_host_poll(h, auth("one"), host_poll, s, at(1)))?;
    Ok((snap, host_poll))
}

#[test]
fn metal_pool_accepts_supported_patch_range_against_canonical_image() -> Test {
    let expected = host::metal_image_digest("5.3.1", 4);
    assert_eq!(
        expected,
        "sha256:b417836c722732d675a2df731ccd8624858e29c77bd3bd969272e46d8013f235"
    );
    for supported in ["5.3.2", "5.3.10"] {
        assert_eq!(host::metal_image_digest(supported, 4), expected);
    }
    for unsupported in ["5.3.0", "5.4.0", "4.0.0", "5.03.1"] {
        assert_ne!(host::metal_image_digest(unsupported, 4), expected);
    }
    assert_ne!(host::metal_image_digest("5.3.2", 5), expected);

    let (s, metal_pool) = metal_settings()?;
    for supported in ["5.3.2", "5.3.10"] {
        let (mut snap, host_poll) = metal_host_snapshot(&s, supported)?;
        assert_eq!(
            pools::pool_status(&s, &snap, &metal_pool, at(2))?,
            PoolStatus::Ready
        );
        queue(&s, &mut snap, "free")?;
        let work = Work::Job(spec("free")?.job_id);
        let launch = reserve(&s, &snap, work, "worker")?;
        assert_eq!(reserved(&launch)?.entry.reserved, Cost::default());
        let queued = updated(host::decide_host_launch_order(
            snap.hosts.first().ok_or("host")?.clone(),
            metal_order(),
            "exec".into(),
            None,
            &s,
            at(2),
        ))?;
        let poll_res = value(host::decide_host_poll(
            &queued,
            auth("one"),
            host_poll,
            &s,
            at(3),
        ))?;
        assert_eq!(poll_res.pending_execution_id.as_deref(), Some("exec"));
        let taken = value(host::decide_host_take(
            queued,
            auth("one"),
            "exec",
            Some((supported, 4)),
            &s,
            at(4),
        ))?;
        assert!(taken.is_some());
    }
    Ok(())
}

#[test]
fn metal_pool_rejects_out_of_range_blender_versions_with_no_image() -> Test {
    let (s, metal_pool) = metal_settings()?;
    for unsupported in ["5.3.0", "5.4.0"] {
        let (mut snap, bad_poll) = metal_host_snapshot(&s, unsupported)?;
        assert_eq!(
            pools::pool_status(&s, &snap, &metal_pool, at(2))?,
            PoolStatus::NoImage
        );
        queue(&s, &mut snap, "free")?;
        let work = Work::Job(spec("free")?.job_id);
        rejects(&reserve(&s, &snap, work, "worker")?, Refusal::NoImage);
        let host_record = snap.hosts.first().ok_or("host")?;
        rejects(
            &host::decide_host_launch_order(
                host_record.clone(),
                metal_order(),
                "exec".into(),
                None,
                &s,
                at(2),
            ),
            Refusal::NoImage,
        );
        let ready_host = updated(host::decide_host_poll(
            host_record,
            auth("one"),
            poll(None),
            &s,
            at(2),
        ))?;
        let queued = updated(host::decide_host_launch_order(
            ready_host,
            metal_order(),
            "exec".into(),
            None,
            &s,
            at(3),
        ))?;
        let poll_res = value(host::decide_host_poll(
            &queued,
            auth("one"),
            bad_poll,
            &s,
            at(4),
        ))?;
        assert_eq!(poll_res.pending_execution_id, None);
        rejects(
            &host::decide_host_take(
                queued,
                auth("one"),
                "exec",
                Some((unsupported, 4)),
                &s,
                at(5),
            ),
            Refusal::NoImage,
        );
    }
    Ok(())
}
