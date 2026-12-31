use std::{collections::BTreeMap, error::Error, time::Duration};

use brender_client::{BrenderApi, ClientConfig};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

#[path = "http/control.rs"]
mod control;
#[path = "http/fleet.rs"]
mod fleet;
#[path = "http/transfers.rs"]
mod transfers;
#[path = "http/workflow.rs"]
mod workflow;

type Test<T = ()> = Result<T, Box<dyn Error>>;

const JOB: &str = "job-aaaaaaaaaaaaaaaaaaaa";
const SESSION: &str = "ses-bbbbbbbbbbbbbbbbbbbb";
const HASH: &str = "a200b7348b45850355a6806f54cf74d14b7b0e21b2908025ffe8178de0473d6e";
const TIME: &str = "2026-01-01T00:00:00Z";

fn key() -> String {
    format!("render_aaaaaaaaaaaa_{}", "1".repeat(64))
}

struct Server {
    listener: TcpListener,
    url: String,
}

struct Exchange {
    first_line: String,
    stream: TcpStream,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Server {
    async fn start() -> Test<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        Ok(Self { listener, url })
    }

    fn api(&self) -> Test<BrenderApi> {
        Ok(BrenderApi::new(ClientConfig::new(&self.url, &key())?)?
            .with_deadline(Duration::from_secs(6)))
    }

    async fn accept_post(&self, path: &str, body: &[u8]) -> Test<Exchange> {
        let mut exchange = self.accept(&format!("POST {path}")).await?;
        let Some(length) = exchange.headers.get("content-length") else {
            exchange
                .stream
                .write_all(b"HTTP/1.1 411 Length Required\r\nContent-Length: 0\r\n\r\n")
                .await?;
            return Err(format!("411 Length Required for POST {path}").into());
        };
        assert_eq!(length, &body.len().to_string());
        assert_eq!(exchange.body, body);
        Ok(exchange)
    }

    async fn accept(&self, route: &str) -> Test<Exchange> {
        let exchange = self.accept_any().await?;
        assert_eq!(exchange.first_line, format!("{route} HTTP/1.1"));
        Ok(exchange)
    }

    async fn accept_any(&self) -> Test<Exchange> {
        let (stream, _) = timeout(Duration::from_secs(5), self.listener.accept()).await??;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let first_line = line.trim_end().to_owned();
        let mut headers = BTreeMap::new();
        loop {
            line.clear();
            reader.read_line(&mut line).await?;
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').ok_or("invalid header")?;
            headers.insert(name.to_lowercase(), value.trim().to_owned());
        }
        let len = headers
            .get("content-length")
            .map(|s| s.parse())
            .transpose()?
            .unwrap_or(0);
        let mut body = vec![0; len];
        reader.read_exact(&mut body).await?;
        if first_line.contains(" /v1/") && !first_line.starts_with("GET /v1/health ") {
            assert!(
                headers
                    .get("authorization")
                    .is_some_and(|value| *value == format!("Bearer {}", key()))
            );
        } else {
            assert!(!headers.contains_key("authorization"));
        }
        Ok(Exchange {
            first_line,
            stream: reader.into_inner(),
            headers,
            body,
        })
    }
}

impl Exchange {
    async fn answer(self, status: u16, value: Value) -> Test {
        self.bytes(status, "", value.to_string().as_bytes()).await
    }

    async fn bytes(mut self, status: u16, headers: &str, body: &[u8]) -> Test {
        let head = format!(
            "HTTP/1.1 {status} Test\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n",
            body.len()
        );
        self.stream.write_all(head.as_bytes()).await?;
        self.stream.write_all(body).await?;
        Ok(())
    }
}

fn job(state: &str) -> Value {
    let workspace = "demo";
    json!({
        "project_id": workspace,
        "job_id":JOB, "state":state, "pool":"mac-1", "scene_sha256":HASH, "format":"png",
        "image":{"slot":1, "digest":format!("sha256:{HASH}"),"worker_protocol":4,"blender_version":"5.3.1"},
        "frames":{"total":5,"done":5,"failed":0,"skipped":0},
        "cost":{"settled_nano_usd":0,"reserved_nano_usd":0},
        "created_at":TIME, "cursor":"a+b", "future":true
    })
}
