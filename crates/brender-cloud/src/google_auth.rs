use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;
use std::time::Duration;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::KeyPair;
use aws_lc_rs::signature::RSA_PKCS1_SHA256;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use brender_core::models::UtcTime;
use brender_protocol::types::{Secret, SecretString};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::hex::uri_encode;
use crate::http::{build_client, read_json_bounded, read_text_bounded, validate_endpoint};
use crate::ports::CloudError;

pub const DEFAULT_METADATA_BASE: &str = "http://metadata.google.internal";
pub const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
pub const DEFAULT_IAM_BASE: &str = "https://iamcredentials.googleapis.com";
const CLOUD_PLATFORM_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const METADATA_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const METADATA_TIMEOUT: Duration = Duration::from_secs(5);
const AUTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const AUTH_TIMEOUT: Duration = Duration::from_secs(15);
const RENEW_MARGIN_SECONDS: i64 = 120;
const MAX_AUTH_RESPONSE_BYTES: usize = 256 * 1024;

#[derive(Clone)]
pub struct ServiceAccountKey {
    pub client_email: String,
    pub private_key_pem: SecretString,
    pub token_uri: String,
}

impl Debug for ServiceAccountKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceAccountKey")
            .field("client_email", &self.client_email)
            .field("private_key_pem", &"[REDACTED]")
            .field("token_uri", &self.token_uri)
            .finish()
    }
}

#[derive(Deserialize)]
struct ServiceAccountFile {
    client_email: String,
    private_key: String,
    token_uri: Option<String>,
}

struct CachedToken {
    token: SecretString,
    renew_at: UtcTime,
}

impl Debug for CachedToken {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedToken")
            .field("token", &"[REDACTED]")
            .field("renew_at", &self.renew_at)
            .finish()
    }
}

enum CredentialSource {
    Metadata {
        metadata_base: String,
        iam_base: String,
        metadata_http: Client,
        iam_http: Client,
        cached_email: RwLock<Option<String>>,
    },
    ServiceAccount {
        client_email: String,
        token_uri: String,
        key_pair: Arc<KeyPair>,
        http: Client,
    },
}

struct GoogleAuthInner {
    source: CredentialSource,
    cached_token: RwLock<Option<CachedToken>>,
}

#[derive(Clone)]
pub struct GoogleAuth {
    inner: Arc<GoogleAuthInner>,
}

impl Debug for GoogleAuth {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let kind = match &self.inner.source {
            CredentialSource::Metadata { .. } => "Metadata",
            CredentialSource::ServiceAccount { .. } => "ServiceAccount",
        };
        f.debug_struct("GoogleAuth")
            .field("source", &kind)
            .field("credentials", &"[REDACTED]")
            .finish()
    }
}

impl GoogleAuth {
    pub fn metadata() -> Result<Self, CloudError> {
        Self::metadata_with_endpoints(DEFAULT_METADATA_BASE, DEFAULT_IAM_BASE)
    }

    pub fn metadata_with_endpoints(
        metadata_base: &str,
        iam_base: &str,
    ) -> Result<Self, CloudError> {
        validate_endpoint(metadata_base, true)?;
        validate_endpoint(iam_base, false)?;
        let metadata_http = build_client(METADATA_CONNECT_TIMEOUT, METADATA_TIMEOUT)?;
        let iam_http = build_client(AUTH_CONNECT_TIMEOUT, AUTH_TIMEOUT)?;
        Ok(Self {
            inner: Arc::new(GoogleAuthInner {
                source: CredentialSource::Metadata {
                    metadata_base: metadata_base.trim_end_matches('/').to_owned(),
                    iam_base: iam_base.trim_end_matches('/').to_owned(),
                    metadata_http,
                    iam_http,
                    cached_email: RwLock::new(None),
                },
                cached_token: RwLock::new(None),
            }),
        })
    }

