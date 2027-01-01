use std::{fs, time::Duration};

use brender_client::{
    BrenderApi, Check, ClientConfig, ClientError, ConfigProblem, DoctorMode, DoctorReport,
    PictureDelivery, ServerProtocolSupport, WaitOutcome, protocol_compatibility_hint,
    protocol_support,
};
use brender_protocol::{
    client::{CommandRequest, CommandState, JobRequest, JobState},
    types::Positive,
};
use serde_json::{Value, json};

fn status(report: &DoctorReport, id: &str) -> Test<Check> {
    Ok(report
        .checks
        .iter()
        .find(|check| check.id == id)
        .ok_or("missing check")?
        .status
        .clone())
}

use super::{HASH, JOB, SESSION, Server, TIME, Test, job, key};

#[tokio::test]
async fn structured_bearer_key_overrides_toml_without_leaking_in_diagnostics() -> Test {
    let server = Server::start().await?;
    let config_file = tempfile::NamedTempFile::new()?;
    let file = config_file.path();
    fs::write(file, "api_url = 'http://example.com'\napi_key = 'wrong'")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(file, fs::Permissions::from_mode(0o644))?;
    }
    let config = ClientConfig::from_environment(|name| match name {
        "BRENDER_CONFIG" => Some(file.display().to_string()),
        "BRENDER_API_KEY" => Some(key()),
        "BRENDER_API_URL" => Some(server.url.clone()),
        _ => None,
    })?;
    assert!(!format!("{config:?}{config}").contains(&key()));
    let api = BrenderApi::new(config)?;
    let offline = api.doctor(DoctorMode::Offline).await;
    assert_eq!(status(&offline, "health")?, Check::Skipped);
    assert_eq!(status(&offline, "pools")?, Check::Skipped);
    let serve = async {
        server
            .accept("GET /v1/health")
            .await?
            .answer(
                200,
                json!({
                    "status":"ok", "version":key(), "worker_protocols":[4],"new_field":42
                }),
            )
            .await?;
        server
            .accept("GET /v1/pools")
            .await?
            .answer(401, json!({"message":key()}))
            .await
    };
    let (report, wire_result) = tokio::join!(api.doctor(DoctorMode::Online), serve);
    wire_result?;
    assert_eq!(status(&report, "pools")?, Check::Unauthorized);
    assert!(
        matches!(status(&report,"health")?, Check::Health { ref worker_protocols } if worker_protocols == &[4.try_into()?])
    );
    assert!(!format!("{report:?}{}", serde_json::to_string(&report)?).contains(&key()));
    drop(server);
    let failed = api.doctor(DoctorMode::Online).await;
    assert_eq!(status(&failed, "health")?, Check::Unreachable);
    assert_eq!(status(&failed, "pools")?, Check::Skipped);
    Ok(())
}

#[tokio::test]
async fn health_precedes_authenticated_pool_probe_and_reports_paused_capacity() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let serve = async {
        server
            .accept("GET /v1/health")
            .await?
            .answer(200, json!({"version":"v","worker_protocols":[4]}))
            .await?;
        server
            .accept("GET /v1/pools")
            .await?
            .answer(200, json!({"paused":true,"pools":[]}))
            .await
    };
    let (report, wire_result) = tokio::join!(api.doctor(DoctorMode::Online), serve);
    wire_result?;
    assert_eq!(
        status(&report, "pools")?,
        Check::Pools {
            configured: 0,
            ready: 0,
            paused: true
        }
    );
    Ok(())
}

#[tokio::test]
async fn refuses_remote_plaintext_and_does_not_follow_redirects_or_forward_keys() -> Test {
    assert!(matches!(
        ClientConfig::new("http://example.com", &key()),
        Err(ClientError::InsecureUrl)
    ));
    let server = Server::start().await?;
    let api = server.api()?;
    let serve = async {
        server
            .accept("GET /v1/pools")
            .await?
            .bytes(307, "Location: http://example.com/?secret=value\r\n", b"")
            .await
    };
    let (answer, wire_result) = tokio::join!(api.list_pools(), serve);
    wire_result?;
    assert!(matches!(answer, Err(ClientError::Refused(ref error)) if error.code == "http_307"));
    Ok(())
}

