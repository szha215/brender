use std::fs;

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    time::timeout,
};

use super::{ABC, HASH, LIMIT, Server, TIME, Test, finish, image, pools, result};

const JOB: &str = "job-aaaaaaaaaaaaaaaaaaaa";

fn job(state: &str) -> Value {
    let workspace = "demo";
    json!({
        "job_id": JOB,"project_id":workspace, "state":state, "pool":"east", "scene_sha256":HASH, "format":"png",
        "image":image(), "frames":{"total":1,"done":i32::from(state=="succeeded"),"failed":0,"skipped":0},
        "cost":{"settled_nano_usd":53_000_000,"reserved_nano_usd":17_000_000},
        "created_at":TIME, "cursor":"next", "files_until":TIME
    })
}

async fn upload(server: &Server) -> Test {
    let announce = server.accept("POST /v1/scenes").await?;
    assert_eq!(
        announce.json()?,
        json!({"sha256":HASH,"size":7,"md5":"c91785bda755554a948210818b059bd4"})
    );
    announce
        .answer(
            200,
            json!({
                "sha256":HASH,"state":"uploading",
                "upload":{"url":format!("{}/put?signature=secret",server.url),"headers":{}}
            }),
        )
        .await?;
    let put = server.accept("PUT /put?signature=secret").await?;
    assert_eq!(put.body, b"BLENDER");
    put.bytes(200, b"").await?;
    server
        .reply(
            &format!("POST /v1/scenes/{HASH}/confirm"),
            json!({"sha256":HASH,"state":"ready"}),
        )
        .await
}

async fn download(server: &Server, bytes: &[u8]) -> Test {
    server
        .reply(&format!("GET /v1/jobs/{JOB}"), job("succeeded"))
        .await?;
    let manifest = format!(
        r#"{{"version":1,"job_id":"{JOB}","outcome":"succeeded","scene_sha256":"{HASH}","frames":[{{"number":1,"state":"done","object":{{"size":3,"md5":"{ABC}"}}}}]}}"#
    );
    server.reply(&format!("GET /v1/jobs/{JOB}/manifest"),
        json!({"url":format!("{}/manifest",server.url),"size":253,"md5":"8418c5ac1c30f3c00cdfdfa4c8ca51c9"})).await?;
    server
        .accept("GET /manifest")
        .await?
        .bytes(200, manifest.as_bytes())
        .await?;
    server
        .reply(
            &format!("GET /v1/jobs/{JOB}/frames"),
            json!({"frames":[{"number":1,"state":"done","download":server.download("frame")}]}),
        )
        .await?;
    server
        .accept("GET /frame?signature=secret")
        .await?
        .bytes(200, bytes)
        .await
}

#[tokio::test]
async fn submit_resolves_preset_and_prints_id_before_wait_then_verifies_files() -> Test {
    let server = Server::new().await?;
    fs::write(server.root.path().join("scene.blend"), b"BLENDER")?;
    fs::write(
        server.root.path().join("brender.toml"),
        "[targets]\ndraw = ['east', 'west']\n",
    )?;
    let mut child = server.start(&[
        "submit",
        "scene.blend",
        "--on",
        "draw",
        "--wait",
        "--to",
        "out",
        "--compact",
        "--config",
        "brender.toml",
        "--resolution",
        "640x480",
        "--samples",
        "4",
        "--camera",
        "Main",
        "--allow-scripts",
    ])?;
    server.reply("GET /v1/pools", pools()).await?;
    upload(&server).await?;
    submit_job(&server).await?;
    let mut stderr = BufReader::new(child.stderr.take().ok_or("missing stderr")?);
    let mut line = String::new();
    timeout(LIMIT, stderr.read_line(&mut line)).await??;
    assert_eq!(line, format!("{JOB}\n"));
    let mut finished = job("succeeded");
    *finished.get_mut("cursor").ok_or("cursor")? = json!("initial");
    server
        .reply(&format!("GET /v1/jobs/{JOB}?wait_seconds=25"), finished)
        .await?;
    download(&server, b"abc").await?;
    let output = finish(child, 0).await?;
    assert_eq!(stderr.read_line(&mut line).await?, 0);
    let text = std::str::from_utf8(&output.stdout)?;
    assert_eq!(text.lines().count(), 1);
    let data: Value = serde_json::from_str(text)?;
    assert_eq!(data.get("job_id"), Some(&json!(JOB)));
    assert_eq!(data.get("cursor"), Some(&json!("next")));
    assert_eq!(data.get("files"), Some(&json!(["out/frame_0001.png"])));
    assert_eq!(
        fs::read(server.root.path().join("out/frame_0001.png"))?,
        b"abc"
    );
    Ok(())
}

