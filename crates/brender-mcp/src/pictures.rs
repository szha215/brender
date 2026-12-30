use std::{
    collections::HashSet,
    fmt::Write as _,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use brender_client::{BrenderApi, ClientError, Overwrite};
use brender_protocol::{
    MAX_COMMAND_PICTURES,
    client::{CommandAnswer, PictureAnswer},
    types::{FrameNumber, PictureName, SessionId},
    wire::Download,
};
use rmcp::model::ContentBlock;
use tempfile::{NamedTempFile, TempDir};
use tokio::{
    task::spawn_blocking,
    time::{Instant, timeout_at},
};

use crate::format;

const DOWNLOAD_BUDGET_BYTES: i64 = 64 * 1024 * 1024;

pub(crate) struct Target {
    kind: TargetKind,
    expected_frames: Vec<FrameNumber>,
}

enum TargetKind {
    File { path: PathBuf, overwrite: Overwrite },
    Directory { dir: PathBuf, overwrite: Overwrite },
}

impl Target {
    pub(crate) fn file(
        path: PathBuf,
        overwrite: Overwrite,
        expected_frames: Vec<FrameNumber>,
    ) -> Self {
        Self {
            kind: TargetKind::File { path, overwrite },
            expected_frames,
        }
    }

    pub(crate) fn directory(
        dir: PathBuf,
        overwrite: Overwrite,
        expected_frames: Vec<FrameNumber>,
    ) -> Self {
        Self {
            kind: TargetKind::Directory { dir, overwrite },
            expected_frames,
        }
    }
}

pub(crate) fn is_allowed_file_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp"
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImageKind {
    Jpeg,
    Png,
    Webp,
}

impl ImageKind {
    fn detect(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\xff\xd8\xff") {
            Some(Self::Jpeg)
        } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.len() >= 12
            && bytes.get(..4) == Some(b"RIFF")
            && bytes.get(8..12) == Some(b"WEBP")
        {
            Some(Self::Webp)
        } else {
            None
        }
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::Webp => "image/webp",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }
}

struct Shown {
    frame: FrameNumber,
    kind: ImageKind,
    bytes: usize,
    saved: Option<PathBuf>,
}

fn verified_inline_bytes(picture: &PictureAnswer) -> Option<&[u8]> {
    let bytes = picture.data.as_ref()?.expose().as_ref();
    picture.download.verify(bytes).ok()?;
    Some(bytes)
}

fn check_extension(path: &Path, kind: ImageKind) -> Result<(), String> {
    let Some(ext) = path.extension() else {
        return Ok(());
    };
    let text = ext
        .to_str()
        .ok_or("destination extension is not supported")?;
    let expected = match text.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => Some(ImageKind::Jpeg),
        "png" => Some(ImageKind::Png),
        "webp" => Some(ImageKind::Webp),
        _ => None,
    };
    if expected != Some(kind) {
        return Err(format!(
            "destination extension .{text} does not match rendered {} image",
            kind.label()
        ));
    }
    Ok(())
}

struct PreviewFile {
    path: PathBuf,
    directory: Option<TempDir>,
}

impl PreviewFile {
    fn create() -> io::Result<Self> {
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
        .map_err(io::Error::other)??;
    api.download(file, &preview.path, Overwrite::Refuse).await?;
    Ok(tokio::fs::read(&preview.path).await?)
}

async fn preview_bytes(
    api: &BrenderApi,
    picture: &PictureAnswer,
    until: Instant,
    remaining: &mut i64,
) -> Result<(ImageKind, Vec<u8>), String> {
    PictureName::try_from(picture.name.as_str()).map_err(|_| "invalid picture name")?;
    let bytes = if let Some(bytes) = verified_inline_bytes(picture) {
        bytes.to_vec()
    } else {
        let size = i64::from(picture.download.size);
        if size > *remaining {
            return Err("preview download limit exceeded".into());
        }
        *remaining -= size;
        timeout_at(until, fetch(api, &picture.download))
            .await
            .map_err(|_| "preview deadline exceeded")?
            .map_err(format::error)?
    };
    let kind = ImageKind::detect(&bytes).ok_or("unsupported image type")?;
    Ok((kind, bytes))
}

fn ensure_directory(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            Err("Destination must be a directory".into())
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir).map_err(|err| format::error(ClientError::from(err)))
        }
        Err(_) => Err("Cannot inspect destination".into()),
    }
}

