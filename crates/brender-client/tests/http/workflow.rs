use super::{HASH, JOB, SESSION, Server, TIME, Test, job};
use brender_client::{
    ANSWER_TIMEOUT, CallPolicy, ClientError, Overwrite, PictureDelivery, Retry, SettleMode,
    StopOutcome, StopWarning, WaitOutcome,
};
use brender_protocol::client::{CommandAnswer, SessionState};
use serde_json::{Value, json};
use std::time::Duration;

const LONG: Duration = Duration::from_secs(30);
const SHORT: Duration = Duration::from_millis(350);

fn session(state: &str, cursor: &str) -> Value {
    let mut value = job(state);
    if let Some(v) = value.as_object_mut() {
        v.extend([
            ("session_id".into(), json!(SESSION)),
            ("minutes".into(), json!(5)),
            ("generation".into(), json!(1)),
            ("cursor".into(), json!(cursor)),
            (
                "last_save".into(),
                json!({"scene_sha256":HASH,"last_sequence":2,"saved_at":TIME}),
            ),
        ]);
    }
    value
}

fn command(sequence: i64, kind: &str, state: &str) -> Value {
    json!({"command_id":format!("cmd-{sequence}"),"kind":kind,"generation":1,"sequence":sequence,
           "state":state,"submitted_at":TIME,"started_at":TIME,"cursor":"next+1"})
}

#[tokio::test]
async fn bell_poll_encodes_cursor_and_notifies_only_on_changes() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let id = SESSION.parse()?;
    let serve = async {
        for (query, state, cursor) in [
            ("wait_seconds=25", "waiting", "a+b"),
            ("cursor=a%2Bb&wait_seconds=25", "waiting", "a+b"),
            ("cursor=a%2Bb&wait_seconds=25", "busy", "c"),
        ] {
            server
                .accept(&format!("GET /v1/sessions/{SESSION}?{query}"))
                .await?
                .answer(200, session(state, cursor))
                .await?;
        }
        Test::Ok(())
    };
    let mut changes = Vec::new();
    let watch = api.wait_for_session(&id, SettleMode::UntilOpen, LONG, |s| changes.push(s.state));
    let (answer, wire) = tokio::join!(watch, serve);
    wire?;
    assert!(matches!(answer?, WaitOutcome::Finished(s) if s.cursor == "c"));
    assert_eq!(changes, [SessionState::Waiting, SessionState::Busy]);
    Ok(())
}

#[tokio::test]
async fn expiring_windows_preserve_latest_session_and_command() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let id = SESSION.parse()?;
    let route = format!("GET /v1/sessions/{SESSION}");
    let serve = async {
        server
            .accept(&format!("{route}?wait_seconds=1"))
            .await?
            .answer(200, session("ready", "a"))
            .await?;
        server
            .accept(&format!("{route}?cursor=a&wait_seconds=1"))
            .await
    };
    let (answer, held) = tokio::join!(
        api.wait_for_session(&id, SettleMode::UntilEnded, SHORT, |_| {}),
        serve
    );
    drop(held?);
    assert!(
        matches!(answer?, WaitOutcome::StillRunning(s) if s.state == SessionState::Ready && s.cursor == "a")
    );
    let op = brender_protocol::types::OperationId::try_from("cmd-1")?;
    let serve = async {
        let cmd = format!("{route}/commands/cmd-1?wait_seconds=1");
        server
            .accept(&format!("{cmd}&pictures=inline"))
            .await?
            .answer(200, command(1, "run", "running"))
            .await?;
        server
            .accept(&format!("{cmd}&cursor=next%2B1&pictures=inline"))
            .await
    };
    let (answer, held) = tokio::join!(
        api.wait_for_command_until(&id, &op, SHORT, PictureDelivery::Inline),
        serve
    );
    drop(held?);
    assert!(matches!(answer?, WaitOutcome::StillRunning(c) if c.cursor == "next+1"));
    Ok(())
}

