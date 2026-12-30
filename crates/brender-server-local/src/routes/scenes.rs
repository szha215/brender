use std::collections::HashSet;

use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::CONTENT_ENCODING},
};
use brender_core::models::{Refusal, Scene, SceneState, Scope};
use brender_protocol::{
    MAX_SCENE_CHUNK_BYTES,
    client::{
        SceneAnswer, SceneChunkCommitRequest, SceneChunkPlanAnswer, SceneChunkPlanRequest,
        SceneUploadRequest,
    },
    types::Sha256,
    wire::SignedUpload,
};
use sha2::{Digest, Sha256 as Sha256Hasher};

use super::{parse_id, read_body_bytes, read_json_body, signed_download};
use crate::{
    auth::project_key,
    error::{ApiError, ServerResult, fill_random, value_of},
    localfs::hex_lower,
    services::Services,
};

pub async fn announce_scene(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<SceneAnswer>> {
    let caller = project_key(&services, &headers, &[Scope::Render, Scope::Session]).await?;
    let req: SceneUploadRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let size = u64::try_from(i64::from(req.size)).map_err(|_| ApiError::invalid_request("size"))?;
    let sha = req.sha256.clone();
    let md5 = req.md5.to_string();
    let (scene, upload) = services
        .blocking(move |svc| start_upload(&svc, &caller.project_id, sha.as_ref(), size, &md5))
        .await?;
    Ok(Json(SceneAnswer {
        sha256: req.sha256,
        state: scene.state,
        upload,
        download: None,
        kept_until: None,
    }))
}

pub fn start_upload(
    services: &Services,
    project_id: &str,
    sha256: &str,
    size: u64,
    md5: &str,
) -> ServerResult<(Scene, Option<SignedUpload>)> {
    let limit = services.settings.max_scene_bytes;
    if size > limit {
        return Err(ApiError::too_large(format!("a scene has at most {limit} bytes")).into());
    }
    let now = services.now();
    let mut name_bytes = [0u8; 16];
    fill_random(&mut name_bytes)?;
    let upload_key = format!(
        "scenes/{project_id}/{sha256}/{}.blend",
        hex_lower(&name_bytes)
    );
    let scene = Scene {
        project_id: project_id.to_owned(),
        sha256: sha256.to_owned(),
        size,
        md5: md5.to_owned(),
        state: SceneState::Uploading,
        upload_key,
        object: None,
        created_at: now,
        open_uses: 0,
        cleanup_at: None,
    };
    let scene = value_of(services.state.start_scene_upload(scene, now)?)?;
    let upload = if scene.state == SceneState::Uploading {
        Some(services.blobs.sign_put(
            &scene.upload_key,
            scene.size,
            &scene.md5,
            services.settings.scene_url_seconds,
            now,
        )?)
    } else {
        None
    };
    Ok((scene, upload))
}

pub async fn confirm_scene(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_sha): Path<String>,
) -> ServerResult<Json<SceneAnswer>> {
    let caller = project_key(&services, &headers, &[Scope::Render, Scope::Session]).await?;
    let sha256: Sha256 = parse_id(&raw_sha, "scene")?;
    let sha_str = sha256.to_string();
    let scene = services
        .blocking(move |svc| {
            let scene = svc
                .state
                .read_scene(&caller.project_id, &sha_str)?
                .ok_or_else(|| ApiError::not_found("scene"))?;
            let stored = svc.blobs.stat(&scene.upload_key)?.ok_or_else(|| {
                ApiError::refusal(Refusal::SceneMissing, "the file is not in storage")
            })?;
            value_of(
                svc.state
                    .confirm_scene(&caller.project_id, &sha_str, stored, svc.now())?,
            )
        })
        .await?;
    Ok(Json(SceneAnswer {
        sha256,
        state: scene.state,
        upload: None,
        download: None,
        kept_until: None,
    }))
}

