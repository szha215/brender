use std::fs;

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    time::timeout,
};

use super::{HASH, LIMIT, Server, TIME, Test, finish, image, key, result};

pub(super) const SESSION: &str = "ses-bbbbbbbbbbbbbbbbbbbb";

pub(super) fn session(state: &str) -> Value {
    let workspace = "demo";
    json!({
        "project_id":workspace,"session_id":SESSION,"state":state,"pool":"east",
        "scene_sha256":HASH,"image":image(),"minutes":10,"generation":2,
        "cost":{"settled_nano_usd":53_000_000,"reserved_nano_usd":17_000_000},"cursor":"next","created_at":TIME,
        "last_save":{"scene_sha256":HASH,"save_id":"save","saved_at":TIME,"last_sequence":2}
    })
}

#[tokio::test]
async fn accepted_command_reports_id_before_poll_and_keeps_it_on_forbidden() -> Test {
    let server = Server::new().await?;
    for (kind, args) in [
        (
            "run",
            vec!["session", "run", SESSION, "--code", "pass", "--json"],
        ),
        ("save", vec!["session", "save", SESSION, "--json"]),
    ] {
        let mut child = server.start(&args)?;
        let route = format!("/v1/sessions/{SESSION}/commands");
        let post = server
            .accept(&format!("POST {route}?pictures=inline"))
            .await?;
        let body = post.json()?;
        let id = body.get("command_id").and_then(Value::as_str).ok_or("id")?;
        post.answer(
            201,
            json!({
                "command_id":id,"sequence":1,"generation":1,"kind":kind,
                "state":"pending","cursor":"next","submitted_at":TIME
            }),
        )
        .await?;
        let poll = server
            .accept(&format!(
                "GET {route}/{id}?wait_seconds=25&cursor=next&pictures=inline"
            ))
            .await?;
        let mut stderr = BufReader::new(child.stderr.take().ok_or("missing stderr")?);
        let mut line = String::new();
        timeout(LIMIT, stderr.read_line(&mut line)).await??;
        assert_eq!(line, format!("{id}\n"));
        child.stderr = Some(stderr.into_inner());
        poll.answer(403, json!({})).await?;
        let output = finish(child, 3).await?;
        let data: Value = serde_json::from_slice(&output.stdout)?;
        let hint = format!("brender session result {SESSION} {id}");
        assert_eq!(data.pointer("/error/code"), Some(&json!("auth_or_config")));
        assert_eq!(data.pointer("/error/session_id"), Some(&json!(SESSION)));
        assert_eq!(data.pointer("/error/command_id"), Some(&json!(id)));
        assert_eq!(data.pointer("/error/recovery"), Some(&json!(hint)));
        assert!(std::str::from_utf8(&output.stderr)?.contains(&hint));
    }
    Ok(())
}

#[tokio::test]
async fn accepted_session_preserves_status_hint_after_failed_poll() -> Test {
    let server = Server::new().await?;
    fs::write(server.root.path().join("scene.blend"), b"BLENDER")?;
    let child = server.start(&["session", "start", "scene.blend", "--json"])?;
    server
        .reply("POST /v1/scenes", json!({"state":"ready","sha256":HASH}))
        .await?;
    server
        .accept("POST /v1/sessions")
        .await?
        .answer(201, session("starting"))
        .await?;
    server
        .accept(&format!("GET /v1/sessions/{SESSION}?wait_seconds=25"))
        .await?
        .answer(403, json!({}))
        .await?;
    let output = finish(child, 3).await?;
    let data: Value = serde_json::from_slice(&output.stdout)?;
    let hint = format!("brender session status {SESSION}");
    assert_eq!(data.pointer("/error/session_id"), Some(&json!(SESSION)));
    assert_eq!(data.pointer("/error/recovery"), Some(&json!(hint)));
    assert!(std::str::from_utf8(&output.stderr)?.contains(&hint));
    Ok(())
}