#[tokio::test]
async fn submitted_command_pins_generation_kind_and_sequence_across_polls() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let id = SESSION.parse()?;
    let seed: CommandAnswer = serde_json::from_value(command(1, "save", "pending"))?;
    for (field, value) in [
        ("kind", json!("run")),
        ("generation", json!(2)),
        ("sequence", json!(2)),
        ("generation", json!(1)),
    ] {
        let mut result = command(1, "save", "done");
        *result.get_mut(field).ok_or("missing field")? = value.clone();
        let serve = async {
            server.accept(&format!("GET /v1/sessions/{SESSION}/commands/cmd-1?wait_seconds=25&cursor=next%2B1&pictures=inline")).await?.answer(200,result).await
        };
        let (answer, wire) = tokio::join!(
            api.wait_for_command_until(&id, &seed, LONG, PictureDelivery::Inline),
            serve
        );
        wire?;
        if value == json!(1) {
            assert!(matches!(answer?, WaitOutcome::Finished(c) if c.command_id == seed.command_id));
        } else {
            assert!(matches!(answer, Err(ClientError::Json)));
        }
    }
    Ok(())
}

fn stopped_commands(state: &str) -> Test<Vec<Value>> {
    let mut cancelled = command(3, "run", "cancelled");
    *cancelled.get_mut("started_at").ok_or("missing start")? = Value::Null;
    let mut commands = vec![cancelled];
    if state == "lost" {
        commands.extend([command(4, "run", "done"), command(5, "save", "interrupted")]);
    }
    Ok(commands)
}

