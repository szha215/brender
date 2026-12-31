use std::{collections::BTreeMap, path::Path};

use axum::{
    body::Body,
    extract::{Path as AxumPath, Query, State},
    http::{
        HeaderMap, Method, StatusCode,
        header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, RANGE, VARY},
    },
    response::{IntoResponse, Response},
};
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;

use crate::{
    compression::{accepts_zstd, blob_content_type, is_compressible_blob, zstd_stream_body},
    localfs::{ReceiveError, md5_content_header},
    services::Services,
};

pub async fn upload(
    State(services): State<Services>,
    AxumPath(key): AxumPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(local) = services.blobs.as_local() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !local.allows("PUT", &key, &query, services.now()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(md5) = query.get("md5").cloned() else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Ok(expected_header) = md5_content_header(&md5) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let sent_header = headers.get("content-md5").and_then(|v| v.to_str().ok());
    if sent_header != Some(expected_header.as_str()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(size) = query.get("size").and_then(|s| s.parse::<u64>().ok()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match local.receive(key, size, md5, body).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(ReceiveError::WrongContent) => StatusCode::BAD_REQUEST.into_response(),
        Err(ReceiveError::AlreadyExists) => StatusCode::PRECONDITION_FAILED.into_response(),
        Err(ReceiveError::Unavailable) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn peek_magic(path: &Path) -> Option<Vec<u8>> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let mut buf = [0u8; 12];
    let mut filled = 0;
    while filled < buf.len() {
        let slice = buf.get_mut(filled..)?;
        let n = file.read(slice).await.ok()?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.get(..filled).map(<[u8]>::to_vec)
}

pub async fn download(
    State(services): State<Services>,
    method: Method,
    AxumPath(key): AxumPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(local) = services.blobs.as_local() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !local.allows("GET", &key, &query, services.now()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(generation) = query.get("generation").cloned() else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let lookup_key = key.clone();
    let file_path = match services
        .blocking(move |svc| match svc.blobs.as_local() {
            Some(local) => local.file_of(&lookup_key, &generation),
            None => Ok(None),
        })
        .await
    {
        Ok(Some(path)) => path,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let content_type = blob_content_type(&key);
    let can_compress =
        method != Method::HEAD && !headers.contains_key(RANGE) && accepts_zstd(&headers);
    if can_compress
        && let Some(magic) = peek_magic(&file_path).await
        && is_compressible_blob(&key, &magic)
    {
        let body = zstd_stream_body(file_path);
        return (
            [
                (CONTENT_TYPE, content_type.to_owned()),
                (CONTENT_ENCODING, "zstd".to_owned()),
                (VARY, "Accept-Encoding".to_owned()),
            ],
            body,
        )
            .into_response();
    }
    let Ok(file) = tokio::fs::File::open(file_path).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Ok(meta) = file.metadata().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let stream = ReaderStream::new(file);
    let body = Body::from_stream(stream);
    (
        [
            (CONTENT_TYPE, content_type.to_owned()),
            (CONTENT_LENGTH, meta.len().to_string()),
            (VARY, "Accept-Encoding".to_owned()),
        ],
        body,
    )
        .into_response()
}