#[tokio::test]
async fn accepted_job_recovers_from_poll_and_download_errors_without_resubmitting() -> Test {
    for (action, exit) in [("wait", 3), ("download", 1)] {
        let server = Server::new().await?;
        fs::write(server.root.path().join("scene.blend"), b"BLENDER")?;
        let path = server.root.path().join("out/frame_0001.png");
        fs::create_dir(server.root.path().join("out"))?;
        fs::write(&path, b"old")?;
        let child = server.start(&[
            "submit",
            "scene.blend",
            "--wait",
            "--to",
            "out",
            "--overwrite",
            "--json",
        ])?;
        server
            .reply("POST /v1/scenes", json!({"state":"ready","sha256":HASH}))
            .await?;
        server
            .accept("POST /v1/jobs")
            .await?
            .answer(201, job("queued"))
            .await?;
        let poll = server
            .accept(&format!("GET /v1/jobs/{JOB}?wait_seconds=25"))
            .await?;
        if action == "wait" {
            poll.answer(403, json!({})).await?;
        } else {
            poll.answer(200, job("succeeded")).await?;
            server
                .accept(&format!("GET /v1/jobs/{JOB}"))
                .await?
                .answer(404, json!({}))
                .await?;
        }
        let output = finish(child, exit).await?;
        let data: Value = serde_json::from_slice(&output.stdout)?;
        let hint = data
            .pointer("/error/recovery")
            .and_then(Value::as_str)
            .ok_or("missing hint")?;
        assert_eq!(data.pointer("/error/job_id"), Some(&json!(JOB)));
        assert_eq!(hint, format!("brender {action} {JOB} --to out --overwrite"));
        assert!(std::str::from_utf8(&output.stderr)?.contains(hint));
        let resume = server.start(&hint.split_whitespace().skip(1).collect::<Vec<_>>())?;
        if action == "wait" {
            server
                .reply(
                    &format!("GET /v1/jobs/{JOB}?wait_seconds=25"),
                    job("succeeded"),
                )
                .await?;
        }
        download(&server, b"abc").await?;
        finish(resume, 0).await?;
        assert_eq!(fs::read(path)?, b"abc");
    }
    Ok(())
}

async fn submit_job(server: &Server) -> Test {
    let submit = server.accept("POST /v1/jobs").await?;
    let body = submit.json()?;
    assert_eq!(body.get("pool"), Some(&json!("east")));
    assert_eq!(body.get("scene_sha256"), Some(&json!(HASH)));
    assert_eq!(body.get("frames"), Some(&json!([1])));
    assert_eq!(
        body.get("render"),
        Some(&json!({"width":640,"height":480,"samples":4,"camera":"Main","format":"png"}))
    );
    assert_eq!(body.get("allow_scripts"), Some(&json!(true)));
    submit.answer(201, job("queued")).await
}

#[tokio::test]
async fn corrupt_frame_cannot_replace_an_existing_file() -> Test {
    let server = Server::new().await?;
    let path = server.root.path().join("frame_0001.png");
    fs::write(&path, b"published")?;
    let child = server.start(&["download", JOB, "--to", ".", "--overwrite", "--compact"])?;
    download(&server, b"bad").await?;
    let error = result(child, 1).await?;
    assert_eq!(
        error.pointer("/error/message"),
        Some(&json!("file identity, size or checksum mismatch"))
    );
    assert_eq!(fs::read(path)?, b"published");
    Ok(())
}

#[tokio::test]
async fn ambiguity_reports_exact_candidates_before_upload_and_conflicts_are_usage_errors() -> Test {
    let server = Server::new().await?;
    let child = server.start(&["submit", "scene.blend", "--on", "gcp"])?;
    server.reply("GET /v1/pools", pools()).await?;
    let answer = finish(child, 3).await?;
    assert_eq!(
        answer.stderr,
        b"brender: ambiguous target 'gcp', matching pools west, east\n"
    );
    for args in [
        &["--on", "east", "--auto"][..],
        &["--pool", "east", "--on", "west"],
        &["--on", "gcp", "--region", "east"],
        &["--on", "gcp", "--gpu", "l4"],
        &["--pool", "east", "--gpu", "l4"],
        &["--to", "out"],
    ] {
        let child = server.start(&[&["submit", "scene.blend"][..], args].concat())?;
        let output = finish(child, 3).await?;
        assert!(std::str::from_utf8(&output.stderr)?.contains("Usage:"));
    }
    Ok(())
}

