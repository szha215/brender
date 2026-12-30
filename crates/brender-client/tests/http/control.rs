use std::{fs, time::Duration};

use brender_client::{BrenderApi, Check, ClientConfig, ClientError, DoctorMode};
use brender_protocol::client::{CommandState, JobRequest, JobState};
use serde_json::{Value, json};

use super::{HASH, JOB, SESSION, Server, TIME, Test, job, key};

#[tokio::test]
async fn environment_overrides_toml_and_diagnostics_never_echo_credentials() -> Test {
    let server = Server::start().await?;
    let config_file = tempfile::NamedTempFile::new()?;
    let file = config_file.path();
    fs::write(file, "api_url = 'http://example.com'\napi_key = 'wrong'")?;
    let config = ClientConfig::from_environment(|name| match name {
        "BRENDER_CONFIG" => Some(file.display().to_string()),
        "BRENDER_API_KEY" => Some(key()),
        "BRENDER_API_URL" => Some(server.url.clone()),
        _ => None,
    })?;
    assert!(!format!("{config:?}{config}").contains(&key()));
    let api = BrenderApi::new(config)?;
    let offline = api.doctor(DoctorMode::Offline).await;
    assert_eq!(offline.server_health, Check::Skipped);
    assert_eq!(offline.server_pools, Check::Skipped);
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
    assert_eq!(report.server_pools, Check::Unauthorized);
    assert!(
        matches!(report.server_health, Check::Health { ref worker_protocols } if worker_protocols == &[4.try_into()?])
    );
    assert!(!format!("{report:?}{}", serde_json::to_string(&report)?).contains(&key()));
    drop(server);
    let failed = api.doctor(DoctorMode::Online).await;
    assert_eq!(failed.server_health, Check::Unreachable);
    assert_eq!(failed.server_pools, Check::Skipped);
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
        report.server_pools,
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
    assert_eq!(answer?.state, JobState::Succeeded);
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
                "GET {route}/checkpoint?wait_seconds=25&pictures=inline"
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
        api.wait_for_command(&id, &saved.command_id, Duration::from_secs(30))
            .await
    };
    let (answer, wire_result) = tokio::join!(run, serve);
    wire_result?;
    assert_eq!(answer?.state, CommandState::Done);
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
            let exchange = server.accept(&format!("POST /v1/jobs/{JOB}/retry")).await?;
            assert_eq!(
                exchange.headers.get("idempotency-key").map(String::as_str),
                Some("same")
            );
            assert_eq!(exchange.body, b"");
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
        assert_eq!(down.server_health, Check::Unavailable);
        assert_eq!(down.server_pools, Check::Skipped);
        api.doctor(DoctorMode::Online).await
    };
    let (report, wire_result) = tokio::join!(probe, serve);
    wire_result?;
    assert_eq!(report.server_pools, Check::Forbidden);
    Ok(())
}

#[cfg(unix)]
#[test]
fn both_key_sources_require_private_file_modes_even_when_toml_key_is_overridden() -> Test {
    use std::os::unix::fs::PermissionsExt;
    let folder = tempfile::tempdir()?;
    let file = folder.path().join("client");
    for (var, contents) in [
        ("BRENDER_API_KEY_FILE", key()),
        ("BRENDER_CONFIG", format!("api_key = '{}'", key())),
    ] {
        fs::write(&file, contents)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
        let load = |override_key| {
            ClientConfig::from_environment(|name| match name {
                "BRENDER_URL" => Some("https://example.com".to_owned()),
                "BRENDER_API_KEY" if override_key => Some(key()),
                _ if name == var => Some(file.display().to_string()),
                _ => None,
            })
        };
        assert!(matches!(load(false), Err(ClientError::InvalidConfig)));
        if var == "BRENDER_CONFIG" {
            assert!(matches!(load(true), Err(ClientError::InvalidConfig)));
        }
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
    let command = "run".parse()?;
    let budget = Duration::from_secs(30);
    let serve = async {
        let request = server
            .accept(&format!("GET /v1/jobs/{JOB}?wait_seconds=25"))
            .await?;
        tokio::time::sleep(Duration::from_millis(150)).await;
        request.answer(200, job("succeeded")).await
    };
    let (result, wire_result) = tokio::join!(api.wait_for_job(&id, budget), serve);
    assert_eq!(result?.state, JobState::Succeeded);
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
    let (result, wire_result) =
        tokio::join!(api.wait_for_command(&session, &command, budget), serve);
    assert_eq!(result?.state, CommandState::Done);
    wire_result?;
    Ok(())
}