async fn command(server: &Server, kind: &str) -> Test {
    let route = format!("/v1/sessions/{SESSION}/commands");
    let request = server
        .accept(&format!("POST {route}?pictures=inline"))
        .await?;
    let body = request.json()?;
    let id = body
        .get("command_id")
        .and_then(Value::as_str)
        .ok_or("missing command ID")?;
    assert_eq!(body.get("generation"), Some(&json!(2)));
    assert_eq!(body.get("kind"), Some(&json!(kind)));
    if kind == "run" {
        assert_eq!(body.get("code"), Some(&json!("print(123)")));
        assert_eq!(body.pointer("/preview/frames"), Some(&json!([8])));
        assert_eq!(body.pointer("/preview/render/width"), Some(&json!(320)));
        assert_eq!(body.pointer("/preview/render/samples"), Some(&json!(5)));
    } else {
        assert_eq!(body.get("code"), Some(&json!("")));
    }
    let answer = |state| {
        json!({"command_id":id, "generation":2, "sequence":2,
        "kind":kind, "state":state, "submitted_at":TIME, "cursor":"next","output":format!("123 {}",key()),
        "scene_sha256":HASH})
    };
    request.answer(201, answer("pending")).await?;
    server
        .reply(
            &format!("GET {route}/{id}?wait_seconds=25&cursor=next&pictures=inline"),
            answer("done"),
        )
        .await
}

#[tokio::test]
async fn session_lifecycle_preserves_generation_and_downloads_confirmed_save() -> Test {
    let server = Server::new().await?;
    let route = format!("/v1/sessions/{SESSION}");
    fs::write(server.root.path().join("scene.blend"), b"BLENDER")?;
    fs::write(server.root.path().join("code.py"), "print(123)")?;
    open(&server).await?;
    run_and_save(&server).await?;
    let status = server.start(&["session", "status", SESSION, "--compact"])?;
    server
        .reply(&format!("GET {route}"), session("ready"))
        .await?;
    assert_eq!(result(status, 0).await?.get("generation"), Some(&json!(2)));
    stop(&server, &route).await
}

async fn open(server: &Server) -> Test {
    let start = server.start(&[
        "session",
        "start",
        "scene.blend",
        "--pool",
        "east",
        "--allow-scripts",
        "--minutes",
        "15",
        "--label",
        "test-render",
        "--compact",
    ])?;
    server
        .reply("POST /v1/scenes", json!({"state":"ready","sha256":HASH}))
        .await?;
    let request = server.accept("POST /v1/sessions").await?;
    let body = request.json()?;
    assert_eq!(body.get("pool"), Some(&json!("east")));
    assert_eq!(body.get("minutes"), Some(&json!(15)));
    assert_eq!(body.get("label"), Some(&json!("test-render")));
    assert_eq!(body.get("allow_scripts"), Some(&json!(true)));
    assert_eq!(body.get("scene_sha256"), Some(&json!(HASH)));
    request.answer(201, session("starting")).await?;
    server
        .reply(
            &format!("GET /v1/sessions/{SESSION}?wait_seconds=25"),
            session("ready"),
        )
        .await?;
    assert_eq!(
        result(start, 0).await?.get("session_id"),
        Some(&json!(SESSION))
    );
    Ok(())
}

async fn run_and_save(server: &Server) -> Test {
    let run = server.start(&[
        "session",
        "run",
        SESSION,
        "--generation",
        "2",
        "--code-file",
        "code.py",
        "--preview-frame",
        "8",
        "--resolution",
        "320x180",
        "--samples",
        "5",
        "--compact",
    ])?;
    command(server, "run").await?;
    assert_eq!(
        result(run, 0).await?.get("output"),
        Some(&json!("123 [redacted]"))
    );
    let save = server.start(&["session", "save", SESSION, "--generation", "2", "--json"])?;
    command(server, "save").await?;
    assert_eq!(
        result(save, 0).await?.get("scene_sha256"),
        Some(&json!(HASH))
    );
    Ok(())
}