    pub fn from_service_account(key: ServiceAccountKey) -> Result<Self, CloudError> {
        if key.client_email.trim().is_empty() {
            return Err(CloudError::Config("service account email is empty".into()));
        }
        validate_endpoint(&key.token_uri, false)?;
        let key_pair = parse_rsa_pem(key.private_key_pem.expose())?;
        let http = build_client(AUTH_CONNECT_TIMEOUT, AUTH_TIMEOUT)?;
        Ok(Self {
            inner: Arc::new(GoogleAuthInner {
                source: CredentialSource::ServiceAccount {
                    client_email: key.client_email,
                    token_uri: key.token_uri,
                    key_pair: Arc::new(key_pair),
                    http,
                },
                cached_token: RwLock::new(None),
            }),
        })
    }

    pub fn from_service_account_json(json: &str) -> Result<Self, CloudError> {
        let parsed: ServiceAccountFile = serde_json::from_str(json)
            .map_err(|_| CloudError::Config("invalid service account JSON".into()))?;
        Self::from_service_account(ServiceAccountKey {
            client_email: parsed.client_email,
            private_key_pem: Secret::new(parsed.private_key),
            token_uri: parsed
                .token_uri
                .filter(|u| !u.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_TOKEN_URI.to_owned()),
        })
    }

    pub fn from_env() -> Result<Self, CloudError> {
        match std::env::var("GOOGLE_APPLICATION_CREDENTIALS") {
            Ok(path) if !path.trim().is_empty() => {
                let raw = std::fs::read_to_string(path).map_err(|_| {
                    CloudError::Config("could not read GOOGLE_APPLICATION_CREDENTIALS".into())
                })?;
                Self::from_service_account_json(&raw)
            }
            _ => Self::metadata(),
        }
    }

    pub async fn access_token(&self) -> Result<SecretString, CloudError> {
        let now = UtcTime::now();
        {
            let guard = self.inner.cached_token.read().await;
            if let Some(cached) = guard.as_ref()
                && now < cached.renew_at
            {
                return Ok(cached.token.clone());
            }
        }
        let mut guard = self.inner.cached_token.write().await;
        let now = UtcTime::now();
        if let Some(cached) = guard.as_ref()
            && now < cached.renew_at
        {
            return Ok(cached.token.clone());
        }
        let fetched = self.fetch_access_token(now).await?;
        let token = fetched.token.clone();
        *guard = Some(fetched);
        Ok(token)
    }

    pub async fn service_account_email(&self) -> Result<String, CloudError> {
        match &self.inner.source {
            CredentialSource::ServiceAccount { client_email, .. } => Ok(client_email.clone()),
            CredentialSource::Metadata {
                metadata_base,
                metadata_http,
                cached_email,
                ..
            } => {
                {
                    let guard = cached_email.read().await;
                    if let Some(email) = guard.as_ref() {
                        return Ok(email.clone());
                    }
                }
                let mut guard = cached_email.write().await;
                if let Some(email) = guard.as_ref() {
                    return Ok(email.clone());
                }
                let email = fetch_metadata_email(metadata_http, metadata_base).await?;
                *guard = Some(email.clone());
                Ok(email)
            }
        }
    }

    pub async fn identity_token(&self, audience: &str) -> Result<SecretString, CloudError> {
        if audience.is_empty() {
            return Err(CloudError::InvalidInput(
                "empty identity token audience".into(),
            ));
        }
        match &self.inner.source {
            CredentialSource::Metadata {
                metadata_base,
                metadata_http,
                ..
            } => fetch_metadata_identity(metadata_http, metadata_base, audience).await,
            CredentialSource::ServiceAccount {
                client_email,
                token_uri,
                key_pair,
                http,
            } => fetch_sa_identity_token(http, token_uri, client_email, key_pair, audience).await,
        }
    }

