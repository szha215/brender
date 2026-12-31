use std::{fs, time::Duration};

use brender_client::{BrenderApi, ClientConfig, ClientError, Overwrite};
use brender_protocol::{client::SceneState, wire::Download};
use md5::Digest;
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, time::sleep};

use super::{HASH, JOB, Server, Test, job, key};

const ABC_MD5: &str = "900150983cd24fb0d6963f7d28e17f72";

fn blob(url: &str) -> Test<Download> {
    Ok(serde_json::from_value(
        json!({"url":format!("{url}/raw?signature=secret"),
        "size":3,"md5":ABC_MD5}),
    )?)
}

#[tokio::test]
async fn upload_confirms_uncertain_put_before_renewing_and_accepts_precondition_failure() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let scene = folder.path().join("scene.blend");
    let mut data = b"BLENDER".to_vec();
    data.resize(1_100_007, b'A');
    fs::write(&scene, &data)?;
    let serve = async {
        server
            .accept("POST /v1/scenes/chunks/plan")
            .await?
            .answer(404, json!({"code":"not_found","message":"no route"}))
            .await?;
        for status in [503, 412] {
            let announce = server.accept("POST /v1/scenes").await?;
            assert_eq!(
                serde_json::from_slice::<Value>(&announce.body)?,
                json!({
                    "sha256":HASH, "size":1_100_007, "md5":"99af83ab8b1dc2f4426717797e7169d5"
                })
            );
            announce.answer(200,json!({
                "sha256":HASH, "state":"uploading", "upload":{
                    "url":format!("{}/put?signature={status}",server.url),
                    "headers":{"x-signed":"token/value+1","Content-Length":"1100007","if-none-match":"*"}
                }
            })).await?;
            let put = server
                .accept(&format!("PUT /put?signature={status}"))
                .await?;
            assert_eq!(
                put.headers.get("x-signed").map(String::as_str),
                Some("token/value+1")
            );
            assert_eq!(
                put.headers.get("if-none-match").map(String::as_str),
                Some("*")
            );
            assert!(put.body == data);
            put.bytes(status, "", b"").await?;
            let confirm = server
                .accept_post(&format!("/v1/scenes/{HASH}/confirm"), b"")
                .await?;
            let (code, body) = if status == 503 {
                (409, json!({"code":"scene_missing","message":"missing"}))
            } else {
                (200, json!({"sha256":HASH,"state":"ready"}))
            };
            confirm.answer(code, body).await?;
        }
        Test::Ok(())
    };
    let (answer, wire_result) = tokio::join!(api.upload_scene(&scene), serve);
    wire_result?;
    let ready = answer?;
    assert_eq!(ready.sha256.as_ref(), HASH);
    assert_eq!(ready.state, SceneState::Ready);
    Ok(())
}