async fn stop(server: &Server, route: &str) -> Test {
    let stop = server.start(&[
        "session",
        "stop",
        SESSION,
        "--download-to",
        "saved/final.blend",
        "--compact",
    ])?;
    server
        .reply(&format!("POST {route}/stop"), session("ended"))
        .await?;
    server
        .reply(
            &format!("GET {route}/commands?after_sequence=1&limit=20"),
            json!({"commands":[]}),
        )
        .await?;
    server
        .reply(
            &format!("GET /v1/scenes/{HASH}"),
            json!({"state":"ready","sha256":HASH,
        "download":{"url":format!("{}/saved?signature=secret",server.url), "size":7, "md5":"c91785bda755554a948210818b059bd4"}}),
        )
        .await?;
    server
        .accept("GET /saved?signature=secret")
        .await?
        .bytes(200, b"BLENDER")
        .await?;
    let path = "saved/final.blend";
    assert_eq!(
        result(stop, 0).await?.get("downloaded_to"),
        Some(&json!(path))
    );
    assert_eq!(fs::read(server.root.path().join(path))?, b"BLENDER");
    Ok(())
}

#[tokio::test]
async fn preview_fetches_verified_files_without_exposing_inline_data_or_code() -> Test {
    let server = Server::new().await?;
    let child = server.start(&[
        "session",
        "run",
        SESSION,
        "--code",
        "print(1)",
        "--preview-frame",
        "1",
        "--compact",
    ])?;
    let request = server
        .accept(&format!(
            "POST /v1/sessions/{SESSION}/commands?pictures=inline"
        ))
        .await?;
    let body = request.json()?;
    assert_eq!(body.get("code"), Some(&json!("print(1)")));
    assert_eq!(body.get("generation"), Some(&json!(1)));
    request.answer(200,json!({
        "command_id":body.get("command_id"),"sequence":1,"generation":1,
        "kind":"run","state":"done","code":"print(1)","cursor":"done","submitted_at":TIME,
        "pictures":[{"name":"render.jpg","download":server.download("preview"),"data":"YWJj"}]
    })).await?;
    let data = result(child, 0).await?;
    assert!(data.get("code").is_none() && data.get("pictures").is_none());
    let file = format!("{SESSION}/1-render.jpg");
    assert_eq!(data.get("files"), Some(&json!([file])));
    assert_eq!(fs::read(server.root.path().join(file))?, b"abc");
    Ok(())
}

#[tokio::test]
async fn broken_and_existing_pictures_do_not_drop_later_inline_or_signed_previews() -> Test {
    let server = Server::new().await?;
    let dir = server.root.path().join(SESSION);
    fs::create_dir(&dir)?;
    fs::write(dir.join("1-existing.jpg"), b"keep")?;
    let child = server.start(&["session", "result", SESSION, "render", "--compact"])?;
    server
        .reply(
            &format!("GET /v1/sessions/{SESSION}/commands/render?wait_seconds=25&pictures=inline"),
            json!({"command_id":"render","generation":1,"sequence":1,"state":"done",
            "kind":"run","submitted_at":TIME,"cursor":"done","pictures":[
                {"name":"bad.jpg","download":server.download("unused"),"data":"YWJk"},
                {"name":"existing.jpg","download":server.download("unused"),"data":"YWJj"},
                {"name":"ok.jpg","download":server.download("unused"),"data":"YWJj"},
                {"name":"large.jpg","download":server.download("signed")}
            ]}),
        )
        .await?;
    server
        .accept("GET /signed?signature=secret")
        .await?
        .bytes(200, b"abc")
        .await?;
    let out = finish(child, 1).await?;
    let data: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        std::str::from_utf8(&out.stderr)?
            .matches("picture download failed")
            .count(),
        2
    );
    assert_eq!(
        data.get("files"),
        Some(&json!([
            format!("{SESSION}/1-ok.jpg"),
            format!("{SESSION}/1-large.jpg")
        ]))
    );
    assert!(!dir.join("1-bad.jpg").try_exists()?);
    assert_eq!(fs::read(dir.join("1-existing.jpg"))?, b"keep");
    assert_eq!(fs::read(dir.join("1-ok.jpg"))?, b"abc");
    assert_eq!(fs::read(dir.join("1-large.jpg"))?, b"abc");
    Ok(())
}

