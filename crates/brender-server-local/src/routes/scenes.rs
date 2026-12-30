use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::HeaderMap,
};
use brender_core::models::{Refusal, Scene, SceneState, Scope};
use brender_protocol::{
    client::{SceneAnswer, SceneUploadRequest},
    types::Sha256,
    wire::SignedUpload,
};

use super::{parse_id, read_json_body, signed_download};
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