pub async fn read_scene(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_sha): Path<String>,
) -> ServerResult<Json<SceneAnswer>> {
    let caller = project_key(&services, &headers, &[Scope::Render, Scope::Session]).await?;
    let sha256: Sha256 = parse_id(&raw_sha, "scene")?;
    let sha_str = sha256.to_string();
    let answer = services
        .blocking(move |svc| {
            let scene = svc
                .state
                .read_scene(&caller.project_id, &sha_str)?
                .ok_or_else(|| ApiError::not_found("scene"))?;
            let (download, kept_until) = match (&scene.state, &scene.object) {
                (SceneState::Ready | SceneState::Marked, Some(obj)) => {
                    (Some(signed_download(&svc, obj)?), scene.cleanup_at)
                }
                _ => (None, None),
            };
            Ok(SceneAnswer {
                sha256,
                state: scene.state,
                upload: None,
                download,
                kept_until,
            })
        })
        .await?;
    Ok(Json(answer))
}

const MAX_ZSTD_CHUNK_WIRE_BYTES: u64 = 1_048_576 + 65_536;

pub async fn plan_scene_chunks(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<SceneChunkPlanAnswer>> {
    let caller = project_key(&services, &headers, &[Scope::Render, Scope::Session]).await?;
    let max_body = services.settings.max_request_bytes.max(4 * 1024 * 1024);
    let req: SceneChunkPlanRequest = read_json_body(body, max_body).await?;
    let size = u64::try_from(i64::from(req.size)).map_err(|_| ApiError::invalid_request("size"))?;
    let limit = services.settings.max_scene_bytes;
    if size > limit {
        return Err(ApiError::too_large(format!("a scene has at most {limit} bytes")).into());
    }
    let sha = req.sha256.clone();
    let chunks = req.chunks;
    let answer = services
        .blocking(move |svc| {
            if let Some(scene) = svc.state.read_scene(&caller.project_id, sha.as_ref())?
                && matches!(scene.state, SceneState::Ready | SceneState::Marked)
            {
                if scene.size != size {
                    return Err(ApiError::refusal(
                        Refusal::Mismatch,
                        "scene size does not match stored scene",
                    )
                    .into());
                }
                return Ok(SceneChunkPlanAnswer {
                    status: scene.state,
                    sha256: sha,
                    missing: Vec::new(),
                });
            }
            let mut seen = HashSet::new();
            let mut missing = Vec::new();
            for chunk in chunks {
                if seen.insert(chunk.sha256.clone())
                    && !svc
                        .blobs
                        .has_chunk(&caller.project_id, chunk.sha256.as_ref())?
                {
                    missing.push(chunk.sha256);
                }
            }
            Ok(SceneChunkPlanAnswer {
                status: SceneState::Uploading,
                sha256: sha,
                missing,
            })
        })
        .await?;
    Ok(Json(answer))
}

fn single_content_encoding(headers: &HeaderMap) -> ServerResult<Option<&str>> {
    let mut values = headers.get_all(CONTENT_ENCODING).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(ApiError::invalid_request("duplicate content-encoding header").into());
    }
    let text = first
        .to_str()
        .map_err(|_| ApiError::invalid_request("invalid content-encoding header"))?;
    Ok(Some(text.trim()))
}