#[tokio::test]
async fn failed_command_only_needs_result_recovery_for_missing_pictures() -> Test {
    let server = Server::new().await?;
    let hint = format!("brender session result {SESSION} render");
    for pictures in [
        vec![],
        vec![json!({"name":"preview.jpg","download":server.download("preview")})],
    ] {
        let child = server.start(&["session", "result", SESSION, "render", "--compact"])?;
        server.reply(
            &format!("GET /v1/sessions/{SESSION}/commands/render?wait_seconds=25&pictures=inline"),
            json!({"command_id":"render","generation":1,"sequence":1,"state":"failed",
                "kind":"run","submitted_at":TIME,"cursor":"done","error":"script failed","pictures":pictures}),
        ).await?;
        if !pictures.is_empty() {
            server
                .accept("GET /preview?signature=secret")
                .await?
                .bytes(200, b"bad")
                .await?;
        }
        let out = finish(child, 1).await?;
        let data: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(data.get("error"), Some(&json!("script failed")));
        assert_eq!(
            std::str::from_utf8(&out.stderr)?.contains(&hint),
            !pictures.is_empty()
        );
        assert_eq!(
            data.get("recovery").cloned(),
            (!pictures.is_empty()).then(|| json!(hint))
        );
    }
    Ok(())
}

#[tokio::test]
async fn preview_failure_keeps_completed_output_and_result_can_recover_it() -> Test {
    let server = Server::new().await?;
    let child = server.start(&[
        "session",
        "run",
        SESSION,
        "--render",
        "1,3-4",
        "--camera",
        "Main",
        "--id",
        "render",
        "--compact",
    ])?;
    let route = format!("/v1/sessions/{SESSION}/commands");
    let post = server
        .accept(&format!("POST {route}?pictures=inline"))
        .await?;
    let body = post.json()?;
    assert_eq!(body.pointer("/preview/frames"), Some(&json!([1, 3, 4])));
    assert_eq!(body.pointer("/preview/render/camera"), Some(&json!("Main")));
    let answer = json!({
        "command_id":"render","sequence":4,"generation":1,"kind":"run","state":"done",
        "output":"finished","error":"warning","cursor":"done","submitted_at":TIME,
        "pictures":[{"name":"preview.jpg","download":server.download("preview")}]
    });
    post.answer(200, answer.clone()).await?;
    let request = "GET /preview?signature=secret";
    server.accept(request).await?.bytes(200, b"bad").await?;
    let out = finish(child, 1).await?;
    let data: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(data.get("output"), Some(&json!("finished")));
    assert_eq!(data.get("error"), Some(&json!("warning")));
    assert_eq!(data.get("sequence"), Some(&json!(4)));
    assert_eq!(data.get("generation"), Some(&json!(1)));
    assert!(
        std::str::from_utf8(&out.stderr)?
            .contains(&format!("brender session result {SESSION} render"))
    );
    recover_preview(&server, answer).await
}

async fn recover_preview(server: &Server, answer: Value) -> Test {
    let route = format!("/v1/sessions/{SESSION}/commands");
    let request = "GET /preview?signature=secret";
    let args = [
        "session",
        "result",
        SESSION,
        "render",
        "--to",
        "images",
        "--compact",
    ];
    let retry = server.start(&args)?;
    server
        .reply(
            &format!("GET {route}/render?wait_seconds=25&pictures=inline"),
            answer,
        )
        .await?;
    server.accept(request).await?.bytes(200, b"abc").await?;
    let data = result(retry, 0).await?;
    assert_eq!(data.get("files"), Some(&json!(["images/4-preview.jpg"])));
    assert_eq!(
        fs::read(server.root.path().join("images/4-preview.jpg"))?,
        b"abc"
    );
    Ok(())
}

