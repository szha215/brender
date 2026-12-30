use std::{io, time::Duration};

use brender_protocol::client::fleet::{FleetEventEnvelope, FleetSnapshot, validate_event_id};
use futures_util::{
    StreamExt, TryStreamExt,
    stream::{self, BoxStream},
};
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE};
use serde::Deserialize;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt},
    time::timeout,
};
use tokio_util::io::StreamReader;

use crate::{
    ANSWER_TIMEOUT, BrenderApi, CallPolicy, ClientError, Result, Retry,
    api::{RequestKind, bounded, status_error},
};

const EVENT_STREAM: &str = "text/event-stream";
const MAX_EVENT_BYTES: usize = 1024 * 1024;

pub type FleetEventStream = BoxStream<'static, Result<FleetEventEnvelope>>;

struct SseReader<R> {
    reader: R,
    idle: Duration,
    saw_cr: bool,
    started: bool,
}

impl BrenderApi {
    pub async fn fleet(&self) -> Result<FleetSnapshot> {
        self.call(self.get("fleet"), RequestKind::Idempotent).await
    }

    pub async fn fleet_events(&self, last_event_id: Option<&str>) -> Result<FleetEventStream> {
        let api = self.with_policy(CallPolicy {
            deadline: None,
            idle_timeout: ANSWER_TIMEOUT,
            retry: Retry::Never,
        });
        let mut request = api
            .get("fleet/events")
            .header(ACCEPT, EVENT_STREAM)
            .header(ACCEPT_ENCODING, "identity");
        if let Some(id) = last_event_id.filter(|id| !id.is_empty()) {
            validate_event_id(id).map_err(|_| ClientError::InvalidRequest)?;
            request = request.header("Last-Event-ID", id);
        }
        let idle = api.policy.idle_timeout;
        let response = bounded(idle, api.send(request)).await?;
        if let Some(error) = status_error(response.status()) {
            return Err(error);
        }
        let mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next());
        if !response.status().is_success()
            || !mime.is_some_and(|v| v.trim().eq_ignore_ascii_case(EVENT_STREAM))
        {
            return Err(ClientError::Http);
        }
        let stream = SseReader {
            reader: StreamReader::new(response.bytes_stream().map_err(io::Error::other)),
            idle,
            saw_cr: false,
            started: false,
        };
        Ok(stream::try_unfold(stream, |mut reader| async move {
            Ok(reader.next_event().await?.map(|event| (event, reader)))
        })
        .boxed())
    }
}

impl<R: AsyncBufRead + Unpin> SseReader<R> {
    async fn bytes(&mut self) -> Result<&[u8]> {
        timeout(self.idle, self.reader.fill_buf())
            .await
            .map_err(|_| ClientError::DeadlineExceeded)?
            .map_err(|_| ClientError::Http)
    }

    async fn next_event(&mut self) -> Result<Option<FleetEventEnvelope>> {
        let mut record = Vec::new();
        let mut raw = 0;
        loop {
            let saw_cr = std::mem::take(&mut self.saw_cr);
            let bytes = self.bytes().await?;
            if bytes.is_empty() {
                return Ok(None);
            }
            if saw_cr && bytes.starts_with(b"\n") {
                self.reader.consume(1);
                if raw != 0 {
                    raw += 1;
                }
                continue;
            }
            let part = bytes
                .split_inclusive(|b| matches!(b, b'\r' | b'\n'))
                .next()
                .ok_or(ClientError::Http)?;
            let consumed = part.len();
            raw += consumed;
            if raw > MAX_EVENT_BYTES {
                return Err(ClientError::TooLarge);
            }
            if let Some(line) = part.strip_suffix(b"\r") {
                record.extend_from_slice(line);
                record.push(b'\n');
                self.saw_cr = true;
            } else {
                record.extend_from_slice(part);
            }
            self.reader.consume(consumed);
            if !record.ends_with(b"\n") {
                continue;
            }
            if !self.started {
                self.started = true;
                if record.starts_with(b"\xef\xbb\xbf") {
                    record.drain(..3);
                }
            }
            if raw == MAX_EVENT_BYTES && self.saw_cr && self.bytes().await?.starts_with(b"\n") {
                return Err(ClientError::TooLarge);
            }
            if record != b"\n" && !record.ends_with(b"\n\n") {
                continue;
            }
            let text = std::str::from_utf8(&record).map_err(|_| ClientError::Json)?;
            if let Some(event) = parse_event(text)? {
                return Ok(Some(event));
            }
            record.clear();
            raw = 0;
        }
    }
}

fn known(name: &str) -> bool {
    matches!(
        name,
        "snapshot" | "host_updated" | "worker_updated" | "heartbeat"
    )
}

fn parse_event(text: &str) -> Result<Option<FleetEventEnvelope>> {
    #[derive(Deserialize)]
    struct Tag {
        #[serde(rename = "type")]
        name: String,
    }
    let mut name = "";
    let mut id = None;
    let mut data = String::new();
    for line in text.lines() {
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "id" if !value.contains('\0') => {
                validate_event_id(value).map_err(|_| ClientError::Json)?;
                id = (!value.is_empty()).then_some(value);
            }
            "event" => name = value,
            "data" => {
                data.push_str(value);
                data.push('\n');
            }
            _ => {}
        }
    }
    if data.is_empty() || (!name.is_empty() && !known(name)) {
        return Ok(None);
    }
    let tag: Tag = serde_json::from_str(&data).map_err(|_| ClientError::Json)?;
    if !known(&tag.name) {
        return Ok(None);
    }
    if !name.is_empty() && name != tag.name {
        return Err(ClientError::Json);
    }
    let event = serde_json::from_str(&data).map_err(|_| ClientError::Json)?;
    Ok(Some(FleetEventEnvelope {
        id: id.map(str::to_owned),
        event,
    }))
}
