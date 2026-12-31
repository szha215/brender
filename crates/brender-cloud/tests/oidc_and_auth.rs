use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::{
    KeyPair as _, RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_SHA256, UnparsedPublicKey,
};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use brender_cloud::google_auth::{GoogleAuth, ServiceAccountKey};
use brender_cloud::oidc::{GoogleOidcVerifier, encode_rsa_spki};
use brender_cloud::ports::{
    IdentityError, IdentityVerifier, LaunchRequest, Machine, MachineFields, MachineState,
    SignedPut, what_matters_first,
};
use brender_core::models::{ProviderTimes, UtcTime};
use brender_protocol::types::{ImageDigest, Secret, WorkerId};
use serde_json::{Value, json};
use tokio::net::TcpListener;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TestRsa {
    key: KeyPair,
    pem: String,
    modulus: Vec<u8>,
    exponent: Vec<u8>,
}

fn generate_test_rsa() -> Result<TestRsa, Box<dyn std::error::Error>> {
    let key = KeyPair::generate(KeySize::Rsa2048)?;
    let pkcs8 = key.as_der()?;
    let pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        STANDARD.encode(pkcs8.as_ref())
    );
    let (modulus, exponent) = extract_rsa_pub_components(key.public_key().as_ref())?;
    Ok(TestRsa {
        key,
        pem,
        modulus,
        exponent,
    })
}

fn extract_rsa_pub_components(der: &[u8]) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    let (seq_tag, seq_body, _) = read_tlv(der)?;
    if seq_tag != 0x30 {
        return Err("expected SEQUENCE");
    }
    let (n_tag, n_bytes, rest) = read_tlv(seq_body)?;
    let (e_tag, e_bytes, _) = read_tlv(rest)?;
    if n_tag != 0x02 || e_tag != 0x02 {
        return Err("expected INTEGER");
    }
    let n = n_bytes.strip_prefix(&[0x00]).unwrap_or(n_bytes).to_vec();
    let e = e_bytes.strip_prefix(&[0x00]).unwrap_or(e_bytes).to_vec();
    Ok((n, e))
}

fn read_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8]), &'static str> {
    let &tag = input.first().ok_or("empty DER")?;
    let &len_byte = input.get(1).ok_or("missing DER length")?;
    let (len, offset) = if len_byte < 0x80 {
        (usize::from(len_byte), 2)
    } else {
        let count = usize::from(len_byte & 0x7f);
        let len_slice = input.get(2..2 + count).ok_or("short DER length")?;
        let mut val = 0usize;
        for &b in len_slice {
            val = (val << 8) | usize::from(b);
        }
        (val, 2 + count)
    };
    let body = input.get(offset..offset + len).ok_or("short DER body")?;
    let rest = input.get(offset + len..).unwrap_or(&[]);
    Ok((tag, body, rest))
}

fn sign_test_jwt(
    key: &KeyPair,
    kid: &str,
    claims: &Value,
) -> Result<String, Box<dyn std::error::Error>> {
    let header = json!({ "alg": "RS256", "typ": "JWT", "kid": kid });
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims)?)
    );
    let mut sig = vec![0u8; key.public_modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signing_input.as_bytes(),
        &mut sig,
    )?;
    Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

async fn serve(app: Router) -> Result<String, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(format!("http://{addr}"))
}

async fn start_jwks_server(
    rsa: &TestRsa,
) -> Result<(String, Arc<AtomicUsize>), Box<dyn std::error::Error>> {
    let hits = Arc::new(AtomicUsize::new(0));
    let jwks = json!({
        "keys": [{
            "kty": "RSA",
            "kid": "k1",
            "use": "sig",
            "alg": "RS256",
            "n": URL_SAFE_NO_PAD.encode(&rsa.modulus),
            "e": URL_SAFE_NO_PAD.encode(&rsa.exponent)
        }]
    });
    let app = Router::new()
        .route(
            "/certs",
            get(
                |State((counter, doc)): State<(Arc<AtomicUsize>, Value)>| async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Json(doc)
                },
            ),
        )
        .with_state((hits.clone(), jwks));
    Ok((serve(app).await?, hits))
}

