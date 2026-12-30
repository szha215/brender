use std::{sync::Arc, time::Duration};

use brender_protocol::{client::HealthAnswer, types::SecretUrl, wire::ErrorAnswer};
use brender_protocol::{
    host::{
        HostDisconnectRequest, HostEndedRequest, HostPollAnswer, HostPollRequest, HostTakeAnswer,
        HostTakeRequest,
    },
    types::{OperationId, PoolId},
};
use reqwest::{
    Client, Method, RequestBuilder, Response, StatusCode, Url,
    header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, HeaderValue},
    redirect, retry,
};
use serde::de::DeserializeOwned;
use tokio::time::{sleep, timeout};

use crate::{
    ANSWER_TIMEOUT, ClientConfig, ClientError, ConfigProblem, DEADLINE, FIRST_PAUSE, KEEP_ALIVE,
    MAX_PAUSE, MAX_WAIT_SECONDS, PROBE_TIMEOUT, Result, config::require_safe,
};

const MAX_KEY_LENGTH: usize = 128;
const MAX_API_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Retry {
    Automatic,
    Never,
}

#[derive(Clone, Copy, Debug)]
pub struct CallPolicy {
    pub deadline: Option<Duration>,
    pub idle_timeout: Duration,
    pub retry: Retry,
}

impl Default for CallPolicy {
    fn default() -> Self {
        Self {
            deadline: Some(DEADLINE),
            idle_timeout: ANSWER_TIMEOUT,
            retry: Retry::Automatic,
        }
    }
}

#[derive(Clone)]
pub struct BrenderApi {
    client: Client,
    storage_tls: Arc<tokio::sync::OnceCell<Client>>,
    pub(crate) config: Arc<ClientConfig>,
    pub(crate) policy: CallPolicy,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum RequestKind {
    Idempotent,
    Reconcile,
}

impl BrenderApi {
    pub fn new(config: ClientConfig) -> Result<Self> {
        let client = if config.api_url.scheme() == "https" {
            Self::https_client()?
        } else {
            Self::client_with_roots(rustls::RootCertStore::empty())?
        };
        Ok(Self {
            client,
            storage_tls: Arc::default(),
            config: Arc::new(config),
            policy: CallPolicy::default(),
        })
    }

    fn https_client() -> Result<Client> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        if roots.is_empty() {
            return Err(ConfigProblem::Tls.into());
        }
        Self::client_with_roots(roots)
    }

