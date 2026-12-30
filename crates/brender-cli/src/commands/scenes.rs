use brender_client::BrenderApi;
use brender_protocol::client::SceneState;
use serde_json::json;

use crate::{Result, args::Scene, output::Report};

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