#[tokio::test]
async fn rejects_untrusted_blob_origins_before_connecting() -> Test {
    let server = Server::start().await?;
    let remote = BrenderApi::new(ClientConfig::new("https://example.com", &key())?)?;
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("image");
    let local = server.api()?;
    for (api, url) in [
        (&remote, server.url.as_str()),
        (&local, "http://example.com"),
    ] {
        let error = api
            .download(&blob(url)?, &path, Overwrite::Refuse)
            .await
            .err()
            .ok_or("plaintext URL accepted")?;
        assert!(matches!(error, ClientError::InsecureUrl));
        assert!(!format!("{error:?}{error}").contains("signature=secret"));
    }
    tokio::select! {
        () = sleep(Duration::from_millis(50)) => {},
        _ = server.listener.accept() => return Err("unexpected connection".into()),
    }
    assert_eq!(fs::read_dir(folder.path())?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn four_downloads_run_before_the_fifth_and_preserve_frame_order() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let frames: Vec<_> = (1..=5).map(|number| json!({
        "number":number,"state":"done","download":{"url":format!("{}/image",server.url),"size":3,"md5":ABC_MD5}
    })).collect();
    let serve = async {
        server
            .accept(&format!("GET /v1/jobs/{JOB}"))
            .await?
            .answer(200, job("running"))
            .await?;
        server
            .accept(&format!("GET /v1/jobs/{JOB}/frames"))
            .await?
            .answer(200, json!({"frames":frames}))
            .await?;
        let mut open = Vec::new();
        for _ in 0..4 {
            let get = server.accept("GET /image").await?;
            assert_eq!(
                get.headers.get("accept-encoding").map(String::as_str),
                Some("zstd")
            );
            open.push(get);
        }
        tokio::select! {
            () = sleep(Duration::from_millis(80)) => {},
            _ = server.listener.accept() => return Err("unexpected connection".into()),
        }
        for get in open.into_iter().rev() {
            get.bytes(200, "", b"abc").await?;
        }
        server
            .accept("GET /image")
            .await?
            .bytes(200, "", b"abc")
            .await
    };
    let id = JOB.parse()?;
    let (files, wire_result) = tokio::join!(
        api.download_job_frames(&id, folder.path(), Overwrite::Refuse),
        serve
    );
    wire_result?;
    let files = files?;
    assert_eq!(files.len(), 5);
    for (i, path) in (1..=5).zip(files) {
        assert_eq!(path, folder.path().join(format!("frame_{i:04}.png")));
        assert_eq!(fs::read(path)?, b"abc");
    }
    assert_eq!(fs::read_dir(folder.path())?.count(), 5);
    Ok(())
}

#[tokio::test]
async fn interrupted_body_resumes_with_range_and_verified_file_needs_no_second_request() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("image");
    let download = blob(&server.url)?;
    let serve = async {
        let mut first = server.accept("GET /raw?signature=secret").await?;
        first
            .stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\na")
            .await?;
        first.stream.shutdown().await?;
        let next = server.accept("GET /raw?signature=secret").await?;
        assert_eq!(
            next.headers.get("range").map(String::as_str),
            Some("bytes=1-")
        );
        next.bytes(206, "Content-Range: bytes 1-2/3\r\n", b"bc")
            .await
    };
    let (result, wire_result) =
        tokio::join!(api.download(&download, &path, Overwrite::Refuse), serve);
    wire_result?;
    result?;
    drop(server);
    api.download(&download, &path, Overwrite::Refuse).await?;
    assert_eq!(fs::read(path)?, b"abc");
    Ok(())
}

