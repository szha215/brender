pub const CLIENT_HTTP_VERSION: u8 = 1;
pub const HOST_HTTP_VERSION: u8 = 1;
pub const WORKER_PROTOCOL: i64 = 4;
pub const SERVED_WORKER_PROTOCOLS: &[i64] = &[WORKER_PROTOCOL];
pub const RUNNER_JSONL_VERSION: u8 = 1;
pub const EXPECTED_BLENDER_VERSION: &str = "5.3.1";
pub const INLINE_PICTURE_BYTES_MAX: usize = 614_400;
pub const FRAME_PARTS_HEADER: &str = "X-Brender-Frame-Parts";
pub const API_SOCKET: &str = "/run/brender/api.sock";

pub const MAX_CODE_BYTES: usize = 262_144;
pub const MAX_SCENE_BYTES: i64 = 4_294_967_296;
pub const MAX_SCENE_CHUNKS: usize = 32_768;
pub const MAX_SCENE_CHUNK_BYTES: i64 = 1_048_576;
pub const MAX_PREVIEW_FRAMES: usize = 20;
pub const MAX_COMMAND_PICTURES: usize = 20;
pub const MAX_ERROR_CHARS: usize = 1_000;
pub const MAX_OUTPUT_TAIL_CHARS: usize = 4_000;
pub const MAX_COMMAND_OUTPUT_CHARS: usize = 65_536;
pub const MAX_COMMAND_ERROR_CHARS: usize = 16_384;

pub mod client;
mod enums;
pub mod redact;
pub use enums::ParseWireError;
pub mod host;
pub mod runner;
pub mod types;
pub mod wire;
pub mod worker;

macro_rules! checked_struct {
    ($(#[$attr:meta])* pub struct $name:ident {
        $($(#[$field_attr:meta])* pub $field:ident: $ty:ty),* $(,)?
    }) => {
        #[derive(Clone, Debug, PartialEq, serde::Serialize)]
        $(#[$attr])*
        pub struct $name {
            $($(#[$field_attr])* pub $field: $ty),*
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
                #[derive(serde::Deserialize)]
                $(#[$attr])*
                struct Fields {
                    $($(#[$field_attr])* $field: $ty),*
                }
                let Fields { $($field),* } = Fields::deserialize(de)?;
                let value = Self { $($field),* };
                value.validate().map_err(serde::de::Error::custom)?;
                Ok(value)
            }
        }
    };
}

macro_rules! redacted_display {
    ($($name:ty),+ $(,)?) => {
        $(impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("[REDACTED]")
            }
        })+
    };
}

pub(crate) use {checked_struct, redacted_display};