#[tokio::test]
async fn oversized_code_file_fails_before_submission_even_at_a_utf8_boundary() -> Test {
    let server = Server::new().await?;
    let mut content = "a".repeat(brender_protocol::MAX_CODE_BYTES);
    content.push('線');
    fs::write(server.root.path().join("large.py"), content)?;
    let child = server.start(&["session", "run", SESSION, "--code-file", "large.py"])?;
    let output = finish(child, 3).await?;
    assert!(std::str::from_utf8(&output.stderr)?.contains("code exceeds 256 KiB"));
    Ok(())
}

fn summary(kind: &str, sequence: i64) -> Value {
    json!({"command_id":"checkpoint","generation":2,"kind":kind,"state":"done",
        "sequence":sequence,"submitted_at":TIME,"started_at":TIME,"cursor":"saved"})
}

async fn stop_with_history(
    server: &Server,
    answer: Value,
    commands: Value,
) -> Test<tokio::process::Child> {
    let child = server.start(&[
        "session",
        "stop",
        SESSION,
        "--download-to",
        "final.blend",
        "--compact",
    ])?;
    let after = if answer.get("last_save").is_none_or(Value::is_null) {
        0
    } else if answer.get("message").is_some() {
        2
    } else {
        1
    };
    let route = format!("/v1/sessions/{SESSION}");
    server.reply(&format!("POST {route}/stop"), answer).await?;
    server
        .reply(
            &format!("GET {route}/commands?after_sequence={after}&limit=20"),
            json!({"commands":commands}),
        )
        .await?;
    Ok(child)
}

#[tokio::test]
async fn lost_and_unsaved_changes_never_publish_an_old_save_as_final() -> Test {
    let server = Server::new().await?;
    for (state, commands, expected) in [
        ("lost", json!([]), "Session lost"),
        ("ended", json!([summary("run", 3)]), "Commands ran after"),
    ] {
        let mut answer = session(state);
        answer
            .as_object_mut()
            .ok_or("session")?
            .insert("message".into(), json!("missing asset"));
        let child = stop_with_history(&server, answer, commands.clone()).await?;
        let out = finish(child, 1).await?;
        let stderr = std::str::from_utf8(&out.stderr)?;
        assert!(stderr.contains("missing asset") && stderr.contains(expected));
        let data: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(data.pointer("/last_save/scene_sha256"), Some(&json!(HASH)));
        assert_eq!(
            data.pointer("/commands/0/sequence"),
            commands.pointer("/0/sequence")
        );
        assert!(data.get("downloaded_to").is_none());
        assert!(!server.root.path().join("final.blend").exists());
    }
    Ok(())
}

#[tokio::test]
async fn failed_download_preserves_stop_and_packing_warning_then_scene_download_recovers() -> Test {
    let server = Server::new().await?;
    let save = summary("save", 2);
    let stop = stop_with_history(&server, session("ended"), json!([save])).await?;
    let mut warning = save;
    warning
        .as_object_mut()
        .ok_or("save")?
        .insert("output".into(), json!(format!("packing failed {}", key())));
    server
        .reply(
            &format!("GET /v1/sessions/{SESSION}/commands/checkpoint"),
            warning,
        )
        .await?;
    let route = format!("GET /v1/scenes/{HASH}");
    server.accept(&route).await?.answer(404, json!({})).await?;
    let output = finish(stop, 1).await?;
    let stderr = std::str::from_utf8(&output.stderr)?;
    assert!(
        stderr.contains("packing failed")
            && stderr.contains(&format!("brender scene download {HASH} --to"))
    );
    let data: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(data.get("state"), Some(&json!("ended")));
    assert_eq!(data.pointer("/last_save/scene_sha256"), Some(&json!(HASH)));
    assert_eq!(data.get("commands"), Some(&json!([])));
    assert_eq!(
        data.get("download_error"),
        Some(&json!("resource not found"))
    );
    let child = server.start(&[
        "scene",
        "download",
        HASH,
        "--to",
        "final.blend",
        "--compact",
    ])?;
    server.reply(&route,json!({"state":"ready","sha256":HASH,
        "download":{"url":format!("{}/saved?signature=secret",server.url),"size":7,"md5":"c91785bda755554a948210818b059bd4"}})).await?;
    server
        .accept("GET /saved?signature=secret")
        .await?
        .bytes(200, b"BLENDER")
        .await?;
    let data = result(child, 0).await?;
    assert_eq!(data.get("file"), Some(&json!("final.blend")));
    assert!(data.get("download").is_none() && data.get("upload").is_none());
    assert_eq!(
        fs::read(server.root.path().join("final.blend"))?,
        b"BLENDER"
    );
    Ok(())
}

