use super::{End, SAVE, SCENE, Server, Test, exercise};
use brender_protocol::worker::PictureIn;
use serde_json::json;

async fn preview(server: &Server) -> Test {
    server.next(1,json!({"command":{"generation":1,"command_id":"draw","sequence":1,"kind":"run","code":"draw","timeout_seconds":10,"preview":{"frames":[1,2,2,3]}}})).await?;
    for (name, oversize) in [("0002.png", false), ("0003.png", true)] {
        let request = server.post("session/pictures/upload").await?;
        let meta = request.json()?;
        assert_eq!(meta.get("name"), Some(&json!(name)));
        assert_eq!(meta.get("command_id"), Some(&json!("draw")));
        request
            .reply(json!({"key":format!("pictures/{name}"),"upload":server.signed()}))
            .await?;
        let bytes = server.put(&meta).await?;
        assert_eq!(bytes.len() > 614_400, oversize);
    }
    let result = server.finish("draw").await?.result;
    assert_eq!(result.output, "printed");
    assert!(
        matches!(result.pictures.as_slice(),[PictureIn::Inline{data,..}, PictureIn::Uploaded{..},PictureIn::Uploaded{..}] if data.expose().as_ref().starts_with(b"\x89PNG"))
    );
    Ok(())
}

async fn save(server: &Server) -> Test {
    server
        .next(
            1,
            json!({"command":{"command_id":"save","sequence":2,"kind":"save","timeout_seconds":5}}),
        )
        .await?;
    let upload = server.post("session/saves/upload").await?;
    let meta = upload.json()?;
    upload.reply(json!({"upload":server.signed()})).await?;
    assert_eq!(server.put(&meta).await?, SAVE);
    let commit = server.post("session/saves/commit").await?;
    let message = commit.json()?;
    assert_eq!(message.get("last_sequence"), Some(&json!(2)));
    assert_eq!(message.get("sha256"), meta.get("sha256"));
    commit.reply(json!({})).await?;
    let result = server.finish("save").await?.result;
    assert_eq!(
        serde_json::to_value(result.scene_sha256)?,
        *meta.get("sha256").ok_or("missing digest")?
    );
    Ok(())
}

#[tokio::test]
async fn cumulative_inline_budget_save_and_recovery_from_confirmed_scene() -> Test {
    exercise("ok",End::Stopped,async |server|{
        server.register(true).await?;
        server.scene(SCENE).await?;
        server.ready(1).await?;
        preview(server).await?;
        save(server).await?;
        server.next(1,json!({"command":{"command_id":"fail","sequence":3,"kind":"run","code":"crash","timeout_seconds":5}})).await?;
        let crash=server.post("session/commands/interrupt").await?;
        assert_eq!(crash.json()?.get("command_id"),Some(&json!("fail")));
        crash.reply(json!({"generation":2})).await?;
        server.ready(2).await?;
        server.next(2,json!({"command":{"command_id":"read","sequence":4,"kind":"run","code":"read","timeout_seconds":5}})).await?;
        let read=server.finish("read").await?;
        assert_eq!(i64::from(read.generation),2);
        assert_eq!(read.result.output,"BLENDER-saved");
        server.next(2,json!({"stop":true})).await?;
        server.post("session/saves/upload").await?.reply(json!({"upload":null})).await?;
        let commit=server.post("session/saves/commit").await?;
        assert_eq!(commit.json()?.get("last_sequence"),Some(&json!(4)));
        commit.reply(json!({})).await?;
        server.end(End::Stopped).await
    }).await
}

#[tokio::test]
async fn stale_generation_never_runs_or_finishes() -> Test {
    exercise("ok",End::Crashed,async |server|{
        server.register(true).await?;
        server.scene(SCENE).await?;
        server.ready(1).await?;
        server.next(1,json!({"command":{"generation":2,"command_id":"stale","sequence":1,"kind":"run","code":"crash","timeout_seconds":5}})).await?;
        let end=server.post("end").await?;
        let body=end.json()?;
        assert_eq!(body.get("reason"),Some(&json!("crashed")));
        assert!(body.pointer("/report/message").and_then(serde_json::Value::as_str).is_some_and(|s|s.contains("stale")));
        end.reply(json!({})).await
    }).await
}

