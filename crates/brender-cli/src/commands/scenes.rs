use brender_client::BrenderApi;
use brender_protocol::client::SceneState;
use brender_protocol::types::Sha256;
use serde_json::json;
use std::path::Path;

use crate::{
    Result,
    args::{Output, Scene},
    output::Report,
};

fn note_reuse(uploaded: bool, hash: &Sha256, flags: &Output) {
    if !uploaded {
        flags.progress(&format!(
            "Scene already stored (reusing {:.12})",
            hash.as_ref()
        ));
    }
}

pub async fn resolve(api: &BrenderApi, scene: &Path, flags: &Output) -> Result<Sha256> {
    if let Some(hash) = scene.to_str().and_then(|s| s.parse::<Sha256>().ok()) {
        match tokio::fs::symlink_metadata(scene).await {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                flags.progress(&format!("Using stored scene {:.12}", hash.as_ref()));
                return Ok(hash);
            }
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
    }
    let mut uploaded = false;
    let hash = api
        .upload_scene_with_progress(scene, || {
            uploaded = true;
            flags.progress("Uploading scene");
        })
        .await?
        .sha256;
    note_reuse(uploaded, &hash, flags);
    Ok(hash)
}

pub async fn resolve_blank(api: &BrenderApi, flags: &Output) -> Result<Sha256> {
    let mut uploaded = false;
    let hash = api
        .upload_scene_bytes_with_progress(brender_client::BLANK_CYCLES_BLEND, || {
            uploaded = true;
            flags.progress("Uploading blank scene");
        })
        .await?
        .sha256;
    note_reuse(uploaded, &hash, flags);
    Ok(hash)
}

pub async fn run(api: &BrenderApi, scene: Scene) -> Result {
    let (answer, file) = match scene {
        Scene::Upload { scene } => (api.upload_scene(&scene).await?, None),
        Scene::Status { sha256 } => (api.scene(&sha256).await?, None),
        Scene::Download {
            sha256,
            to,
            overwrite,
        } => (api.download_scene(&sha256, &to, overwrite).await?, Some(to)),
    };
    let state = match answer.state {
        SceneState::Uploading => "uploading",
        SceneState::Ready => "ready",
        SceneState::Marked => "marked",
        SceneState::Deleted => "deleted",
    };
    let mut report = Report::new(
        json!({"sha256":answer.sha256, "state":state, "kept_until":answer.kept_until}),
        format!("{}  {state}", answer.sha256),
    );
    if let Some(path) = file {
        report.text = format!("{} saved to {}", answer.sha256, path.display());
        report.insert("file", json!(path))?;
    }
    Ok(report)
}