#[tokio::test]
async fn checksum_and_length_failures_clean_up_without_replacing_existing_file() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("image");
    fs::write(&path, b"old")?;
    let download = blob(&server.url)?;
    assert!(matches!(
        api.download(&download, &path, Overwrite::Refuse).await,
        Err(ClientError::DestinationExists)
    ));
    for body in [b"bad".as_slice(), b"abcd", b"abc"] {
        let serve = async {
            server
                .accept("GET /raw?signature=secret")
                .await?
                .bytes(200, "", body)
                .await
        };
        let (result, wire_result) =
            tokio::join!(api.download(&download, &path, Overwrite::Replace), serve);
        wire_result?;
        match body {
            b"bad" => assert!(matches!(result, Err(ClientError::IntegrityMismatch))),
            b"abcd" => assert!(matches!(result, Err(ClientError::TooLarge))),
            _ => result?,
        }
        assert_eq!(
            fs::read(&path)?,
            if body == b"abc" { b"abc" } else { b"old" }
        );
        assert_eq!(fs::read_dir(folder.path())?.count(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn gzip_is_checked_and_published_as_raw_bytes() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("image");
    let gzip = [
        31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 75, 76, 164, 12, 0, 0, 85, 101, 180, 137, 64, 0, 0, 0,
    ];
    for (size, md5) in [
        (24, "014842d480b571495a4a0363793f7367"),
        (24, "3ee9a8cb5ef5bdb0eab9d1ec6a1040e3"),
    ] {
        let download = serde_json::from_value(
            json!({"url":format!("{}/gzip",server.url),"size":size,"md5":md5}),
        )?;
        let serve = async {
            server
                .accept("GET /gzip")
                .await?
                .bytes(200, "Content-Encoding: gzip\r\n", &gzip)
                .await
        };
        let (result, wire_result) =
            tokio::join!(api.download(&download, &path, Overwrite::Refuse), serve);
        wire_result?;
        if md5.starts_with('0') {
            assert!(matches!(result, Err(ClientError::IntegrityMismatch)));
            assert_eq!(fs::read_dir(folder.path())?.count(), 0);
        } else {
            result?;
            assert_eq!(fs::read(&path)?, gzip);
        }
    }
    Ok(())
}

#[tokio::test]
async fn deadline_cancels_stalled_transfer_and_drops_temporary_file() -> Test {
    let server = Server::start().await?;
    let api = server.api()?.with_deadline(Duration::from_millis(300));
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("image");
    let download = blob(&server.url)?;
    let serve = async {
        let mut get = server.accept("GET /raw?signature=secret").await?;
        get.stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\na")
            .await?;
        assert_eq!(fs::read_dir(folder.path())?.count(), 1);
        Test::Ok(get)
    };
    let (result, held) = tokio::join!(api.download(&download, &path, Overwrite::Refuse), serve);
    drop(held?);
    assert!(matches!(result, Err(ClientError::DeadlineExceeded)));
    assert_eq!(fs::read_dir(folder.path())?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn manifest_rejects_a_frame_with_a_different_digest_before_storage_access() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let id = JOB.parse()?;
    let serve = async {
        send_manifest(&server, 1, "175d31173eb9ab19673134eee29c3812").await?;
        server.accept(&format!("GET /v1/jobs/{JOB}/frames")).await?.answer(200,json!({
            "frames":[{"number":1,"state":"done","download":{"url":"http://example.com","size":3,"md5":"0".repeat(32)}}]
        })).await
    };
    let (result, wire_result) = tokio::join!(
        api.download_job_frames(&id, folder.path(), Overwrite::Refuse),
        serve
    );
    wire_result?;
    assert!(matches!(result, Err(ClientError::IntegrityMismatch)));
    assert!(folder.path().join(format!("manifest-{JOB}.json")).is_file());
    assert_eq!(fs::read_dir(folder.path())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn rejects_future_manifest_version_before_listing_frames() -> Test {
    let server = Server::start().await?;
    let api = server.api()?.with_deadline(Duration::from_secs(1));
    let folder = tempfile::tempdir()?;
    let id = JOB.parse()?;
    let (result, wire_result) = tokio::join!(
        api.download_job_frames(&id, folder.path(), Overwrite::Refuse),
        send_manifest(&server, 2, "5cce9f442f4a4e7e9886daa5c669882e")
    );
    wire_result?;
    assert!(matches!(result, Err(ClientError::IntegrityMismatch)));
    Ok(())
}

async fn send_manifest(server: &Server, version: u8, md5: &str) -> Test {
    let mut response = job("succeeded");
    response
        .as_object_mut()
        .ok_or("missing job")?
        .insert("files_until".into(), json!(super::TIME));
    server
        .accept(&format!("GET /v1/jobs/{JOB}"))
        .await?
        .answer(200, response)
        .await?;
    server
        .accept(&format!("GET /v1/jobs/{JOB}/manifest"))
        .await?
        .answer(
            200,
            json!({
                "url":format!("{}/manifest",server.url),"size":253,"md5":md5
            }),
        )
        .await?;
    let manifest = format!(
        r#"{{"version":{version},"job_id":"{JOB}","outcome":"succeeded","scene_sha256":"{HASH}","frames":[{{"number":1,"state":"done","object":{{"size":3,"md5":"{ABC_MD5}"}}}}]}}"#
    );
    server
        .accept("GET /manifest")
        .await?
        .bytes(200, "", manifest.as_bytes())
        .await
}

#[tokio::test]
async fn bad_signed_header_never_surfaces_in_http_diagnostics() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("bad.blend");
    let mut data = b"BLENDER".to_vec();
    data.resize(1_100_007, b'A');
    fs::write(&path, data)?;
    let serve = async {
        server
            .accept("POST /v1/scenes/chunks/plan")
            .await?
            .answer(404, json!({"code":"not_found","message":"no route"}))
            .await?;
        server
            .accept("POST /v1/scenes")
            .await?
            .answer(
                200,
                json!({
                    "sha256":HASH,"state":"uploading","upload":{
                        "url":format!("{}/put?signature=secret",server.url),
                        "headers":{"x-signed":"private-signature\ninvalid"}
                    }
                }),
            )
            .await
    };
    let (result, wire_result) = tokio::join!(api.upload_scene(&path), serve);
    wire_result?;
    let error = result.err().ok_or("accepted invalid header")?;
    assert!(matches!(error, ClientError::Json));
    let diagnostic = format!("{error:?} {error}");
    assert!(!diagnostic.contains("signature=secret"));
    assert!(!diagnostic.contains("private-signature"));
    Ok(())
}

const SMALL_HASH: &str = "bebad1fc32a15a67cace8405265fb1bfea76c2cf903efe05dcce3b0cf1a35591";

#[tokio::test]
async fn marked_scene_is_already_stored_and_needs_no_put_or_confirmation() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("small.blend");
    fs::write(&path, b"BLENDER")?;
    let serve = async {
        let announce = server.accept("POST /v1/scenes").await?;
        assert_eq!(
            serde_json::from_slice::<Value>(&announce.body)?.get("sha256"),
            Some(&json!(SMALL_HASH))
        );
        announce
            .answer(200, json!({"sha256":SMALL_HASH,"state":"marked"}))
            .await
    };
    let (result, wire_result) = tokio::join!(api.upload_scene(&path), serve);
    wire_result?;
    assert_eq!(result?.state, SceneState::Marked);
    Ok(())
}

#[tokio::test]
async fn empty_or_unrecognized_scene_never_reaches_the_server() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("invalid.blend");
    for bytes in [b"".as_slice(), b"invalid contents"] {
        fs::write(&path, bytes)?;
        assert!(matches!(
            api.upload_scene(&path).await,
            Err(ClientError::InvalidRequest)
        ));
    }
    tokio::select! {
        () = sleep(Duration::from_millis(50)) => {},
        _ = server.listener.accept() => return Err("invalid scene announced".into()),
    }
    Ok(())
}

async fn sign_upload(server: &Server, url: &str) -> Test {
    server
        .accept("POST /v1/scenes")
        .await?
        .answer(
            200,
            json!({
                "sha256":SMALL_HASH,"state":"uploading","upload":{"url":url,"headers":{}}
            }),
        )
        .await
}

#[tokio::test]
async fn refuses_plaintext_remote_upload_address() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("scene.blend");
    fs::write(&path, b"BLENDER")?;
    let (result, wire_result) = tokio::join!(
        api.upload_scene(&path),
        sign_upload(&server, "http://example.com/put?signature=secret")
    );
    wire_result?;
    assert!(matches!(result, Err(ClientError::InsecureUrl)));
    Ok(())
}

#[tokio::test]
async fn refuses_a_third_expired_upload_address_without_more_retries() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("scene.blend");
    fs::write(&path, b"BLENDER")?;
    let serve = async {
        for (attempt, status) in [400, 403, 403].into_iter().enumerate() {
            sign_upload(&server, &format!("{}/put/{attempt}", server.url)).await?;
            let put = server.accept(&format!("PUT /put/{attempt}")).await?;
            assert_eq!(put.body, b"BLENDER");
            put.bytes(status, "", b"").await?;
            if attempt < 2 {
                server
                    .accept(&format!("POST /v1/scenes/{SMALL_HASH}/confirm"))
                    .await?
                    .answer(409, json!({"code":"scene_missing","message":"missing"}))
                    .await?;
            }
        }
        Test::Ok(())
    };
    let (result, wire_result) = tokio::join!(api.upload_scene(&path), serve);
    wire_result?;
    assert!(matches!(result, Err(ClientError::Forbidden)));
    Ok(())
}