#[tokio::test]
async fn refused_and_invalid_messages_do_not_leak_server_echoes() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    for status in [409, 200] {
        let serve = async {
            server.accept("GET /v1/pools").await?.answer(status, json!({
                "code":"bad", "message":key(), "paused":"signed-header", "pools":"?signature=secret"
            })).await
        };
        let (answer, wire_result) = tokio::join!(api.list_pools(), serve);
        wire_result?;
        let error = answer.err().ok_or("expected rejection")?;
        if status == 409 {
            assert!(matches!(error, ClientError::Refused(ref e) if e.code == "bad"));
        } else {
            assert!(matches!(error, ClientError::Json));
        }
        let diagnostic = format!("{error:?}{error}");
        for secret in [key().as_str(), "signed-header", "?signature=secret"] {
            assert!(!diagnostic.contains(secret));
        }
    }
    Ok(())
}

#[tokio::test]
async fn job_retries_preserve_key_and_body_then_watch_with_encoded_cursor() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let request: JobRequest = serde_json::from_value(json!({"scene_sha256":HASH,"frames":[1,2]}))?;
    assert!(matches!(
        api.submit_job(&request, "bad key").await,
        Err(ClientError::InvalidRequest)
    ));
    let serve = async {
        for status in [503, 201] {
            let exchange = server.accept("POST /v1/jobs").await?;
            assert_eq!(
                exchange.headers.get("idempotency-key").map(String::as_str),
                Some("once")
            );
            assert_eq!(
                serde_json::from_slice::<JobRequest>(&exchange.body)?,
                request
            );
            exchange.answer(status, job("queued")).await?;
        }
        server
            .accept(&format!("GET /v1/jobs/{JOB}?wait_seconds=25"))
            .await?
            .answer(200, job("running"))
            .await?;
        server
            .accept(&format!("GET /v1/jobs/{JOB}?wait_seconds=25&cursor=a%2Bb"))
            .await?
            .answer(200, job("succeeded"))
            .await
    };
    let run = async {
        let submitted = api.submit_job(&request, "once").await?;
        api.wait_for_job(&submitted.job_id, Duration::from_secs(45))
            .await
    };
    let (answer, wire_result) = tokio::join!(run, serve);
    wire_result?;
    assert!(matches!(answer?, WaitOutcome::Finished(job) if job.state == JobState::Succeeded));
    Ok(())
}

#[tokio::test]
async fn save_uses_generation_and_command_identity_then_polls_inline() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let route = format!("/v1/sessions/{SESSION}/commands");
    let serve = async {
        let exchange = server
            .accept(&format!("POST {route}?pictures=inline"))
            .await?;
        assert!(!exchange.headers.contains_key("idempotency-key"));
        let body: Value = serde_json::from_slice(&exchange.body)?;
        assert_eq!(body.get("generation"), Some(&json!(3)));
        assert_eq!(body.get("kind"), Some(&json!("save")));
        assert_eq!(body.get("command_id"), Some(&json!("checkpoint")));
        let answer = |state| {
            json!({"command_id":"checkpoint","generation":3,"sequence":1,"kind":"save",
            "state":state,"submitted_at":TIME,"cursor":"next","scene_sha256":HASH})
        };
        exchange.answer(201, answer("pending")).await?;
        server
            .accept(&format!(
                "GET {route}/checkpoint?wait_seconds=25&cursor=next&pictures=inline"
            ))
            .await?
            .answer(200, answer("done"))
            .await
    };
    let id = SESSION.parse()?;
    let command = "checkpoint".parse()?;
    let generation = 3.try_into()?;
    let run = async {
        let saved = api.save_session(&id, command, generation).await?;
        api.wait_for_command_until(
            &id,
            &saved,
            Duration::from_secs(30),
            PictureDelivery::Inline,
        )
        .await
    };
    let (answer, wire_result) = tokio::join!(run, serve);
    wire_result?;
    assert!(
        matches!(answer?, WaitOutcome::Finished(command) if command.state == CommandState::Done)
    );
    Ok(())
}