    pub async fn sign_blob(&self, payload: &[u8]) -> Result<Vec<u8>, CloudError> {
        match &self.inner.source {
            CredentialSource::ServiceAccount { key_pair, .. } => sign_rsa_sha256(key_pair, payload),
            CredentialSource::Metadata {
                iam_base, iam_http, ..
            } => {
                let email = self.service_account_email().await?;
                let token = self.access_token().await?;
                sign_via_iam(iam_http, iam_base, &email, token.expose(), payload).await
            }
        }
    }

    async fn fetch_access_token(&self, now: UtcTime) -> Result<CachedToken, CloudError> {
        match &self.inner.source {
            CredentialSource::Metadata {
                metadata_base,
                metadata_http,
                ..
            } => fetch_metadata_token(metadata_http, metadata_base, now).await,
            CredentialSource::ServiceAccount {
                client_email,
                token_uri,
                key_pair,
                http,
            } => fetch_sa_access_token(http, token_uri, client_email, key_pair, now).await,
        }
    }
}

#[derive(Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    expires_in: Option<i64>,
}

#[derive(Deserialize)]
struct IdTokenResponse {
    id_token: String,
}

#[derive(Serialize)]
struct JwtHeader {
    alg: &'static str,
    typ: &'static str,
}

#[derive(Serialize)]
struct AccessJwtClaims<'a> {
    iss: &'a str,
    scope: &'a str,
    aud: &'a str,
    iat: i64,
    exp: i64,
}

#[derive(Serialize)]
struct IdJwtClaims<'a> {
    iss: &'a str,
    target_audience: &'a str,
    aud: &'a str,
    iat: i64,
    exp: i64,
}

#[derive(Serialize)]
struct SignBlobRequest {
    payload: String,
}

#[derive(Deserialize)]
struct SignBlobResponse {
    #[serde(rename = "signedBlob")]
    signed_blob: String,
}

async fn fetch_metadata_email(http: &Client, metadata_base: &str) -> Result<String, CloudError> {
    let url = format!("{metadata_base}/computeMetadata/v1/instance/service-accounts/default/email");
    let resp = http
        .get(url)
        .header("Metadata-Flavor", "Google")
        .send()
        .await
        .map_err(|_| CloudError::Auth("metadata email request failed".into()))?;
    if !resp.status().is_success() {
        return Err(CloudError::Auth(format!(
            "metadata email HTTP {}",
            resp.status().as_u16()
        )));
    }
    let email = read_text_bounded(resp, MAX_AUTH_RESPONSE_BYTES)
        .await
        .map_err(|kind| CloudError::Auth(format!("invalid metadata email response: {kind}")))?
        .trim()
        .to_owned();
    if email.is_empty() {
        return Err(CloudError::Auth(
            "empty metadata service account email".into(),
        ));
    }
    Ok(email)
}

async fn fetch_metadata_token(
    http: &Client,
    metadata_base: &str,
    now: UtcTime,
) -> Result<CachedToken, CloudError> {
    let url = format!("{metadata_base}/computeMetadata/v1/instance/service-accounts/default/token");
    let resp = http
        .get(url)
        .header("Metadata-Flavor", "Google")
        .send()
        .await
        .map_err(|_| CloudError::Auth("metadata token request failed".into()))?;
    if !resp.status().is_success() {
        return Err(CloudError::Auth(format!(
            "metadata token HTTP {}",
            resp.status().as_u16()
        )));
    }
    let body: OAuthTokenResponse = read_json_bounded(resp, MAX_AUTH_RESPONSE_BYTES)
        .await
        .map_err(|kind| CloudError::Auth(format!("invalid metadata token response: {kind}")))?;
    build_cached_token(body, now)
}