#[tokio::test]
async fn stop_uses_final_save_boundary_and_reports_runs_and_incomplete_saves() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let id = SESSION.parse()?;
    let route = format!("/v1/sessions/{SESSION}");
    for state in ["ended", "lost"] {
        let serve = async {
            server
                .accept(&format!("POST {route}/stop"))
                .await?
                .answer(200, session("busy", "b"))
                .await?;
            let mut final_session = session(state, "done");
            if state == "lost" {
                final_session
                    .as_object_mut()
                    .ok_or("session")?
                    .insert("message".into(), json!("packing error https://secret"));
            }
            server
                .accept(&format!("GET {route}?cursor=b&wait_seconds=25"))
                .await?
                .answer(200, final_session)
                .await?;
            let commands = stopped_commands(state)?;
            server
                .accept(&format!("GET {route}/commands?after_sequence=2&limit=20"))
                .await?
                .answer(200, json!({"commands":commands}))
                .await
        };
        let (answer, wire) = tokio::join!(api.stop_and_reconcile(&id, LONG), serve);
        wire?;
        let StopOutcome::Ended {
            session,
            commands_since_save,
            lost_changes,
            warnings,
        } = answer?
        else {
            return Err("expected reconciled stop".into());
        };
        assert_eq!(session.state.to_string(), state);
        if state == "ended" {
            assert_eq!(commands_since_save.len(), 1);
            assert_eq!(lost_changes.len(), 0);
            assert_eq!(warnings.len(), 0);
        } else {
            assert!(lost_changes.iter().map(|c| i64::from(c.sequence)).eq([4]));
            assert_eq!(
                warnings,
                [
                    StopWarning::FinalSaveMessage("packing error [redacted]".into()),
                    StopWarning::Trusted("Session lost. Verify the last confirmed save.".into()),
                    StopWarning::Trusted("Save cmd-5 has status interrupted.".into()),
                    StopWarning::Trusted("Commands ran after the last confirmed save.".into()),
                ]
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn download_scene_checks_both_digests_before_atomic_replacement() -> Test {
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let server = Server::start().await?;
    let api = server.api()?;
    let file = tempfile::NamedTempFile::new()?;
    let path = file.path();
    tokio::fs::write(path, b"old").await?;
    for (hash, policy) in [
        (ABC, Overwrite::Refuse),
        (HASH, Overwrite::Replace),
        (ABC, Overwrite::Replace),
    ] {
        let serve = async {
            server.accept(&format!("GET /v1/scenes/{hash}")).await?.answer(200,json!({"sha256":hash,"state":"ready",
                "download":{"url":format!("{}/scene",server.url),"size":3,"md5":"900150983cd24fb0d6963f7d28e17f72"}})).await?;
            if policy == Overwrite::Replace {
                server
                    .accept("GET /scene")
                    .await?
                    .bytes(200, "", b"abc")
                    .await?;
            }
            Test::Ok(())
        };
        let digest = hash.parse()?;
        let (answer, wire) = tokio::join!(api.download_scene(&digest, path, policy), serve);
        wire?;
        if policy == Overwrite::Refuse {
            assert!(matches!(answer, Err(ClientError::DestinationExists)));
        } else if hash == HASH {
            assert!(matches!(answer, Err(ClientError::IntegrityMismatch)));
        } else {
            assert_eq!(answer?.sha256, digest);
            assert_eq!(tokio::fs::read(path).await?, b"abc");
            continue;
        }
        assert_eq!(tokio::fs::read(path).await?, b"old");
    }
    Ok(())
}

#[tokio::test]
async fn scoped_policy_distinguishes_uncertain_mutations_from_failed_reads() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let scoped = api.with_policy(CallPolicy {
        deadline: Some(SHORT),
        idle_timeout: LONG,
        retry: Retry::Never,
    });
    let id = SESSION.parse()?;
    let serve = async {
        server
            .accept(&format!("POST /v1/sessions/{SESSION}/stop"))
            .await?
            .bytes(200, "", b"bad")
            .await?;
        server
            .accept("GET /v1/pools")
            .await?
            .bytes(200, "", b"bad")
            .await?;
        server
            .accept("GET /v1/pools")
            .await?
            .bytes(503, "", b"")
            .await?;
        server
            .accept(&format!("POST /v1/sessions/{SESSION}/stop"))
            .await
    };
    let calls = async {
        let uncertain = scoped
            .stop_session(&id)
            .await
            .err()
            .ok_or("expected bad reply")?;
        assert!(uncertain.is_outcome_unknown());
        let read = scoped
            .list_pools()
            .await
            .err()
            .ok_or("expected bad reply")?;
        assert!(!read.is_outcome_unknown());
        assert!(matches!(
            scoped.list_pools().await,
            Err(ClientError::Unavailable)
        ));
        assert!(matches!(
            scoped.stop_session(&id).await,
            Err(ClientError::OutcomeUnknown)
        ));
        Test::Ok(())
    };
    let (result, held) = tokio::join!(calls, serve);
    drop(held?);
    result
}

#[tokio::test]
async fn unbounded_policy_never_retries_a_failed_rpc() -> Test {
    let server = Server::start().await?;
    let api = server.api()?.with_policy(CallPolicy {
        deadline: None,
        ..CallPolicy::default()
    });
    let serve = async {
        server
            .accept("GET /v1/pools")
            .await?
            .bytes(503, "", b"")
            .await
    };
    let (answer, wire) = tokio::join!(tokio::time::timeout(SHORT, api.list_pools()), serve);
    wire?;
    assert!(matches!(answer?, Err(ClientError::Unavailable)));
    Ok(())
}

#[tokio::test]
async fn failed_bell_poll_cannot_report_stale_data_as_still_running() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let id = SESSION.parse()?;
    let route = format!("GET /v1/sessions/{SESSION}");
    let serve = async {
        server
            .accept(&format!("{route}?wait_seconds=1"))
            .await?
            .answer(200, session("starting", "old"))
            .await?;
        server
            .accept(&format!("{route}?cursor=old&wait_seconds=1"))
            .await?
            .bytes(503, "", b"")
            .await
    };
    let (answer, wire) = tokio::join!(
        api.wait_for_session(&id, SettleMode::UntilOpen, SHORT, |_| {}),
        serve
    );
    wire?;
    assert!(matches!(answer, Err(ClientError::Unavailable)));
    Ok(())
}

#[tokio::test]
async fn reused_explicit_save_fetches_packing_output_without_inline_pictures() -> Test {
    let server = Server::start().await?;
    let api = server.api()?.with_deadline(Duration::from_millis(1));
    let id = SESSION.parse()?;
    let route = format!("/v1/sessions/{SESSION}");
    let serve = async {
        let mut ended = session("ended", "saved");
        ended
            .get_mut("last_save")
            .and_then(Value::as_object_mut)
            .ok_or("save")?
            .insert("save_id".into(), json!("0123456789abcdef0123456789abcdef"));
        let stop = server.accept(&format!("POST {route}/stop")).await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        stop.answer(200, ended).await?;
        server
            .accept(&format!("GET {route}/commands?after_sequence=1&limit=20"))
            .await?
            .answer(
                200,
                json!({"commands":[command(2,"save","done"),command(3,"save","failed")]}),
            )
            .await?;
        let mut saved = command(2, "save", "done");
        saved
            .as_object_mut()
            .ok_or("command")?
            .insert("output".into(), json!("missing texture https://secret"));
        server
            .accept(&format!("GET {route}/commands/cmd-2"))
            .await?
            .answer(200, saved)
            .await
    };
    let (answer, wire) = tokio::join!(api.stop_and_reconcile(&id, Duration::ZERO), serve);
    wire?;
    let StopOutcome::Ended {
        commands_since_save,
        lost_changes,
        warnings,
        ..
    } = answer?
    else {
        return Err("stop history missing".into());
    };
    assert!(
        commands_since_save
            .iter()
            .map(|c| i64::from(c.sequence))
            .eq([3])
    );
    assert_eq!(lost_changes.len(), 0);
    assert_eq!(
        warnings,
        [
            StopWarning::PackingOutput("missing texture [redacted]".into()),
            StopWarning::Trusted("Save cmd-3 has status failed.".into())
        ]
    );
    Ok(())
}

#[tokio::test]
async fn history_timeout_preserves_confirmed_ended_session() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let id = SESSION.parse()?;
    let route = format!("/v1/sessions/{SESSION}");
    let serve = async {
        server
            .accept(&format!("POST {route}/stop"))
            .await?
            .answer(200, session("ended", "last"))
            .await?;
        let held = server
            .accept(&format!("GET {route}/commands?after_sequence=2&limit=20"))
            .await?;
        tokio::time::pause();
        tokio::time::advance(ANSWER_TIMEOUT + Duration::from_secs(1)).await;
        Test::Ok(held)
    };
    let (answer, held) = tokio::join!(api.stop_and_reconcile(&id, SHORT), serve);
    drop(held?);
    assert!(
        matches!(answer?, StopOutcome::EndedUnverified { session, error: ClientError::DeadlineExceeded }
        if session.state == SessionState::Ended && session.cursor == "last")
    );
    Ok(())
}

