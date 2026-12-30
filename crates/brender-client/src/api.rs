use std::time::Duration;

use brender_protocol::{client::HealthAnswer, types::SecretUrl, wire::ErrorAnswer};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url, redirect, retry};
use serde::de::DeserializeOwned;
use tokio::time::{sleep, timeout};

use crate::{
    ANSWER_TIMEOUT, ClientConfig, ClientError, DEADLINE, FIRST_PAUSE, KEEP_ALIVE, MAX_PAUSE,
    MAX_WAIT_SECONDS, Result, config::require_safe,
};

#[derive(Clone)]
pub struct BrenderApi {
    client: Client,
    config: ClientConfig,
    pub(crate) deadline: Duration,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Retry {
    Idempotent,
    Reconcile,
    Never,
}

impl BrenderApi {
    pub fn new(config: ClientConfig) -> Result<Self> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        if roots.is_empty() && config.api_url.scheme() == "https" {
            return Err(ClientError::InvalidConfig);
        }
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let tls = rustls::ClientConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .map_err(|_| ClientError::InvalidConfig)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let client = Client::builder()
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
            .build()?;
        Ok(Self {
            client,
            config,
            deadline: DEADLINE,
        })
    }

    #[must_use]
    pub fn with_deadline(mut self, budget: Duration) -> Self {
        self.deadline = budget;
        self
    }

    pub async fn health(&self) -> Result<HealthAnswer> {
        self.call(self.health_request(), Retry::Idempotent).await
    }

    pub(crate) fn health_request(&self) -> RequestBuilder {
        self.client.get(self.endpoint("health"))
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
    }

    pub(crate) fn post(&self, path: &str) -> RequestBuilder {
        self.client
            .post(self.endpoint(path))
            .bearer_auth(self.config.api_key.expose())
    }

    pub(crate) fn keyed(&self, path: &str, key: &str) -> Result<RequestBuilder> {
        if !(1..=128).contains(&key.len()) || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ClientError::InvalidRequest);
        }
        Ok(self.post(path).header("Idempotency-Key", key))
    }

    pub(crate) fn storage(&self, method: Method, address: &SecretUrl) -> Result<RequestBuilder> {
        let url = Url::parse(address.expose().as_ref()).map_err(|_| ClientError::InsecureUrl)?;
        require_safe(&url, self.config.api_url.scheme() == "http")?;
        Ok(self.client.request(method, url))
    }

    pub(crate) async fn send(&self, request: RequestBuilder) -> Result<Response> {
        let request = request.build().map_err(|_| ClientError::InvalidRequest)?;
        require_safe(request.url(), self.config.api_url.scheme() == "http")?;
        Ok(self.client.execute(request).await?)
    }

    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        policy: Retry,
    ) -> Result<T> {
        self.call_within(self.deadline, request, policy).await
    }

    pub(crate) async fn call_within<T: DeserializeOwned>(
        &self,
        budget: Duration,
        request: RequestBuilder,
        policy: Retry,
    ) -> Result<T> {
        bounded(budget, async {
            let mut pause = FIRST_PAUSE;
            let mut had_failure = false;
            loop {
                let attempt = request.try_clone().ok_or(ClientError::InvalidRequest)?;
                let result = self.answer(attempt.timeout(ANSWER_TIMEOUT)).await;
                match result {
                    Err(ClientError::Unavailable | ClientError::Http) if policy != Retry::Never => {
                        had_failure = true;
                        backoff(&mut pause).await;
                    }
                    Err(_) if policy == Retry::Reconcile && had_failure => {
                        return Err(ClientError::OutcomeUnknown);
                    }
                    _ => return result,
                }
            }
        })
        .await
    }

    async fn answer<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T> {
        let response = self.send(request).await?;
        let status = response.status();
        if let Some(error) = status_error(status) {
            return Err(error);
        }
        let bytes = response.bytes().await?;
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

pub(crate) fn wait_query(remaining: Duration, cursor: Option<&str>) -> Vec<(&'static str, String)> {
    let seconds = remaining
        .as_secs()
        .saturating_add(u64::from(remaining.subsec_nanos() > 0));
    let mut query = vec![("wait_seconds", seconds.min(MAX_WAIT_SECONDS).to_string())];
    if let Some(cursor) = cursor {
        query.push(("cursor", cursor.to_owned()));
    }
    query
}