#[tokio::test]
async fn code_failure_is_redacted_and_does_not_restart_or_replay() -> Test {
    exercise("ok",End::Stopped,async |server|{
        server.register(true).await?;
        server.scene(SCENE).await?;
        server.ready(1).await?;
        server.next(1,json!({"command":{"command_id":"error","sequence":1,"kind":"run","code":"fail","timeout_seconds":5}})).await?;
        let request=server.post("session/commands/finish").await?;
        let body=request.json()?;
        assert_eq!(body.get("succeeded"),Some(&json!(false)));
        assert_eq!(body.pointer("/result/output"),Some(&json!("before failure")));
        assert!(!body.to_string().contains("hidden"));
        request.reply(json!({})).await?;
        server.next(1,json!({"command":{"command_id":"draw","sequence":2,"kind":"run","timeout_seconds":5,"preview":{"frames":[1]}}})).await?;
        let inline=server.post("session/commands/finish").await?;
        assert!(inline.json()?.pointer("/result/pictures/0/data").is_some());
        inline.bytes(413,b"{}").await?;
        let upload=server.post("session/pictures/upload").await?;
        let meta=upload.json()?;
        upload.reply(json!({"key":"pictures/retry.png","upload":server.signed()})).await?;
        server.put(&meta).await?;
        let stored=server.finish("draw").await?;
        assert!(matches!(stored.result.pictures.as_slice(),[PictureIn::Uploaded{..}]));
        server.next(1,json!({"stop":true})).await?;
        server.post("session/saves/upload").await?.reply(json!({"upload":null})).await?;
        server.post("session/saves/commit").await?.reply(json!({})).await?;
        server.end(End::Stopped).await
    }).await
}

async fn start(server: &mut Server) -> Test {
    server.register(true).await?;
    server.scene(SCENE).await?;
    server.ready(1).await
}

async fn stop_dirty(server: &Server) -> Test {
    server.next(1, json!({"stop":true})).await?;
    server
        .post("session/saves/upload")
        .await?
        .reply(json!({"upload":null}))
        .await?;
    server
        .post("session/saves/commit")
        .await?
        .reply(json!({}))
        .await?;
    server.end(End::Stopped).await
}

async fn draw(server: &Server, frames: &[u32]) -> Test {
    let command = json!({"command_id":"draw","sequence":1,"kind":"run","timeout_seconds":8,"preview":{"frames":frames}});
    server.next(1, json!({"command":command})).await
}

async fn failed_preview(server: &Server) -> Test<String> {
    let request = server.post("session/commands/finish").await?;
    let result: brender_protocol::worker::FinishCommandRequest =
        serde_json::from_slice(&request.body)?;
    assert!(!result.succeeded && !result.result.error.is_empty());
    assert_eq!(result.result.pictures.len(), 0);
    request.reply(json!({})).await?;
    stop_dirty(server).await?;
    Ok(result.result.error)
}

