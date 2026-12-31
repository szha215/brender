mod common;

use brender_protocol::{
    types::{ApiToken, Sha256},
    wire::Download,
    worker::{
        EndRequest, FinishCommandRequest, HeartbeatRequest, RegisterRequest, WorkerEndReason as End,
    },
};
use brender_worker::{
    Error,
    api::{Api, Config},
    run,
    storage::Storage,
};
use common::{Test, fake};
use serde_json::{Value, json};
use sha2::Digest;
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream, UnixListener},
    time::{Instant, timeout},
};

const ID: &str = "wrk-aaaaaaaaaaaaaaaaaaaa";
const SCENE: &[u8] = b"BLENDER-initial";
const SAVE: &[u8] = b"BLENDER-saved";

fn config(url: String) -> Test<Config> {
    Ok(Config::new(
        url,
        ID.parse()?,
        ApiToken::new(format!("brt_{ID}_start")),
    ))
}

fn hex(data: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    for b in data {
        let _ = write!(text, "{b:02x}");
    }
    text
}

fn assignment(url: &str, live: bool) -> Value {
    let work = if live {
        json!({"type":"session","session_id":"ses-bbbbbbbbbbbbbbbbbbbb","generation":1,"idle_seconds":50})
    } else {
        json!({"type":"render","job_id":"job-aaaaaaaaaaaaaaaaaaaa","render":{"width":16,"height":16,"samples":4,"format":"png"},"frame_timeout_seconds":5})
    };
    json!({"time_limit_seconds":45,"heartbeat_seconds":15,"api_unreachable_seconds":5,"renders_on":"metal","allow_scripts":false,
        "scene":{"url":format!("{url}/scene"),"size":SCENE.len(),"md5":hex(&md5::Md5::digest(SCENE))},"scene_sha256":hex(&sha2::Sha256::digest(SCENE)),"work":work})
}

struct Request<S> {
    stream: S,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Request<S> {
    async fn read(stream: S, route: &str) -> Test<Self> {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        assert_eq!(line.trim_end(), format!("{route} HTTP/1.1"));
        let mut headers = BTreeMap::new();
        loop {
            line.clear();
            reader.read_line(&mut line).await?;
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').ok_or("bad header")?;
            headers.insert(name.to_lowercase(), value.trim().to_owned());
        }
        let length = headers
            .get("content-length")
            .map(|n| n.parse::<usize>())
            .transpose()?;
        assert!(route.starts_with("GET ") || length.is_some());
        let mut body = vec![0; length.unwrap_or(0)];
        reader.read_exact(&mut body).await?;
        Ok(Self {
            stream: reader.into_inner(),
            headers,
            body,
        })
    }

    fn json(&self) -> Test<Value> {
        Ok(serde_json::from_slice(&self.body)?)
    }

    async fn reply(self, value: Value) -> Test {
        self.bytes(200, value.to_string().as_bytes()).await
    }

    async fn bytes(mut self, status: u16, data: &[u8]) -> Test {
        let headers = format!(
            "HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            data.len()
        );
        self.stream.write_all(headers.as_bytes()).await?;
        self.stream.write_all(data).await?;
        Ok(())
    }
}

struct Server {
    listener: TcpListener,
    url: String,
    token: String,
}

impl Server {
    async fn bind() -> Test<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        Ok(Self {
            url: format!("http://{}", listener.local_addr()?),
            listener,
            token: format!("Bearer brt_{ID}_start"),
        })
    }

    async fn request(&self, route: &str) -> Test<Request<TcpStream>> {
        let (stream, _) = timeout(Duration::from_secs(15), self.listener.accept()).await??;
        let request = Request::read(stream, route).await?;
        if route.starts_with("POST ") {
            assert!(
                request
                    .headers
                    .get("authorization")
                    .is_some_and(|v| v == &self.token)
            );
        } else {
            assert!(!request.headers.contains_key("authorization"));
        }
        Ok(request)
    }

    async fn post(&self, path: &str) -> Test<Request<TcpStream>> {
        self.request(&format!("POST /worker/v1/{path}")).await
    }

    async fn register(&mut self, live: bool) -> Test {
        self.register_with_interval(live, 15).await
    }

    async fn register_with_interval(&mut self, live: bool, interval: u64) -> Test {
        let mut reply = assignment(&self.url, live);
        *reply
            .get_mut("heartbeat_seconds")
            .ok_or("heartbeat interval")? = json!(interval);
        self.assign(reply).await
    }

    async fn assign(&mut self, reply: Value) -> Test {
        let request = self.post("register").await?;
        let body: RegisterRequest = serde_json::from_slice(&request.body)?;
        assert_eq!(i64::from(body.protocol), 4);
        assert!(!request.headers.contains_key("x-brender-worker-identity"));
        let secret = body.worker_secret.expose();
        assert!(!format!("{body:?}").contains(secret.as_ref()));
        self.token = format!("Bearer brw_{ID}_{secret}");
        request.reply(reply).await
    }