#[tokio::test]
async fn rejects_oversized_chunked_stream_without_waiting_for_end_of_body() -> Test {
    let server = Server::start().await?;
    let api = server.api()?.with_deadline(Duration::from_secs(1));
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("image");
    let download = blob(&server.url)?;
    let serve = async {
        let mut request = server.accept("GET /raw?signature=secret").await?;
        request
            .stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n1\r\nd\r\n",
            )
            .await?;
        Test::Ok(request)
    };
    let (result, held) = tokio::join!(api.download(&download, &path, Overwrite::Refuse), serve);
    drop(held?);
    assert!(matches!(result, Err(ClientError::TooLarge)));
    assert_eq!(fs::read_dir(folder.path())?.count(), 0);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_destination_is_never_followed_or_replaced() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let target = folder.path().join("original");
    let path = folder.path().join("link");
    fs::write(&target, b"old")?;
    std::os::unix::fs::symlink(&target, &path)?;
    for overwrite in [Overwrite::Refuse, Overwrite::Replace] {
        assert!(matches!(
            api.download(&blob(&server.url)?, &path, overwrite).await,
            Err(ClientError::DestinationExists)
        ));
        assert_eq!(fs::read_link(&path)?, target);
        assert_eq!(fs::read(&target)?, b"old");
    }
    Ok(())
}

#[tokio::test]
async fn download_deadline_resets_on_stream_progress() -> Test {
    let server = Server::start().await?;
    let api = server.api()?.with_deadline(Duration::from_millis(350));
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("image");
    let download = blob(&server.url)?;
    let serve = async {
        let mut request = server.accept("GET /raw?signature=secret").await?;
        request
            .stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n")
            .await?;
        for byte in b"abc" {
            sleep(Duration::from_millis(150)).await;
            request.stream.write_u8(*byte).await?;
        }
        Test::Ok(())
    };
    let (result, wire_result) =
        tokio::join!(api.download(&download, &path, Overwrite::Refuse), serve);
    result?;
    wire_result?;
    assert_eq!(fs::read(path)?, b"abc");
    Ok(())
}

