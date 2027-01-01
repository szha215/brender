use std::{collections::BTreeMap, error::Error, time::Duration};

use brender_client::ClientConfig;
use brender_mcp::{McpError, serve_transport};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};

#[path = "rpc/commands.rs"]
mod commands;
#[path = "rpc/deadlines.rs"]
mod deadlines;
#[path = "rpc/sessions.rs"]
mod sessions;

type Test<T = ()> = Result<T, Box<dyn Error>>;
const SESSION: &str = "ses-bbbbbbbbbbbbbbbbbbbb";
const HASH: &str = "eb1907e5ad1382e9acbcb3a331b89c1c527632597a87ed320fc7f44ac7d2772f";
const TIME: &str = "2026-01-01T00:00:00Z";
const LIMIT: Duration = Duration::from_secs(8);

fn key() -> String {
    format!("brender_aaaaaaaaaaaa_{}", "1".repeat(64))
}

enum Outcome {
    Success,
    Error,
}

struct Rpc {
    listener: TcpListener,
    url: String,
    pipe: BufReader<DuplexStream>,
    server: JoinHandle<Result<(), McpError>>,
    instructions: String,
    request_id: u64,
}

impl Rpc {
    async fn open() -> Test<Self> {
        Self::configured(None).await
    }

    async fn configured(default_target: Option<String>) -> Test<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        let mut config = ClientConfig::new(&url, &key())?;
        if default_target.is_some() {
            config
                .targets
                .insert("api_key".into(), vec!["gcp/l4".into()]);
            config.targets.insert(
                key(),
                vec![key(), "https://example.invalid/signed-secret".into()],
            );
        }
        config.default_target = default_target;
        config
            .targets
            .insert("draw".into(), vec!["mac-1".into(), "gcp/l4".into()]);
        let (client, server) = duplex(8192);
        let mut rpc = Self {
            listener,
            url,
            pipe: BufReader::new(client),
            server: tokio::spawn(serve_transport(config, server)),
            instructions: String::new(),
            request_id: 1,
        };
        rpc.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}
        }})).await?;
        let init = rpc.receive().await?;
        assert_eq!(init.pointer("/serverInfo/name"), Some(&json!("brender")));
        assert!(init.pointer("/capabilities/tools").is_some());
        rpc.instructions = init
            .get("instructions")
            .and_then(Value::as_str)
            .ok_or("missing instructions")?
            .to_owned();
        rpc.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        Ok(rpc)
    }

    async fn send(&mut self, request: Value) -> Test {
        self.pipe
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await?;
        Ok(())
    }

    async fn receive(&mut self) -> Test<Value> {
        let mut line = String::new();
        timeout(LIMIT, self.pipe.read_line(&mut line)).await??;
        for forbidden in [
            key().as_str(),
            &"1".repeat(64),
            "signed-secret",
            "header-secret",
        ] {
            assert!(!line.contains(forbidden), "secret exposed in JSON-RPC");
        }
        let value: Value = serde_json::from_str(&line)?;
        assert_eq!(value.get("jsonrpc"), Some(&json!("2.0")));
        value
            .get("result")
            .cloned()
            .ok_or_else(|| "missing RPC result".into())
    }

    async fn call(&mut self, name: &str, args: Value) -> Test {
        self.request_id += 1;
        self.send(
            json!({"jsonrpc":"2.0","id":self.request_id,"method":"tools/call",
            "params":{"name":name,"arguments":args}}),
        )
        .await
    }

    async fn cancel(&mut self) -> Test {
        self.send(
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":self.request_id}}),
        )
        .await
    }

    async fn failure(&mut self) -> Test<String> {
        let (text, images) = self.result(Outcome::Error).await?;
        assert_eq!(images.len(), 0);
        Ok(text)
    }

    async fn success(&mut self) -> Test<(String, Vec<ContentBlock>)> {
        self.result(Outcome::Success).await
    }

    async fn result(&mut self, expected: Outcome) -> Test<(String, Vec<ContentBlock>)> {
        let result: CallToolResult = serde_json::from_value(self.receive().await?)?;
        let mut blocks = result.content.into_iter();
        let text = blocks
            .next()
            .and_then(|b| b.as_text().map(|t| t.text.clone()))
            .ok_or("missing text")?;
        assert_eq!(
            result.is_error,
            Some(matches!(expected, Outcome::Error)),
            "{text}"
        );
        Ok((text, blocks.collect()))
    }

    async fn close(self) -> Test {
        drop(self.pipe);
        timeout(LIMIT, self.server).await???;
        Ok(())
    }

    async fn accept(&self, route: &str) -> Test<Exchange> {
        let (stream, _) = timeout(LIMIT, self.listener.accept()).await??;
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
            let (name, value) = line.split_once(':').ok_or("invalid header")?;
            headers.insert(name.to_lowercase(), value.trim().to_owned());
        }
        if route.contains(" /v1/") && route != "GET /v1/health" {
            assert!(
                headers
                    .get("authorization")
                    .is_some_and(|h| *h == format!("Bearer {}", key()))
            );
        } else {
            assert!(!headers.contains_key("authorization"));
        }
        let len = headers
            .get("content-length")
            .map(|s| s.parse())
            .transpose()?
            .unwrap_or(0);
        let mut body = vec![0; len];
        reader.read_exact(&mut body).await?;
        Ok(Exchange {
            stream: reader.into_inner(),
            body,
            headers,
        })
    }
}

