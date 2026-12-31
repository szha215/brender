use std::collections::HashSet;

use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::CONTENT_ENCODING},
};
use brender_core::models::{Outcome, Refusal, Scene, SceneState, Scope, UtcTime};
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
const GCS_CHUNK_PLAN_CONCURRENCY: usize = 16;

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
    if let Some(status) =
        existing_ready_scene(&services, &caller.project_id, sha.as_ref(), size).await?
    {
        return Ok(Json(SceneChunkPlanAnswer {
            status,
            sha256: sha,
            missing: Vec::new(),
        }));
    }
    let missing = if services.blobs.is_gcs() {
        find_missing_gcs_chunks(&services, &caller.project_id, chunks).await?
    } else {
        let project_id = caller.project_id;
        services
            .blocking(move |svc| find_missing_local_chunks(&svc, &project_id, chunks))
            .await?
    };
    Ok(Json(SceneChunkPlanAnswer {
        status: SceneState::Uploading,
        sha256: sha,
        missing,
    }))
}

async fn existing_ready_scene(
    services: &Services,
    project_id: &str,
    sha256: &str,
    size: u64,
) -> ServerResult<Option<SceneState>> {
    let project_id = project_id.to_owned();
    let sha256 = sha256.to_owned();
    services
        .blocking(move |svc| {
            if let Some(scene) = svc.state.read_scene(&project_id, &sha256)?
                && matches!(scene.state, SceneState::Ready | SceneState::Marked)
            {
                if scene.size != size {
                    return Err(ApiError::refusal(
                        Refusal::Mismatch,
                        "scene size does not match stored scene",
                    )
                    .into());
                }
                return Ok(Some(scene.state));
            }
            Ok(None)
        })
        .await
}

async fn find_missing_gcs_chunks(
    services: &Services,
    project_id: &str,
    chunks: Vec<brender_protocol::client::SceneChunkRef>,
) -> ServerResult<Vec<Sha256>> {
    let mut seen = HashSet::new();
    let unique: Vec<Sha256> = chunks
        .into_iter()
        .filter_map(|chunk| seen.insert(chunk.sha256.clone()).then_some(chunk.sha256))
        .collect();
    let mut missing_flags = vec![false; unique.len()];
    let mut join_set = tokio::task::JoinSet::new();
    let mut next_spawn = 0usize;
    fill_chunk_stat_tasks(
        &mut join_set,
        &mut next_spawn,
        services,
        project_id,
        &unique,
    );
    while let Some(joined) = join_set.join_next().await {
        let Ok((idx, Ok(exists))) = joined else {
            join_set.abort_all();
            return Err(match joined {
                Ok((_, Err(err))) => err,
                Ok((_, Ok(_))) | Err(_) => ApiError::unavailable().into(),
            });
        };
        if !exists && let Some(slot) = missing_flags.get_mut(idx) {
            *slot = true;
        }
        fill_chunk_stat_tasks(
            &mut join_set,
            &mut next_spawn,
            services,
            project_id,
            &unique,
        );
    }
    Ok(unique
        .into_iter()
        .zip(missing_flags)
        .filter_map(|(sha, is_missing)| is_missing.then_some(sha))
        .collect())
}

fn fill_chunk_stat_tasks(
    join_set: &mut tokio::task::JoinSet<(usize, ServerResult<bool>)>,
    next_spawn: &mut usize,
    services: &Services,
    project_id: &str,
    unique: &[Sha256],
) {
    while join_set.len() < GCS_CHUNK_PLAN_CONCURRENCY
        && let Some(sha) = unique.get(*next_spawn)
    {
        let idx = *next_spawn;
        *next_spawn += 1;
        let svc = services.clone();
        let pid = project_id.to_owned();
        let sha_str = sha.to_string();
        join_set.spawn(async move {
            let res = svc.blobs.has_chunk_async(&pid, &sha_str).await;
            (idx, res)
        });
    }
}