#[tokio::test]
async fn stop_without_wait_budget_retains_nonterminal_answer() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let id = SESSION.parse()?;
    let serve = async {
        server
            .accept_post(&format!("/v1/sessions/{SESSION}/stop"), b"")
            .await?
            .answer(200, session("busy", "stopping"))
            .await
    };
    let (answer, wire) = tokio::join!(api.stop_and_reconcile(&id, Duration::ZERO), serve);
    wire?;
    assert!(
        matches!(answer?, StopOutcome::Stopping { session, error: None } if session.cursor == "stopping")
    );
    Ok(())
}

#[tokio::test]
async fn job_wait_expiry_keeps_last_successful_answer() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let id = JOB.parse()?;
    let serve = async {
        server
            .accept(&format!("GET /v1/jobs/{JOB}?wait_seconds=1"))
            .await?
            .answer(200, job("running"))
            .await?;
        server
            .accept(&format!("GET /v1/jobs/{JOB}?wait_seconds=1&cursor=a%2Bb"))
            .await
    };
    let (answer, held) = tokio::join!(api.wait_for_job(&id, SHORT), serve);
    drop(held?);
    assert!(
        matches!(answer?, WaitOutcome::StillRunning(job) if job.job_id == id && job.cursor == "a+b")
    );
    Ok(())
}