#[tokio::test]
async fn cancellation_is_successful_but_waiting_for_cancelled_work_fails() -> Test {
    let server = Server::new().await?;
    let route = format!("/v1/jobs/{JOB}");
    for (command, request, state, code) in [
        ("status", format!("GET {route}"), "running", 0),
        ("status", format!("GET {route}"), "failed", 1),
        ("cancel", format!("POST {route}/cancel"), "cancelled", 0),
        (
            "wait",
            format!("GET {route}?wait_seconds=25"),
            "cancelled",
            1,
        ),
    ] {
        let child = server.start(&[command, JOB, "--compact"])?;
        server.reply(&request, job(state)).await?;
        assert_eq!(result(child, code).await?.get("state"), Some(&json!(state)));
    }
    Ok(())
}

#[tokio::test]
async fn retry_preserves_parent_by_default_and_sends_only_explicit_overrides() -> Test {
    let server = Server::new().await?;
    fs::write(
        server.root.path().join("brender.toml"),
        "default_pool = 'east'",
    )?;
    for (args, expected) in [
        (vec![], None),
        (vec!["--auto"], Some(json!({"auto":true}))),
        (vec!["--gpu", "l4"], Some(json!({"gpu":"nvidia-l4"}))),
        (
            vec!["--region", "us-east1"],
            Some(json!({"region":"us-east1"})),
        ),
        (
            vec!["--provider", "gcp", "--gpu", "l4"],
            Some(json!({"provider":"gcp","gpu":"nvidia-l4"})),
        ),
        (
            vec!["--provider", "aws", "--region", "us-east-1", "--gpu", "l4"],
            Some(json!({"provider":"aws","region":"us-east-1","gpu":"nvidia-l4"})),
        ),
    ] {
        let child = server.start(
            &[
                &["retry", JOB, "--config", "brender.toml", "--compact"][..],
                &args,
            ]
            .concat(),
        )?;
        let retry = server.accept(&format!("POST /v1/jobs/{JOB}/retry")).await?;
        if let Some(body) = expected {
            assert_eq!(retry.json()?, body);
        } else {
            assert_eq!(retry.body, b"");
        }
        retry.answer(201, job("queued")).await?;
        assert_eq!(result(child, 0).await?.get("state"), Some(&json!("queued")));
    }
    Ok(())
}

#[tokio::test]
async fn invalid_job_flags_reject_before_any_scene_transfer() -> Test {
    let server = Server::new().await?;
    fs::write(server.root.path().join("scene.blend"), b"BLENDER")?;
    for (flag, value, reason) in [
        ("--frames", "0-1048574", "20000 frames"),
        ("--resolution", "0x0", "below minimum"),
        ("--resolution", "16385x16385", "above maximum"),
        ("--idempotency-key", "has spaces", "visible ASCII"),
        ("--idempotency-key", &"a".repeat(129), "visible ASCII"),
    ] {
        let output = finish(server.start(&["submit", "scene.blend", flag, value])?, 3).await?;
        assert!(std::str::from_utf8(&output.stderr)?.contains(reason));
    }
    Ok(())
}

#[tokio::test]
async fn preset_skips_offline_pool_and_reports_exhausted_fallbacks() -> Test {
    let server = Server::new().await?;
    fs::write(
        server.root.path().join("brender.toml"),
        "[targets]\ndraw = ['west','east']\n",
    )?;
    let args = ["retry", JOB, "--config", "brender.toml", "--on", "draw"];
    let mut list = pools();
    *list.pointer_mut("/pools/0/status").ok_or("west")? = json!("offline");
    let child = server.start(&args)?;
    server.reply("GET /v1/pools", list.clone()).await?;
    let request = server.accept(&format!("POST /v1/jobs/{JOB}/retry")).await?;
    assert_eq!(request.json()?, json!({"pool":"east"}));
    request.answer(201, job("queued")).await?;
    let out = finish(child, 0).await?;
    assert_eq!(out.stderr, b"Skipped west (offline)\nSelected east\n");
    *list.pointer_mut("/pools/1/enabled").ok_or("east")? = json!(false);
    let child = server.start(&args)?;
    server.reply("GET /v1/pools", list).await?;
    let out = finish(child, 2).await?;
    let message = std::str::from_utf8(&out.stderr)?;
    assert!(message.contains("west (offline)") && message.contains("east (disabled)"));
    Ok(())
}