#[tokio::test]
async fn oidc_verifier_validates_signature_claims_and_caches_jwks() -> TestResult {
    let rsa = generate_test_rsa()?;
    let (base, hits) = start_jwks_server(&rsa).await?;
    let verifier = GoogleOidcVerifier::with_certs_url(&format!("{base}/certs"))?;
    let now = UtcTime::now();
    let now_s = now.as_second();

    let valid = sign_test_jwt(
        &rsa.key,
        "k1",
        &json!({
            "iss": "https://accounts.google.com",
            "aud": "https://api.example.test",
            "exp": now_s + 300,
            "iat": now_s - 5,
            "email": "worker@example.test",
            "email_verified": true
        }),
    )?;
    assert_eq!(
        verifier
            .verify_oidc_token(&valid, "https://api.example.test")
            .await?,
        Some("worker@example.test".to_owned())
    );
    let skewed = sign_test_jwt(
        &rsa.key,
        "k1",
        &json!({
            "iss": "accounts.google.com",
            "aud": "https://api.example.test",
            "exp": now_s - 5,
            "email": "worker@example.test",
            "email_verified": true
        }),
    )?;
    assert_eq!(
        verifier
            .verify_at(&skewed, "https://api.example.test", now)
            .await?,
        Some("worker@example.test".to_owned())
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let tampered = format!("{valid}x");
    assert_eq!(
        verifier
            .verify_at(&tampered, "https://api.example.test", now)
            .await?,
        None
    );
    assert_rejected_oidc_cases(&verifier, &rsa.key, now).await
}

async fn assert_rejected_oidc_cases(
    verifier: &GoogleOidcVerifier,
    key: &KeyPair,
    now: UtcTime,
) -> TestResult {
    let now_s = now.as_second();
    let bad_cases = [
        json!({"iss": "https://accounts.google.com", "aud": "https://api.example.test", "exp": now_s - 30, "email": "a@example.test", "email_verified": true}),
        json!({"iss": "https://accounts.google.com", "aud": "https://other.example.test", "exp": now_s + 300, "email": "a@example.test", "email_verified": true}),
        json!({"iss": "https://evil.example.test", "aud": "https://api.example.test", "exp": now_s + 300, "email": "a@example.test", "email_verified": true}),
        json!({"iss": "https://accounts.google.com", "aud": "https://api.example.test", "exp": now_s + 300, "email": "a@example.test", "email_verified": false}),
        json!({"iss": "https://accounts.google.com", "aud": "https://api.example.test", "exp": now_s + 300, "email": "a@example.test", "email_verified": "true"}),
    ];
    for claims in bad_cases {
        let tok = sign_test_jwt(key, "k1", &claims)?;
        assert_eq!(
            verifier
                .verify_at(&tok, "https://api.example.test", now)
                .await?,
            None
        );
    }
    Ok(())
}

#[tokio::test]
async fn oidc_verifier_fails_closed_on_jwks_errors() -> TestResult {
    let rsa = generate_test_rsa()?;
    let app = Router::new()
        .route(
            "/err500",
            get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        )
        .route("/badjson", get(|| async { "not-json" }));
    let base = serve(app).await?;
    let tok = sign_test_jwt(
        &rsa.key,
        "k1",
        &json!({
            "iss": "https://accounts.google.com",
            "aud": "aud",
            "exp": UtcTime::now().as_second() + 60,
            "email": "u@example.test",
            "email_verified": true
        }),
    )?;

    let v500 = GoogleOidcVerifier::with_certs_url(&format!("{base}/err500"))?;
    assert!(matches!(
        v500.verify_oidc_token(&tok, "aud").await,
        Err(IdentityError::Unavailable(_))
    ));

    let vbad = GoogleOidcVerifier::with_certs_url(&format!("{base}/badjson"))?;
    assert!(matches!(
        vbad.verify_oidc_token(&tok, "aud").await,
        Err(IdentityError::Unavailable(_))
    ));
    Ok(())
}

#[tokio::test]
async fn google_auth_service_account_exchanges_jwt_and_signs_locally() -> TestResult {
    let rsa = generate_test_rsa()?;
    let spki = encode_rsa_spki(&rsa.modulus, &rsa.exponent).ok_or("failed SPKI")?;
    let token_hits = Arc::new(AtomicUsize::new(0));
    let state = (token_hits.clone(), spki.clone());
    let app = Router::new()
        .route(
            "/token",
            post(
                |State((hits, pub_spki)): State<(Arc<AtomicUsize>, Vec<u8>)>, body: String| async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let params: BTreeMap<String, String> =
                        form_urlencoded::parse(body.as_bytes()).into_owned().collect();
                    let assertion = params.get("assertion").cloned().unwrap_or_default();
                    let mut parts = assertion.split('.');
                    let (Some(hdr), Some(pay), Some(sig_b64)) =
                        (parts.next(), parts.next(), parts.next())
                    else {
                        return (StatusCode::BAD_REQUEST, Json(json!({})));
                    };
                    let Ok(sig) = URL_SAFE_NO_PAD.decode(sig_b64.as_bytes()) else {
                        return (StatusCode::BAD_REQUEST, Json(json!({})));
                    };
                    let input = format!("{hdr}.{pay}");
                    let verifier =
                        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &pub_spki);
                    if verifier.verify(input.as_bytes(), &sig).is_err() {
                        return (StatusCode::UNAUTHORIZED, Json(json!({})));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({"access_token": "sa-tok-secret", "expires_in": 3600})),
                    )
                },
            ),
        )
        .with_state(state);
    let base = serve(app).await?;
    let sa_key = ServiceAccountKey {
        client_email: "svc@example.test".into(),
        private_key_pem: Secret::new(rsa.pem),
        token_uri: format!("{base}/token"),
    };
    assert!(!format!("{sa_key:?}").contains("BEGIN PRIVATE KEY"));

    let auth = GoogleAuth::from_service_account(sa_key)?;
    assert!(!format!("{auth:?}").contains("BEGIN PRIVATE KEY"));
    assert_eq!(auth.access_token().await?.expose(), "sa-tok-secret");
    assert_eq!(auth.access_token().await?.expose(), "sa-tok-secret");
    assert_eq!(token_hits.load(Ordering::SeqCst), 1);

    let sig = auth.sign_blob(b"canonical-payload").await?;
    UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &spki)
        .verify(b"canonical-payload", &sig)?;
    Ok(())
}

