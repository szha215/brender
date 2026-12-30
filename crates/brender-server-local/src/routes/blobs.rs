use std::collections::BTreeMap;

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{
        HeaderMap, StatusCode,
        header::{CONTENT_LENGTH, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
};
use tokio_util::io::ReaderStream;

use crate::{
    localfs::{ReceiveError, md5_content_header},
    services::Services,
};

pub async fn upload(
    State(services): State<Services>,
    Path(key): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !services.blobs.allows("PUT", &key, &query, services.now()) {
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
    match services.blobs.receive(key, size, md5, body).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(ReceiveError::WrongContent) => StatusCode::BAD_REQUEST.into_response(),
        Err(ReceiveError::AlreadyExists) => StatusCode::PRECONDITION_FAILED.into_response(),
        Err(ReceiveError::Unavailable) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub async fn download(
    State(services): State<Services>,
    Path(key): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if !services.blobs.allows("GET", &key, &query, services.now()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(generation) = query.get("generation").cloned() else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let file_path = match services
        .blocking(move |svc| svc.blobs.file_of(&key, &generation))
        .await
    {
        Ok(Some(path)) => path,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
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
            (CONTENT_TYPE, "application/octet-stream".to_owned()),
            (CONTENT_LENGTH, meta.len().to_string()),
        ],
        body,
    )
        .into_response()
}