#[tokio::test]
async fn cancel_and_retry_send_explicit_lengths_with_and_without_placement() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let id = JOB.parse()?;
    let placement = serde_json::from_value(json!({"auto":true}))?;
    let serve = async {
        server
            .accept_post(&format!("/v1/jobs/{JOB}/cancel"), b"")
            .await?
            .answer(200, job("cancelled"))
            .await?;
        let retry = format!("/v1/jobs/{JOB}/retry");
        for body in [b"".as_slice(), br#"{"auto":true}"#] {
            server
                .accept_post(&retry, body)
                .await?
                .answer(200, job("queued"))
                .await?;
        }
        Test::Ok(())
    };
    let run = async {
        api.cancel_job(&id).await?;
        api.retry_job(&id, "default", None).await?;
        api.retry_job(&id, "auto", Some(&placement)).await
    };
    let (answer, wire) = tokio::join!(run, serve);
    wire?;
    assert_eq!(answer?.state, JobState::Queued);
    Ok(())
}

#[tokio::test]
async fn retry_without_placement_sends_no_body_and_a_late_refusal_is_uncertain() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let id = JOB.parse()?;
    let retry = serde_json::from_value(json!({}))?;
    let serve = async {
        for status in [429, 409] {
            let exchange = server
                .accept_post(&format!("/v1/jobs/{JOB}/retry"), b"")
                .await?;
            assert_eq!(
                exchange.headers.get("idempotency-key").map(String::as_str),
                Some("same")
            );
            assert!(!exchange.headers.contains_key("content-type"));
            exchange
                .answer(status, json!({"code":"wrong_state","message":"ended"}))
                .await?;
        }
        Test::Ok(())
    };
    let (result, wire_result) = tokio::join!(api.retry_job(&id, "same", Some(&retry)), serve);
    wire_result?;
    assert!(matches!(result, Err(ClientError::OutcomeUnknown)));
    Ok(())
}

#[tokio::test]
async fn doctor_distinguishes_service_outage_from_missing_pool_permission() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let serve = async {
        server
            .accept("GET /v1/health")
            .await?
            .bytes(503, "", b"")
            .await?;
        server
            .accept("GET /v1/health")
            .await?
            .answer(200, json!({"version":"v","worker_protocols":[4]}))
            .await?;
        server
            .accept("GET /v1/pools")
            .await?
            .bytes(403, "", b"")
            .await
    };
    let probe = async {
        let down = api.doctor(DoctorMode::Online).await;
        assert_eq!(status(&down, "health")?, Check::Unavailable);
        assert_eq!(status(&down, "pools")?, Check::Skipped);
        Test::Ok(api.doctor(DoctorMode::Online).await)
    };
    let (report, wire_result) = tokio::join!(probe, serve);
    wire_result?;
    assert_eq!(status(&report?, "pools")?, Check::Forbidden);
    Ok(())
}

