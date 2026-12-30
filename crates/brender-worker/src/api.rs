use std::{
    net::IpAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use brender_protocol::{
    API_SOCKET, FRAME_PARTS_HEADER, WORKER_PROTOCOL,
    types::{ApiToken, Positive, WorkerId, WorkerSecret},
    wire::{FramePartsIn, SignedUpload},
    worker::{
        ClaimAnswer, ClaimRequest, EndRequest, FinishCommandRequest, FrameCommitRequest,
        FrameFailureAnswer, FrameFailureRequest, FrameUploadRequest, GenerationAnswer,
        HeartbeatRequest, InterruptRequest, NextCommandAnswer, NextCommandRequest,
        PictureUploadAnswer, PictureUploadRequest, RegisterAnswer, RegisterRequest,
        SaveCommitRequest, SaveUploadAnswer, SaveUploadRequest, SessionCall,
    },
};
use reqwest::{Client, Response, Url, header::HeaderValue};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::time::{Instant, sleep, timeout};

use crate::{Error, Result, duration, millis};

const METADATA: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/identity";

pub struct Config {
    pub url: String,
    pub worker_id: WorkerId,
    pub start_token: ApiToken,
    pub identity_audience: Option<String>,
    pub relay: PathBuf,
}

impl Config {
    pub fn from_environment() -> Result<Self> {
        let required = |name| std::env::var(name).map_err(|_| Error::Config);
        let mut config = Self::new(
            required("BRENDER_API_URL")?,
            required("BRENDER_WORKER_ID")?
                .parse()
                .map_err(|_| Error::Config)?,
            ApiToken::new(required("BRENDER_START_TOKEN")?),
        );
        if let Some(value) = std::env::var_os("BRENDER_WORKER_IDENTITY_AUDIENCE") {
            config.identity_audience = Some(value.into_string().map_err(|_| Error::Config)?);
        } else if std::env::var_os("CLOUD_RUN_EXECUTION").is_some() {
            config.identity_audience = Some(config.url.clone());
        }
        Ok(config)
    }

    #[must_use]
    pub fn new(url: String, worker_id: WorkerId, start_token: ApiToken) -> Self {
        Self {
            url,
            worker_id,
            start_token,
            identity_audience: None,
            relay: API_SOCKET.into(),
        }
    }
}

pub struct Api {
    client: Client,
    base: String,
    token: ApiToken,
    pub(crate) budget: Duration,
    pub(crate) storage: crate::storage::Storage,
}

pub(crate) fn address(value: &str) -> Result<(Url, bool)> {
    let url = Url::parse(value).map_err(|_| Error::Config)?;
    let host = url.host_str().ok_or(Error::Config)?;
    let local = matches!(host, "localhost" | "[::1]")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if !(url.scheme() == "https" || local && url.scheme() == "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::Config);
    }
    Ok((url, local))
}

pub(crate) fn client_builder(relay: Option<&Path>) -> Result<reqwest::ClientBuilder> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    let tls = rustls::ClientConfig::builder_with_provider(
        rustls::crypto::aws_lc_rs::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .map_err(|_| Error::Config)?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let mut builder = Client::builder()
        .use_preconfigured_tls(tls)
        .no_proxy()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(60));
    if let Some(path) = relay {
        builder = builder.unix_socket(path.to_owned());
    }
    Ok(builder)
}

fn client(relay: Option<&Path>) -> Result<Client> {
    client_builder(relay)?
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|_| Error::Config)
}