fn has_google_flavor(headers: &HeaderMap) -> bool {
    headers.get("Metadata-Flavor").and_then(|v| v.to_str().ok()) == Some("Google")
}

async fn handle_iam_sign_blob(
    axum::extract::Path(action): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if !action.ends_with(":signBlob")
        || headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer meta-tok-123")
    {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    let decoded = STANDARD
        .decode(body.get("payload").and_then(Value::as_str).unwrap_or(""))
        .unwrap_or_default();
    let mut signed = b"signed:".to_vec();
    signed.extend_from_slice(&decoded);
    (
        StatusCode::OK,
        Json(json!({"signedBlob": STANDARD.encode(signed)})),
    )
}

#[tokio::test]
async fn google_auth_metadata_uses_flavor_header_and_iam_sign_blob() -> TestResult {
    let app = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            get(|headers: HeaderMap| async move {
                if !has_google_flavor(&headers) {
                    return (StatusCode::FORBIDDEN, Json(json!({})));
                }
                (
                    StatusCode::OK,
                    Json(json!({"access_token": "meta-tok-123", "expires_in": 3600})),
                )
            }),
        )
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/email",
            get(|headers: HeaderMap| async move {
                if !has_google_flavor(&headers) {
                    return (StatusCode::FORBIDDEN, String::new());
                }
                (StatusCode::OK, "meta-sa@example.test\n".to_owned())
            }),
        )
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/identity",
            get(|headers: HeaderMap| async move {
                if !has_google_flavor(&headers) {
                    return (StatusCode::FORBIDDEN, String::new());
                }
                (StatusCode::OK, "oidc.jwt.value".to_owned())
            }),
        )
        .route(
            "/v1/projects/-/serviceAccounts/{action}",
            post(handle_iam_sign_blob),
        );
    let base = serve(app).await?;
    let auth = GoogleAuth::metadata_with_endpoints(&base, &base)?;
    assert_eq!(auth.access_token().await?.expose(), "meta-tok-123");
    assert_eq!(auth.service_account_email().await?, "meta-sa@example.test");
    assert_eq!(
        auth.identity_token("brender-aws").await?.expose(),
        "oidc.jwt.value"
    );
    assert_eq!(auth.sign_blob(b"hello").await?, b"signed:hello");
    Ok(())
}

fn make_machine(
    id: &str,
    state: MachineState,
    created: UtcTime,
    started: Option<UtcTime>,
    ended: Option<UtcTime>,
) -> Result<Machine, brender_cloud::ports::CloudError> {
    Machine::new(MachineFields {
        execution_id: id.into(),
        worker_id: None,
        pool_id: "l4".into(),
        state,
        created_at: created,
        started_at: started,
        ended_at: ended,
        provider_times: ProviderTimes::new(),
    })
}