fn persist_file(
    path: &Path,
    dir: Option<&Path>,
    bytes: &[u8],
    overwrite: Overwrite,
) -> Result<PathBuf, String> {
    if let Some(dir) = dir {
        ensure_directory(dir)?;
    }
    let parent = path
        .parent()
        .ok_or_else(|| "Destination parent directory does not exist".to_owned())?;
    let mut temp =
        NamedTempFile::new_in(parent).map_err(|e| format::error(ClientError::from(e)))?;
    temp.write_all(bytes)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|e| format::error(ClientError::from(e)))?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => return Err("Destination must be a regular file".into()),
        Ok(_) if overwrite == Overwrite::Refuse => {
            return Err("Destination exists. Choose another or pass overwrite=true".into());
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err("Cannot inspect destination".into());
        }
        _ => {}
    }
    if overwrite == Overwrite::Replace {
        temp.persist(path)
            .map_err(|e| format::error(ClientError::from(e.error)))?;
    } else {
        temp.persist_noclobber(path).map_err(|e| {
            if e.error.kind() == io::ErrorKind::AlreadyExists {
                "Destination exists. Choose another or pass overwrite=true".into()
            } else {
                format::error(ClientError::from(e.error))
            }
        })?;
    }
    Ok(path.to_path_buf())
}

async fn save_picture(
    target: &Target,
    frame: Option<FrameNumber>,
    index: usize,
    kind: ImageKind,
    bytes: Vec<u8>,
) -> Result<PathBuf, String> {
    let (path, dir, overwrite) = match &target.kind {
        TargetKind::File { path, overwrite } => {
            check_extension(path, kind)?;
            (path.clone(), None, *overwrite)
        }
        TargetKind::Directory { dir, overwrite } => {
            let number = frame.map_or_else(|| i64::try_from(index + 1).unwrap_or(1), i64::from);
            let name = format!("frame_{number:04}.{}", kind.extension());
            (dir.join(name), Some(dir.clone()), *overwrite)
        }
    };
    spawn_blocking(move || persist_file(&path, dir.as_deref(), &bytes, overwrite))
        .await
        .map_err(|_| "Could not save picture".to_owned())?
}

fn append_summary(
    message: &mut String,
    shown: &[Shown],
    target: Option<&Target>,
    saved_count: usize,
) {
    match shown {
        [] => {}
        [one] => {
            if let Some(path) = &one.saved {
                let _ = write!(
                    message,
                    "\nbelow, the picture of frame {} ({}, {} bytes, saved to {})",
                    one.frame,
                    one.kind.label(),
                    one.bytes,
                    path.display()
                );
            } else {
                let _ = write!(
                    message,
                    "\nbelow, the picture of frame {} ({}, {} bytes)",
                    one.frame,
                    one.kind.label(),
                    one.bytes
                );
            }
        }
        many => {
            let list: Vec<_> = many.iter().map(|s| s.frame.to_string()).collect();
            let _ = write!(
                message,
                "\nbelow, the pictures of frames {}, in this order",
                list.join(", ")
            );
            if let Some(Target {
                kind: TargetKind::Directory { dir, .. },
                ..
            }) = target
                && saved_count > 0
            {
                let noun = if saved_count == 1 {
                    "picture"
                } else {
                    "pictures"
                };
                let _ = write!(message, "\nsaved {saved_count} {noun} to {}", dir.display());
            }
        }
    }
}