async fn fetch_metadata_identity(
    http: &Client,
    metadata_base: &str,
    audience: &str,
) -> Result<SecretString, CloudError> {
    let url = format!(
        "{metadata_base}/computeMetadata/v1/instance/service-accounts/default/identity?audience={}&format=full",
        uri_encode(audience, true)
    );
    let resp = http
        .get(url)
        .header("Metadata-Flavor", "Google")
        .send()
        .await
        .map_err(|_| CloudError::Auth("metadata identity request failed".into()))?;
    if !resp.status().is_success() {
        return Err(CloudError::Auth(format!(
            "metadata identity HTTP {}",
            resp.status().as_u16()
        )));
    }
    let text = read_text_bounded(resp, MAX_AUTH_RESPONSE_BYTES)
        .await
        .map_err(|kind| CloudError::Auth(format!("invalid metadata identity response: {kind}")))?
        .trim()
        .to_owned();
    if text.is_empty() {
        return Err(CloudError::Auth("empty metadata identity token".into()));
    }
    Ok(Secret::new(text))
}

async fn fetch_sa_access_token(
    http: &Client,
    token_uri: &str,
    client_email: &str,
    key_pair: &KeyPair,
    now: UtcTime,
) -> Result<CachedToken, CloudError> {
    let iat = now.as_second();
    let claims = AccessJwtClaims {
        iss: client_email,
        scope: CLOUD_PLATFORM_SCOPE,
        aud: token_uri,
        iat,
        exp: iat.saturating_add(3600),
    };
    let assertion = build_signed_jwt(&claims, key_pair)?;
    let form = serde_urlencoded::to_string([
        ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
        ("assertion", assertion.as_str()),
    ])
    .map_err(|_| CloudError::Auth("could not encode token request".into()))?;
    let resp = http
        .post(token_uri)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .map_err(|_| CloudError::Auth("oauth token exchange failed".into()))?;
    if !resp.status().is_success() {
        return Err(CloudError::Auth(format!(
            "oauth token exchange HTTP {}",
            resp.status().as_u16()
        )));
    }
    let body: OAuthTokenResponse = read_json_bounded(resp, MAX_AUTH_RESPONSE_BYTES)
        .await
        .map_err(|kind| CloudError::Auth(format!("invalid oauth token response: {kind}")))?;
    build_cached_token(body, now)
}

async fn fetch_sa_identity_token(
    http: &Client,
    token_uri: &str,
    client_email: &str,
    key_pair: &KeyPair,
    audience: &str,
) -> Result<SecretString, CloudError> {
    let iat = UtcTime::now().as_second();
    let claims = IdJwtClaims {
        iss: client_email,
        target_audience: audience,
        aud: token_uri,
        iat,
        exp: iat.saturating_add(3600),
    };
    let assertion = build_signed_jwt(&claims, key_pair)?;
    let form = serde_urlencoded::to_string([
        ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
        ("assertion", assertion.as_str()),
    ])
    .map_err(|_| CloudError::Auth("could not encode identity token request".into()))?;
    let resp = http
        .post(token_uri)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .map_err(|_| CloudError::Auth("identity token exchange failed".into()))?;
    if !resp.status().is_success() {
        return Err(CloudError::Auth(format!(
            "identity token exchange HTTP {}",
            resp.status().as_u16()
        )));
    }
    let body: IdTokenResponse = read_json_bounded(resp, MAX_AUTH_RESPONSE_BYTES)
        .await
        .map_err(|kind| CloudError::Auth(format!("invalid identity token response: {kind}")))?;
    if body.id_token.is_empty() {
        return Err(CloudError::Auth("empty identity token".into()));
    }
    Ok(Secret::new(body.id_token))
}

