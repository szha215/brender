use std::{fs, process::Command};

use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::model::ContentBlock;
use serde_json::{Value, json};

use super::{HASH, Rpc, SESSION, TIME, Test, key};

const JPEG: &[u8] = b"\xff\xd8\xfftest";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\ntest";

fn route() -> String {
    format!("POST /v1/sessions/{SESSION}/commands?wait_seconds=10&pictures=inline")
}

fn jpeg(rpc: &Rpc) -> Value {
    json!({"name":"frame.png","data":STANDARD.encode(JPEG),"download":{
        "url":format!("{}/unused",rpc.url),"size":7,"md5":"271c19e46e724a482c4ec77d156499b0"}})
}

fn fallback(rpc: &Rpc) -> Value {
    json!({"name":"frame.jpg","data":STANDARD.encode(b"damaged-data"),"download":{
        "url":format!("{}/image?signed-secret",rpc.url),"size":12,"md5":"294ac68d8811d44eb942d4d12ea85538"}})
}

fn run(pictures: &[Value], output: &str) -> Value {
    json!({"command_id":"draw","sequence":1,"generation":1,"kind":"run","state":"done",
        "preview":{"frames":[7,7,3]},"output":output,"pictures":pictures,"submitted_at":TIME,"cursor":"a"})
}

fn assert_image(block: Option<&ContentBlock>, mime: &str, bytes: &[u8]) -> Test {
    let image = block
        .and_then(ContentBlock::as_image)
        .ok_or("missing image")?;
    assert_eq!(image.mime_type, mime);
    assert_eq!(STANDARD.decode(&image.data)?, bytes);
    Ok(())
}

async fn execute(rpc: &mut Rpc, answer: Value) -> Test {
    rpc.call(
        "execute_blender_code",
        json!({"session_id":SESSION,"command_id":"draw",
        "code":"print(7)","frames":[7,7,3],"samples":0}),
    )
    .await?;
    let req = rpc.accept(&route()).await?;
    let body: Value = serde_json::from_slice(&req.body)?;
    assert_eq!(body.get("code"), Some(&json!("print(7)")));
    assert_eq!(body.pointer("/preview/render/width"), Some(&json!(960)));
    assert_eq!(body.pointer("/preview/render/height"), Some(&json!(540)));
    assert_eq!(body.pointer("/preview/render/samples"), Some(&Value::Null));
    assert_eq!(body.pointer("/preview/frames"), Some(&json!([7, 7, 3])));
    req.json(answer).await
}

#[tokio::test]
async fn collapses_only_cycles_progress_and_recovers_corrupt_inline_bytes() -> Test {
    let mut rpc = Rpc::open().await?;
    let output = format!(
        "before\nFra:1 Mem:42M | Sample 1/50\nFra:1 Mem:42M | Sample 50/50\nFra:1 Mem:42M | Warning: Syncing failed\nFra:1 Mem:42M | Synchronizing Lamp\nFra:1 Mem:42M | Path Tracing Tile 4/4\n{}\nhttps://example.invalid/signed-secret\nX-Signed: header-secret\nafter",
        key()
    );
    let answer = run(&[jpeg(&rpc), fallback(&rpc)], &output);
    execute(&mut rpc, answer).await?;
    let get = rpc.accept("GET /image?signed-secret").await?;
    assert_eq!(
        get.headers.get("accept-encoding").map(String::as_str),
        Some("identity")
    );
    get.bytes(200, PNG).await?;
    let (text, images) = rpc.success().await?;
    assert!(!text.contains("Sample 1/50") && !text.contains("Lamp"));
    for line in [
        "Sample 50/50",
        "Warning: Syncing failed",
        "Path Tracing Tile 4/4",
        "  | after",
        "frames 7, 3, in this order",
    ] {
        assert!(text.contains(line), "{text}");
    }
    assert_eq!(images.len(), 2);
    assert_image(images.first(), "image/jpeg", JPEG)?;
    assert_image(images.last(), "image/png", PNG)?;
    rpc.close().await
}

