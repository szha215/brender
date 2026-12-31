use std::sync::{Arc, OnceLock};
use std::time::Duration;

use reqwest::{Client, Response, redirect, retry};
use serde::de::DeserializeOwned;
use url::Url;

use crate::ports::CloudError;

const SHARED_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const METADATA_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const METADATA_TIMEOUT: Duration = Duration::from_secs(5);
const POOL_MAX_IDLE_PER_HOST: usize = 32;

pub fn shared_tls_config() -> Result<Arc<rustls::ClientConfig>, CloudError> {
    static TLS: OnceLock<Result<Arc<rustls::ClientConfig>, &'static str>> = OnceLock::new();
    let entry = TLS.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        let _ = roots.add_parsable_certificates(native.certs);
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        rustls::ClientConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .map_err(|_| "could not initialize TLS configuration")
            .map(|builder| Arc::new(builder.with_root_certificates(roots).with_no_client_auth()))
    });
    match entry {
        Ok(cfg) => Ok(Arc::clone(cfg)),
        Err(msg) => Err(CloudError::Config((*msg).to_owned())),
    }
}

pub fn shared_cloud_client() -> Result<Client, CloudError> {
    static CLIENT: OnceLock<Result<Client, &'static str>> = OnceLock::new();
    let entry = CLIENT.get_or_init(|| {
        let tls = shared_tls_config().map_err(|_| "could not initialize TLS configuration")?;
        Client::builder()
            .use_preconfigured_tls((*tls).clone())
            .no_proxy()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .connect_timeout(SHARED_CONNECT_TIMEOUT)
            .pool_max_idle_per_host(POOL_MAX_IDLE_PER_HOST)
            .build()
            .map_err(|_| "could not initialize HTTP client")
    });
    match entry {
        Ok(client) => Ok(client.clone()),
        Err(msg) => Err(CloudError::Config((*msg).to_owned())),
    }
}

pub fn shared_metadata_client() -> Result<Client, CloudError> {
    static CLIENT: OnceLock<Result<Client, &'static str>> = OnceLock::new();
    let entry = CLIENT.get_or_init(|| {
        let tls = shared_tls_config().map_err(|_| "could not initialize TLS configuration")?;
        Client::builder()
            .use_preconfigured_tls((*tls).clone())
            .no_proxy()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .connect_timeout(METADATA_CONNECT_TIMEOUT)
            .timeout(METADATA_TIMEOUT)
            .build()
            .map_err(|_| "could not initialize metadata HTTP client")
    });
    match entry {
        Ok(client) => Ok(client.clone()),
        Err(msg) => Err(CloudError::Config((*msg).to_owned())),
    }
}

pub fn validate_endpoint(raw: &str, allow_metadata: bool) -> Result<Url, CloudError> {
    let url = Url::parse(raw).map_err(|_| CloudError::Config("invalid endpoint URL".into()))?;
    let host = url
        .host_str()
        .ok_or_else(|| CloudError::Config("endpoint URL missing host".into()))?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1");
    let is_metadata = allow_metadata && host == "metadata.google.internal";
    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback || is_metadata => Ok(url),
        _ => Err(CloudError::Config(
            "endpoint URL requires HTTPS outside loopback".into(),
        )),
    }
}

pub async fn read_bounded(mut resp: Response, max_bytes: usize) -> Result<Vec<u8>, &'static str> {
    if let Some(len) = resp.content_length()
        && u64::try_from(max_bytes).is_ok_and(|limit| len > limit)
    {
        return Err("ResponseTooLarge");
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|_| "BodyReadError")? {
        let next_len = out
            .len()
            .checked_add(chunk.len())
            .ok_or("ResponseTooLarge")?;
        if next_len > max_bytes {
            return Err("ResponseTooLarge");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub async fn read_text_bounded(resp: Response, max_bytes: usize) -> Result<String, &'static str> {
    let bytes = read_bounded(resp, max_bytes).await?;
    String::from_utf8(bytes).map_err(|_| "InvalidUtf8")
}

pub async fn read_json_bounded<T: DeserializeOwned>(
    resp: Response,
    max_bytes: usize,
) -> Result<T, &'static str> {
    let bytes = read_bounded(resp, max_bytes).await?;
    serde_json::from_slice(&bytes).map_err(|_| "InvalidJson")
}
