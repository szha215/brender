use brender_protocol::types::{KeyId, SecretString, Sha256 as Hex, WorkerId};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

fn base32(bytes: &[u8], count: usize) -> String {
    let mut bits = bytes
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |i| (byte >> i) & 1));
    (0..count)
        .filter_map(|_| {
            let n = bits.by_ref().take(5).fold(0u8, |v, b| (v << 1) | b);
            b"abcdefghijklmnopqrstuvwxyz234567"
                .get(usize::from(n))
                .copied()
                .map(char::from)
        })
        .collect()
}
fn derived(project: &str, key: &str) -> String {
    base32(&Sha256::digest(format!("{project}\n{key}")), 20)
}
#[must_use]
pub fn job_id_for(project: &str, key: &str) -> String {
    format!("job-{}", derived(project, key))
}
#[must_use]
pub fn session_id_for(project: &str, key: &str) -> String {
    format!("ses-{}", derived(project, key))
}
#[must_use]
pub fn new_worker_id(random: [u8; 13]) -> String {
    format!("wrk-{}", base32(&random, 20))
}
#[must_use]
pub fn new_key_id(random: [u8; 8]) -> String {
    base32(&random, 12)
}
#[must_use]
pub fn new_operation_id(random: [u8; 16]) -> String {
    format!("{:032x}", u128::from_be_bytes(random))
}
#[must_use]
pub fn new_secret(random: [u8; 32]) -> SecretString {
    SecretString::new(hex(&random))
}
fn hex(random: &[u8]) -> String {
    use std::fmt::Write;
    let mut secret = String::with_capacity(64);
    for byte in random {
        let _ = write!(secret, "{byte:02x}");
    }
    secret
}
#[must_use]
pub fn hash_secret(secret: &str) -> String {
    hex(&Sha256::digest(secret))
}
#[must_use]
pub fn view_hash(hash: &str) -> String {
    hash_secret(&format!("view:{hash}"))
}
#[must_use]
pub fn host_hash(pool: &str, hash: &str) -> String {
    hash_secret(&format!("host:{pool}:{hash}"))
}
#[must_use]
pub fn same_hash(one: &str, other: &str) -> bool {
    bool::from(one.as_bytes().ct_eq(other.as_bytes()))
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    ApiKey,
    Start,
    Worker,
}
impl TokenKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::ApiKey => "brender",
            Self::Start => "brt",
            Self::Worker => "brw",
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenClaim {
    pub id: String,
    pub secret_hash: SecretString,
}
#[must_use]
pub fn token_text(kind: TokenKind, id: &str, secret: &SecretString) -> SecretString {
    SecretString::new(format!("{}_{id}_{}", kind.prefix(), secret.expose()))
}
#[must_use]
pub fn read_token(kind: TokenKind, text: &str) -> Option<TokenClaim> {
    let (prefix, rest) = text.split_once('_')?;
    let (id, secret) = rest.split_once('_')?;
    if prefix != kind.prefix() {
        return None;
    }
    match kind {
        TokenKind::ApiKey => {
            KeyId::try_from(id).ok()?;
        }
        _ => {
            WorkerId::try_from(id).ok()?;
        }
    }
    Hex::try_from(secret).ok()?;
    Some(TokenClaim {
        id: id.into(),
        secret_hash: SecretString::new(hash_secret(secret)),
    })
}
