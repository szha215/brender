use std::{
    fs::File,
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
};

use axum::{
    body::{Body, Bytes, to_bytes},
    http::{
        HeaderMap, HeaderValue, Method, Request, StatusCode,
        header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, RANGE, VARY},
    },
    middleware::Next,
    response::{IntoResponse, Response},
};
use futures_util::stream;
use tokio::sync::mpsc;

const JSON_MIN_COMPRESS_BYTES: usize = 1024;
const JSON_OFFLOAD_COMPRESS_BYTES: usize = 64 * 1024;
const JSON_MAX_BUFFER_BYTES: usize = 16 * 1024 * 1024;
const ZSTD_LEVEL: i32 = 3;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[must_use]
pub fn accepts_encoding(headers: &HeaderMap, target: &str) -> bool {
    headers
        .get_all(ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|header| header.split(','))
        .any(|item| token_accepts(item, target))
}

fn token_accepts(item: &str, target: &str) -> bool {
    let mut parts = item.split(';');
    let Some(name) = parts.next().map(str::trim) else {
        return false;
    };
    if !name.eq_ignore_ascii_case(target) {
        return false;
    }
    for param in parts {
        let Some((key, val)) = param.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("q") {
            let Ok(q) = val.trim().parse::<f32>() else {
                return false;
            };
            if q <= 0.0 || q.is_nan() {
                return false;
            }
        }
    }
    true
}

#[must_use]
pub fn accepts_zstd(headers: &HeaderMap) -> bool {
    accepts_encoding(headers, "zstd")
}

#[must_use]
pub fn blob_content_type(key: &str) -> &'static str {
    let ext = Path::new(key)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("webp") => "image/webp",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    }
}

#[must_use]
pub fn is_compressible_blob(key: &str, magic: &[u8]) -> bool {
    if magic.starts_with(b"\xff\xd8")
        || magic.starts_with(b"\x89PNG")
        || magic.starts_with(b"\x28\xb5\x2f\xfd")
        || magic.starts_with(b"\x1f\x8b")
        || (magic.len() >= 12
            && magic.get(..4) == Some(b"RIFF")
            && magic.get(8..12) == Some(b"WEBP"))
    {
        return false;
    }
    if magic.starts_with(b"BLENDER") || magic.starts_with(b"\x76\x2f\x31\x01") {
        return true;
    }
    Path::new(key)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("txt"))
}

pub fn zstd_stream_body(path: PathBuf) -> Body {
    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(4);
    tokio::task::spawn_blocking(move || {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(err) => {
                let _ = tx.blocking_send(Err(err));
                return;
            }
        };
        let mut enc = zstd_native::StreamEncoder::new(ZSTD_LEVEL);
        if let Ok(meta) = file.metadata() {
            let window_log = meta
                .len()
                .max(1024)
                .checked_next_power_of_two()
                .map_or(21, u64::trailing_zeros)
                .clamp(10, 21);
            let _ = enc.set_window_log(window_log);
        }
        let mut encoder = zstd_native::ReadEncoder::with_encoder(
            BufReader::with_capacity(STREAM_CHUNK_BYTES, file),
            enc,
        );
        let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
        loop {
            match encoder.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let Some(slice) = buf.get(..n) else {
                        let _ = tx.blocking_send(Err(io::Error::other("buffer overflow")));
                        return;
                    };
                    if tx.blocking_send(Ok(Bytes::copy_from_slice(slice))).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.blocking_send(Err(err));
                    break;
                }
            }
        }
    });
    let body_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Body::from_stream(body_stream)
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
}

async fn compress_json(raw: Bytes) -> (Bytes, Option<Vec<u8>>) {
    if raw.len() >= JSON_OFFLOAD_COMPRESS_BYTES {
        let result = tokio::task::spawn_blocking(move || {
            let compressed = zstd_native::compress(&raw, ZSTD_LEVEL).ok();
            (raw, compressed)
        })
        .await;
        match result {
            Ok((raw, compressed)) => (raw, compressed),
            Err(_) => (Bytes::new(), None),
        }
    } else {
        let compressed = zstd_native::compress(&raw, ZSTD_LEVEL).ok();
        (raw, compressed)
    }
}

pub async fn zstd_json_middleware(req: Request<Body>, next: Next) -> Response {
    let skip_body = req.method() == Method::HEAD || req.headers().contains_key(RANGE);
    let wants_zstd = !skip_body && accepts_zstd(req.headers());
    let mut response = next.run(req).await;
    if response.headers().contains_key(CONTENT_ENCODING)
        || !is_json_content_type(response.headers())
    {
        return response;
    }
    response
        .headers_mut()
        .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    if !wants_zstd {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(raw) = to_bytes(body, JSON_MAX_BUFFER_BYTES).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if raw.len() < JSON_MIN_COMPRESS_BYTES {
        return Response::from_parts(parts, Body::from(raw));
    }
    let (raw, compressed) = compress_json(raw).await;
    if raw.is_empty() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Some(compressed) = compressed
        && compressed.len() < raw.len()
    {
        parts
            .headers
            .insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        if let Ok(len) = HeaderValue::from_str(&compressed.len().to_string()) {
            parts.headers.insert(CONTENT_LENGTH, len);
        }
        return Response::from_parts(parts, Body::from(compressed));
    }
    Response::from_parts(parts, Body::from(raw))
}