    async fn scene(&self, data: &[u8]) -> Test {
        let get = self.request("GET /scene").await?;
        assert!(
            get.headers
                .get("accept-encoding")
                .is_some_and(|v| v == "identity")
        );
        get.bytes(200, data).await
    }

    async fn start_batch(&mut self, data: &[u8]) -> Test {
        self.register(false).await?;
        let claim = self.post("claim").await?;
        assert!(claim.json()?.get("previous").is_some_and(Value::is_null));
        claim
            .reply(json!({"chunk":{"chunk_index":0,"epoch":7,"frames":[1]}}))
            .await?;
        self.scene(data).await
    }

    async fn end(&self, expected: End) -> Test {
        let request = self.post("end").await?;
        let body: EndRequest = serde_json::from_slice(&request.body)?;
        assert_eq!(body.reason, expected);
        assert_eq!(body.report.failure.is_some(), expected == End::SceneFailed);
        request.reply(json!({})).await
    }

    fn signed(&self) -> Value {
        json!({"url":format!("{}/object",self.url),"headers":{"X-Signed":"exact-value"}})
    }

    async fn put(&self, meta: &Value) -> Test<Vec<u8>> {
        let put = self.request("PUT /object").await?;
        assert!(
            put.headers
                .get("x-signed")
                .is_some_and(|s| s == "exact-value")
        );
        assert_eq!(meta.get("size"), Some(&json!(put.body.len())));
        assert_eq!(
            meta.get("md5"),
            Some(&json!(hex(&md5::Md5::digest(&put.body))))
        );
        let bytes = put.body.clone();
        put.bytes(200, b"").await?;
        Ok(bytes)
    }

    async fn next(&self, generation: i64, command: Value) -> Test {
        let request = self.post("session/next").await?;
        let body = request.json()?;
        assert_eq!(body.get("generation"), Some(&json!(generation)));
        assert_eq!(body.get("wait_seconds"), Some(&json!(25)));
        request.reply(command).await
    }

    async fn ready(&self, generation: i64) -> Test {
        let ready = self.post("session/ready").await?;
        assert_eq!(ready.json()?, json!({"generation":generation}));
        ready.reply(json!({})).await
    }

    async fn finish(&self, id: &str) -> Test<FinishCommandRequest> {
        let request = self.post("session/commands/finish").await?;
        let body: FinishCommandRequest = serde_json::from_slice(&request.body)?;
        assert_eq!(body.command_id.as_ref(), id);
        assert!(body.succeeded);
        request.reply(json!({})).await?;
        Ok(body)
    }
}

