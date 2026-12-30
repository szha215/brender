use crate::{
    models::{
        Checked, Decision, Refusal, Scene, SceneState, StoredObject, UtcTime, add, days, refused,
        repeated, write,
    },
    settings::Settings,
};
pub(crate) fn use_scene(scene: Option<&Scene>, project: &str, hash: &str) -> Checked<Scene> {
    let mut scene = scene
        .filter(|s| {
            s.project_id == project
                && s.sha256 == hash
                && matches!(s.state, SceneState::Ready | SceneState::Marked)
                && s.object.is_some()
        })
        .cloned()
        .ok_or(Refusal::SceneMissing)?;
    scene.open_uses = add(scene.open_uses, 1)?;
    scene.cleanup_at = None;
    scene.state = SceneState::Ready;
    Ok(scene)
}
pub(crate) fn give_back(
    mut scene: Scene,
    corrupt: bool,
    settings: &Settings,
    now: UtcTime,
) -> Checked<Scene> {
    scene.open_uses = scene.open_uses.checked_sub(1).ok_or(Refusal::WrongState)?;
    if scene.open_uses == 0 {
        if corrupt {
            scene.state = SceneState::Marked;
        }
        scene.cleanup_at = Some(days(
            now,
            if corrupt {
                settings.marked_scene_days
            } else {
                settings.scene_days
            },
        )?);
    }
    Ok(scene)
}
fn matches_object(scene: &Scene, o: &StoredObject) -> bool {
    scene.upload_key == o.key && scene.size == o.size && scene.md5 == o.md5
}
pub(crate) fn saved(
    mut scene: Scene,
    stored: Option<StoredObject>,
    settings: &Settings,
    now: UtcTime,
) -> Checked<Scene> {
    let keep = days(now, settings.saved_session_days)?;
    match scene.state {
        SceneState::Deleted => return Err(Refusal::SceneMissing),
        SceneState::Uploading => {
            scene.object = Some(
                stored
                    .filter(|o| matches_object(&scene, o))
                    .ok_or(Refusal::ObjectMismatch)?,
            );
            scene.cleanup_at = Some(keep);
        }
        _ => scene.cleanup_at = scene.cleanup_at.map(|t| t.max(keep)),
    }
    scene.state = SceneState::Ready;
    Ok(scene)
}
pub fn decide_start_scene_upload(
    old: Option<&Scene>,
    mut scene: Scene,
    settings: &Settings,
    now: UtcTime,
) -> Decision<Scene> {
    let cleanup = Some(check!(days(now, settings.leftovers_days)));
    if let Some(old) = old {
        if old.project_id != scene.project_id || old.sha256 != scene.sha256 {
            return refused(Refusal::Mismatch);
        }
        if old.state != SceneState::Deleted {
            if old.size != scene.size || old.md5 != scene.md5 {
                return refused(Refusal::Mismatch);
            }
            if old.state != SceneState::Uploading {
                return repeated(old.clone());
            }
            let updated = Scene {
                cleanup_at: cleanup,
                ..old.clone()
            };
            let mut d = repeated(updated.clone());
            d.writes.push(updated.into());
            return d;
        }
        if old.cleanup_at.is_some() {
            return refused(Refusal::TooEarly);
        }
    }
    if scene.size == 0 || scene.size > settings.max_scene_bytes {
        return refused(Refusal::Mismatch);
    }
    scene.state = SceneState::Uploading;
    scene.object = None;
    scene.open_uses = 0;
    scene.cleanup_at = cleanup;
    write(scene)
}
pub fn decide_confirm_scene(
    mut scene: Scene,
    stored: StoredObject,
    settings: &Settings,
    now: UtcTime,
) -> Decision<Scene> {
    match scene.state {
        SceneState::Ready | SceneState::Marked => return repeated(scene),
        SceneState::Deleted => return refused(Refusal::WrongState),
        SceneState::Uploading => {}
    }
    if !matches_object(&scene, &stored) {
        return refused(Refusal::ObjectMismatch);
    }
    scene.state = SceneState::Ready;
    scene.object = Some(stored);
    scene.cleanup_at = Some(check!(days(now, settings.scene_days)));
    write(scene)
}
pub fn decide_mark_scene(mut scene: Scene, settings: &Settings, now: UtcTime) -> Decision<Scene> {
    if scene.state == SceneState::Marked {
        return repeated(scene);
    }
    if scene.state != SceneState::Ready {
        return refused(Refusal::WrongState);
    }
    if scene.open_uses != 0 || scene.cleanup_at.is_none_or(|t| t > now) {
        return refused(Refusal::TooEarly);
    }
    scene.state = SceneState::Marked;
    scene.cleanup_at = Some(check!(days(now, settings.marked_scene_days)));
    write(scene)
}
pub fn decide_delete_scene(mut scene: Scene, now: UtcTime) -> Decision<Scene> {
    if scene.state == SceneState::Deleted {
        return repeated(scene);
    }
    if scene.state == SceneState::Ready {
        return refused(Refusal::WrongState);
    }
    if scene.open_uses != 0 || scene.cleanup_at.is_none_or(|t| t > now) {
        return refused(Refusal::TooEarly);
    }
    scene.state = SceneState::Deleted;
    scene.cleanup_at = Some(now);
    write(scene)
}
pub fn decide_scene_object_deleted(mut scene: Scene, key: &str) -> Decision<Scene> {
    if scene.state != SceneState::Deleted || scene.upload_key != key {
        return refused(Refusal::WrongState);
    }
    if scene.cleanup_at.take().is_none() {
        return repeated(scene);
    }
    write(scene)
}