#[tokio::test]
async fn stop_without_a_save_keeps_the_terminal_answer_and_history() -> Test {
    let server = Server::new().await?;
    let mut answer = session("ended");
    *answer.get_mut("last_save").ok_or("save")? = Value::Null;
    let child = stop_with_history(&server, answer, json!([])).await?;
    let data = result(child, 1).await?;
    assert_eq!(data.get("state"), Some(&json!("ended")));
    assert_eq!(data.get("commands"), Some(&json!([])));
    assert_eq!(
        data.get("download_error"),
        Some(&json!("No confirmed save is available to download"))
    );
    assert_eq!(
        data.get("recovery"),
        Some(&json!("brender scene download <sha256> --to <FILE>"))
    );
    Ok(())
}

#[tokio::test]
async fn destination_conflicts_are_rejected_before_sending_stop() -> Test {
    let server = Server::new().await?;
    let path = server.root.path().join("saved.blend");
    fs::write(&path, b"keep")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("saved.blend", server.root.path().join("link"))?;
    for args in [
        &["saved.blend"][..],
        &[".", "--overwrite"],
        #[cfg(unix)]
        &["link", "--overwrite"],
    ] {
        let child = server.start(
            &[
                &["session", "stop", SESSION, "--json", "--download-to"][..],
                args,
            ]
            .concat(),
        )?;
        let data = tokio::select! {
            output = result(child, 1) => output?,
            _ = server.listener.accept() => return Err("stop request sent despite conflict".into()),
        };
        assert_eq!(
            data.pointer("/error/message"),
            Some(&json!("destination exists"))
        );
    }
    assert_eq!(fs::read(path)?, b"keep");
    Ok(())
}

#[tokio::test]
async fn accepted_stop_survives_a_failed_poll_or_history_read() -> Test {
    let server = Server::new().await?;
    let route = format!("/v1/sessions/{SESSION}");
    for (state, next, warning) in [
        ("busy", "?cursor=next&wait_seconds=25", "still stopping"),
        (
            "ended",
            "/commands?after_sequence=1&limit=20",
            "Could not verify",
        ),
    ] {
        let child = server.start(&[
            "session",
            "stop",
            SESSION,
            "--download-to",
            "out.blend",
            "--compact",
        ])?;
        server
            .reply(&format!("POST {route}/stop"), session(state))
            .await?;
        server
            .accept(&format!("GET {route}{next}"))
            .await?
            .answer(404, json!({}))
            .await?;
        let out = finish(child, 1).await?;
        let data: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(data.get("state"), Some(&json!(state)));
        assert_eq!(data.pointer("/last_save/scene_sha256"), Some(&json!(HASH)));
        assert!(std::str::from_utf8(&out.stderr)?.contains(warning));
        if state == "busy" {
            assert_eq!(
                data.get("download_error"),
                Some(&json!("Session is still stopping"))
            );
        }
        assert!(!server.root.path().join("out.blend").exists());
    }
    Ok(())
}