pub async fn upload_scene_chunk(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(raw_sha): Path<String>,
    body: Body,
) -> ServerResult<StatusCode> {
    let caller = project_key(&services, &headers, &[Scope::Render, Scope::Session]).await?;
    let chunk_sha: Sha256 = raw_sha
        .parse()
        .map_err(|_| ApiError::invalid_request("invalid chunk sha256"))?;
    let encoding = single_content_encoding(&headers)?;
    let max_raw = u64::try_from(MAX_SCENE_CHUNK_BYTES).unwrap_or(1_048_576);
    let decoded = match encoding {
        None => read_body_bytes(body, max_raw).await?.to_vec(),
        Some(enc) if enc.eq_ignore_ascii_case("identity") => {
            read_body_bytes(body, max_raw).await?.to_vec()
        }
        Some(enc) if enc.eq_ignore_ascii_case("zstd") => {
            let compressed = read_body_bytes(body, MAX_ZSTD_CHUNK_WIRE_BYTES).await?;
            let limit = usize::try_from(MAX_SCENE_CHUNK_BYTES).unwrap_or(1_048_576);
            tokio::task::spawn_blocking(move || {
                zstd_native::decompress_with_limit(&compressed, limit)
            })
            .await
            .map_err(|_| ApiError::unavailable())?
            .map_err(|err| match err {
                zstd_native::Error::OutputTooLarge => {
                    ApiError::too_large("decompressed chunk exceeds 1 MiB")
                }
                _ => ApiError::invalid_request("invalid zstd chunk"),
            })?
        }
        Some(_) => {
            return Err(ApiError::invalid_request("unsupported content-encoding").into());
        }
    };
    if decoded.is_empty() || hex_lower(&Sha256Hasher::digest(&decoded)) != chunk_sha.as_ref() {
        return Err(ApiError::invalid_request("chunk sha256 mismatch").into());
    }
    services
        .blocking(move |svc| {
            svc.blobs
                .write_chunk(&caller.project_id, chunk_sha.as_ref(), &decoded)
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn commit_scene_chunks(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<SceneAnswer>> {
    let caller = project_key(&services, &headers, &[Scope::Render, Scope::Session]).await?;
    let max_body = services.settings.max_request_bytes.max(4 * 1024 * 1024);
    let req: SceneChunkCommitRequest = read_json_body(body, max_body).await?;
    let size = u64::try_from(i64::from(req.size)).map_err(|_| ApiError::invalid_request("size"))?;
    let limit = services.settings.max_scene_bytes;
    if size > limit {
        return Err(ApiError::too_large(format!("a scene has at most {limit} bytes")).into());
    }
    let sha = req.sha256.clone();
    let chunks: Vec<String> = req.chunks.into_iter().map(|c| c.to_string()).collect();
    let state = services
        .blocking(move |svc| {
            finish_chunked_scene(&svc, &caller.project_id, sha.as_ref(), size, &chunks)
        })
        .await?;
    Ok(Json(SceneAnswer {
        sha256: req.sha256,
        state,
        upload: None,
        download: None,
        kept_until: None,
    }))
}

fn finish_chunked_scene(
    services: &Services,
    project_id: &str,
    sha256: &str,
    size: u64,
    chunks: &[String],
) -> ServerResult<SceneState> {
    if let Some(existing) = services.state.read_scene(project_id, sha256)?
        && matches!(existing.state, SceneState::Ready | SceneState::Marked)
    {
        if existing.size != size {
            return Err(ApiError::refusal(
                Refusal::Mismatch,
                "scene size does not match stored scene",
            )
            .into());
        }
        return Ok(existing.state);
    }
    let assembled = services
        .blobs
        .assemble_chunks(project_id, chunks, sha256, size)?;
    let now = services.now();
    let mut name_bytes = [0u8; 16];
    fill_random(&mut name_bytes)?;
    let upload_key = format!(
        "scenes/{project_id}/{sha256}/{}.blend",
        hex_lower(&name_bytes)
    );
    let scene = Scene {
        project_id: project_id.to_owned(),
        sha256: sha256.to_owned(),
        size: assembled.size,
        md5: assembled.md5.clone(),
        state: SceneState::Uploading,
        upload_key,
        object: None,
        created_at: now,
        open_uses: 0,
        cleanup_at: None,
    };
    let scene = value_of(services.state.start_scene_upload(scene, now)?)?;
    if matches!(scene.state, SceneState::Ready | SceneState::Marked) {
        return Ok(scene.state);
    }
    let stored = services
        .blobs
        .publish_assembled(assembled, &scene.upload_key)?;
    let confirmed = value_of(services.state.confirm_scene(
        project_id,
        sha256,
        stored,
        services.now(),
    )?)?;
    Ok(confirmed.state)
}