async fn bounded(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unreachable)? {
        if chunk.len() > limit - body.len() {
            return Err(Error::Protocol);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn identity(audience: &str, metadata: &str) -> Result<HeaderValue> {
    if audience.trim().is_empty() {
        return Err(Error::Identity);
    }
    let http = client(None)?;
    for _ in 0..3 {
        let Ok(answer) = http
            .get(metadata)
            .query(&[("audience", audience), ("format", "full")])
            .header("Metadata-Flavor", "Google")
            .timeout(Duration::from_secs(2))
            .send()
            .await
        else {
            continue;
        };
        if answer.status() != 200
            || answer
                .headers()
                .get("Metadata-Flavor")
                .is_none_or(|h| h != "Google")
        {
            continue;
        }
        let body = bounded(answer, 16384).await.map_err(|_| Error::Identity)?;
        let value = std::str::from_utf8(&body)
            .map_err(|_| Error::Identity)?
            .trim();
        if value.is_empty() {
            continue;
        }
        let mut token = HeaderValue::from_str(value).map_err(|_| Error::Identity)?;
        token.set_sensitive(true);
        return Ok(token);
    }
    Err(Error::Identity)
}

fn refusal(status: u16, body: &[u8]) -> Error {
    if status == 401 {
        return Error::WorkerEnded;
    }
    let answer = serde_json::from_slice::<Value>(body).unwrap_or_default();
    match answer.get("code").and_then(Value::as_str) {
        Some("lease_lost") => Error::LeaseLost,
        Some("lease_expired") => Error::LeaseExpired,
        Some("frame_closed") => Error::Closed,
        Some("object_mismatch") => Error::Mismatch,
        Some("scene_missing" | "too_early") => Error::RetrySave,
        Some("session_ended") => Error::Stopped,
        Some("job_ended") => Error::JobEnded,
        Some("worker_ended") => Error::WorkerEnded,
        Some("old_generation" | "stale_generation" | "generation_mismatch") => Error::Stale,
        _ => Error::Refused(status),
    }
}

pub(crate) async fn backoff(start: Instant, budget: Duration, delay: &mut Duration) -> bool {
    if start.elapsed() + *delay >= budget {
        return false;
    }
    sleep(*delay).await;
    *delay = (*delay * 2).min(Duration::from_secs(15));
    start.elapsed() < budget
}

#[derive(Deserialize)]
struct Ack {}

impl Api {
    pub async fn register(config: Config, started: Instant) -> Result<(Self, RegisterAnswer)> {
        let (url, local) = address(&config.url)?;
        if url.query().is_some() {
            return Err(Error::Config);
        }
        let prefix = format!("brt_{}_", config.worker_id);
        if !config
            .start_token
            .expose()
            .strip_prefix(&prefix)
            .is_some_and(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
        {
            return Err(Error::Config);
        }
        let relay = config.relay.try_exists()?.then_some(config.relay.as_path());
        let mut api = Self {
            client: client(relay.filter(|_| local))?,
            base: format!("{}/worker/v1", url.as_str().trim_end_matches('/')),
            token: config.start_token,
            budget: Duration::from_secs(300),
            storage: crate::storage::Storage::new(relay)?,
        };
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|_| Error::Io)?;
        let secret = WorkerSecret::new(crate::hex(&bytes).try_into()?);
        let header = match config.identity_audience {
            Some(audience) => Some((
                "X-Brender-Worker-Identity",
                identity(&audience, METADATA).await?,
            )),
            None => None,
        };
        let message = RegisterRequest {
            protocol: WORKER_PROTOCOL.try_into()?,
            worker_secret: secret,
            uptime_ms: millis(started.elapsed()),
        };
        let answer: RegisterAnswer = api.post("register", &message, header).await?;
        api.token = ApiToken::new(format!(
            "brw_{}_{}",
            config.worker_id,
            message.worker_secret.expose()
        ));
        api.budget = duration(answer.api_unreachable_seconds);
        api.storage.budget = api.budget;
        Ok((api, answer))
    }

    async fn post<A: DeserializeOwned>(
        &self,
        path: &str,
        message: &impl Serialize,
        header: Option<(&str, HeaderValue)>,
    ) -> Result<A> {
        let mut request = self
            .client
            .post(format!("{}/{path}", self.base))
            .bearer_auth(self.token.expose())
            .json(message);
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        let started = Instant::now();
        let mut delay = Duration::from_secs(1);
        timeout(self.budget, async {
            loop {
                let attempt = request.try_clone().ok_or(Error::Protocol)?;
                if let Ok(response) = attempt.send().await {
                    let status = response.status().as_u16();
                    if !matches!(status, 408 | 429 | 500..=599) {
                        match bounded(response, 1 << 20).await {
                            Ok(body) if status != 200 => return Err(refusal(status, &body)),
                            Ok(body) => {
                                return serde_json::from_slice(&body).map_err(|_| Error::Protocol);
                            }
                            Err(Error::Unreachable) => (),
                            Err(e) => return Err(e),
                        }
                    }
                }
                if !backoff(started, self.budget, &mut delay).await {
                    return Err(Error::Unreachable);
                }
            }
        })
        .await
        .map_err(|_| Error::Unreachable)?
    }

    pub async fn claim_chunk(&self, request: &ClaimRequest) -> Result<ClaimAnswer> {
        self.post("claim", request, None).await
    }

    pub async fn heartbeat(&self, request: &HeartbeatRequest) -> Result<()> {
        self.post::<Ack>("heartbeat", request, None).await.map(drop)
    }

    pub async fn request_frame_upload(&self, request: &FrameUploadRequest) -> Result<SignedUpload> {
        self.post("frames/upload", request, None).await
    }

    pub async fn commit_frame(
        &self,
        request: &FrameCommitRequest,
        parts: &FramePartsIn,
    ) -> Result<()> {
        let mut value = serde_json::to_value(parts).map_err(|_| Error::Protocol)?;
        value
            .as_object_mut()
            .ok_or(Error::Protocol)?
            .retain(|_, v| !v.is_null());
        let header = HeaderValue::from_str(&value.to_string()).map_err(|_| Error::Protocol)?;
        self.post::<Ack>("frames/commit", request, Some((FRAME_PARTS_HEADER, header)))
            .await
            .map(drop)
    }

    pub async fn frame_failure(&self, request: &FrameFailureRequest) -> Result<FrameFailureAnswer> {
        self.post("frames/failure", request, None).await
    }

    pub async fn end_worker(&self, request: &EndRequest) -> Result<()> {
        request.validate()?;
        self.post::<Ack>("end", request, None).await.map(drop)
    }

    pub async fn session_ready(&self, generation: Positive) -> Result<()> {
        self.post::<Ack>("session/ready", &SessionCall { generation }, None)
            .await
            .map(drop)
    }

    pub async fn next_command(&self, request: &NextCommandRequest) -> Result<NextCommandAnswer> {
        let value: Value = self.post("session/next", request, None).await?;
        for field in [
            value.get("generation"),
            value.pointer("/command/generation"),
        ]
        .into_iter()
        .flatten()
        {
            if field.as_i64() != Some(request.generation.into()) {
                return Err(Error::Stale);
            }
        }
        serde_json::from_value(value).map_err(|_| Error::Protocol)
    }

    pub async fn finish_command(&self, request: &FinishCommandRequest) -> Result<()> {
        request.result.validate()?;
        self.post::<Ack>("session/commands/finish", request, None)
            .await
            .map(drop)
    }

    pub async fn interrupt(&self, request: &InterruptRequest) -> Result<GenerationAnswer> {
        request.result.validate()?;
        self.post("session/commands/interrupt", request, None).await
    }

    pub async fn request_picture_upload(
        &self,
        request: &PictureUploadRequest,
    ) -> Result<PictureUploadAnswer> {
        self.post("session/pictures/upload", request, None).await
    }

    pub async fn request_save_upload(
        &self,
        request: &SaveUploadRequest,
    ) -> Result<SaveUploadAnswer> {
        self.post("session/saves/upload", request, None).await
    }

    pub async fn commit_save(&self, request: &SaveCommitRequest) -> Result<()> {
        self.post::<Ack>("session/saves/commit", request, None)
            .await
            .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::{Error, identity};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    #[tokio::test]
    async fn identity_requires_metadata_attestation_and_nonempty_token()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let metadata = format!("http://{}/identity", listener.local_addr()?);
        let server = async {
            for (flavor, body) in [
                ("", "token"),
                ("Metadata-Flavor: other\r\n", "token"),
                ("Metadata-Flavor: Google\r\n", " "),
                ("Metadata-Flavor: Google\r\n", "token"),
            ] {
                let mut connection = BufReader::new(listener.accept().await?.0);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    if connection.read_line(&mut request).await? == 0 {
                        return Err(std::io::ErrorKind::UnexpectedEof.into());
                    }
                }
                assert!(request.starts_with("GET /identity?audience=example&format=full "));
                assert!(request.to_lowercase().contains("metadata-flavor: google"));
                assert!(!request.to_lowercase().contains("authorization:"));
                let response = format!(
                    "HTTP/1.1 200 OK\r\n{flavor}Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                connection.write_all(response.as_bytes()).await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let client = async {
            assert!(matches!(
                identity("example", &metadata).await,
                Err(Error::Identity)
            ));
            let token = identity("example", &metadata).await?;
            assert!(token.is_sensitive() && token == "token");
            Ok::<_, Error>(())
        };
        let (responses, authenticated) =
            tokio::time::timeout(std::time::Duration::from_secs(8), async {
                tokio::join!(server, client)
            })
            .await?;
        responses?;
        authenticated?;
        Ok(())
    }
}
