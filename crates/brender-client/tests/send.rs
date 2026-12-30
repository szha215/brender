use brender_client::{
    BrenderApi, ClientConfig, DoctorMode, Overwrite, PictureDelivery, SettleMode,
};
use serde_json::json;
use std::{path::Path, time::Duration};

fn assert_send<T: Send>(_: T) {}

#[test]
fn all_client_futures_are_send() -> Result<(), Box<dyn std::error::Error>> {
    let key = format!("brender_aaaaaaaaaaaa_{}", "a".repeat(64));
    let api = BrenderApi::new(ClientConfig::new("http://localhost", &key)?)?;
    let job = "job-aaaaaaaaaaaaaaaaaaaa".parse()?;
    let id = "ses-aaaaaaaaaaaaaaaaaaaa".parse()?;
    let op: brender_protocol::types::OperationId = "a".parse()?;
    let path = Path::new("test");
    let budget = Duration::from_secs(30);
    let hash = "a".repeat(64);
    let session = serde_json::from_value(json!({"scene_sha256":hash}))?;
    let render = serde_json::from_value(json!({"scene_sha256":hash,"frames":[1]}))?;
    let command = serde_json::from_value(json!({"generation":1,"kind":"save","command_id":"a"}))?;
    let download =
        serde_json::from_value(json!({"url":"https://example.org","md5":"a".repeat(32),"size":1}))?;
    assert_send(api.health());
    assert_send(api.fleet());
    assert_send(api.fleet_events(Some("42")));
    assert_send(None::<brender_client::FleetEventStream>);
    assert_send(api.doctor(DoctorMode::Online));
    assert_send(api.list_pools());
    assert_send(api.submit_job(&render, "once"));
    assert_send(api.list_jobs(None, None));
    assert_send(api.job_status(&job));
    assert_send(api.wait_for_job(&job, budget));
    assert_send(api.cancel_job(&job));
    assert_send(api.retry_job(&job, "once", None));
    assert_send(api.list_frames(&job, None, None));
    assert_send(api.start_session(&session, "once"));
    assert_send(api.list_sessions(None, None));
    assert_send(api.session_status(&id));
    assert_send(api.stop_session(&id));
    assert_send(api.session_status_wait(&id, None, budget));
    assert_send(api.wait_for_session(&id, SettleMode::UntilOpen, budget, |_| {}));
    assert_send(api.stop_and_reconcile(&id, budget));
    assert_send(api.wait_for_command_until(&id, &op, budget, PictureDelivery::Inline));
    assert_send(api.submit_command(&id, &command, None));
    assert_send(api.list_commands(&id, brender_protocol::types::Count::default()));
    assert_send(api.read_command(&id, &op, PictureDelivery::Omit));
    assert_send(api.save_session(&id, op, 1.try_into()?));
    assert_send(api.scene(&hash.parse()?));
    assert_send(api.upload_scene(path));
    assert_send(api.download_scene(&hash.parse()?, path, Overwrite::Refuse));
    assert_send(api.download(&download, path, Overwrite::Refuse));
    assert_send(api.download_job_frames(&job, path, Overwrite::Refuse));
    assert_send(api.download_job_frames_with_status(&job, path, Overwrite::Refuse));
    Ok(())
}