#[tokio::test]
async fn list_and_status_skip_closed_sessions_and_fetch_missing_costs() -> Test {
    let server = Server::new().await?;
    for action in ["list", "status"] {
        let child = server.start(&["session", action])?;
        server
            .reply(
                "GET /v1/sessions",
                json!({"sessions":[session("ended")],"next_page":"b"}),
            )
            .await?;
        let mut summary = session("ready");
        if action == "list" {
            summary.as_object_mut().ok_or("summary")?.remove("cost");
        }
        server
            .reply("GET /v1/sessions?page=b", json!({"sessions":[summary]}))
            .await?;
        if action == "list" {
            server
                .reply(&format!("GET /v1/sessions/{SESSION}"), session("ready"))
                .await?;
        }
        let out = finish(child, 0).await?;
        let text = std::str::from_utf8(&out.stdout)?;
        assert!(text.contains(SESSION) && text.contains("east") && text.contains("ready"));
        assert!(!text.contains("ended"));
        assert!(text.contains("$0.053 settled") && text.contains("$0.017 reserved"));
    }
    Ok(())
}

#[tokio::test]
async fn missing_cost_lookup_keeps_the_summary_only_on_not_found() -> Test {
    let server = Server::new().await?;
    let mut summary = session("busy");
    summary.as_object_mut().ok_or("summary")?.remove("cost");
    let mut next = session("ready");
    let second = "ses-cccccccccccccccccccc";
    *next.get_mut("session_id").ok_or("id")? = json!(second);
    for (status, exit) in [(404, 0), (403, 3)] {
        let child = server.start(&["session", "list"])?;
        server
            .reply("GET /v1/sessions", json!({"sessions":[summary,next]}))
            .await?;
        server
            .accept(&format!("GET /v1/sessions/{SESSION}"))
            .await?
            .answer(status, json!({}))
            .await?;
        let out = finish(child, exit).await?;
        if status == 404 {
            let text = std::str::from_utf8(&out.stdout)?;
            assert!(text.contains(&format!("{SESSION}  busy  pool east  cost unavailable")));
            assert!(text.contains(&format!("{second}  ready  pool east  $0.053 settled")));
        } else {
            assert!(std::str::from_utf8(&out.stderr)?.contains("permission denied"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn start_reuses_stored_hash_and_stop_reports_final_cost() -> Test {
    let server = Server::new().await?;
    let child = server.start(&["session", "start", HASH, "--quiet"])?;
    let post = server.accept("POST /v1/sessions").await?;
    assert_eq!(post.json()?.get("scene_sha256"), Some(&json!(HASH)));
    post.answer(201, session("ready")).await?;
    assert_eq!(
        finish(child, 0).await?.stderr,
        format!("{SESSION}\n").as_bytes()
    );
    let child = server.start(&["session", "status", SESSION])?;
    let route = format!("/v1/sessions/{SESSION}");
    server
        .reply(&format!("GET {route}"), session("ready"))
        .await?;
    let out = finish(child, 0).await?;
    assert!(std::str::from_utf8(&out.stdout)?.contains("$0.017 reserved"));
    let child = server.start(&["session", "stop", SESSION])?;
    server
        .reply(&format!("POST {route}/stop"), session("ended"))
        .await?;
    server
        .reply(
            &format!("GET {route}/commands?after_sequence=1&limit=20"),
            json!({"commands":[]}),
        )
        .await?;
    let out = finish(child, 0).await?;
    let text = std::str::from_utf8(&out.stdout)?;
    assert!(text.contains("$0.053 settled") && !text.contains("reserved"));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn previews_follow_parent_links_but_refuse_linked_destinations() -> Test {
    use std::os::unix::fs::symlink;
    let server = Server::new().await?;
    let root = server.root.path();
    fs::create_dir(root.join("other"))?;
    symlink("other", root.join("symlink_parent"))?;
    symlink("other", root.join("out_link"))?;
    symlink("other/out", root.join("1-render.jpg"))?;
    symlink("other/out", root.join("1-signed.jpg"))?;
    let nested = "symlink_parent/sub/out";
    for dest in [".", "out_link", "out_link/", nested] {
        let child = server.start(&["session", "result", SESSION, "render", "--to", dest])?;
        server
            .reply(
                &format!(
                    "GET /v1/sessions/{SESSION}/commands/render?wait_seconds=25&pictures=inline"
                ),
                json!({"command_id":"render","generation":1,"sequence":1,"state":"done",
                "kind":"run","submitted_at":TIME,"cursor":"done","pictures":[
                    {"name":"render.jpg","download":server.download("unused"),"data":"YWJj"},
                    {"name":"signed.jpg","download":server.download("signed")}
                ]}),
            )
            .await?;
        if dest == nested {
            server
                .accept("GET /signed?signature=secret")
                .await?
                .bytes(200, b"abc")
                .await?;
            finish(child, 0).await?;
            for name in ["1-render.jpg", "1-signed.jpg"] {
                assert_eq!(fs::read(root.join("other/sub/out").join(name))?, b"abc");
            }
        } else {
            let out = finish(child, 1).await?;
            assert_eq!(
                std::str::from_utf8(&out.stderr)?
                    .matches("destination exists")
                    .count(),
                2
            );
            assert_eq!(fs::read_dir(root.join("other"))?.count(), 0);
        }
    }
    assert!(root.join("1-render.jpg").is_symlink());
    assert!(root.join("1-signed.jpg").is_symlink());
    Ok(())
}

#[tokio::test]
async fn start_blank_uploads_built_in_cycles_scene() -> Test {
    const BLANK_HASH: &str = "6a91bef812c88d317829322b43a3a14ae047167760d07682bc1e8c00093f605e";
    let server = Server::new().await?;
    let child = server.start(&["session", "start", "--blank", "--compact"])?;
    let plan = server.accept("POST /v1/scenes/chunks/plan").await?;
    assert_eq!(plan.json()?.get("sha256"), Some(&json!(BLANK_HASH)));
    plan.answer(
        200,
        json!({"status":"ready","sha256":BLANK_HASH,"missing":[]}),
    )
    .await?;
    let post = server.accept("POST /v1/sessions").await?;
    assert_eq!(post.json()?.get("scene_sha256"), Some(&json!(BLANK_HASH)));
    post.answer(201, session("ready")).await?;
    assert_eq!(
        result(child, 0).await?.get("session_id"),
        Some(&json!(SESSION))
    );
    Ok(())
}

#[tokio::test]
async fn session_run_supports_webp_jpg_png_formats_and_rejects_exr() -> Test {
    let server = Server::new().await?;
    for (flag, wire) in [("webp", "webp"), ("jpg", "jpeg"), ("png", "png")] {
        let child = server.start(&[
            "session",
            "run",
            SESSION,
            "--render",
            "1",
            "--format",
            flag,
            "--id",
            "fmt-run",
            "--compact",
        ])?;
        let post = server
            .accept(&format!(
                "POST /v1/sessions/{SESSION}/commands?pictures=inline"
            ))
            .await?;
        assert_eq!(
            post.json()?.pointer("/preview/render/format"),
            Some(&json!(wire))
        );
        post.answer(
            200,
            json!({"command_id":"fmt-run","generation":1,"sequence":1,"state":"done",
            "kind":"run","submitted_at":TIME,"cursor":"done","pictures":[]}),
        )
        .await?;
        let data = result(child, 0).await?;
        assert_eq!(data.get("state"), Some(&json!("done")));
    }
    for raw in ["exr", "EXR"] {
        let bad = server.start(&["session", "run", SESSION, "--render", "1", "--format", raw])?;
        let out = finish(bad, 3).await?;
        assert!(std::str::from_utf8(&out.stderr)?.contains(
            "exr is only supported for batch renders (use 'brender submit --format exr'); previews support png, jpg, or webp"
        ));
    }
    let unknown = server.start(&[
        "session", "run", SESSION, "--render", "1", "--format", "avif",
    ])?;
    let out = finish(unknown, 3).await?;
    assert!(std::str::from_utf8(&out.stderr)?.contains("expected png, jpg, or webp"));
    Ok(())
}