#[tokio::test]
async fn healthy_upload_steps_do_not_share_a_single_wall_clock_limit() -> Test {
    let server = Server::start().await?;
    let api = server.api()?.with_deadline(Duration::from_millis(350));
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("scene.blend");
    fs::write(&path, b"BLENDER")?;
    let serve = async {
        sleep(Duration::from_millis(150)).await;
        sign_upload(&server, &format!("{}/put", server.url)).await?;
        let put = server.accept("PUT /put").await?;
        assert_eq!(put.body, b"BLENDER");
        sleep(Duration::from_millis(150)).await;
        put.bytes(200, "", b"").await?;
        let confirm = server
            .accept(&format!("POST /v1/scenes/{SMALL_HASH}/confirm"))
            .await?;
        sleep(Duration::from_millis(150)).await;
        confirm
            .answer(200, json!({"sha256":SMALL_HASH,"state":"ready"}))
            .await
    };
    let (result, wire_result) = tokio::join!(api.upload_scene(&path), serve);
    assert_eq!(result?.state, SceneState::Ready);
    wire_result?;
    Ok(())
}

#[tokio::test]
async fn range_ignored_restarts_the_digest_and_counts_replayed_bytes_as_activity() -> Test {
    let server = Server::start().await?;
    let api = server.api()?.with_deadline(Duration::from_millis(1400));
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("image");
    let download = blob(&server.url)?;
    let serve = async {
        let mut first = server.accept("GET /raw?signature=secret").await?;
        first
            .stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nzz")
            .await?;
        first.stream.shutdown().await?;
        let mut second = server.accept("GET /raw?signature=secret").await?;
        assert_eq!(
            second.headers.get("range").map(String::as_str),
            Some("bytes=2-")
        );
        second
            .stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\na")
            .await?;
        sleep(Duration::from_millis(650)).await;
        second.stream.write_all(b"bc").await?;
        Test::Ok(())
    };
    let (result, wire_result) =
        tokio::join!(api.download(&download, &path, Overwrite::Refuse), serve);
    result?;
    wire_result?;
    assert_eq!(fs::read(path)?, b"abc");
    Ok(())
}

#[tokio::test]
async fn repeated_storage_failures_exhaust_the_retry_window_without_leaving_a_partial_file() -> Test
{
    let server = Server::start().await?;
    let api = server.api()?.with_deadline(Duration::from_secs(2));
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("image");
    let download = blob(&server.url)?;
    let serve = async {
        for _ in 0..2 {
            server
                .accept("GET /raw?signature=secret")
                .await?
                .bytes(503, "", b"")
                .await?;
        }
        Test::Ok(())
    };
    let (result, wire_result) =
        tokio::join!(api.download(&download, &path, Overwrite::Refuse), serve);
    wire_result?;
    assert!(matches!(result, Err(ClientError::DeadlineExceeded)));
    assert_eq!(fs::read_dir(folder.path())?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn cancelled_future_removes_partial_download_off_the_runtime_thread() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tokio::task::spawn_blocking(tempfile::tempdir).await??;
    let target = folder.path().join("image");
    let download = blob(&server.url)?;
    let held = tokio::select! {
        result = api.download(&download, &target, Overwrite::Refuse) => {
            return Err(format!("download finished before response {result:?}").into());
        }
        request = server.accept("GET /raw?signature=secret") => request?,
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        while tokio::fs::read_dir(folder.path())
            .await?
            .next_entry()
            .await?
            .is_some()
        {
            tokio::task::yield_now().await;
        }
        Test::Ok(())
    })
    .await??;
    assert!(!tokio::fs::try_exists(target).await?);
    drop(held);
    tokio::task::spawn_blocking(move || folder.close()).await??;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn missing_temporary_path_does_not_mask_a_bad_digest() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tokio::task::spawn_blocking(tempfile::tempdir).await??;
    let target = folder.path().join("frame");
    let download = blob(&server.url)?;
    let serve = async {
        let request = server.accept("GET /raw?signature=secret").await?;
        let temp = tokio::fs::read_dir(folder.path())
            .await?
            .next_entry()
            .await?
            .ok_or("missing partial")?;
        tokio::fs::remove_file(temp.path()).await?;
        request.bytes(200, "", b"bad").await
    };
    let (answer, wire) = tokio::join!(api.download(&download, &target, Overwrite::Refuse), serve);
    wire?;
    tokio::task::spawn_blocking(move || folder.close()).await??;
    assert!(matches!(answer, Err(ClientError::IntegrityMismatch)));
    Ok(())
}

