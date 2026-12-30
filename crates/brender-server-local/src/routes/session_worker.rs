use std::{collections::BTreeSet, time::Duration};

use axum::{Json, body::Body, extract::State, http::HeaderMap};
use brender_core::{
    models::{
        Command, CommandKind, CommandResult, CommandState, Outcome, Picture, PreviewSettings,
        Refusal, Save, SceneState, Session, SessionState, Work, Worker,
    },
    transitions::sessions::{Call, Next, decide_picture_upload, decide_save_upload},
};
use brender_protocol::{
    INLINE_PICTURE_BYTES_MAX,
    types::Positive,
    wire::ImageFormat,
    worker::{
        CommandResultIn, CommandWork, FinishCommandRequest, GenerationAnswer, InterruptRequest,
        NextCommandAnswer, NextCommandRequest, PictureIn, PictureUploadAnswer,
        PictureUploadRequest, SaveCommitRequest, SaveUploadAnswer, SaveUploadRequest, SessionCall,
    },
};
use md5::{Digest as _, Md5};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::{read_json_body, scenes::start_upload};
use crate::{
    auth::worker_token,
    error::{ApiError, ServerResult, value_of},
    localfs::hex_lower,
    services::Services,
};

pub async fn ready(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<Value>> {
    let worker = worker_token(&services, &headers, false).await?;
    let req: SessionCall = read_json_body(body, services.settings.max_request_bytes).await?;
    let session_id = session_of(&worker)?.to_owned();
    let generation = u64::try_from(i64::from(req.generation))
        .map_err(|_| ApiError::invalid_request("generation"))?;
    services
        .blocking(move |svc| {
            let call = Call {
                worker_id: &worker.worker_id,
                generation,
            };
            value_of(svc.state.session_ready(&session_id, call, svc.now())?)?;
            svc.bell.ring(&session_id);
            let _ = svc.publish_fleet_sync();
            Ok(())
        })
        .await?;
    Ok(Json(json!({})))
}

pub async fn next_command(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<NextCommandAnswer>> {
    let worker = worker_token(&services, &headers, false).await?;
    let req: NextCommandRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let session_id = session_of(&worker)?.to_owned();
    let generation = u64::try_from(i64::from(req.generation))
        .map_err(|_| ApiError::invalid_request("generation"))?;
    let wait_secs = u64::try_from(i64::from(req.wait_seconds)).unwrap_or(0);
    let mut listener = services.bell.listen(&session_id);
    let found = take_next(&services, &worker.worker_id, &session_id, generation).await?;
    if !matches!(found, Next::Wait) {
        return Ok(Json(to_next_answer(found)?));
    }
    let session = read_session(&services, &session_id).await?;
    let max_wait = bounded_wait_duration(&services, &session, wait_secs);
    let deadline = Instant::now() + max_wait;
    let poll = Duration::from_millis(services.settings.session_poll_ms);
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        listener.wait(poll.min(left)).await;
        let session = read_session(&services, &session_id).await?;
        if has_news(&session, &worker.worker_id, generation) {
            let next = take_next(&services, &worker.worker_id, &session_id, generation).await?;
            if !matches!(next, Next::Wait) {
                return Ok(Json(to_next_answer(next)?));
            }
        }
    }
    Ok(Json(NextCommandAnswer {
        command: None,
        stop: false,
    }))
}

async fn take_next(
    services: &Services,
    worker_id: &str,
    session_id: &str,
    generation: u64,
) -> ServerResult<Next> {
    let wid = worker_id.to_owned();
    let sid = session_id.to_owned();
    services
        .blocking(move |svc| {
            let call = Call {
                worker_id: &wid,
                generation,
            };
            let next = value_of(svc.state.next_command(&sid, call, svc.now())?)?;
            if matches!(next, Next::Run(_)) {
                let _ = svc.publish_fleet_sync();
            }
            Ok(next)
        })
        .await
}

async fn read_session(services: &Services, session_id: &str) -> ServerResult<Session> {
    let sid = session_id.to_owned();
    services
        .blocking(move |svc| {
            svc.state
                .read_session(&sid)?
                .ok_or_else(|| ApiError::not_found("session").into())
        })
        .await
}

fn bounded_wait_duration(services: &Services, session: &Session, wait_secs: u64) -> Duration {
    let mut duration = Duration::from_secs(wait_secs);
    if let Some(limit_at) = session.limit_at {
        let remaining_ms = limit_at.duration_since(services.now()).as_millis().max(0);
        let until_limit = Duration::from_millis(u64::try_from(remaining_ms).unwrap_or(u64::MAX));
        duration = duration.min(until_limit);
    }
    duration
}

fn has_news(session: &Session, worker_id: &str, generation: u64) -> bool {
    let open_for_us = matches!(session.state, SessionState::Ready | SessionState::Busy)
        && session.worker_id.as_deref() == Some(worker_id)
        && session.generation == generation;
    !open_for_us || !session.pending.is_empty() || session.running.is_some() || session.stop_asked
}

fn to_next_answer(next: Next) -> ServerResult<NextCommandAnswer> {
    match next {
        Next::Wait => Ok(NextCommandAnswer {
            command: None,
            stop: false,
        }),
        Next::StopAsked => Ok(NextCommandAnswer {
            command: None,
            stop: true,
        }),
        Next::Run(cmd) => Ok(NextCommandAnswer {
            command: Some(CommandWork {
                command_id: cmd
                    .command_id
                    .parse()
                    .map_err(|_| ApiError::unavailable())?,
                sequence: Positive::try_from(
                    i64::try_from(cmd.sequence).map_err(|_| ApiError::unavailable())?,
                )
                .map_err(|_| ApiError::unavailable())?,
                kind: cmd.kind,
                code: cmd.code,
                preview: cmd.preview,
                timeout_seconds: Positive::try_from(
                    i64::try_from(cmd.timeout_seconds).map_err(|_| ApiError::unavailable())?,
                )
                .map_err(|_| ApiError::unavailable())?,
            }),
            stop: false,
        }),
    }
}

pub async fn upload_picture(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<PictureUploadAnswer>> {
    let worker = worker_token(&services, &headers, false).await?;
    let req: PictureUploadRequest =
        read_json_body(body, services.settings.max_request_bytes).await?;
    let session_id = session_of(&worker)?.to_owned();
    let generation = u64::try_from(i64::from(req.generation))
        .map_err(|_| ApiError::invalid_request("generation"))?;
    let answer = services
        .blocking(move |svc| {
            let session = svc
                .state
                .read_session(&session_id)?
                .ok_or_else(|| ApiError::not_found("session"))?;
            let call = Call {
                worker_id: &worker.worker_id,
                generation,
            };
            value_of(decide_picture_upload(&session, call, req.command_id.as_ref()).outcome)?;
            let size = u64::try_from(i64::from(req.size))
                .map_err(|_| ApiError::invalid_request("size"))?;
            let limit = svc.settings.max_picture_bytes;
            if size > limit {
                return Err(
                    ApiError::too_large(format!("a picture has at most {limit} bytes")).into(),
                );
            }
            let key = picture_key(
                &session.session_id,
                req.command_id.as_ref(),
                req.md5.as_ref(),
                req.name.as_ref(),
            );
            let upload = svc.blobs.sign_put(
                &key,
                size,
                req.md5.as_ref(),
                svc.settings.url_seconds,
                svc.now(),
            )?;
            Ok(PictureUploadAnswer {
                key: key.parse().map_err(|_| ApiError::unavailable())?,
                upload,
            })
        })
        .await?;
    Ok(Json(answer))
}

pub async fn finish_command(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<Value>> {
    let worker = worker_token(&services, &headers, false).await?;
    let req: FinishCommandRequest =
        read_json_body(body, services.settings.max_request_bytes).await?;
    let session_id = session_of(&worker)?.to_owned();
    let generation = u64::try_from(i64::from(req.generation))
        .map_err(|_| ApiError::invalid_request("generation"))?;
    services
        .blocking(move |svc| {
            let session = svc
                .state
                .read_session(&session_id)?
                .ok_or_else(|| ApiError::not_found("session"))?;
            let command = svc
                .state
                .read_command(&session_id, req.command_id.as_ref())?
                .ok_or_else(|| ApiError::not_found("command"))?;
            let call = Call {
                worker_id: &worker.worker_id,
                generation,
            };
            let result = if matches!(command.state, CommandState::Done | CommandState::Failed) {
                CommandResult::default()
            } else {
                value_of(decide_picture_upload(&session, call, req.command_id.as_ref()).outcome)?;
                let saved = if req.succeeded && command.kind == CommandKind::Save {
                    Some(scene_saved_by(&session, &command)?)
                } else {
                    None
                };
                build_command_result(
                    &svc,
                    &session_id,
                    Some(req.command_id.as_ref()),
                    &req.result,
                    command.preview.as_ref(),
                    saved,
                )?
            };
            value_of(svc.state.finish_command(
                &session_id,
                req.command_id.as_ref(),
                call,
                req.succeeded,
                result,
                svc.now(),
            )?)?;
            svc.bell.ring(&session_id);
            let _ = svc.publish_fleet_sync();
            Ok(())
        })
        .await?;
    Ok(Json(json!({})))
}

pub async fn interrupt_command(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<GenerationAnswer>> {
    let worker = worker_token(&services, &headers, false).await?;
    let req: InterruptRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let session_id = session_of(&worker)?.to_owned();
    let generation = u64::try_from(i64::from(req.generation))
        .map_err(|_| ApiError::invalid_request("generation"))?;
    let next_gen = services
        .blocking(move |svc| {
            execute_interrupt(&svc, &worker.worker_id, &session_id, generation, req)
        })
        .await?;
    Ok(Json(GenerationAnswer {
        generation: next_gen,
    }))
}

fn execute_interrupt(
    svc: &Services,
    worker_id: &str,
    session_id: &str,
    generation: u64,
    req: InterruptRequest,
) -> ServerResult<Positive> {
    let call = Call {
        worker_id,
        generation,
    };
    let mut sent = req.result;
    let mut preview = None;
    if sent
        .pictures
        .iter()
        .any(|p| matches!(p, PictureIn::Inline { .. }))
    {
        let session = svc
            .state
            .read_session(session_id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cid = req.command_id.as_ref().map_or("", AsRef::as_ref);
        if matches!(
            decide_picture_upload(&session, call, cid).outcome,
            Outcome::Done { .. }
        ) {
            preview = svc
                .state
                .read_command(session_id, cid)?
                .and_then(|c| c.preview);
        } else {
            sent.pictures
                .retain(|p| matches!(p, PictureIn::Uploaded { .. }));
        }
    }
    let result = build_command_result(
        svc,
        session_id,
        req.command_id.as_ref().map(AsRef::as_ref),
        &sent,
        preview.as_ref(),
        None,
    )?;
    let updated = value_of(svc.state.interrupt_command(
        session_id,
        call,
        req.command_id.as_ref().map(AsRef::as_ref),
        result,
        svc.now(),
    )?)?;
    svc.bell.ring(session_id);
    let _ = svc.publish_fleet_sync();
    Positive::try_from(i64::try_from(updated.generation).map_err(|_| ApiError::unavailable())?)
        .map_err(|_| ApiError::unavailable().into())
}

pub async fn upload_save(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<SaveUploadAnswer>> {
    let worker = worker_token(&services, &headers, false).await?;
    let req: SaveUploadRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let session_id = session_of(&worker)?.to_owned();
    let generation = u64::try_from(i64::from(req.generation))
        .map_err(|_| ApiError::invalid_request("generation"))?;
    let upload = services
        .blocking(move |svc| {
            let session = svc
                .state
                .read_session(&session_id)?
                .ok_or_else(|| ApiError::not_found("session"))?;
            let call = Call {
                worker_id: &worker.worker_id,
                generation,
            };
            value_of(decide_save_upload(&session, call).outcome)?;
            let size = u64::try_from(i64::from(req.size))
                .map_err(|_| ApiError::invalid_request("size"))?;
            let (_, upload) = start_upload(
                &svc,
                &session.project_id,
                req.sha256.as_ref(),
                size,
                req.md5.as_ref(),
            )?;
            Ok(upload)
        })
        .await?;
    Ok(Json(SaveUploadAnswer { upload }))
}

pub async fn commit_save(
    State(services): State<Services>,
    headers: HeaderMap,
    body: Body,
) -> ServerResult<Json<Value>> {
    let worker = worker_token(&services, &headers, false).await?;
    let req: SaveCommitRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let session_id = session_of(&worker)?.to_owned();
    let generation = u64::try_from(i64::from(req.generation))
        .map_err(|_| ApiError::invalid_request("generation"))?;
    services
        .blocking(move |svc| {
            let session = svc
                .state
                .read_session(&session_id)?
                .ok_or_else(|| ApiError::not_found("session"))?;
            let scene = svc
                .state
                .read_scene(&session.project_id, req.sha256.as_ref())?;
            let stored = match &scene {
                Some(s) => svc.blobs.stat(&s.upload_key)?,
                None => None,
            };
            if stored.is_none()
                && scene
                    .as_ref()
                    .is_some_and(|s| matches!(s.state, SceneState::Ready | SceneState::Marked))
            {
                return Err(ApiError::refusal(
                    Refusal::ObjectMismatch,
                    "storage does not hold the saved scene",
                )
                .into());
            }
            let now = svc.now();
            let save = Save {
                scene_sha256: req.sha256.to_string(),
                save_id: Some(req.save_id.to_string()),
                saved_at: now,
                last_sequence: u64::try_from(i64::from(req.last_sequence))
                    .map_err(|_| ApiError::invalid_request("last_sequence"))?,
            };
            let call = Call {
                worker_id: &worker.worker_id,
                generation,
            };
            value_of(
                svc.state
                    .commit_save(&session_id, call, save, stored, now)?,
            )?;
            Ok(())
        })
        .await?;
    Ok(Json(json!({})))
}

fn session_of(worker: &Worker) -> ServerResult<&str> {
    match &worker.work {
        Work::Session(id) => Ok(id),
        Work::Job(_) => {
            Err(ApiError::refusal(Refusal::WrongState, "a render worker has no session").into())
        }
    }
}

fn scene_saved_by(session: &Session, command: &Command) -> ServerResult<String> {
    let Some(save) = &session.last_save else {
        return Err(ApiError::refusal(
            Refusal::WrongState,
            "no save of this command was committed",
        )
        .into());
    };
    if save.last_sequence != command.sequence {
        return Err(ApiError::refusal(
            Refusal::WrongState,
            "no save of this command was committed",
        )
        .into());
    }
    Ok(save.scene_sha256.clone())
}

fn picture_key(session_id: &str, command_id: &str, md5: &str, name: &str) -> String {
    format!("sessions/{session_id}/{command_id}/{md5}/{name}")
}

fn build_command_result(
    services: &Services,
    session_id: &str,
    command_id: Option<&str>,
    sent: &CommandResultIn,
    preview: Option<&PreviewSettings>,
    scene_sha256: Option<String>,
) -> ServerResult<CommandResult> {
    let mut names = BTreeSet::new();
    let mut inline_total: usize = 0;
    for pic in &sent.pictures {
        let name = match pic {
            PictureIn::Uploaded { name, .. } => name.as_ref(),
            PictureIn::Inline { name, data, .. } => {
                inline_total = inline_total.saturating_add(data.expose().as_ref().len());
                name.as_ref()
            }
        };
        if !names.insert(name) {
            return Err(ApiError::invalid_request("result.pictures: two have one name").into());
        }
    }
    if inline_total > INLINE_PICTURE_BYTES_MAX {
        return Err(ApiError::too_large(format!(
            "a message carries at most {INLINE_PICTURE_BYTES_MAX} bytes"
        ))
        .into());
    }
    let mut pictures = Vec::with_capacity(sent.pictures.len());
    for pic in &sent.pictures {
        match pic {
            PictureIn::Uploaded { name, key } => {
                pictures.push(verified_uploaded_picture(
                    services,
                    session_id,
                    command_id,
                    name.as_ref(),
                    key.as_ref(),
                )?);
            }
            PictureIn::Inline { name, data, md5 } => {
                pictures.push(store_inline_picture(
                    services,
                    session_id,
                    command_id,
                    preview,
                    name.as_ref(),
                    data.expose().as_ref(),
                    md5.as_ref(),
                )?);
            }
        }
    }
    Ok(CommandResult {
        output: sent.output.clone(),
        error: sent.error.clone(),
        pictures,
        scene_sha256,
        run_ms: sent.run_ms,
    })
}

fn verified_uploaded_picture(
    services: &Services,
    session_id: &str,
    command_id: Option<&str>,
    name: &str,
    key: &str,
) -> ServerResult<Picture> {
    let parts: Vec<&str> = key.split('/').collect();
    let md5 = parts.get(3).copied().unwrap_or("");
    let expected = command_id.map(|cid| picture_key(session_id, cid, md5, name));
    let stored = if expected.as_deref() == Some(key) {
        services.blobs.stat(key)?
    } else {
        None
    };
    let Some(stored) = stored.filter(|s| s.md5 == md5) else {
        return Err(ApiError::refusal(
            Refusal::ObjectMismatch,
            "storage does not hold this picture",
        )
        .into());
    };
    Ok(Picture {
        name: name.to_owned(),
        object: stored,
    })
}

fn store_inline_picture(
    services: &Services,
    session_id: &str,
    command_id: Option<&str>,
    preview: Option<&PreviewSettings>,
    name: &str,
    data: &[u8],
    expected_md5: &str,
) -> ServerResult<Picture> {
    let (Some(cid), Some(preview)) = (command_id, preview) else {
        return Err(ApiError::invalid_request("result.pictures: no preview was asked for").into());
    };
    let limit = services.settings.max_picture_bytes;
    if data.len() as u64 > limit {
        return Err(ApiError::too_large(format!("a picture has at most {limit} bytes")).into());
    }
    let render = &preview.render;
    let found = picture_dimensions(render.format, data);
    let wanted = match (render.width, render.height) {
        (Some(w), Some(h)) => Some((
            u32::try_from(i64::from(w)).unwrap_or(0),
            u32::try_from(i64::from(h)).unwrap_or(0),
        )),
        _ => found,
    };
    let md5 = hex_lower(&Md5::digest(data));
    if md5 != expected_md5 || found.is_none() || found != wanted {
        return Err(ApiError::refusal(
            Refusal::ObjectMismatch,
            "this is not the picture that was named",
        )
        .into());
    }
    let key = picture_key(session_id, cid, &md5, name);
    let stored = services.blobs.write(&key, data).map_err(|_| {
        ApiError::refusal(Refusal::ObjectMismatch, "storage did not take this picture")
    })?;
    if stored.md5 != md5 {
        return Err(ApiError::refusal(
            Refusal::ObjectMismatch,
            "storage holds another file under this name",
        )
        .into());
    }
    services.recent.put(&stored, data.to_vec());
    Ok(Picture {
        name: name.to_owned(),
        object: stored,
    })
}

#[must_use]
pub fn picture_dimensions(format: ImageFormat, data: &[u8]) -> Option<(u32, u32)> {
    match format {
        ImageFormat::Png => png_dimensions(data),
        ImageFormat::Jpeg => jpeg_dimensions(data),
        ImageFormat::Webp => webp_dimensions(data),
        ImageFormat::Exr => exr_dimensions(data),
    }
}

fn webp_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.get(..4) != Some(b"RIFF") || data.get(8..12) != Some(b"WEBP") {
        return None;
    }
    let riff_size = u64::from(u32::from_le_bytes(*data.get(4..8)?.first_chunk()?));
    if riff_size.checked_add(8)? != u64::try_from(data.len()).ok()? {
        return None;
    }
    let fourcc = data.get(12..16)?;
    let chunk_size = usize::try_from(u32::from_le_bytes(*data.get(16..20)?.first_chunk()?)).ok()?;
    let payload = data.get(20..20_usize.checked_add(chunk_size)?)?;
    let (w, h) = match fourcc {
        b"VP8 " => {
            let hdr = payload.get(..10)?;
            if (hdr.first()? & 1) != 0 || hdr.get(3..6) != Some(&[0x9d, 0x01, 0x2a]) {
                return None;
            }
            let w = u32::from(u16::from_le_bytes(*hdr.get(6..8)?.first_chunk()?) & 0x3fff);
            let h = u32::from(u16::from_le_bytes(*hdr.get(8..10)?.first_chunk()?) & 0x3fff);
            (w, h)
        }
        b"VP8L" => {
            let hdr = payload.get(..5)?;
            if hdr.first() != Some(&0x2f) {
                return None;
            }
            let bits = u32::from_le_bytes(*hdr.get(1..5)?.first_chunk()?);
            ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
        }
        b"VP8X" => {
            if chunk_size != 10 {
                return None;
            }
            let hdr = payload.get(..10)?;
            let w = (u32::from(*hdr.get(4)?)
                | (u32::from(*hdr.get(5)?) << 8)
                | (u32::from(*hdr.get(6)?) << 16))
                + 1;
            let h = (u32::from(*hdr.get(7)?)
                | (u32::from(*hdr.get(8)?) << 8)
                | (u32::from(*hdr.get(9)?) << 16))
                + 1;
            (w, h)
        }
        _ => return None,
    };
    (w > 0 && h > 0 && w <= 16_384 && h <= 16_384).then_some((w, h))
}

fn png_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.get(..8) != Some(b"\x89PNG\r\n\x1a\n") || data.get(12..16) != Some(b"IHDR") {
        return None;
    }
    let w = u32::from_be_bytes(*data.get(16..20)?.first_chunk()?);
    let h = u32::from_be_bytes(*data.get(20..24)?.first_chunk()?);
    (w > 0 && h > 0).then_some((w, h))
}

fn jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 4 || !data.ends_with(&[0xff, 0xd9]) {
        return None;
    }
    let mut rest = data.strip_prefix(&[0xff, 0xd8])?;
    let mut size = None;
    while let [0xff, marker, tail @ ..] = rest {
        if *marker == 0xff {
            rest = rest.get(1..)?;
            continue;
        }
        let len = usize::from(u16::from_be_bytes(*tail.first_chunk()?));
        if len < 2 || *marker == 0xd9 {
            return None;
        }
        let seg = tail.get(..len)?;
        match marker {
            0xda if len >= 6 => return size,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                let [h1, h2, w1, w2] = *seg.get(3..)?.first_chunk()?;
                let w = u32::from(u16::from_be_bytes([w1, w2]));
                let h = u32::from(u16::from_be_bytes([h1, h2]));
                if w == 0 || h == 0 {
                    return None;
                }
                size = Some((w, h));
            }
            _ => {}
        }
        rest = tail.get(len..)?;
    }
    None
}

fn exr_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let mut rest = data.strip_prefix(b"\x76\x2f\x31\x01")?.get(4..)?;
    while rest.first() != Some(&0) {
        let name_end = rest.iter().position(|b| *b == 0)?;
        let name = rest.get(..name_end)?;
        rest = rest.get(name_end + 1..)?;
        let kind_end = rest.iter().position(|b| *b == 0)?;
        let kind = rest.get(..kind_end)?;
        rest = rest.get(kind_end + 1..)?;
        let (len_bytes, body) = rest.split_first_chunk::<4>()?;
        let len = u32::from_le_bytes(*len_bytes) as usize;
        let (val, next) = body.split_at_checked(len)?;
        if name == b"displayWindow" && kind == b"box2i" && val.len() == 16 {
            let x0 = i64::from(i32::from_le_bytes(*val.get(0..4)?.first_chunk()?));
            let y0 = i64::from(i32::from_le_bytes(*val.get(4..8)?.first_chunk()?));
            let x1 = i64::from(i32::from_le_bytes(*val.get(8..12)?.first_chunk()?));
            let y1 = i64::from(i32::from_le_bytes(*val.get(12..16)?.first_chunk()?));
            return Some((
                u32::try_from(x1 - x0 + 1).ok()?,
                u32::try_from(y1 - y0 + 1).ok()?,
            ));
        }
        rest = next;
    }
    None
}
