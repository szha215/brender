use super::{
    Api, Download, Error, Instant, Request, SCENE, Server, Sha256, Storage, Test, UnixListener,
    assignment, config,
};
use serde_json::json;

#[tokio::test]
async fn loopback_relay_registers_over_unix_socket_and_redacts_refusal() -> Test {
    let dir = tempfile::tempdir()?;
    let mut config = config("http://127.0.0.1:1".into())?;
    config.relay = dir.path().join("relay");
    let listener = UnixListener::bind(&config.relay)?;
    let serve = async {
        let register =
            Request::read(listener.accept().await?.0, "POST /worker/v1/register").await?;
        let secret = register
            .json()?
            .get("worker_secret")
            .and_then(serde_json::Value::as_str)
            .ok_or("missing secret")?
            .to_owned();
        register.reply(assignment("http://localhost", true)).await?;
        let ready =
            Request::read(listener.accept().await?.0, "POST /worker/v1/session/ready").await?;
        assert!(
            ready
                .headers
                .get("authorization")
                .is_some_and(|value| value.ends_with(&secret))
        );
        ready
            .bytes(
                403,
                json!({"code":secret,"message":"https://secret.invalid/?signature=hidden"})
                    .to_string()
                    .as_bytes(),
            )
            .await
    };
    let client = async {
        let (api, _) = Api::register(config, Instant::now()).await?;
        let Err(error) = api.session_ready(1.try_into()?).await else {
            return Err::<(), Box<dyn std::error::Error>>("refusal ignored".into());
        };
        assert_eq!(
            format!("{error:?} {error}"),
            "Refused(403) API refused request (403)"
        );
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    tokio::try_join!(serve, client)?;
    Ok(())
}

#[tokio::test]
async fn bad_sha_partial_body_and_existing_destination_do_not_publish() -> Test {
    let dir = tempfile::tempdir()?;
    let server = Server::bind().await?;
    let data = assignment(&server.url, false);
    let source: Download = serde_json::from_value(data.get("scene").ok_or("scene")?.clone())?;
    let sha: Sha256 = serde_json::from_value(data.get("scene_sha256").ok_or("sha")?.clone())?;
    let storage = Storage::new(None)?;
    let path = dir.path().join("scene");
    let client = async {
        let wrong = "a".repeat(64).parse()?;
        assert_eq!(
            storage.download(&source, &wrong, &path).await,
            Err(Error::scene(
                brender_protocol::wire::FailureReason::SceneCorrupt,
                None,
            ))
        );
        assert_eq!(
            storage.download(&source, &sha, &path).await,
            Err(Error::Integrity)
        );
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
        std::fs::write(&path, b"existing")?;
        assert_eq!(storage.download(&source, &sha, &path).await, Err(Error::Io));
        assert_eq!(std::fs::read(&path)?, b"existing");
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let serve = async {
        server.scene(SCENE).await?;
        server.scene(b"short").await?;
        server.scene(SCENE).await
    };
    tokio::try_join!(serve, client)?;
    Ok(())
}

fn example<T: serde::de::DeserializeOwned>(name: &str) -> Test<T> {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../contracts/v4/worker_v4_fixtures.json"
    ))?;
    let body = vectors
        .get("positive")
        .and_then(serde_json::Value::as_array)
        .and_then(|cases| {
            cases
                .iter()
                .find(|case| case.get("name").and_then(serde_json::Value::as_str) == Some(name))
        })
        .and_then(|case| case.get("body"))
        .ok_or("missing worker fixture")?;
    Ok(serde_json::from_value(body.clone())?)
}

async fn invoke(api: &Api, route: &str) -> Test<brender_worker::Result<()>> {
    let result = match route {
        "claim" => api.claim_chunk(&example("first_claim")?).await.map(drop),
        "heartbeat" => api.heartbeat(&example("idle")?).await,
        "frames/upload" => api
            .request_frame_upload(&example("upload_frame")?)
            .await
            .map(drop),
        "frames/commit" => {
            api.commit_frame(&example("commit_frame")?, &example("frame_parts_header")?)
                .await
        }
        "frames/failure" => api.frame_failure(&example("failed_frame")?).await.map(drop),
        "end" => api.end_worker(&example("no_work")?).await,
        "session/ready" => api.session_ready(1.try_into()?).await,
        "session/next" => api.next_command(&example("poll_limit")?).await.map(drop),
        "session/pictures/upload" => api
            .request_picture_upload(&example("upload_picture")?)
            .await
            .map(drop),
        "session/commands/finish" => api.finish_command(&example("finish_preview")?).await,
        "session/commands/interrupt" => api
            .interrupt(&example("crashed_during_command")?)
            .await
            .map(drop),
        "session/saves/upload" => api
            .request_save_upload(&example("upload_save")?)
            .await
            .map(drop),
        "session/saves/commit" => api.commit_save(&example("commit_save")?).await,
        _ => return Err("unexpected route".into()),
    };
    Ok(result)
}

#[tokio::test]
async fn all_worker_v4_post_paths_match_server_and_reject_old_generation() -> Test {
    let mut server = Server::bind().await?;
    let config = config(server.url.clone())?;
    let (registration, registered) = tokio::join!(
        server.register(false),
        Api::register(config, Instant::now())
    );
    registration?;
    let (api, _) = registered?;
    for route in [
        "claim",
        "heartbeat",
        "frames/upload",
        "frames/commit",
        "frames/failure",
        "end",
        "session/ready",
        "session/next",
        "session/pictures/upload",
        "session/commands/finish",
        "session/commands/interrupt",
        "session/saves/upload",
        "session/saves/commit",
    ] {
        let serve = async {
            let request = server.post(route).await?;
            request.bytes(409, br#"{"code":"old_generation"}"#).await
        };
        let ((), answer) = tokio::try_join!(serve, invoke(&api, route))?;
        assert_eq!(answer, Err(Error::Stale), "{route}");
    }
    Ok(())
}

#[tokio::test]
async fn non_loopback_plaintext_and_invalid_explicit_identity_fail_before_registration() -> Test {
    let config_remote = config("http://render.invalid".into())?;
    assert!(matches!(
        Api::register(config_remote, Instant::now()).await,
        Err(Error::Config)
    ));
    let server = Server::bind().await?;
    let mut local = config(server.url)?;
    local.identity_audience = Some(String::new());
    assert!(matches!(
        Api::register(local, Instant::now()).await,
        Err(Error::Identity)
    ));
    Ok(())
}