    fn client_with_roots(roots: rustls::RootCertStore) -> Result<Client> {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let tls = rustls::ClientConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .map_err(|_| ConfigProblem::Tls)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Client::builder()
            .use_preconfigured_tls(tls)
            .no_proxy()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .connect_timeout(ANSWER_TIMEOUT)
            .pool_idle_timeout(KEEP_ALIVE)
            .build()?)
    }

    #[must_use]
    pub fn with_policy(&self, mut policy: CallPolicy) -> Self {
        if policy.deadline.is_none() {
            policy.retry = Retry::Never;
        }
        Self {
            policy,
            ..self.clone()
        }
    }

    #[must_use]
    pub fn with_deadline(&self, budget: Duration) -> Self {
        self.with_policy(CallPolicy {
            deadline: Some(budget),
            idle_timeout: budget,
            ..self.policy
        })
    }

    pub async fn health(&self) -> Result<HealthAnswer> {
        self.call(
            self.client
                .get(self.endpoint("health"))
                .header(ACCEPT_ENCODING, "zstd"),
            RequestKind::Idempotent,
        )
        .await
    }

    async fn host_call<T: DeserializeOwned>(
        &self,
        pool: &PoolId,
        path: &str,
        request: &impl serde::Serialize,
    ) -> Result<T> {
        let mut url = self.config.api_url.clone();
        url.set_path(&format!("/host/v1/pools/{pool}/{path}"));
        self.answer(
            self.client
                .post(url)
                .bearer_auth(self.config.api_key.expose())
                .header(ACCEPT_ENCODING, "zstd")
                .timeout(PROBE_TIMEOUT)
                .json(request),
        )
        .await
    }

    pub async fn host_poll(
        &self,
        pool: &PoolId,
        request: &HostPollRequest,
    ) -> Result<HostPollAnswer> {
        self.host_call(pool, "poll", request).await
    }

    pub async fn host_take(
        &self,
        pool: &PoolId,
        id: &OperationId,
        request: &HostTakeRequest,
    ) -> Result<HostTakeAnswer> {
        self.host_call(pool, &format!("orders/{id}/take"), request)
            .await
    }

    pub async fn host_ended(
        &self,
        pool: &PoolId,
        id: &OperationId,
        request: &HostEndedRequest,
    ) -> Result<()> {
        self.host_call::<serde_json::Map<String, serde_json::Value>>(
            pool,
            &format!("orders/{id}/ended"),
            request,
        )
        .await
        .map(drop)
    }

    pub async fn host_disconnect(
        &self,
        pool: &PoolId,
        request: &HostDisconnectRequest,
    ) -> Result<()> {
        self.host_call::<serde_json::Map<String, serde_json::Value>>(pool, "disconnect", request)
            .await
            .map(drop)
    }

    fn endpoint(&self, path: &str) -> Url {
        let mut url = self.config.api_url.clone();
        url.set_path(&format!("/v1/{path}"));
        url
    }

    pub(crate) fn get(&self, path: &str) -> RequestBuilder {
        self.client
            .get(self.endpoint(path))
            .bearer_auth(self.config.api_key.expose())
            .header(ACCEPT_ENCODING, "zstd")
    }

    pub(crate) fn post(&self, path: &str) -> RequestBuilder {
        self.client
            .post(self.endpoint(path))
            .bearer_auth(self.config.api_key.expose())
            .header(ACCEPT_ENCODING, "zstd")
    }

    pub(crate) fn put_api(&self, path: &str) -> RequestBuilder {
        self.client
            .put(self.endpoint(path))
            .bearer_auth(self.config.api_key.expose())
            .header(ACCEPT_ENCODING, "zstd")
    }

    pub(crate) fn keyed(&self, path: &str, key: &str) -> Result<RequestBuilder> {
        if !(1..=MAX_KEY_LENGTH).contains(&key.len()) || !key.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(ClientError::InvalidRequest);
        }
        Ok(self.post(path).header("Idempotency-Key", key))
    }

    pub(crate) fn storage(&self, method: Method, address: &SecretUrl) -> Result<RequestBuilder> {
        let url = Url::parse(address.expose().as_ref()).map_err(|_| ClientError::InsecureUrl)?;
        require_safe(&url, &self.config.api_url)?;
        Ok(self.client.request(method, url))
    }

    pub(crate) async fn send(&self, request: RequestBuilder) -> Result<Response> {
        let mut request = request.build().map_err(|_| ClientError::InvalidRequest)?;
        if matches!(
            *request.method(),
            Method::POST | Method::PUT | Method::PATCH
        ) && request.body().is_none()
            && !request.headers().contains_key(CONTENT_LENGTH)
        {
            request
                .headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
        }
        require_safe(request.url(), &self.config.api_url)?;
        let client = if self.config.api_url.scheme() == "http" && request.url().scheme() == "https"
        {
            self.storage_tls
                .get_or_try_init(|| async {
                    tokio::task::spawn_blocking(Self::https_client)
                        .await
                        .map_err(std::io::Error::other)?
                })
                .await?
        } else {
            &self.client
        };
        Ok(client.execute(request).await?)
    }

    pub(crate) fn for_wait(&self, budget: Duration) -> Self {
        self.with_policy(CallPolicy {
            deadline: Some(budget),
            idle_timeout: ANSWER_TIMEOUT,
            ..self.policy
        })
    }

    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        kind: RequestKind,
    ) -> Result<T> {
        let budget = self.policy.deadline;
        let mut retry_error = None;
        let operation = async {
            let mut had_transient = false;
            let mut pause = FIRST_PAUSE;
            loop {
                let attempt = request.try_clone().ok_or(ClientError::InvalidRequest)?;
                let attempt = if budget.is_none_or(|limit| limit > self.policy.idle_timeout) {
                    attempt.timeout(self.policy.idle_timeout)
                } else {
                    attempt
                };
                let result = self.answer(attempt).await;
                match result {
                    Err(error @ (ClientError::Unavailable | ClientError::Http))
                        if self.policy.retry == Retry::Automatic =>
                    {
                        had_transient = true;
                        retry_error = Some(error);
                        backoff(&mut pause).await;
                        retry_error = None;
                    }
                    Err(_) if kind == RequestKind::Reconcile && had_transient => {
                        return Err(ClientError::OutcomeUnknown);
                    }
                    _ => return result,
                }
            }
        };
        let result = match budget {
            Some(limit) => bounded(limit, operation).await,
            None => operation.await,
        };
        match result {
            Err(
                ClientError::Http
                | ClientError::Json
                | ClientError::DeadlineExceeded
                | ClientError::Unavailable,
            ) if kind == RequestKind::Reconcile && budget != Some(Duration::ZERO) => {
                Err(ClientError::OutcomeUnknown)
            }
            Err(ClientError::DeadlineExceeded) => {
                Err(retry_error.unwrap_or(ClientError::DeadlineExceeded))
            }
            other => other,
        }
    }

    async fn answer<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T> {
        let response = self.send(request).await?;
        let status = response.status();
        if let Some(error) = status_error(status) {
            if response.url().path().starts_with("/host/v1/")
                && matches!(
                    status,
                    StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                )
                && let Ok(decoded) = read_api_body(response).await
                && let Ok(mut body) =
                    serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&decoded)
            {
                body.entry("message")
                    .or_insert_with(|| serde_json::Value::String(String::new()));
                if let Ok(answer) = serde_json::from_value::<ErrorAnswer>(body.into())
                    && matches!(
                        answer.code.as_str(),
                        "protocol_not_served" | "token_invalid" | "host_conflict"
                    )
                {
                    return Err(ClientError::Refused(answer));
                }
            }
            return Err(error);
        }
        let bytes = read_api_body(response).await?;
        if status.is_success() {
            serde_json::from_slice(&bytes).map_err(|_| ClientError::Json)
        } else {
            let refusal = serde_json::from_slice(&bytes).unwrap_or_else(|_| ErrorAnswer {
                code: format!("http_{}", status.as_u16()),
                message: status.to_string(),
                possible_seconds: None,
                needed_nano_usd: None,
                work: None,
            });
            Err(ClientError::Refused(refusal))
        }
    }
}