fn find_missing_local_chunks(
    services: &Services,
    project_id: &str,
    chunks: Vec<brender_protocol::client::SceneChunkRef>,
) -> ServerResult<Vec<Sha256>> {
    let mut seen = HashSet::new();
    let mut missing = Vec::new();
    for chunk in chunks {
        if seen.insert(chunk.sha256.clone())
            && !services
                .blobs
                .has_chunk(project_id, chunk.sha256.as_ref())?
        {
            missing.push(chunk.sha256);
        }
    }
    Ok(missing)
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
    if services.blobs.is_gcs() {
        services
            .blobs
            .write_chunk_async(&caller.project_id, chunk_sha.as_ref(), &decoded)
            .await?;
    } else {
        services
            .blocking(move |svc| {
                svc.blobs
                    .write_chunk(&caller.project_id, chunk_sha.as_ref(), &decoded)
            })
            .await?;
    }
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
    let state = if let Some(ready) =
        existing_ready_scene(&services, &caller.project_id, sha.as_ref(), size).await?
    {
        ready
    } else if services.blobs.is_gcs() {
        finish_gcs_chunked_scene(&services, &caller.project_id, sha.as_ref(), size, &chunks).await?
    } else {
        let project_id = caller.project_id;
        let sha_str = sha.to_string();
        services
            .blocking(move |svc| {
                finish_local_chunked_scene(&svc, &project_id, &sha_str, size, &chunks)
            })
            .await?
    };
    Ok(Json(SceneAnswer {
        sha256: req.sha256,
        state,
        upload: None,
        download: None,
        kept_until: None,
    }))
}

fn finish_local_chunked_scene(
    services: &Services,
    project_id: &str,
    sha256: &str,
    size: u64,
    chunks: &[String],
) -> ServerResult<SceneState> {
    let assembled = services
        .blobs
        .assemble_local_chunks(project_id, chunks, sha256, size)?;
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
        .publish_local_assembled(assembled, &scene.upload_key)?;
    let confirmed = value_of(services.state.confirm_scene(
        project_id,
        sha256,
        stored,
        services.now(),
    )?)?;
    Ok(confirmed.state)
}

async fn delete_gcs_orphan(services: &Services, key: &str) {
    if let Err(err) = services.blobs.delete_gcs_async(key).await {
        eprintln!(
            "brender orphan GCS scene cleanup failed: {}",
            brender_protocol::redact::redact_text(&err.to_string())
        );
    }
}

async fn start_gcs_scene_upload(
    services: &Services,
    scene: Scene,
    now: UtcTime,
) -> ServerResult<Scene> {
    let upload_key = scene.upload_key.clone();
    let start_res = services
        .blocking(move |svc| svc.state.start_scene_upload(scene, now))
        .await;
    match start_res {
        Ok(Outcome::Done { value, .. }) => Ok(value),
        Ok(Outcome::Refused(detail)) => {
            delete_gcs_orphan(services, &upload_key).await;
            Err(detail.into())
        }
        Err(err) => Err(err),
    }
}

async fn finish_gcs_chunked_scene(
    services: &Services,
    project_id: &str,
    sha256: &str,
    size: u64,
    chunks: &[String],
) -> ServerResult<SceneState> {
    let now = services.now();
    let mut name_bytes = [0u8; 16];
    fill_random(&mut name_bytes)?;
    let upload_key = format!(
        "scenes/{project_id}/{sha256}/{}.blend",
        hex_lower(&name_bytes)
    );
    let mut stored = services
        .blobs
        .assemble_gcs_chunks_async(project_id, chunks, sha256, size, &upload_key)
        .await?;
    let scene = Scene {
        project_id: project_id.to_owned(),
        sha256: sha256.to_owned(),
        size: stored.size,
        md5: stored.md5.clone(),
        state: SceneState::Uploading,
        upload_key: stored.key.clone(),
        object: None,
        created_at: now,
        open_uses: 0,
        cleanup_at: None,
    };
    let scene = start_gcs_scene_upload(services, scene, now).await?;
    if matches!(scene.state, SceneState::Ready | SceneState::Marked) {
        let references_different_key = scene
            .object
            .as_ref()
            .is_some_and(|obj| obj.key != stored.key)
            && scene.upload_key != stored.key;
        if references_different_key {
            delete_gcs_orphan(services, &stored.key).await;
        }
        return Ok(scene.state);
    }
    if scene.upload_key != stored.key {
        let temp_key = stored.key;
        let reassembled = services
            .blobs
            .assemble_gcs_chunks_async(project_id, chunks, sha256, size, &scene.upload_key)
            .await;
        delete_gcs_orphan(services, &temp_key).await;
        stored = reassembled?;
    }
    let project_owned = project_id.to_owned();
    let sha_owned = sha256.to_owned();
    let confirmed = services
        .blocking(move |svc| {
            value_of(
                svc.state
                    .confirm_scene(&project_owned, &sha_owned, stored, svc.now())?,
            )
        })
        .await?;
    Ok(confirmed.state)
}
