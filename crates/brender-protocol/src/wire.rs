use serde::{Deserialize, Deserializer, Serialize, de::Error};

use crate::types::{
    Camera, Count, Dimension, FrameNumber, Md5, Milliseconds, NanoUsd, Samples, SecretBase64,
    SecretHeaders, SecretUrl,
};
use crate::{
    INLINE_PICTURE_BYTES_MAX, MAX_CODE_BYTES, MAX_ERROR_CHARS, MAX_OUTPUT_TAIL_CHARS,
    MAX_PREVIEW_FRAMES, checked_struct, redacted_display,
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    #[default]
    Png,
    #[serde(alias = "jpg")]
    Jpeg,
    Webp,
    Exr,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    #[default]
    Run,
    Save,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FailureReason {
    FramesFailed,
    NoProgress,
    LimitTooSmall,
    SceneCorrupt,
    SceneUnreadable,
    FilesMissing,
    ScriptsBlocked,
    GpuInactive,
    SettingsInvalid,
    WrongEngine,
    SceneUnsupported,
}

fn present_image_format<'de, D: Deserializer<'de>>(de: D) -> Result<Option<ImageFormat>, D::Error> {
    ImageFormat::deserialize(de).map(Some)
}

macro_rules! shared_models {
    ($render:ident, $(#[$format_attr:meta])* $format:ty,
        $preview:ident, $phases:ident, $parts:ident, $failure:ident, $report:ident
        $(, $strict:ident)?) => {
        checked_struct! {
            #[derive(Default)]
            $(#[serde($strict)])?
            pub struct $render {
                pub width: Option<Dimension>,
                pub height: Option<Dimension>,
                pub samples: Option<Samples>,
                pub camera: Option<Camera>,
                #[serde(default)]
                $(#[$format_attr])*
                pub format: $format,
            }
        }

        impl $render {
            pub fn validate(&self) -> Result<(), &'static str> {
                if self.width.is_some() != self.height.is_some() {
                    return Err("width and height must be supplied together");
                }
                Ok(())
            }
        }

        checked_struct! {
            $(#[serde($strict)])?
            pub struct $preview {
                pub frames: Vec<FrameNumber>,
                #[serde(default)]
                pub render: $render,
            }
        }

        impl $preview {
            pub fn validate(&self) -> Result<(), &'static str> {
                if !(1..=MAX_PREVIEW_FRAMES).contains(&self.frames.len()) {
                    return Err("preview requires 1 to 20 frames");
                }
                self.render.validate()
            }
        }

        #[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
        #[serde(default)]
        $(#[serde($strict)])?
        pub struct $phases {
            pub starting_ms: Milliseconds,
            pub loading_ms: Milliseconds,
            pub rendering_ms: Milliseconds,
            pub uploading_ms: Milliseconds,
            pub idle_ms: Milliseconds,
        }

        #[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
        $(#[serde($strict)])?
        pub struct $parts {
            pub prepare_ms: Option<Milliseconds>,
            pub sampling_ms: Option<Milliseconds>,
            pub save_ms: Option<Milliseconds>,
            pub upload_ms: Option<Milliseconds>,
        }

        #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
        $(#[serde($strict)])?
        pub struct $failure {
            pub reason: FailureReason,
            #[serde(deserialize_with = "bounded_text::<_, MAX_ERROR_CHARS>")]
            pub message: String,
            pub frame: Option<FrameNumber>,
            #[serde(default, deserialize_with = "bounded_text::<_, MAX_OUTPUT_TAIL_CHARS>")]
            pub output_tail: String,
            pub needed_nano_usd: Option<NanoUsd>,
        }

        #[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
        #[serde(default)]
        $(#[serde($strict)])?
        pub struct $report {
            pub phases: $phases,
            pub unfinished_frame_ms: Milliseconds,
            pub failure: Option<$failure>,
            #[serde(deserialize_with = "bounded_text::<_, MAX_ERROR_CHARS>")]
            pub message: String,
        }
    };
}

shared_models!(
    RenderSettingsIn,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "present_image_format")]
    Option<ImageFormat>,
    PreviewSettingsIn,
    PhasesIn,
    FramePartsIn,
    JobFailureIn,
    WorkerReportIn,
    deny_unknown_fields
);
shared_models!(
    RenderSettings,
    ImageFormat,
    PreviewSettings,
    Phases,
    FrameParts,
    JobFailure,
    WorkerReport
);

pub(crate) fn bounded_text<'de, D: Deserializer<'de>, const MAX: usize>(
    de: D,
) -> Result<String, D::Error> {
    let value = String::deserialize(de)?;
    check_chars(&value, MAX).map_err(D::Error::custom)?;
    Ok(value)
}

pub(crate) fn check_code_bytes(code: &str) -> Result<(), &'static str> {
    if code.len() > MAX_CODE_BYTES {
        return Err("code exceeds byte limit");
    }
    Ok(())
}

pub(crate) fn check_chars(value: &str, limit: usize) -> Result<(), &'static str> {
    if value.chars().count() > limit {
        return Err("text exceeds character limit");
    }
    Ok(())
}

pub(crate) fn check_inline_budget<'a>(
    pictures: impl Iterator<Item = &'a SecretBase64>,
) -> Result<(), &'static str> {
    let mut remaining = INLINE_PICTURE_BYTES_MAX;
    for data in pictures {
        remaining = remaining
            .checked_sub(data.expose().as_ref().len())
            .ok_or("inline pictures exceed byte limit")?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpError {
    InvalidRequest,
    Unauthorized,
    Forbidden,
    TooLarge,
    WouldEndWork,
    ProtocolNotServed,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ErrorAnswer {
    pub code: String,
    pub message: String,
    pub possible_seconds: Option<Count>,
    pub needed_nano_usd: Option<Count>,
    pub work: Option<Count>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SignedUpload {
    #[serde(serialize_with = "crate::types::wire_secret")]
    pub url: SecretUrl,
    #[serde(serialize_with = "crate::types::wire_secret")]
    pub headers: SecretHeaders,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Download {
    #[serde(serialize_with = "crate::types::wire_secret")]
    pub url: SecretUrl,
    pub size: Count,
    pub md5: Md5,
}

redacted_display!(SignedUpload, Download);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum IntegrityError {
    #[error("download size mismatch")]
    SizeMismatch,
    #[error("download MD5 mismatch")]
    Md5Mismatch,
}

impl Download {
    pub fn verify(&self, bytes: &[u8]) -> Result<(), IntegrityError> {
        use md5::Digest;
        if i64::try_from(bytes.len()) != Ok(self.size.into()) {
            return Err(IntegrityError::SizeMismatch);
        }
        let digest: [u8; 16] = md5::Md5::digest(bytes).into();
        if Md5::from(digest) != self.md5 {
            return Err(IntegrityError::Md5Mismatch);
        }
        Ok(())
    }
}