#[cfg(unix)]
#[test]
fn only_selected_key_sources_require_private_file_modes() -> Test {
    use std::os::unix::fs::PermissionsExt;
    let folder = tempfile::tempdir()?;
    let file = folder.path().join("client");
    for (var, contents) in [
        ("BRENDER_API_KEY_FILE", key()),
        ("BRENDER_CONFIG", format!("api_key = '{}'", key())),
    ] {
        fs::write(&file, contents)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
        let load = |override_key: Option<String>| {
            ClientConfig::from_environment(|name| match name {
                "BRENDER_URL" => Some("https://example.com".to_owned()),
                "BRENDER_API_KEY" => override_key.clone(),
                _ if name == var => Some(file.display().to_string()),
                _ => None,
            })
        };
        assert!(matches!(
            load(None),
            Err(ClientError::InvalidConfig(ConfigProblem::KeyPermissions))
        ));
        assert!(matches!(
            load(Some("bad".into())),
            Err(ClientError::InvalidConfig(ConfigProblem::InvalidApiKey))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn empty_overrides_and_relative_config_home_fall_back_to_private_home_and_legacy_url() -> Test
{
    let server = Server::start().await?;
    let home = tempfile::tempdir()?;
    let dir = home.path().join(".config/brender");
    fs::create_dir_all(&dir)?;
    let file = dir.join("brender.toml");
    fs::write(
        &file,
        format!("api_url = 'http://example.com'\napi_key = '{}'", key()),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    }
    for xdg in ["", "  ", "relative"] {
        let config = ClientConfig::from_environment(|name| match name {
            "BRENDER_CONFIG" | "BRENDER_API_KEY" | "BRENDER_API_KEY_FILE" | "BRENDER_API_URL" => {
                Some(" \t".into())
            }
            "XDG_CONFIG_HOME" => Some(xdg.into()),
            "HOME" => Some(home.path().display().to_string()),
            "BRENDER_URL" => Some(format!(" {} ", server.url)),
            _ => None,
        })?;
        let api = BrenderApi::new(config)?;
        let serve = async {
            server
                .accept("GET /v1/pools")
                .await?
                .answer(200, json!({"pools":[],"paused":true}))
                .await
        };
        let (pools, wire_result) = tokio::join!(api.list_pools(), serve);
        wire_result?;
        assert!(pools?.paused);
    }
    Ok(())
}

#[tokio::test]
async fn long_polls_use_the_callers_budget_even_when_normal_requests_have_a_short_deadline() -> Test
{
    let server = Server::start().await?;
    let api = server.api()?.with_deadline(Duration::from_millis(50));
    let id = JOB.parse()?;
    let session = SESSION.parse()?;
    let command: brender_protocol::types::OperationId = "run".parse()?;
    let budget = Duration::from_secs(30);
    let serve = async {
        let request = server
            .accept(&format!("GET /v1/jobs/{JOB}?wait_seconds=25"))
            .await?;
        tokio::time::sleep(Duration::from_millis(150)).await;
        request.answer(200, job("succeeded")).await
    };
    let (result, wire_result) = tokio::join!(api.wait_for_job(&id, budget), serve);
    assert!(matches!(result?, WaitOutcome::Finished(job) if job.state == JobState::Succeeded));
    wire_result?;
    let serve = async {
        let request = server
            .accept(&format!(
                "GET /v1/sessions/{SESSION}/commands/run?wait_seconds=25&pictures=inline"
            ))
            .await?;
        tokio::time::sleep(Duration::from_millis(150)).await;
        request
            .answer(
                200,
                json!({"command_id":"run","generation":1,"sequence":1,"kind":"run",
            "state":"done","submitted_at":TIME,"cursor":"end"}),
            )
            .await
    };
    let (result, wire_result) = tokio::join!(
        api.wait_for_command_until(&session, &command, budget, PictureDelivery::Inline),
        serve
    );
    assert!(
        matches!(result?, WaitOutcome::Finished(command) if command.state == CommandState::Done)
    );
    wire_result?;
    Ok(())
}

#[tokio::test]
async fn doctor_reports_auth_and_every_target_using_one_pool_snapshot() -> Test {
    let server = Server::start().await?;
    let mut config = ClientConfig::new(&server.url, &key())?;
    config.default_target = Some("draw".into());
    config
        .targets
        .insert("draw".into(), vec!["first".into(), "gcp/l4".into()]);
    config
        .targets
        .insert("broken".into(), vec!["missing".into()]);
    config.targets.insert("down".into(), vec!["first".into()]);
    let api = BrenderApi::new(config)?;
    let pool = |name, status| {
        json!({"pool":name,"status":status,"provider":"gcp","region":"east","gpu":"l4",
        "backend":"test","cpu":4,"memory_gib":8,"enabled":true,"image_ready":true,
        "price_nano_usd_per_second":1,"max_workers":2})
    };
    let serve = async {
        server
            .accept("GET /v1/health")
            .await?
            .answer(200, json!({"version":"v","worker_protocols":[4]}))
            .await?;
        server
            .accept("GET /v1/pools")
            .await?
            .answer(
                200,
                json!({"paused":false,"pools":[pool("first","offline"),pool("second","ready")]}),
            )
            .await
    };
    let (report, wire) = tokio::join!(api.doctor(DoctorMode::Online), serve);
    wire?;
    assert!(
        report
            .checks
            .iter()
            .map(|check| check.id)
            .eq(["config", "health", "auth", "pools", "targets"])
    );
    assert_eq!(status(&report, "auth")?, Check::Valid);
    assert_eq!(status(&report, "targets")?, Check::InvalidTargets);
    let hint = report
        .checks
        .last()
        .and_then(|t| t.hint.as_deref())
        .ok_or("missing target hint")?;
    for detail in [
        "default_target -> gcp/l4 (second)",
        "draw -> gcp/l4 (second)",
        "broken -> unknown target 'missing'",
        "down -> no usable pool",
        "first (offline)",
    ] {
        assert!(hint.contains(detail), "{hint}");
    }
    Ok(())
}

#[test]
fn structured_keys_require_exact_segments_and_ascii_prefixes() -> Test {
    let url = "https://example.com";
    for prefix in ["a", "studio-123456789"] {
        let config = ClientConfig::new(url, &format!("{prefix}_abcdef234567_{HASH}"))?;
        assert!(!format!("{config:?}{config}").contains(HASH));
    }
    for invalid in [
        format!("_aaaaaaaaaaaa_{HASH}"),
        format!("123_aaaaaaaaaaaa_{HASH}"),
        format!("-abc_aaaaaaaaaaaa_{HASH}"),
        format!("UPPER_aaaaaaaaaaaa_{HASH}"),
        format!("bad.name_aaaaaaaaaaaa_{HASH}"),
        format!("studio-1234567890_aaaaaaaaaaaa_{HASH}"),
        format!("prefix_too_long_over_16_chars_aaaaaaaaaaaa_{HASH}"),
        format!("render team_aaaaaaaaaaaa_{HASH}"),
        format!("render_{HASH}"),
        format!("render_aaaaaaaaaaa1_{HASH}"),
        format!("render_aaaaaaaaaaaa_{}", "A".repeat(64)),
        format!(" {}", key()),
        format!("{}\n", key()),
        format!("{}_extra", key()),
    ] {
        assert!(matches!(
            ClientConfig::new(url, &invalid),
            Err(ClientError::InvalidConfig(ConfigProblem::InvalidApiKey))
        ));
        let from_env = ClientConfig::from_environment(|name| match name {
            "BRENDER_API_URL" => Some(url.into()),
            "BRENDER_API_KEY" => Some(invalid.clone()),
            _ => None,
        });
        assert!(matches!(
            from_env,
            Err(ClientError::InvalidConfig(ConfigProblem::InvalidApiKey))
        ));
    }
    Ok(())
}

#[test]
fn file_keys_are_relative_to_config_and_diagnostics_omit_source_text() -> Test {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("client.toml");
    let private = tempfile::NamedTempFile::new_in(folder.path())?;
    fs::write(private.path(), format!("{}\n", key()))?;
    let load = |text: &str| -> Test<Result<ClientConfig, ClientError>> {
        fs::write(&path, format!("api_url='https://example.com'\n{text}"))?;
        Ok(ClientConfig::from_environment(|name| {
            (name == "BRENDER_CONFIG").then(|| path.display().to_string())
        }))
    };
    let file_name = private
        .path()
        .file_name()
        .ok_or("missing file name")?
        .to_string_lossy();
    for name in ["default_target", "default_pool"] {
        let config = load(&format!("api_key_file='{file_name}'\n{name}='draw'"))??;
        assert_eq!(config.default_target.as_deref(), Some("draw"));
    }
    for (text, problem) in [
        (
            format!("api_key='{}'\napi_key_file='private'", key()),
            ConfigProblem::ConflictingKeySources,
        ),
        (format!("api_ky='{}'", key()), ConfigProblem::InvalidToml),
        ("api_key_file='absent'".into(), ConfigProblem::ReadKey),
        (String::new(), ConfigProblem::MissingKey),
    ] {
        let error = load(&text)?.err().ok_or("accepted bad config")?;
        assert!(matches!(error,ClientError::InvalidConfig(p) if p==problem));
        assert!(!format!("{error:?}{error}").contains(&key()));
    }
    assert!(matches!(
        ClientConfig::validate_url("https://example.com/query"),
        Err(ClientError::InvalidConfig(ConfigProblem::InvalidUrl))
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn private_key_rejects_symlinks_directories_and_non_exact_modes() -> Test {
    use brender_client::read_private_key;
    use std::os::unix::fs::{PermissionsExt, symlink};
    let folder = tempfile::tempdir()?;
    let file = tempfile::NamedTempFile::new_in(folder.path())?;
    fs::write(file.path(), key())?;
    let alias = folder.path().join("alias");
    symlink(file.path(), &alias)?;
    for path in [alias.as_path(), folder.path()] {
        assert!(matches!(
            read_private_key(path),
            Err(ClientError::InvalidConfig(ConfigProblem::NotRegular))
        ));
    }
    fs::set_permissions(file.path(), fs::Permissions::from_mode(0o400))?;
    assert!(matches!(
        read_private_key(file.path()),
        Err(ClientError::InvalidConfig(ConfigProblem::KeyPermissions))
    ));
    Ok(())
}

#[test]
fn loading_disallows_nested_presets_with_no_server_contact() -> Test {
    let config = tempfile::NamedTempFile::new()?;
    fs::write(config.path(), "[targets]\ndraw=['next']\nnext=['gpu']")?;
    let loaded = ClientConfig::from_environment(|name| match name {
        "BRENDER_CONFIG" => Some(config.path().display().to_string()),
        "BRENDER_API_URL" => Some("https://example.com".into()),
        "BRENDER_API_KEY" => Some(key()),
        _ => None,
    });
    assert!(matches!(
        loaded,
        Err(ClientError::InvalidConfig(ConfigProblem::InvalidTarget))
    ));
    Ok(())
}

#[test]
fn doctor_serializes_config_failure_and_skipped_probes_as_tagged_checks() -> Test {
    let report = DoctorReport::from_config_problem(&ConfigProblem::MissingUrl);
    let json = serde_json::to_value(report)?;
    assert_eq!(
        json.pointer("/checks/0"),
        Some(&json!({"id":"config","status":"invalid_config","hint":"missing API URL"}))
    );
    let checks = json
        .get("checks")
        .and_then(Value::as_array)
        .ok_or("missing checks")?;
    assert_eq!(checks.len(), 5);
    for check in checks.iter().skip(1) {
        assert_eq!(check.get("status"), Some(&json!("skipped")));
    }
    Ok(())
}

#[tokio::test]
async fn doctor_classifies_legacy_v4_and_unknown_worker_protocols() -> Test {
    let pos = |n: i64| -> Test<Positive> { Ok(Positive::try_from(n)?) };
    assert_eq!(
        protocol_support(&[pos(1)?, pos(2)?, pos(3)?]),
        ServerProtocolSupport::Legacy
    );
    assert_eq!(
        protocol_support(&[pos(4)?]),
        ServerProtocolSupport::Supported
    );
    assert_eq!(
        protocol_support(&[pos(3)?, pos(4)?]),
        ServerProtocolSupport::Supported
    );
    assert_eq!(protocol_support(&[]), ServerProtocolSupport::Unknown);
    assert_eq!(protocol_support(&[pos(5)?]), ServerProtocolSupport::Unknown);
    assert!(protocol_compatibility_hint(&[pos(4)?]).is_none());

    let server = Server::start().await?;
    let api = server.api()?;
    for (wire_protos, expected_fragment) in [
        (json!([1, 2, 3]), Some("Worker protocol 4 absent")),
        (json!([4]), None),
        (json!([3, 4]), None),
        (json!([]), Some("did not advertise worker protocol 4")),
        (json!([5]), Some("did not advertise worker protocol 4")),
    ] {
        let serve = async {
            server
                .accept("GET /v1/health")
                .await?
                .answer(200, json!({"version":"v","worker_protocols":wire_protos}))
                .await?;
            server
                .accept("GET /v1/pools")
                .await?
                .answer(200, json!({"paused":false,"pools":[]}))
                .await
        };
        let (report, wire) = tokio::join!(api.doctor(DoctorMode::Online), serve);
        wire?;
        let health = report.checks.get(1).ok_or("missing health check")?;
        if let Some(fragment) = expected_fragment {
            assert!(
                health.hint.as_deref().is_some_and(|h| h.contains(fragment)),
                "{health:?}"
            );
            assert_eq!(report.warnings.len(), 1);
            assert_eq!(
                report.warnings.first().map(String::as_str),
                health.hint.as_deref()
            );
        } else {
            assert!(health.hint.is_none(), "{health:?}");
            assert_eq!(report.warnings, Vec::<String>::new());
        }
    }
    Ok(())
}

#[tokio::test]
async fn webp_invalid_request_appends_hint_without_downgrade_or_retry_on_commands_and_jobs() -> Test
{
    let server = Server::start().await?;
    let api = server.api()?;
    let sid = SESSION.parse()?;
    for (fmt, code, expect_hint) in [
        ("webp", "invalid_request", true),
        ("png", "invalid_request", false),
        ("webp", "wrong_state", false),
    ] {
        let cmd: CommandRequest = serde_json::from_value(json!({
            "command_id":"c1","generation":1,"kind":"run","code":"",
            "preview":{"frames":[1],"render":{"format":fmt}}
        }))?;
        let serve = async {
            let ex = server
                .accept(&format!(
                    "POST /v1/sessions/{SESSION}/commands?pictures=inline"
                ))
                .await?;
            assert_eq!(
                serde_json::from_slice::<Value>(&ex.body)?.pointer("/preview/render/format"),
                Some(&json!(fmt))
            );
            ex.answer(400, json!({"code":code,"message":"bad format"}))
                .await
        };
        let (res, wire) = tokio::join!(api.submit_command(&sid, &cmd, None), serve);
        wire?;
        let Err(ClientError::Refused(answer)) = res else {
            return Err("expected Refused".into());
        };
        assert_eq!(answer.code, code);
        assert_eq!(answer.message.contains("brender doctor"), expect_hint);
    }

    for (fmt, expect_hint) in [("webp", true), ("png", false)] {
        let req: JobRequest = serde_json::from_value(json!({
            "scene_sha256":HASH,"frames":[1],"render":{"format":fmt}
        }))?;
        let serve = async {
            let ex = server.accept("POST /v1/jobs").await?;
            ex.answer(
                400,
                json!({"code":"invalid_request","message":"bad format"}),
            )
            .await
        };
        let (res, wire) = tokio::join!(api.submit_job(&req, "job-k"), serve);
        wire?;
        let Err(ClientError::Refused(answer)) = res else {
            return Err("expected Refused".into());
        };
        assert_eq!(answer.code, "invalid_request");
        assert_eq!(answer.message.contains("brender doctor"), expect_hint);
    }
    Ok(())
}

#[tokio::test]
async fn webp_outcome_unknown_after_transient_error_never_adds_hint() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let sid = SESSION.parse()?;
    let cmd: CommandRequest = serde_json::from_value(json!({
        "command_id":"c2","generation":1,"kind":"run","code":"",
        "preview":{"frames":[1],"render":{"format":"webp"}}
    }))?;
    let route = format!("POST /v1/sessions/{SESSION}/commands?pictures=inline");
    let serve = async {
        server.accept(&route).await?.answer(503, json!({})).await?;
        server
            .accept(&route)
            .await?
            .answer(400, json!({"code":"invalid_request","message":"late"}))
            .await
    };
    let (res, wire) = tokio::join!(api.submit_command(&sid, &cmd, None), serve);
    wire?;
    assert!(matches!(res, Err(ClientError::OutcomeUnknown)));
    Ok(())
}

#[tokio::test]
async fn webp_hint_survives_line_scoped_redaction_of_server_message() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let sid = SESSION.parse()?;
    let cmd: CommandRequest = serde_json::from_value(json!({
        "command_id":"c3","generation":1,"kind":"run","code":"",
        "preview":{"frames":[1],"render":{"format":"webp"}}
    }))?;
    for server_msg in ["bad format api_key=synthetic", "bad format api_key="] {
        let serve = async {
            server
                .accept(&format!(
                    "POST /v1/sessions/{SESSION}/commands?pictures=inline"
                ))
                .await?
                .answer(400, json!({"code":"invalid_request","message":server_msg}))
                .await
        };
        let (res, wire) = tokio::join!(api.submit_command(&sid, &cmd, None), serve);
        wire?;
        let err = res.err().ok_or("expected error")?;
        let rendered = brender_protocol::redact::redact_text(&err.to_string());
        assert!(rendered.contains("[redacted]"), "{rendered}");
        assert!(!rendered.contains("synthetic"), "{rendered}");
        assert!(
            rendered.contains(
                "If this service lacks WebP support, choose png or jpg or run 'brender doctor'."
            ),
            "{rendered}"
        );
    }
    Ok(())
}