const BLANK_HASH: &str = "6a91bef812c88d317829322b43a3a14ae047167760d07682bc1e8c00093f605e";

#[tokio::test]
async fn blank_scene_asset_is_zstd_and_upload_scene_bytes_handles_dedup_and_upload() -> Test {
    let bytes = brender_client::BLANK_CYCLES_BLEND;
    assert_ne!(bytes.len(), 0);
    assert!(bytes.starts_with(b"\x28\xb5\x2f\xfd"));
    let server = Server::start().await?;
    let api = server.api()?;
    let dedup = async {
        let plan = server.accept("POST /v1/scenes/chunks/plan").await?;
        assert_eq!(
            serde_json::from_slice::<Value>(&plan.body)?.get("sha256"),
            Some(&json!(BLANK_HASH))
        );
        plan.answer(
            200,
            json!({"status":"ready","sha256":BLANK_HASH,"missing":[]}),
        )
        .await
    };
    let (ready, wire) = tokio::join!(api.upload_scene_bytes(bytes), dedup);
    wire?;
    let ready = ready?;
    assert_eq!(ready.sha256.as_ref(), BLANK_HASH);
    assert_eq!(ready.state, SceneState::Ready);

    let upload = async {
        server
            .accept("POST /v1/scenes/chunks/plan")
            .await?
            .answer(404, json!({"code":"not_found","message":"no route"}))
            .await?;
        server
            .accept("POST /v1/scenes")
            .await?
            .answer(
                200,
                json!({"sha256":BLANK_HASH,"state":"uploading","upload":{
                    "url":format!("{}/put-blank",server.url),"headers":{}
                }}),
            )
            .await?;
        let put = server.accept("PUT /put-blank").await?;
        assert_eq!(put.body, bytes);
        put.bytes(200, "", b"").await?;
        server
            .accept_post(&format!("/v1/scenes/{BLANK_HASH}/confirm"), b"")
            .await?
            .answer(200, json!({"sha256":BLANK_HASH,"state":"ready"}))
            .await
    };
    let (uploaded, wire) = tokio::join!(api.upload_scene_bytes(bytes), upload);
    wire?;
    assert_eq!(uploaded?.sha256.as_ref(), BLANK_HASH);
    Ok(())
}

#[tokio::test]
async fn chunk_plan_fallback_handles_405_and_501_without_retrying() -> Test {
    for status in [405_u16, 501] {
        let server = Server::start().await?;
        let api = server.api()?;
        let bytes = brender_client::BLANK_CYCLES_BLEND;
        let serve = async {
            server
                .accept("POST /v1/scenes/chunks/plan")
                .await?
                .bytes(status, "", b"")
                .await?;
            server
                .accept("POST /v1/scenes")
                .await?
                .answer(200, json!({"sha256":BLANK_HASH,"state":"ready"}))
                .await
        };
        let (res, wire) = tokio::join!(api.upload_scene_bytes(bytes), serve);
        wire?;
        assert_eq!(res?.state, SceneState::Ready);
    }
    Ok(())
}

#[tokio::test]
async fn zstd_download_decompresses_valid_and_rejects_bomb_and_corrupt_streams() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let target = folder.path().join("scene.blend");
    let raw = [b"BLENDER".as_slice(), &vec![b'Z'; 4096]].concat();
    let compressed = zstd_native::compress(&raw, 3)?;
    assert!(compressed.len() < raw.len() / 5);
    let digest: [u8; 16] = md5::Md5::digest(&raw).into();
    let md5 = brender_protocol::types::Md5::from(digest);
    let download: Download = serde_json::from_value(json!({
        "url": format!("{}/zstd-ok", server.url), "size": raw.len(), "md5": md5
    }))?;
    let serve = async {
        let get = server.accept("GET /zstd-ok").await?;
        assert_eq!(
            get.headers.get("accept-encoding").map(String::as_str),
            Some("zstd")
        );
        get.bytes(200, "Content-Encoding: zstd\r\n", &compressed)
            .await
    };
    let (res, wire) = tokio::join!(api.download(&download, &target, Overwrite::Refuse), serve);
    wire?;
    res?;
    assert_eq!(fs::read(&target)?, raw);

    let bomb = zstd_native::compress(&vec![0u8; 8192], 3)?;
    let small_dl = blob(&server.url)?;
    for (name, payload) in [
        ("bomb.blend", bomb.as_slice()),
        ("corrupt.blend", b"not-zstd-frame".as_slice()),
    ] {
        let path = folder.path().join(name);
        let serve_bad = async {
            server
                .accept("GET /raw?signature=secret")
                .await?
                .bytes(200, "Content-Encoding: zstd\r\n", payload)
                .await
        };
        let (res, wire) =
            tokio::join!(api.download(&small_dl, &path, Overwrite::Refuse), serve_bad);
        wire?;
        assert!(matches!(res, Err(ClientError::IntegrityMismatch)));
        assert!(!path.exists());
    }
    Ok(())
}