fn append_errors(
    message: &mut String,
    id: &SessionId,
    command: &CommandAnswer,
    missing: &mut Vec<String>,
    save_errors: &[String],
) {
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
    if !save_errors.is_empty() {
        let _ = write!(message, "\npictures not saved: {}", save_errors.join(", "));
    }
}

struct Collector<'a> {
    api: &'a BrenderApi,
    until: Instant,
    target: Option<&'a Target>,
    save_allowed: bool,
    shown: Vec<Shown>,
    images: Vec<ContentBlock>,
    missing: Vec<String>,
    save_errors: Vec<String>,
    saved_count: usize,
    remaining: i64,
}

impl<'a> Collector<'a> {
    fn new(
        api: &'a BrenderApi,
        until: Instant,
        target: Option<&'a Target>,
        save_allowed: bool,
    ) -> Self {
        Self {
            api,
            until,
            target,
            save_allowed,
            shown: Vec::new(),
            images: Vec::new(),
            missing: Vec::new(),
            save_errors: Vec::new(),
            saved_count: 0,
            remaining: DOWNLOAD_BUDGET_BYTES,
        }
    }

    async fn push(&mut self, picture: &PictureAnswer, frame: Option<FrameNumber>, index: usize) {
        let (kind, bytes) =
            match preview_bytes(self.api, picture, self.until, &mut self.remaining).await {
                Ok(pair) => pair,
                Err(error) => {
                    self.missing.push(format!("#{} {error}", index + 1));
                    return;
                }
            };
        let len = bytes.len();
        self.images
            .push(ContentBlock::image(STANDARD.encode(&bytes), kind.mime()));
        let saved = match self.target.filter(|_| self.save_allowed) {
            Some(dest) => match save_picture(dest, frame, index, kind, bytes).await {
                Ok(path) => {
                    self.saved_count += 1;
                    Some(path)
                }
                Err(err) => {
                    self.save_errors.push(format!("#{} {err}", index + 1));
                    None
                }
            },
            None => None,
        };
        if let Some(number) = frame {
            self.shown.push(Shown {
                frame: number,
                kind,
                bytes: len,
                saved,
            });
        }
    }
}

pub(crate) async fn collect(
    api: &BrenderApi,
    command: &CommandAnswer,
    id: &SessionId,
    until: Instant,
    target: Option<&Target>,
    message: &mut String,
) -> (Vec<ContentBlock>, bool) {
    let mut seen = HashSet::new();
    let response_frames: Vec<FrameNumber> = command
        .preview
        .iter()
        .flat_map(|p| &p.frames)
        .copied()
        .filter(|f| seen.insert(*f))
        .collect();
    let actual = command.pictures.len();
    let save_allowed = target.is_some_and(|dest| {
        actual == dest.expected_frames.len() && response_frames == dest.expected_frames
    });
    let mut state = Collector::new(api, until, target, save_allowed);
    if let Some(dest) = target
        && !save_allowed
    {
        if actual == dest.expected_frames.len() {
            state
                .save_errors
                .push("returned frames do not match requested frames".into());
        } else {
            state.save_errors.push(format!(
                "expected {} picture(s), got {actual}",
                dest.expected_frames.len()
            ));
        }
    }
    let mut frames = response_frames.into_iter();
    for (index, picture) in command
        .pictures
        .iter()
        .take(MAX_COMMAND_PICTURES)
        .enumerate()
    {
        state.push(picture, frames.next(), index).await;
    }
    append_summary(message, &state.shown, target, state.saved_count);
    append_errors(message, id, command, &mut state.missing, &state.save_errors);
    let download_failed = target.is_some_and(|dest| {
        !save_allowed
            || state.saved_count != dest.expected_frames.len()
            || !state.missing.is_empty()
            || !state.save_errors.is_empty()
    });
    (state.images, download_failed)
}