pub(crate) fn response_is_zstd(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("zstd"))
}

pub(crate) async fn read_api_body(mut response: Response) -> Result<Vec<u8>> {
    let is_zstd = response_is_zstd(&response);
    if response
        .content_length()
        .is_some_and(|n| n > MAX_API_RESPONSE_BYTES as u64)
    {
        return Err(ClientError::TooLarge);
    }
    let mut raw = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if raw.len().saturating_add(chunk.len()) > MAX_API_RESPONSE_BYTES {
            return Err(ClientError::TooLarge);
        }
        raw.extend_from_slice(&chunk);
    }
    if !is_zstd {
        return Ok(raw);
    }
    zstd_native::decompress_with_limit(&raw, MAX_API_RESPONSE_BYTES).map_err(|err| match err {
        zstd_native::Error::OutputTooLarge => ClientError::TooLarge,
        _ => ClientError::Json,
    })
}

pub(crate) fn status_error(status: StatusCode) -> Option<ClientError> {
    match status {
        StatusCode::UNAUTHORIZED => Some(ClientError::Unauthorized),
        StatusCode::FORBIDDEN => Some(ClientError::Forbidden),
        StatusCode::NOT_FOUND => Some(ClientError::NotFound),
        StatusCode::PAYLOAD_TOO_LARGE => Some(ClientError::TooLarge),
        StatusCode::TOO_MANY_REQUESTS => Some(ClientError::Unavailable),
        _ if status.is_server_error() => Some(ClientError::Unavailable),
        _ => None,
    }
}

pub(crate) async fn bounded<T>(
    budget: Duration,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    if budget.is_zero() {
        return Err(ClientError::DeadlineExceeded);
    }
    timeout(budget, operation)
        .await
        .map_err(|_| ClientError::DeadlineExceeded)?
}

pub(crate) async fn backoff(pause: &mut Duration) {
    sleep(*pause).await;
    *pause = (*pause * 2).min(MAX_PAUSE);
}

pub(crate) fn wait_seconds(remaining: Duration) -> u64 {
    let seconds = remaining
        .as_secs()
        .saturating_add(u64::from(remaining.subsec_nanos() > 0));
    seconds.min(MAX_WAIT_SECONDS)
}

pub(crate) fn wait_query(remaining: Duration, cursor: Option<&str>) -> Vec<(&'static str, String)> {
    let mut query = vec![("wait_seconds", wait_seconds(remaining).to_string())];
    if let Some(cursor) = cursor {
        query.push(("cursor", cursor.to_owned()));
    }
    query
}