#[tokio::test]
async fn expired_wait_preserves_the_last_running_job() -> Test {
    let server = Server::new().await?;
    let child = server.start(&[
        "wait",
        JOB,
        "--timeout",
        "1",
        "--to",
        "it's $out",
        "--compact",
    ])?;
    server
        .reply(
            &format!("GET /v1/jobs/{JOB}?wait_seconds=1"),
            job("running"),
        )
        .await?;
    let pending = server
        .accept(&format!("GET /v1/jobs/{JOB}?wait_seconds=1&cursor=next"))
        .await?;
    let data = result(child, 2).await?;
    assert_eq!(data.get("job_id"), Some(&json!(JOB)));
    assert_eq!(data.get("state"), Some(&json!("running")));
    assert_eq!(
        data.get("recovery"),
        Some(&json!(format!(r"brender wait {JOB} --to 'it'\''s $out'")))
    );
    drop(pending);
    Ok(())
}

#[tokio::test]
async fn unfinished_download_uses_one_status_request_and_returns_partial_failure() -> Test {
    let server = Server::new().await?;
    let child = server.start(&["download", JOB, "--to", "out", "--json"])?;
    server
        .reply(&format!("GET /v1/jobs/{JOB}"), job("running"))
        .await?;
    server
        .reply(&format!("GET /v1/jobs/{JOB}/frames"), json!({"frames":[]}))
        .await?;
    let data = result(child, 1).await?;
    assert_eq!(data.get("state"), Some(&json!("running")));
    assert_eq!(data.get("files"), Some(&json!([])));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn interrupting_a_pending_wait_returns_shell_interrupt_status() -> Test {
    let server = Server::new().await?;
    let child = server.start(&["wait", JOB])?;
    let pending = server
        .accept(&format!("GET /v1/jobs/{JOB}?wait_seconds=25"))
        .await?;
    let pid = child.id().ok_or("missing child PID")?;
    let signal = tokio::process::Command::new("kill")
        .arg("-INT")
        .arg(pid.to_string())
        .status()
        .await?;
    assert_eq!(signal.code(), Some(0));
    let output = finish(child, 130).await?;
    assert!(std::str::from_utf8(&output.stderr)?.contains("interrupted"));
    drop(pending);
    Ok(())
}

#[tokio::test]
async fn stored_hash_skips_transfer_but_a_local_file_named_like_a_hash_wins() -> Test {
    let server = Server::new().await?;
    let child = server.start(&["submit", HASH, "--wait"])?;
    let submit = server.accept("POST /v1/jobs").await?;
    assert_eq!(submit.json()?.get("scene_sha256"), Some(&json!(HASH)));
    submit.answer(201, job("queued")).await?;
    let route = format!("GET /v1/jobs/{JOB}?wait_seconds=25");
    server.reply(&route, job("running")).await?;
    server
        .reply(&format!("{route}&cursor=next"), job("running"))
        .await?;
    server
        .reply(&format!("{route}&cursor=next"), job("succeeded"))
        .await?;
    let output = finish(child, 0).await?;
    let progress = std::str::from_utf8(&output.stderr)?;
    assert!(progress.contains("Using stored scene bebad1fc32a1"));
    assert!(!progress.contains("Uploading scene"));
    assert!(progress.contains("waiting\nrunning 0/1 frames"));
    assert_eq!(progress.matches("running").count(), 1);
    let text = std::str::from_utf8(&output.stdout)?;
    assert!(text.contains("$0.053") && !text.contains("reserved"));

    let path = "a".repeat(64);
    fs::write(server.root.path().join(&path), b"BLENDER")?;
    let child = server.start(&["submit", &path])?;
    upload(&server).await?;
    let submit = server.accept("POST /v1/jobs").await?;
    assert_eq!(submit.json()?.get("scene_sha256"), Some(&json!(HASH)));
    submit.answer(201, job("queued")).await?;
    assert!(std::str::from_utf8(&finish(child, 0).await?.stderr)?.contains("Uploading scene"));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn dangling_scene_link_named_like_a_hash_is_a_local_file_error() -> Test {
    let server = Server::new().await?;
    std::os::unix::fs::symlink("missing.blend", server.root.path().join(HASH))?;
    let child = server.start(&["submit", HASH])?;
    drop(server.listener);
    let output = finish(child, 1).await?;
    let error = std::str::from_utf8(&output.stderr)?;
    assert!(error.contains("file operation failed (entity not found)"));
    assert!(!error.contains("stored"));
    Ok(())
}

#[tokio::test]
async fn running_cost_includes_unsettled_work_and_download_shows_settled_cost() -> Test {
    let server = Server::new().await?;
    let child = server.start(&["status", JOB])?;
    let mut running = job("running");
    running
        .get_mut("cost")
        .and_then(Value::as_object_mut)
        .ok_or("cost")?
        .insert("unsettled_estimate_nano_usd".into(), json!(7_000_000));
    server
        .reply(&format!("GET /v1/jobs/{JOB}"), running)
        .await?;
    let output = finish(child, 0).await?;
    let text = std::str::from_utf8(&output.stdout)?;
    assert!(text.contains("$0.06 estimated") && text.contains("$0.017 reserved"));
    let child = server.start(&["download", JOB, "--to", "out"])?;
    download(&server, b"abc").await?;
    let output = finish(child, 0).await?;
    assert!(std::str::from_utf8(&output.stdout)?.contains("$0.053 settled"));
    Ok(())
}

#[tokio::test]
async fn deduplicated_file_skips_upload_progress_and_respects_output_modes() -> Test {
    let server = Server::new().await?;
    fs::write(server.root.path().join("scene.blend"), b"BLENDER")?;
    for flag in [None, Some("--json"), Some("--quiet")] {
        let mut args = vec!["submit", "scene.blend", "--wait"];
        args.extend(flag);
        let child = server.start(&args)?;
        server
            .reply("POST /v1/scenes", json!({"state":"ready","sha256":HASH}))
            .await?;
        server.reply("POST /v1/jobs", job("queued")).await?;
        server
            .reply(
                &format!("GET /v1/jobs/{JOB}?wait_seconds=25"),
                job("succeeded"),
            )
            .await?;
        let output = finish(child, 0).await?;
        let progress = std::str::from_utf8(&output.stderr)?;
        if flag.is_none() {
            assert!(progress.contains("Scene already stored (reusing bebad1fc32a1)"));
            assert!(!progress.contains("Uploading scene"));
        } else {
            assert_eq!(progress, format!("{JOB}\n"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn submit_accepts_jpg_jpeg_webp_png_exr_formats_and_downloads_matching_extensions() -> Test {
    let server = Server::new().await?;
    for (flag, wire) in [
        ("jpg", "jpeg"),
        ("JPEG", "jpeg"),
        ("webp", "webp"),
        ("png", "png"),
        ("exr", "exr"),
    ] {
        let child = server.start(&["submit", HASH, "--format", flag])?;
        let post = server.accept("POST /v1/jobs").await?;
        assert_eq!(post.json()?.pointer("/render/format"), Some(&json!(wire)));
        let mut answer = job("queued");
        *answer.get_mut("format").ok_or("format")? = json!(wire);
        post.answer(201, answer).await?;
        finish(child, 0).await?;
    }
    for (wire, ext) in [("webp", "webp"), ("jpeg", "jpg")] {
        let dir = format!("out-{wire}");
        let child = server.start(&["download", JOB, "--to", &dir])?;
        let mut running = job("running");
        *running.get_mut("format").ok_or("format")? = json!(wire);
        server
            .reply(&format!("GET /v1/jobs/{JOB}"), running)
            .await?;
        server
            .reply(
                &format!("GET /v1/jobs/{JOB}/frames"),
                json!({"frames":[{"number":1,"state":"done","download":server.download("f1")}]}),
            )
            .await?;
        server
            .accept("GET /f1?signature=secret")
            .await?
            .bytes(200, b"abc")
            .await?;
        let out = finish(child, 1).await?;
        assert!(std::str::from_utf8(&out.stdout)?.contains("Downloaded 1 frames"));
        assert_eq!(
            fs::read(
                server
                    .root
                    .path()
                    .join(&dir)
                    .join(format!("frame_0001.{ext}"))
            )?,
            b"abc"
        );
    }
    Ok(())
}