async fn sign_via_iam(
    http: &Client,
    iam_base: &str,
    email: &str,
    access_token: &str,
    payload: &[u8],
) -> Result<Vec<u8>, CloudError> {
    let encoded_email = uri_encode(email, true);
    let url = format!("{iam_base}/v1/projects/-/serviceAccounts/{encoded_email}:signBlob");
    let req = SignBlobRequest {
        payload: STANDARD.encode(payload),
    };
    let resp = http
        .post(url)
        .bearer_auth(access_token)
        .json(&req)
        .send()
        .await
        .map_err(|_| CloudError::Auth("iam signBlob request failed".into()))?;
    if !resp.status().is_success() {
        return Err(CloudError::Auth(format!(
            "iam signBlob HTTP {}",
            resp.status().as_u16()
        )));
    }
    let body: SignBlobResponse = read_json_bounded(resp, MAX_AUTH_RESPONSE_BYTES)
        .await
        .map_err(|kind| CloudError::Auth(format!("invalid iam signBlob response: {kind}")))?;
    STANDARD
        .decode(body.signed_blob.as_bytes())
        .map_err(|_| CloudError::Auth("invalid signedBlob base64".into()))
}

fn build_cached_token(body: OAuthTokenResponse, now: UtcTime) -> Result<CachedToken, CloudError> {
    if body.access_token.is_empty() {
        return Err(CloudError::Auth("empty access token".into()));
    }
    let ttl = body.expires_in.unwrap_or(3600).max(0);
    let margin = RENEW_MARGIN_SECONDS.min(ttl / 2);
    let effective = u64::try_from(ttl.saturating_sub(margin)).unwrap_or(0);
    let renew_at = now
        .checked_add(Duration::from_secs(effective))
        .unwrap_or(now);
    Ok(CachedToken {
        token: Secret::new(body.access_token),
        renew_at,
    })
}

fn build_signed_jwt<T: Serialize>(claims: &T, key_pair: &KeyPair) -> Result<String, CloudError> {
    let header = JwtHeader {
        alg: "RS256",
        typ: "JWT",
    };
    let header_json = serde_json::to_vec(&header)
        .map_err(|_| CloudError::Auth("could not serialize JWT header".into()))?;
    let claims_json = serde_json::to_vec(claims)
        .map_err(|_| CloudError::Auth("could not serialize JWT claims".into()))?;
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json),
        URL_SAFE_NO_PAD.encode(claims_json)
    );
    let sig = sign_rsa_sha256(key_pair, signing_input.as_bytes())?;
    Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

fn sign_rsa_sha256(key_pair: &KeyPair, payload: &[u8]) -> Result<Vec<u8>, CloudError> {
    let mut signature = vec![0u8; key_pair.public_modulus_len()];
    let rng = SystemRandom::new();
    key_pair
        .sign(&RSA_PKCS1_SHA256, &rng, payload, &mut signature)
        .map_err(|_| CloudError::Auth("RSA-SHA256 signing failed".into()))?;
    Ok(signature)
}

fn parse_rsa_pem(pem: &str) -> Result<KeyPair, CloudError> {
    if let Some(der) = extract_pem_block(
        pem,
        "-----BEGIN PRIVATE KEY-----",
        "-----END PRIVATE KEY-----",
    )? {
        return KeyPair::from_pkcs8(&der)
            .map_err(|_| CloudError::Config("invalid PKCS#8 RSA private key".into()));
    }
    if let Some(der) = extract_pem_block(
        pem,
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----END RSA PRIVATE KEY-----",
    )? {
        return KeyPair::from_der(&der)
            .map_err(|_| CloudError::Config("invalid PKCS#1 RSA private key".into()));
    }
    Err(CloudError::Config(
        "unsupported private key PEM format".into(),
    ))
}

fn extract_pem_block(pem: &str, begin: &str, end: &str) -> Result<Option<Vec<u8>>, CloudError> {
    let Some(start) = pem.find(begin) else {
        return Ok(None);
    };
    let after = pem.get(start + begin.len()..).unwrap_or("");
    let stop = after
        .find(end)
        .ok_or_else(|| CloudError::Config("unterminated PEM block".into()))?;
    let body = after.get(..stop).unwrap_or("");
    let compact: String = body.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let decoded = STANDARD
        .decode(compact.as_bytes())
        .map_err(|_| CloudError::Config("invalid PEM base64".into()))?;
    Ok(Some(decoded))
}