#[test]
fn ports_enforce_machine_invariants_ordering_and_redaction() -> TestResult {
    let t0: UtcTime = "2026-12-30T10:00:00Z".parse()?;
    let t1: UtcTime = "2026-12-30T10:01:00Z".parse()?;
    let t2: UtcTime = "2026-12-30T10:05:00Z".parse()?;

    assert!(matches!(
        make_machine("e1", MachineState::Running, t0, None, None),
        Err(brender_cloud::ports::CloudError::InvalidInput(_))
    ));
    assert!(matches!(
        make_machine("e2", MachineState::Pending, t0, Some(t1), None),
        Err(brender_cloud::ports::CloudError::InvalidInput(_))
    ));
    assert!(matches!(
        make_machine("e3", MachineState::Ended, t0, Some(t2), Some(t1)),
        Err(brender_cloud::ports::CloudError::InvalidInput(_))
    ));

    let running = make_machine("run", MachineState::Running, t0, Some(t1), None)?;
    let pending = make_machine("pend", MachineState::Pending, t0, None, None)?;
    let ended_long = make_machine("long", MachineState::Ended, t0, Some(t0), Some(t2))?;
    let ended_never = make_machine("never", MachineState::Ended, t0, None, Some(t1))?;
    assert!(what_matters_first(&running) < what_matters_first(&pending));
    assert!(what_matters_first(&pending) < what_matters_first(&ended_long));
    assert!(what_matters_first(&ended_long) < what_matters_first(&ended_never));

    let req = LaunchRequest {
        worker_id: WorkerId::try_from("wrk-aaaaaaaaaaaaaaaaaaaa")?,
        pool_id: "l4".into(),
        image_slot: 1,
        image_digest: ImageDigest::try_from(format!("sha256:{}", "a".repeat(64)).as_str())?,
        timeout_seconds: 300,
        api_url: "https://api.example.test".into(),
        start_token: Secret::new("brt_canary_secret_999".into()),
    };
    assert!(!format!("{req:?}").contains("brt_canary_secret_999"));

    let put = SignedPut::new(
        "https://storage.example.test/signed?X-Goog-Signature=secret".into(),
        BTreeMap::from([("Content-MD5".into(), "secret-md5".into())]),
    );
    assert!(!format!("{put:?}").contains("secret"));
    assert!(!format!("{put}").contains("secret"));
    Ok(())
}

async fn start_flaky_and_huge_jwks(
    rsa: &TestRsa,
) -> Result<(String, Arc<AtomicUsize>), Box<dyn std::error::Error>> {
    let calls = Arc::new(AtomicUsize::new(0));
    let jwks = json!({
        "keys": [{
            "kty": "RSA",
            "kid": "k1",
            "use": "sig",
            "alg": "RS256",
            "n": URL_SAFE_NO_PAD.encode(&rsa.modulus),
            "e": URL_SAFE_NO_PAD.encode(&rsa.exponent)
        }]
    });
    let app = Router::new()
        .route(
            "/flaky",
            get(
                |State((cnt, doc)): State<(Arc<AtomicUsize>, Value)>| async move {
                    if cnt.fetch_add(1, Ordering::SeqCst) == 0 {
                        Json(json!({"keys": []}))
                    } else {
                        Json(doc)
                    }
                },
            ),
        )
        .route(
            "/huge",
            get(|| async {
                let chunk = axum::body::Bytes::from(vec![b' '; 600 * 1024]);
                axum::body::Body::from_stream(futures_util::stream::iter(vec![Ok::<
                    _,
                    std::io::Error,
                >(
                    chunk
                )]))
            }),
        )
        .with_state((calls.clone(), jwks));
    Ok((serve(app).await?, calls))
}

#[tokio::test]
async fn oidc_rejects_empty_jwks_without_caching_and_bounds_oversized_response() -> TestResult {
    let rsa = generate_test_rsa()?;
    let (base, calls) = start_flaky_and_huge_jwks(&rsa).await?;
    let tok = sign_test_jwt(
        &rsa.key,
        "k1",
        &json!({
            "iss": "https://accounts.google.com",
            "aud": "aud",
            "exp": UtcTime::now().as_second() + 120,
            "email": "u@example.test",
            "email_verified": true
        }),
    )?;

    let flaky = GoogleOidcVerifier::with_certs_url(&format!("{base}/flaky"))?;
    assert!(matches!(
        flaky.verify_oidc_token(&tok, "aud").await,
        Err(IdentityError::Unavailable(_))
    ));
    assert_eq!(
        flaky.verify_oidc_token(&tok, "aud").await?,
        Some("u@example.test".to_owned())
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let huge = GoogleOidcVerifier::with_certs_url(&format!("{base}/huge"))?;
    assert!(matches!(
        huge.verify_oidc_token(&tok, "aud").await,
        Err(IdentityError::Unavailable(msg)) if msg.contains("ResponseTooLarge")
    ));
    Ok(())
}
