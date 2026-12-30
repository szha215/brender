use std::{collections::HashSet, fmt::Write, path::PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use brender_client::{BrenderApi, ClientError, Overwrite};
use brender_protocol::{
    MAX_COMMAND_PICTURES,
    client::{CommandAnswer, PictureAnswer},
    types::{PictureName, SessionId},
    wire::Download,
};
use rmcp::model::ContentBlock;
use tempfile::TempDir;
use tokio::{
    task::spawn_blocking,
    time::{Instant, timeout_at},
};

use crate::format;

const DOWNLOAD_BUDGET_BYTES: i64 = 64 * 1024 * 1024;

fn verified_inline_bytes(picture: &PictureAnswer) -> Option<&[u8]> {
    let bytes = picture.data.as_ref()?.expose().as_ref();
    picture.download.verify(bytes).ok()?;
    Some(bytes)
}

fn image_content(bytes: &[u8]) -> Result<ContentBlock, String> {
    let mime = if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else {
        return Err("unsupported image type".into());
    };
    Ok(ContentBlock::image(STANDARD.encode(bytes), mime))
}

struct PreviewFile {
    path: PathBuf,
    directory: Option<TempDir>,
}

impl PreviewFile {
    fn create() -> std::io::Result<Self> {
        let directory = tempfile::tempdir()?;
        Ok(Self {
            path: directory.path().join("preview"),
            directory: Some(directory),
        })
    }
}

impl Drop for PreviewFile {
    fn drop(&mut self) {
        if let Some(dir) = self.directory.take() {
            spawn_blocking(move || drop(dir));
        }
    }
}

async fn fetch(api: &BrenderApi, file: &Download) -> Result<Vec<u8>, ClientError> {
    let preview = spawn_blocking(PreviewFile::create)
        .await
        .map_err(std::io::Error::other)??;
    api.download(file, &preview.path, Overwrite::Refuse).await?;
    Ok(tokio::fs::read(&preview.path).await?)
}

async fn preview_image(
    api: &BrenderApi,
    picture: &PictureAnswer,
    until: Instant,
    remaining: &mut i64,
) -> Result<ContentBlock, String> {
    PictureName::try_from(picture.name.as_str()).map_err(|_| "invalid picture name")?;
    if let Some(bytes) = verified_inline_bytes(picture) {
        return image_content(bytes);
    }
    let size = i64::from(picture.download.size);
    if size > *remaining {
        return Err("preview download limit exceeded".into());
    }
    *remaining -= size;
    let bytes = timeout_at(until, fetch(api, &picture.download))
        .await
        .map_err(|_| "preview deadline exceeded")?
        .map_err(format::error)?;
    image_content(&bytes)
}

pub async fn collect(
    api: &BrenderApi,
    command: &CommandAnswer,
    id: &SessionId,
    until: Instant,
    message: &mut String,
) -> Vec<ContentBlock> {
    let mut seen = HashSet::new();
    let mut frames = command
        .preview
        .iter()
        .flat_map(|p| &p.frames)
        .filter(|f| seen.insert(**f));
    let mut shown = Vec::new();
    let mut images = Vec::new();
    let mut missing = Vec::new();
    let mut remaining = DOWNLOAD_BUDGET_BYTES;
    for (index, picture) in command
        .pictures
        .iter()
        .take(MAX_COMMAND_PICTURES)
        .enumerate()
    {
        let frame = frames.next();
        match preview_image(api, picture, until, &mut remaining).await {
            Ok(content) => {
                images.push(content);
                if let Some(number) = frame {
                    shown.push(number.to_string());
                }
            }
            Err(error) => missing.push(format!("#{} {error}", index + 1)),
        }
    }
    match shown.as_slice() {
        [] => {}
        [one] => {
            let _ = write!(message, "\nbelow, the picture of frame {one}");
        }
        many => {
            let _ = write!(
                message,
                "\nbelow, the pictures of frames {}, in this order",
                many.join(", ")
            );
        }
    }
    if command.pictures.len() > MAX_COMMAND_PICTURES {
        missing.push("too many pictures".into());
    }
    if !missing.is_empty() {
        let again = format::lookup(id, &command.command_id);
        let _ = write!(
            message,
            "\npictures not fetched: {}. Check {again}",
            missing.join(", ")
        );
    }
    images
}
