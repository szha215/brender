use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aws_lc_rs::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use brender_core::models::UtcTime;
use reqwest::Client;
use serde::Deserialize;
use tokio::sync::RwLock;

use crate::http::{read_bounded, shared_cloud_client, validate_endpoint};
use crate::ports::{BoxFuture, CloudError, IdentityError, IdentityVerifier};

pub const DEFAULT_CERTS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
const CERTIFICATE_TTL: Duration = Duration::from_secs(3600);
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const CLOCK_SKEW_SECONDS: i64 = 10;
const MAX_JWKS_BYTES: usize = 512 * 1024;
const RSA_ENCRYPTION_ALGO_ID: [u8; 15] = [
    0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
];

#[derive(Deserialize)]
struct JwksDocument {
    keys: Vec<JwkKey>,
}

#[derive(Deserialize)]
struct JwkKey {
    kty: String,
    kid: Option<String>,
    #[serde(rename = "use")]
    key_use: Option<String>,
    alg: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    kid: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AudienceClaim {
    Single(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct IdTokenClaims {
    iss: Option<String>,
    aud: Option<AudienceClaim>,
    exp: Option<i64>,
    nbf: Option<i64>,
    iat: Option<i64>,
    email: Option<String>,
    email_verified: Option<serde_json::Value>,
}

struct CachedJwks {
    keys: BTreeMap<String, Vec<u8>>,
    expires_at: Instant,
}

struct VerifierInner {
    certs_url: String,
    http: Client,
    cache: RwLock<Option<CachedJwks>>,
}

#[derive(Clone)]
pub struct GoogleOidcVerifier {
    inner: Arc<VerifierInner>,
}

impl GoogleOidcVerifier {
    pub fn new() -> Result<Self, CloudError> {
        Self::with_certs_url(DEFAULT_CERTS_URL)
    }

    pub fn with_certs_url(certs_url: &str) -> Result<Self, CloudError> {
        validate_endpoint(certs_url, false)?;
        let http = shared_cloud_client()?;
        Ok(Self {
            inner: Arc::new(VerifierInner {
                certs_url: certs_url.to_owned(),
                http,
                cache: RwLock::new(None),
            }),
        })
    }

    pub async fn verify_at(
        &self,
        token: &str,
        audience: &str,
        now: UtcTime,
    ) -> Result<Option<String>, IdentityError> {
        let Some((header_b64, payload_b64, sig_b64)) = split_jwt(token) else {
            return Ok(None);
        };
        let Some(header) = decode_json_part::<JwtHeader>(header_b64) else {
            return Ok(None);
        };
        if header.alg != "RS256" {
            return Ok(None);
        }
        let Some(kid) = header.kid.as_deref().filter(|k| !k.is_empty()) else {
            return Ok(None);
        };
        let Ok(signature) = URL_SAFE_NO_PAD.decode(sig_b64.as_bytes()) else {
            return Ok(None);
        };
        let keys = self.jwks().await?;
        let Some(spki_der) = keys.get(kid) else {
            return Ok(None);
        };
        let signing_input = format!("{header_b64}.{payload_b64}");
        let verifier = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, spki_der);
        if verifier
            .verify(signing_input.as_bytes(), &signature)
            .is_err()
        {
            return Ok(None);
        }
        let Some(claims) = decode_json_part::<IdTokenClaims>(payload_b64) else {
            return Ok(None);
        };
        Ok(validate_claims(claims, audience, now))
    }

    async fn jwks(&self) -> Result<BTreeMap<String, Vec<u8>>, IdentityError> {
        let now = Instant::now();
        {
            let guard = self.inner.cache.read().await;
            if let Some(cached) = guard.as_ref()
                && now < cached.expires_at
            {
                return Ok(cached.keys.clone());
            }
        }
        let mut guard = self.inner.cache.write().await;
        let now = Instant::now();
        if let Some(cached) = guard.as_ref()
            && now < cached.expires_at
        {
            return Ok(cached.keys.clone());
        }
        let resp = self
            .inner
            .http
            .get(&self.inner.certs_url)
            .timeout(FETCH_TIMEOUT)
            .send()
            .await
            .map_err(|_| IdentityError::Unavailable("JWKS request failed".into()))?;
        if resp.status().as_u16() != 200 {
            return Err(IdentityError::Unavailable(format!(
                "JWKS endpoint returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        let raw = read_bounded(resp, MAX_JWKS_BYTES)
            .await
            .map_err(|kind| IdentityError::Unavailable(format!("JWKS read error: {kind}")))?;
        let doc: JwksDocument = serde_json::from_slice(&raw)
            .map_err(|_| IdentityError::Unavailable("invalid JWKS JSON".into()))?;
        let keys = parse_jwks_keys(&doc);
        if keys.is_empty() {
            return Err(IdentityError::Unavailable(
                "JWKS returned no usable RS256 keys".into(),
            ));
        }
        *guard = Some(CachedJwks {
            keys: keys.clone(),
            expires_at: now + CERTIFICATE_TTL,
        });
        Ok(keys)
    }
}

impl IdentityVerifier for GoogleOidcVerifier {
    fn verify_oidc_token<'a>(
        &'a self,
        token: &'a str,
        audience: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, IdentityError>> {
        Box::pin(async move { self.verify_at(token, audience, UtcTime::now()).await })
    }
}

fn split_jwt(token: &str) -> Option<(&str, &str, &str)> {
    let mut parts = token.split('.');
    let header = parts.next()?;
    let payload = parts.next()?;
    let sig = parts.next()?;
    if parts.next().is_some() || header.is_empty() || payload.is_empty() || sig.is_empty() {
        return None;
    }
    Some((header, payload, sig))
}

fn decode_json_part<T: for<'de> Deserialize<'de>>(part: &str) -> Option<T> {
    let bytes = URL_SAFE_NO_PAD.decode(part.as_bytes()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn validate_claims(claims: IdTokenClaims, expected_audience: &str, now: UtcTime) -> Option<String> {
    let issuer = claims.iss.as_deref()?;
    if !matches!(
        issuer,
        "https://accounts.google.com" | "accounts.google.com"
    ) {
        return None;
    }
    let aud_matches = match claims.aud {
        Some(AudienceClaim::Single(aud)) => aud == expected_audience,
        Some(AudienceClaim::Many(auds)) => auds.iter().any(|aud| aud == expected_audience),
        None => false,
    };
    if !aud_matches {
        return None;
    }
    let now_sec = now.as_second();
    let exp = claims.exp?;
    if now_sec > exp.saturating_add(CLOCK_SKEW_SECONDS) {
        return None;
    }
    if let Some(nbf) = claims.nbf
        && now_sec.saturating_add(CLOCK_SKEW_SECONDS) < nbf
    {
        return None;
    }
    if let Some(iat) = claims.iat
        && now_sec.saturating_add(CLOCK_SKEW_SECONDS) < iat
    {
        return None;
    }
    if claims.email_verified != Some(serde_json::Value::Bool(true)) {
        return None;
    }
    let email = claims.email?;
    if email.is_empty() { None } else { Some(email) }
}

fn parse_jwks_keys(doc: &JwksDocument) -> BTreeMap<String, Vec<u8>> {
    let mut keys = BTreeMap::new();
    for key in &doc.keys {
        if key.kty != "RSA" {
            continue;
        }
        if key.key_use.as_deref().is_some_and(|u| u != "sig") {
            continue;
        }
        if key.alg.as_deref().is_some_and(|a| a != "RS256") {
            continue;
        }
        let (Some(kid), Some(n_b64), Some(e_b64)) = (&key.kid, &key.n, &key.e) else {
            continue;
        };
        let (Ok(n), Ok(e)) = (
            URL_SAFE_NO_PAD.decode(n_b64.as_bytes()),
            URL_SAFE_NO_PAD.decode(e_b64.as_bytes()),
        ) else {
            continue;
        };
        if let Some(spki) = encode_rsa_spki(&n, &e) {
            keys.insert(kid.clone(), spki);
        }
    }
    keys
}

#[must_use]
pub fn encode_rsa_spki(modulus: &[u8], exponent: &[u8]) -> Option<Vec<u8>> {
    if modulus.is_empty() || exponent.is_empty() {
        return None;
    }
    let mut rsa_pub = Vec::with_capacity(modulus.len() + exponent.len() + 16);
    push_der_integer(modulus, &mut rsa_pub);
    push_der_integer(exponent, &mut rsa_pub);
    let rsa_seq = wrap_der(0x30, &rsa_pub);

    let mut bit_string_body = Vec::with_capacity(rsa_seq.len() + 1);
    bit_string_body.push(0x00);
    bit_string_body.extend_from_slice(&rsa_seq);
    let bit_string = wrap_der(0x03, &bit_string_body);

    let mut spki_body = Vec::with_capacity(RSA_ENCRYPTION_ALGO_ID.len() + bit_string.len());
    spki_body.extend_from_slice(&RSA_ENCRYPTION_ALGO_ID);
    spki_body.extend_from_slice(&bit_string);
    Some(wrap_der(0x30, &spki_body))
}

fn push_der_integer(unsigned_be: &[u8], out: &mut Vec<u8>) {
    let first_nonzero = unsigned_be.iter().position(|&b| b != 0);
    let trimmed = match first_nonzero {
        Some(idx) => unsigned_be.get(idx..).unwrap_or(&[0]),
        None => &[0],
    };
    let needs_pad = trimmed.first().is_some_and(|&b| b & 0x80 != 0);
    let mut value = Vec::with_capacity(trimmed.len() + usize::from(needs_pad));
    if needs_pad {
        value.push(0x00);
    }
    value.extend_from_slice(trimmed);
    out.extend_from_slice(&wrap_der(0x02, &value));
}

fn wrap_der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 6);
    out.push(tag);
    push_der_length(body.len(), &mut out);
    out.extend_from_slice(body);
    out
}

fn push_der_length(len: usize, out: &mut Vec<u8>) {
    if len < 128 {
        if let Ok(short) = u8::try_from(len) {
            out.push(short);
        }
        return;
    }
    let bytes = len.to_be_bytes();
    let first = bytes
        .iter()
        .position(|&b| b != 0)
        .unwrap_or(bytes.len() - 1);
    let significant = bytes.get(first..).unwrap_or(&[]);
    if let Ok(count) = u8::try_from(significant.len()) {
        out.push(0x80 | count);
        out.extend_from_slice(significant);
    }
}