struct Exchange {
    stream: TcpStream,
    body: Vec<u8>,
    headers: BTreeMap<String, String>,
}

impl Exchange {
    async fn expect_disconnect(mut self) -> Test {
        let mut byte = [0];
        assert_eq!(timeout(LIMIT, self.stream.read(&mut byte)).await??, 0);
        Ok(())
    }

    async fn bytes(mut self, status: u16, body: &[u8]) -> Test {
        let head = format!(
            "HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        self.stream.write_all(head.as_bytes()).await?;
        self.stream.write_all(body).await?;
        Ok(())
    }

    async fn json(self, value: Value) -> Test {
        self.bytes(200, value.to_string().as_bytes()).await
    }
}

#[tokio::test]
async fn live_inventory_and_instructions_fit_the_v4_budget() -> Test {
    let mut rpc = Rpc::open().await?;
    rpc.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
        .await?;
    let result = rpc.receive().await?;
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .ok_or("missing tools")?;
    let manifest: Value =
        serde_json::from_str(include_str!("../../../contracts/v4/manifest.json"))?;
    let names: Vec<_> = tools.iter().map(|tool| tool.get("name")).collect();
    assert_eq!(manifest.get("mcp_tool_names"), Some(&json!(names)));
    let budget = manifest
        .get("mcp_compact_schema_chars")
        .and_then(Value::as_u64)
        .ok_or("no budget")?;
    let count = rpc.instructions.chars().count() + serde_json::to_string(tools)?.chars().count();
    assert!(
        u64::try_from(count)? <= budget,
        "{count} compact characters"
    );
    assert!(
        u64::try_from(rpc.instructions.chars().count() + result.to_string().chars().count())?
            <= budget
    );
    assert!(rpc.instructions.contains("stop_session") && rpc.instructions.contains("  | "));
    let start = result
        .pointer("/tools/1/inputSchema/properties")
        .ok_or("missing start schema")?;
    assert_eq!(
        start.pointer("/provider/type"),
        Some(&json!(["string", "null"]))
    );
    assert_eq!(
        start.pointer("/provider/enum"),
        Some(&json!(["local", "gcp", "aws", null]))
    );
    assert_eq!(start.pointer("/minutes/minimum"), Some(&json!(1)));
    assert_eq!(
        result.pointer("/tools/2/inputSchema/properties/width/maximum"),
        Some(&json!(16_384))
    );
    rpc.close().await
}