#[tokio::test]
async fn inline_limit_is_in_decoded_bytes_and_applies_to_the_entire_answer() -> Test {
    let mut rpc = Rpc::open().await?;
    let mut bytes = vec![0xff, 0xd8, 0xff];
    bytes.resize(614_400, 0);
    let large = json!({"name":"full.jpg","data":STANDARD.encode(&bytes),"download":{
        "url":format!("{}/unused",rpc.url),"size":614_400,"md5":"01defbe490e18d59cfbaf5f17e83c441"}});
    execute(&mut rpc, run(std::slice::from_ref(&large), "ok")).await?;
    let (_, images) = rpc.success().await?;
    assert_image(images.first(), "image/jpeg", &bytes)?;
    let over = run(&[large, jpeg(&rpc)], "over budget");
    execute(&mut rpc, over).await?;
    let text = rpc.failure().await?;
    assert!(text.contains("outcome unknown") && text.contains("command_id='draw'"));
    rpc.close().await
}

async fn partial(rpc: &mut Rpc) -> Test {
    let answer = run(&[fallback(rpc), jpeg(rpc)], "work survived");
    execute(rpc, answer).await
}

async fn assert_partial(mut rpc: Rpc) -> Test {
    let (text, images) = rpc.success().await?;
    assert!(text.starts_with("command draw #1: done"));
    assert!(text.contains("  | work survived"));
    assert!(text.contains("pictures not fetched:") && text.contains("command_id='draw'"));
    assert!(text.contains("picture of frame 3"));
    assert_eq!(images.len(), 1);
    assert_image(images.first(), "image/jpeg", JPEG)?;
    rpc.close().await
}

#[tokio::test]
async fn failed_checksum_preserves_later_inline_picture_and_output() -> Test {
    let mut rpc = Rpc::open().await?;
    partial(&mut rpc).await?;
    rpc.accept("GET /image?signed-secret")
        .await?
        .bytes(200, b"wrong-digest")
        .await?;
    assert_partial(rpc).await
}

#[tokio::test]
async fn unavailable_temp_directory_preserves_successful_command_and_inline_picture() -> Test {
    if std::env::var_os("BRENDER_TEST_BAD_TEMP").is_none() {
        let file = tempfile::NamedTempFile::new()?;
        let result = Command::new(std::env::current_exe()?)
            .args(["--exact","commands::unavailable_temp_directory_preserves_successful_command_and_inline_picture"])
            .env("BRENDER_TEST_BAD_TEMP","1").env("TMPDIR",file.path()).env("TMP",file.path()).env("TEMP",file.path()).output()?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        return Ok(());
    }
    let mut rpc = Rpc::open().await?;
    partial(&mut rpc).await?;
    assert_partial(rpc).await
}

#[tokio::test]
async fn redaction_precedes_unicode_truncation_and_failed_command_status_is_readable() -> Test {
    let mut rpc = Rpc::open().await?;
    let output = format!(
        "{}{} {}{} {}",
        "界".repeat(1995),
        key(),
        "x".repeat(3000),
        key(),
        "z".repeat(5930)
    );
    let failure = json!({"command_id":"draw","sequence":1,"generation":1,"kind":"run","state":"failed",
        "submitted_at":TIME,"cursor":"a","output":output,"error":format!("RuntimeError\rforged\n{}","e".repeat(12000))});
    execute(&mut rpc, failure.clone()).await?;
    let text = rpc.failure().await?;
    assert_eq!(text.matches("chars omitted").count(), 2);
    assert!(text.contains("[redacted") && text.contains("\n  | forged"));
    rpc.call(
        "session_status",
        json!({"session_id":SESSION,"command_id":"draw"}),
    )
    .await?;
    rpc.accept(&format!(
        "GET /v1/sessions/{SESSION}/commands/draw?wait_seconds=25&pictures=inline"
    ))
    .await?
    .json(failure)
    .await?;
    assert_eq!(rpc.success().await?.0, text);
    rpc.close().await
}