#[tokio::test]
async fn command_poll_omits_pictures_and_preserves_transport_failures() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let id = SESSION.parse()?;
    let seed: CommandAnswer = serde_json::from_value(command(1, "run", "pending"))?;
    let route = format!("GET /v1/sessions/{SESSION}/commands/cmd-1?wait_seconds=1&cursor=next%2B1");
    let serve = server.accept(&route);
    let (answer, wire) = tokio::join!(
        api.wait_for_command_until(&id, &seed, SHORT, PictureDelivery::Omit),
        async {
            drop(serve.await?);
            Test::Ok(())
        }
    );
    wire?;
    assert!(matches!(answer, Err(ClientError::Http)));
    Ok(())
}

#[tokio::test]
async fn scene_download_creates_missing_ancestors_and_removes_failed_partials() -> Test {
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tokio::task::spawn_blocking(tempfile::tempdir).await??;
    let parent = folder.path().join("missing/nested");
    let path = parent.join("saved.blend");
    for bytes in [b"bad", b"abc"] {
        let serve = async {
            server.accept(&format!("GET /v1/scenes/{ABC}")).await?.answer(200,json!({"sha256":ABC,"state":"ready",
                "download":{"url":format!("{}/scene",server.url),"size":3,"md5":"900150983cd24fb0d6963f7d28e17f72"}})).await?;
            server
                .accept("GET /scene")
                .await?
                .bytes(200, "", bytes)
                .await
        };
        let digest = ABC.parse()?;
        let (answer, wire) =
            tokio::join!(api.download_scene(&digest, &path, Overwrite::Refuse), serve);
        wire?;
        if bytes == b"bad" {
            assert!(matches!(answer, Err(ClientError::IntegrityMismatch)));
            assert!(
                tokio::fs::read_dir(&parent)
                    .await?
                    .next_entry()
                    .await?
                    .is_none()
            );
        } else {
            assert_eq!(answer?.sha256, digest);
            assert_eq!(tokio::fs::read(&path).await?, b"abc");
        }
    }
    tokio::task::spawn_blocking(move || folder.close()).await??;
    Ok(())
}

#[tokio::test]
async fn long_poll_after_backoff_expires_with_last_session() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let id = SESSION.parse()?;
    let route = format!("GET /v1/sessions/{SESSION}");
    let serve = async {
        server
            .accept(&format!("{route}?wait_seconds=25"))
            .await?
            .answer(200, session("starting", "a"))
            .await?;
        let poll = format!("{route}?cursor=a&wait_seconds=25");
        server.accept(&poll).await?.bytes(503, "", b"").await?;
        let held = server.accept(&poll).await?;
        tokio::time::pause();
        tokio::time::advance(LONG).await;
        Test::Ok(held)
    };
    let (answer, held) = tokio::join!(
        api.wait_for_session(&id, SettleMode::UntilOpen, LONG, |_| {}),
        serve
    );
    drop(held?);
    assert!(matches!(answer?, WaitOutcome::StillRunning(s) if s.cursor == "a"));
    Ok(())
}

#[tokio::test]
async fn accepted_stop_retains_the_poll_error() -> Test {
    let server = Server::start().await?;
    let api = server.api()?.with_policy(CallPolicy {
        retry: Retry::Never,
        ..CallPolicy::default()
    });
    let id = SESSION.parse()?;
    let route = format!("/v1/sessions/{SESSION}");
    let serve = async {
        server
            .accept(&format!("POST {route}/stop"))
            .await?
            .answer(200, session("busy", "accepted"))
            .await?;
        server
            .accept(&format!("GET {route}?cursor=accepted&wait_seconds=25"))
            .await?
            .bytes(503, "", b"")
            .await
    };
    let (answer, wire) = tokio::join!(api.stop_and_reconcile(&id, LONG), serve);
    wire?;
    assert!(
        matches!(answer?, StopOutcome::Stopping { session, error: Some(ClientError::Unavailable) } if session.cursor == "accepted")
    );
    Ok(())
}