#[tokio::test]
async fn preview_cpu_and_test_flag_never_publish_on_gpu_worker() -> Test {
    for mode in ["cpu", "flag"] {
        exercise(mode, End::Stopped, async |server| {
            start(server).await?;
            draw(server, &[1]).await?;
            let error = failed_preview(server).await?;
            assert_eq!(error, "preview did not use the required GPU device");
            Ok(())
        })
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn runner_refusals_surface_redacted_details_and_cycles_hint() -> Test {
    exercise("refuse_render", End::Stopped, async |server| {
        start(server).await?;
        draw(server, &[1]).await?;
        let error = failed_preview(server).await?;
        assert_eq!(error, "render_failed: could not write [redacted]");
        assert!(!error.contains("secret.example"));
        assert_ne!(error, "Blender refused command");
        Ok(())
    })
    .await?;
    exercise("refuse_auth", End::Stopped, async |server| {
        start(server).await?;
        draw(server, &[1]).await?;
        let error = failed_preview(server).await?;
        assert!(!error.contains("topsecret"), "{error}");
        assert!(error.contains("[redacted]"), "{error}");
        Ok(())
    })
    .await?;
    exercise("wrong_engine", End::Stopped, async |server| {
        start(server).await?;
        draw(server, &[1]).await?;
        let error = failed_preview(server).await?;
        assert!(
            error.starts_with(
                "scene failed (WrongEngine): set bpy.context.scene.render.engine = 'CYCLES';"
            ),
            "{error}"
        );
        assert!(error.contains("scene uses BLENDER_EEVEE_NEXT"), "{error}");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn failed_overflow_upload_fails_only_command_and_late_quit_crash_keeps_stop() -> Test {
    exercise("quit_crash", End::Stopped, async |server| {
        start(server).await?;
        draw(server, &[1]).await?;
        server
            .post("session/commands/finish")
            .await?
            .bytes(413, b"{}")
            .await?;
        server
            .post("session/pictures/upload")
            .await?
            .bytes(413, b"{}")
            .await?;
        let error = failed_preview(server).await?;
        assert_eq!(error, "The preview could not be stored");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn interrupted_preview_can_recover_without_rejected_inline_data() -> Test {
    exercise("preview_crash", End::Stopped, async |server| {
        start(server).await?;
        draw(server, &[1, 2]).await?;
        let first = server.post("session/commands/interrupt").await?;
        assert!(first.json()?.pointer("/result/pictures/0/data").is_some());
        first.bytes(409, br#"{"code":"object_mismatch"}"#).await?;
        let retry = server.post("session/commands/interrupt").await?;
        assert_eq!(retry.json()?.pointer("/result/pictures"), Some(&json!([])));
        assert_eq!(retry.json()?.get("command_id"), Some(&json!("draw")));
        retry.reply(json!({"generation":2})).await?;
        server.ready(2).await?;
        server.next(2, json!({"stop":true})).await?;
        server.end(End::Stopped).await
    })
    .await
}

#[tokio::test]
async fn reopening_after_confirmed_save_never_marks_scene_unreadable() -> Test {
    exercise("reopen", End::Crashed, async |server| {
        start(server).await?;
        save(server).await?;
        let command = json!({
            "command_id":"crash", "sequence":3, "kind":"run", "code":"crash", "timeout_seconds":5
        });
        server.next(1, json!({"command":command})).await?;
        server
            .post("session/commands/interrupt")
            .await?
            .reply(json!({"generation":2}))
            .await?;
        server.end(End::Crashed).await
    })
    .await
}

#[tokio::test]
async fn late_dequeued_command_finishes_even_after_idle_deadline() -> Test {
    exercise("ok", End::Stopped, async |server| {
        let mut work = super::assignment(&server.url, true);
        *work.pointer_mut("/work/idle_seconds").ok_or("idle")? = json!(1);
        server.assign(work).await?;
        server.scene(SCENE).await?;
        server.ready(1).await?;
        let next = server.post("session/next").await?;
        tokio::time::sleep(std::time::Duration::from_millis(1150)).await;
        let command =
            json!({"command_id":"late","sequence":1,"kind":"run","code":"ok","timeout_seconds":5});
        next.reply(json!({"command":command})).await?;
        assert_eq!(server.finish("late").await?.result.output, "printed");
        server
            .post("session/next")
            .await?
            .reply(json!({"stop":true}))
            .await?;
        server
            .post("session/saves/upload")
            .await?
            .reply(json!({"upload":null}))
            .await?;
        server
            .post("session/saves/commit")
            .await?
            .reply(json!({}))
            .await?;
        server.end(End::Stopped).await
    })
    .await
}

#[tokio::test]
async fn hard_limit_during_dirty_command_reports_unsaved_changes() -> Test {
    exercise("ok", End::TimeLimit, async |server| {
        let mut work = super::assignment(&server.url, true);
        *work.get_mut("time_limit_seconds").ok_or("limit")? = json!(5);
        server.assign(work).await?;
        server.scene(SCENE).await?;
        server.ready(1).await?;
        let command = json!({
            "command_id":"timed", "sequence":1, "kind":"run", "code":"sleep", "timeout_seconds":10
        });
        server
            .post("session/next")
            .await?
            .reply(json!({"command":command}))
            .await?;
        server
            .post("session/commands/interrupt")
            .await?
            .reply(json!({"generation":2}))
            .await?;
        let end = server.post("end").await?;
        let message = json!("changes after the last save were lost");
        assert_eq!(end.json()?.pointer("/report/message"), Some(&message));
        end.reply(json!({})).await
    })
    .await
}