#[tokio::test]
async fn save_polls_same_command_and_downloads_only_to_an_authorized_destination() -> Test {
    let mut rpc = Rpc::open().await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("work.blend");
    fs::write(&path, b"original")?;
    rpc.call(
        "save_session",
        json!({"session_id":SESSION,"download_to":path}),
    )
    .await?;
    assert!(rpc.failure().await?.contains("overwrite=true"));
    assert_eq!(fs::read(&path)?, b"original");
    rpc.call("save_session",json!({"session_id":SESSION,"generation":2,"command_id":"keep","download_to":path,"overwrite":true})).await?;
    let post = rpc.accept(&route()).await?;
    let body: Value = serde_json::from_slice(&post.body)?;
    assert_eq!(body.get("kind"), Some(&json!("save")));
    assert_eq!(body.get("generation"), Some(&json!(2)));
    assert_eq!(body.get("command_id"), Some(&json!("keep")));
    post.json(json!({"command_id":"keep","generation":2,"kind":"save","state":"pending","sequence":3,"submitted_at":TIME,"cursor":"a"})).await?;
    rpc.accept(&format!("GET /v1/sessions/{SESSION}/commands/keep?wait_seconds=25&cursor=a&pictures=inline")).await?.json(json!({
        "command_id":"keep","generation":2,"kind":"save","state":"done","sequence":3,"submitted_at":TIME,"cursor":"b",
        "scene_sha256":HASH,"output":"WARNING missing texture"})).await?;
    rpc.accept(&format!("GET /v1/scenes/{HASH}")).await?.json(json!({"sha256":HASH,"state":"ready","download":{
        "url":format!("{}/save?signed-secret",rpc.url),"size":12,"md5":"847eabb4ac7c1e2957de172c6b599281"}})).await?;
    let download = rpc.accept("GET /save?signed-secret").await?;
    super::deadlines::exceed_short_rpc_window().await;
    download.bytes(200, b"BLENDER test").await?;
    let (text, _) = rpc.success().await?;
    assert!(
        text.contains(HASH)
            && text.contains("downloaded to")
            && text.contains("  | WARNING missing texture")
    );
    assert_eq!(fs::read(&path)?, b"BLENDER test");
    rpc.close().await
}

#[tokio::test]
async fn hostile_name_does_not_hide_later_inline_or_signed_previews() -> Test {
    let mut rpc = Rpc::open().await?;
    let mut hostile = jpeg(&rpc);
    *hostile.get_mut("name").ok_or("name")? = json!("../escape.png");
    let mut answer = run(&[hostile, jpeg(&rpc), fallback(&rpc)], "mixed");
    *answer.pointer_mut("/preview/frames").ok_or("frames")? = json!([1, 2, 3]);
    execute(&mut rpc, answer).await?;
    rpc.accept("GET /image?signed-secret")
        .await?
        .bytes(200, PNG)
        .await?;
    let (text, images) = rpc.success().await?;
    assert!(text.contains("invalid picture name") && text.contains("frames 2, 3"));
    assert_eq!(images.len(), 2);
    assert_image(images.first(), "image/jpeg", JPEG)?;
    assert_image(images.last(), "image/png", PNG)?;
    rpc.close().await
}

#[tokio::test]
async fn failed_download_does_not_suppress_another_signed_preview() -> Test {
    let mut rpc = Rpc::open().await?;
    let mut other = fallback(&rpc);
    *other.get_mut("name").ok_or("name")? = json!("second.png");
    let answer = run(&[fallback(&rpc), other], "mixed");
    execute(&mut rpc, answer).await?;
    rpc.accept("GET /image?signed-secret")
        .await?
        .bytes(200, b"wrong-digest")
        .await?;
    rpc.accept("GET /image?signed-secret")
        .await?
        .bytes(200, PNG)
        .await?;
    let (text, images) = rpc.success().await?;
    assert!(text.contains("checksum mismatch") && text.contains("frame 3"));
    assert_image(images.first(), "image/png", PNG)?;
    rpc.close().await
}

#[tokio::test]
async fn bare_carriage_return_separates_cycles_progress_from_user_text() -> Test {
    let mut rpc = Rpc::open().await?;
    execute(
        &mut rpc,
        run(
            &[],
            "Fra:1 Mem:42M | Sample 1/50\ruser text\nFra:1 Mem:42M | Sample 2/50",
        ),
    )
    .await?;
    let (text, _) = rpc.success().await?;
    assert!(text.contains("Sample 1/50\n  | user text\n  | Fra:1 Mem:42M | Sample 2/50"));
    rpc.close().await
}