#[tokio::test]
async fn batch_frame_download_names_webp_and_jpeg_files_correctly() -> Test {
    for (wire_fmt, expected_name) in [("webp", "frame_0001.webp"), ("jpeg", "frame_0001.jpg")] {
        let server = Server::start().await?;
        let api = server.api()?;
        let folder = tempfile::tempdir()?;
        let mut status = job("running");
        *status.get_mut("format").ok_or("format")? = json!(wire_fmt);
        let serve = async {
            server
                .accept(&format!("GET /v1/jobs/{JOB}"))
                .await?
                .answer(200, status)
                .await?;
            server
                .accept(&format!("GET /v1/jobs/{JOB}/frames"))
                .await?
                .answer(
                    200,
                    json!({"frames":[{"number":1,"state":"done","download":{
                        "url":format!("{}/frame",server.url),"size":3,"md5":ABC_MD5
                    }}]}),
                )
                .await?;
            server
                .accept("GET /frame")
                .await?
                .bytes(200, "", b"abc")
                .await
        };
        let id = JOB.parse()?;
        let (files, wire) = tokio::join!(
            api.download_job_frames(&id, folder.path(), Overwrite::Refuse),
            serve
        );
        wire?;
        let files = files?;
        assert_eq!(files, vec![folder.path().join(expected_name)]);
        assert_eq!(fs::read(folder.path().join(expected_name))?, b"abc");
    }
    Ok(())
}

#[tokio::test]
async fn api_body_reader_rejects_oversized_identity_and_zstd_json_bombs() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let serve_identity = async {
        let mut req = server.accept("GET /v1/health").await?;
        req.stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 16777217\r\nConnection: close\r\n\r\n")
            .await?;
        Test::Ok(())
    };
    let (res, wire) = tokio::join!(api.health(), serve_identity);
    wire?;
    assert!(matches!(res, Err(ClientError::TooLarge)));

    let bomb_raw = vec![b' '; 16 * 1024 * 1024 + 1];
    let bomb_zstd = zstd_native::compress(&bomb_raw, 3)?;
    assert!(bomb_zstd.len() < 100_000);
    let serve_bomb = async {
        server
            .accept("GET /v1/health")
            .await?
            .bytes(
                200,
                "Content-Type: application/json\r\nContent-Encoding: zstd\r\n",
                &bomb_zstd,
            )
            .await
    };
    let (res, wire) = tokio::join!(api.health(), serve_bomb);
    wire?;
    assert!(matches!(res, Err(ClientError::TooLarge)));
    Ok(())
}

#[tokio::test]
async fn zstd_download_rejects_truncated_frame_and_trailing_garbage() -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let folder = tempfile::tempdir()?;
    let raw = [b"BLENDER".as_slice(), &vec![b'Q'; 4096]].concat();
    let compressed = zstd_native::compress(&raw, 3)?;
    let truncated = compressed
        .get(..compressed.len() - 4)
        .ok_or("compressed")?
        .to_vec();
    let mut with_trailing = compressed;
    with_trailing.extend_from_slice(b"GARBAGE!");
    let digest: [u8; 16] = md5::Md5::digest(&raw).into();
    let md5 = brender_protocol::types::Md5::from(digest);
    let download: Download = serde_json::from_value(json!({
        "url": format!("{}/zstd-bad", server.url), "size": raw.len(), "md5": md5
    }))?;
    for (name, payload) in [
        ("truncated.blend", truncated.as_slice()),
        ("trailing.blend", with_trailing.as_slice()),
    ] {
        let path = folder.path().join(name);
        let serve = async {
            server
                .accept("GET /zstd-bad")
                .await?
                .bytes(200, "Content-Encoding: zstd\r\n", payload)
                .await
        };
        let (res, wire) = tokio::join!(api.download(&download, &path, Overwrite::Refuse), serve);
        wire?;
        assert!(matches!(res, Err(ClientError::IntegrityMismatch)), "{name}");
        assert!(!path.exists(), "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn chunked_upload_multi_wave_per_chunk_deadline_and_fail_closed_without_commit() -> Test {
    let mut raw = b"BLENDER-v300".to_vec();
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    while raw.len() < 1_600_000 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        raw.extend_from_slice(&state.to_le_bytes());
    }
    assert_multi_wave_chunked_upload(&raw).await?;
    assert_chunk_put_failure_aborts_without_commit(&raw).await
}