async fn exercise(
    mode: &'static str,
    expected: End,
    serve: impl AsyncFnOnce(&mut Server) -> Test,
) -> Test {
    let mut server = Server::bind().await?;
    let config = config(server.url.clone())?;
    let worker = async {
        let end = Box::pin(run(config, fake(mode, Path::new("unused")))).await?;
        assert_eq!(end, expected);
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    timeout(Duration::from_secs(20), async {
        tokio::try_join!(serve(&mut server), worker)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn batch_leased_render_and_verified_commit() -> Test {
    exercise("ok",End::NoWork,async |server|{
        server.start_batch(SCENE).await?;
        let beat=server.post("heartbeat").await?;
        let body:HeartbeatRequest=serde_json::from_slice(&beat.body)?;
        assert!(matches!(body,HeartbeatRequest::Leased{lease,current_frame:Some(frame),..} if i64::from(lease.epoch)==7 && i64::from(frame)==1));
        beat.reply(json!({})).await?;
        let request=server.post("frames/upload").await?;
        let meta=request.json()?;
        request.reply(server.signed()).await?;
        let data=server.put(&meta).await?;
        assert!(data.starts_with(b"\x89PNG"));
        assert!(!data.windows(4).any(|w|w==b"tEXt"));
        let commit=server.post("frames/commit").await?;
        let parts:Value=serde_json::from_str(commit.headers.get("x-brender-frame-parts").ok_or("missing telemetry")?)?;
        assert_eq!(parts.get("sampling_ms"),Some(&json!(3)));
        assert!(parts.get("upload_ms").is_some_and(Value::is_number));
        let body=commit.json()?;
        for (key,value) in meta.as_object().ok_or("missing request")?{assert_eq!(body.get(key),Some(value));}
        commit.reply(json!({})).await?;
        let claim=server.post("claim").await?;
        assert_eq!(claim.json()?.pointer("/previous/epoch"),Some(&json!(7)));
        claim.reply(json!({"end":"no_work"})).await?;
        server.end(End::NoWork).await
    }).await
}

#[tokio::test]
async fn false_gpu_claims_fail_before_render() -> Test {
    for (mode, reason) in [("cpu", "gpu_inactive"), ("flag", "gpu_inactive")] {
        exercise(mode, End::SceneFailed, async |server| {
            server.start_batch(SCENE).await?;
            let end = server.post("end").await?;
            let body = end.json()?;
            assert_eq!(body.get("reason"), Some(&json!("scene_failed")));
            assert_eq!(body.pointer("/report/failure/reason"), Some(&json!(reason)));
            let tail = body
                .pointer("/report/failure/output_tail")
                .and_then(Value::as_str)
                .ok_or("tail")?;
            assert!(tail.contains("device check") && !tail.contains("hidden"));
            end.reply(json!({})).await
        })
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn batch_long_unicode_wrong_engine_preserves_cycles_hint() -> Test {
    exercise("wrong_engine_open", End::SceneFailed, async |server| {
        server.start_batch(SCENE).await?;
        let end = server.post("end").await?;
        let body = end.json()?;
        assert_eq!(body.get("reason"), Some(&json!("scene_failed")));
        assert_eq!(
            body.pointer("/report/failure/reason"),
            Some(&json!("wrong_engine"))
        );
        let message = body
            .pointer("/report/failure/message")
            .and_then(Value::as_str)
            .ok_or("message")?;
        assert!(
            message.starts_with(
                "scene failed (WrongEngine): set bpy.context.scene.render.engine = 'CYCLES';"
            ),
            "{message}"
        );
        assert!(message.chars().count() <= brender_protocol::MAX_ERROR_CHARS);
        end.reply(json!({})).await
    })
    .await
}

#[path = "http/session.rs"]
mod session;
#[path = "http/transport.rs"]
mod transport;

#[tokio::test]
async fn lost_lease_interrupts_hung_render_and_reclaims_without_upload() -> Test {
    exercise("lease", End::NoWork, async |server| {
        server.register_with_interval(false, 1).await?;
        server
            .post("claim")
            .await?
            .reply(json!({"chunk":{"chunk_index":3,"epoch":7,"frames":[5]}}))
            .await?;
        server.scene(SCENE).await?;
        server.post("heartbeat").await?.reply(json!({})).await?;
        let periodic = server.post("heartbeat").await?;
        let body = periodic.json()?;
        assert_eq!(body.get("current_frame"), Some(&json!(5)));
        assert_eq!(body.pointer("/lease/epoch"), Some(&json!(7)));
        periodic.bytes(409, br#"{"code":"lease_lost"}"#).await?;
        let reclaim = server.post("claim").await?;
        assert_eq!(reclaim.json()?.get("previous"), body.get("lease"));
        reclaim.reply(json!({"end":"no_work"})).await?;
        server.end(End::NoWork).await
    })
    .await
}

#[tokio::test]
async fn marker_cameras_retry_short_and_bad_md5_scenes_and_replay_conditional_put() -> Test {
    exercise("markers", End::NoWork, async |server| {
        server.register(false).await?;
        let chunk = json!({"chunk_index":0, "epoch":1, "frames":[1,2]});
        server
            .post("claim")
            .await?
            .reply(json!({"chunk":chunk}))
            .await?;
        server.request("GET /scene").await?.bytes(429, b"").await?;
        server.scene(b"short").await?;
        server.scene(b"BLENDER-changed").await?;
        server.scene(SCENE).await?;
        for frame in 1..=2 {
            server.post("heartbeat").await?.reply(json!({})).await?;
            let upload = server.post("frames/upload").await?;
            let meta = upload.json()?;
            assert_eq!(meta.get("frame"), Some(&json!(frame)));
            let url = format!("{}/object", server.url);
            let headers = json!({"x-goog-if-generation-match":"0"});
            upload.reply(json!({"url":url, "headers":headers})).await?;
            let statuses: &[u16] = if frame == 1 { &[503, 412] } else { &[412] };
            for &code in statuses {
                let request = server.request("PUT /object").await?;
                let condition = request.headers.get("x-goog-if-generation-match");
                assert!(condition.is_some_and(|v| v == "0"));
                let digest = hex(&md5::Md5::digest(&request.body));
                assert_eq!(meta.get("md5"), Some(&json!(digest)));
                request.bytes(code, b"").await?;
            }
            let commit = server.post("frames/commit").await?;
            assert_eq!(commit.json()?.get("frame"), Some(&json!(frame)));
            commit.reply(json!({})).await?;
        }
        server
            .post("claim")
            .await?
            .reply(json!({"end":"no_work"}))
            .await?;
        server.end(End::NoWork).await
    })
    .await
}

#[tokio::test]
async fn corrupt_scene_requires_matching_size_and_md5_and_different_sha() -> Test {
    exercise("ok", End::SceneFailed, async |server| {
        let mut work = assignment(&server.url, false);
        *work.get_mut("scene_sha256").ok_or("sha")? = json!("b".repeat(64));
        server.assign(work).await?;
        server
            .post("claim")
            .await?
            .reply(json!({"chunk":{"chunk_index":0,"epoch":1,"frames":[1]}}))
            .await?;
        server.scene(SCENE).await?;
        let request = server.post("end").await?;
        assert_eq!(
            request.json()?.pointer("/report/failure/reason"),
            Some(&json!("scene_corrupt"))
        );
        request.reply(json!({})).await
    })
    .await
}

#[tokio::test]
async fn repeated_short_downloads_end_after_three_attempts_without_blaming_scene() -> Test {
    exercise("ok", End::Crashed, async |server| {
        server.start_batch(b"short").await?;
        server.scene(b"short").await?;
        server.scene(b"short").await?;
        server.end(End::Crashed).await
    })
    .await
}

#[tokio::test]
async fn terminal_auth_and_exhausted_api_budget_skip_goodbye() -> Test {
    for (status, expected) in [
        (401, Error::WorkerEnded),
        (409, Error::WorkerEnded),
        (503, Error::Unreachable),
    ] {
        let mut server = Server::bind().await?;
        let config = config(server.url.clone())?;
        let serve = async {
            let mut work = assignment(&server.url, false);
            *work.get_mut("api_unreachable_seconds").ok_or("budget")? = json!(1);
            server.assign(work).await?;
            server
                .post("claim")
                .await?
                .bytes(
                    status,
                    if status == 409 {
                        br#"{"code":"worker_ended"}"#
                    } else {
                        b"{}"
                    },
                )
                .await?;
            if tokio::time::timeout(Duration::from_millis(1300), server.listener.accept())
                .await
                .is_ok()
            {
                return Err::<(), Box<dyn std::error::Error>>(
                    "unexpected call after terminal refusal".into(),
                );
            }
            Ok(())
        };
        let (answer, result) = tokio::join!(
            serve,
            Box::pin(run(config, fake("ok", Path::new("unused"))))
        );
        answer?;
        assert_eq!(result, Err(expected));
    }
    Ok(())
}

#[tokio::test]
async fn batch_worker_renders_webp_and_jpeg_frames_end_to_end() -> Test {
    for wire_fmt in ["webp", "jpeg"] {
        exercise("ok", End::NoWork, async |server| {
            let mut work = assignment(&server.url, false);
            *work
                .pointer_mut("/work/render/format")
                .ok_or("format field")? = json!(wire_fmt);
            server.assign(work).await?;
            server
                .post("claim")
                .await?
                .reply(json!({"chunk":{"chunk_index":0,"epoch":1,"frames":[1]}}))
                .await?;
            server.scene(SCENE).await?;
            server.post("heartbeat").await?.reply(json!({})).await?;
            let upload = server.post("frames/upload").await?;
            let meta = upload.json()?;
            upload.reply(server.signed()).await?;
            let bytes = server.put(&meta).await?;
            if wire_fmt == "webp" {
                assert_eq!(bytes.get(..4), Some(b"RIFF".as_slice()));
                assert_eq!(bytes.get(8..12), Some(b"WEBP".as_slice()));
                let img = webp_turbo::read(&bytes, webp_turbo::DecodeLimits::default())?;
                assert_eq!((img.width(), img.height()), (16, 16));
            } else {
                assert_eq!(bytes.get(..2), Some(&[0xff, 0xd8][..]));
                assert_eq!(bytes.get(bytes.len() - 2..), Some(&[0xff, 0xd9][..]));
                assert!(!bytes.windows(12).any(|w| w == b"Blender:File"));
            }
            server.post("frames/commit").await?.reply(json!({})).await?;
            server
                .post("claim")
                .await?
                .reply(json!({"end":"no_work"}))
                .await?;
            server.end(End::NoWork).await
        })
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn batch_worker_accepts_supported_5_3_2_patch_end_to_end() -> Test {
    exercise("version_532", End::NoWork, async |server| {
        server.start_batch(SCENE).await?;
        server.post("heartbeat").await?.reply(json!({})).await?;
        let request = server.post("frames/upload").await?;
        let meta = request.json()?;
        request.reply(server.signed()).await?;
        let _ = server.put(&meta).await?;
        server.post("frames/commit").await?.reply(json!({})).await?;
        server
            .post("claim")
            .await?
            .reply(json!({"end":"no_work"}))
            .await?;
        server.end(End::NoWork).await
    })
    .await
}