async fn assert_multi_wave_chunked_upload(raw: &[u8]) -> Test {
    let server = Server::start().await?;
    let api = server.api()?.with_deadline(Duration::from_millis(450));
    let serve = async {
        let plan_req = server.accept("POST /v1/scenes/chunks/plan").await?;
        let plan_json: serde_json::Value = serde_json::from_slice(&plan_req.body)?;
        let sha = plan_json
            .get("sha256")
            .and_then(|v| v.as_str())
            .ok_or("missing sha256")?
            .to_owned();
        let chunks: Vec<String> = plan_json
            .get("chunks")
            .and_then(|v| v.as_array())
            .ok_or("missing chunks")?
            .iter()
            .filter_map(|c| {
                c.get("sha256")
                    .and_then(|s| s.as_str())
                    .map(ToOwned::to_owned)
            })
            .collect();
        assert!(chunks.len() >= 10);
        plan_req
            .answer(
                200,
                json!({"status": "uploading", "sha256": sha, "missing": chunks}),
            )
            .await?;
        let mut wave1 = Vec::with_capacity(8);
        for _ in 0..8 {
            wave1.push(server.accept_any().await?);
        }
        sleep(Duration::from_millis(260)).await;
        for req in wave1 {
            assert!(req.first_line.starts_with("PUT /v1/scenes/chunks/"));
            req.bytes(204, "", b"").await?;
        }
        let mut wave2 = Vec::new();
        for _ in 8..chunks.len() {
            wave2.push(server.accept_any().await?);
        }
        sleep(Duration::from_millis(260)).await;
        for req in wave2 {
            assert!(req.first_line.starts_with("PUT /v1/scenes/chunks/"));
            req.bytes(204, "", b"").await?;
        }
        let commit = server.accept("POST /v1/scenes/chunks/commit").await?;
        commit
            .answer(200, json!({"sha256": sha, "state": "ready"}))
            .await
    };
    let (res, wire) = tokio::join!(api.upload_scene_bytes(raw), serve);
    wire?;
    assert_eq!(res?.state, SceneState::Ready);
    Ok(())
}

async fn assert_chunk_put_failure_aborts_without_commit(raw: &[u8]) -> Test {
    let server = Server::start().await?;
    let api = server.api()?;
    let saw_commit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_commit_srv = std::sync::Arc::clone(&saw_commit);
    let serve = async move {
        let plan_req = server.accept("POST /v1/scenes/chunks/plan").await?;
        let plan_json: serde_json::Value = serde_json::from_slice(&plan_req.body)?;
        let sha = plan_json
            .get("sha256")
            .and_then(|v| v.as_str())
            .ok_or("missing sha256")?
            .to_owned();
        let chunks: Vec<String> = plan_json
            .get("chunks")
            .and_then(|v| v.as_array())
            .ok_or("missing chunks")?
            .iter()
            .filter_map(|c| {
                c.get("sha256")
                    .and_then(|s| s.as_str())
                    .map(ToOwned::to_owned)
            })
            .collect();
        plan_req
            .answer(
                200,
                json!({"status": "uploading", "sha256": sha, "missing": chunks}),
            )
            .await?;
        let first = server.accept_any().await?;
        first
            .answer(
                400,
                json!({"code": "invalid_request", "message": "chunk rejected"}),
            )
            .await?;
        while let Ok(Ok(req)) =
            tokio::time::timeout(Duration::from_millis(120), server.accept_any()).await
        {
            if req.first_line.starts_with("POST /v1/scenes/chunks/commit") {
                saw_commit_srv.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let _ = req.bytes(204, "", b"").await;
        }
        Test::Ok(())
    };
    let (res, wire) = tokio::join!(api.upload_scene_bytes(raw), serve);
    wire?;
    assert!(matches!(
        res,
        Err(ClientError::Refused(err)) if err.code == "invalid_request"
    ));
    assert!(!saw_commit.load(std::sync::atomic::Ordering::SeqCst));
    Ok(())
}
