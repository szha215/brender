use std::collections::BTreeMap;
use std::fmt::{self, Debug, Display, Formatter};
use std::str::FromStr;
use std::sync::LazyLock;

use base64::{Engine, display::Base64Display, engine::general_purpose::STANDARD};
use regex_lite::Regex;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

use crate::INLINE_PICTURE_BYTES_MAX;

pub type UtcTime = jiff::Timestamp;

macro_rules! string_traits {
    ($name:ident, $inner:ty) => {
        impl Display for $name {
            fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
                Display::fmt(&self.0, f)
            }
        }

        impl FromStr for $name {
            type Err = &'static str;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                let inner = value
                    .parse::<$inner>()
                    .map_err(|_| concat!("invalid ", stringify!($name)))?;
                Self::try_from(inner)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = &'static str;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                value.parse()
            }
        }
    };
}

macro_rules! number {
    ($name:ident, $min:expr, $max:expr $(, $default:ident)?) => {
        #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize $(, $default)?)]
        #[serde(try_from = "i64")]
        #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
        #[cfg_attr(feature = "schemars", schemars(extend("minimum" = $min, "maximum" = $max)))]
        pub struct $name(i64);

        string_traits!($name, i64);

        impl TryFrom<i64> for $name {
            type Error = &'static str;

            fn try_from(value: i64) -> Result<Self, Self::Error> {
                Self::new_const(value)
            }
        }

        impl $name {
            pub const fn new_const(value: i64) -> Result<Self, &'static str> {
                if value < $min {
                    return Err(concat!(stringify!($name), " below minimum"));
                }
                if value > $max {
                    return Err(concat!(stringify!($name), " above maximum"));
                }
                Ok(Self(value))
            }
        }

        impl From<$name> for i64 {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}

pub const MAX_WAIT_SECONDS: i64 = 25;

number!(Count, 0, i64::MAX, Default);
number!(Positive, 1, i64::MAX);
number!(NanoUsd, 0, i64::MAX, Default);
number!(Milliseconds, 0, 604_800_000, Default);
number!(FrameNumber, 0, 1_048_574);
number!(SlotNumber, 1, 4);
number!(WaitSeconds, 0, MAX_WAIT_SECONDS);
number!(Dimension, 16, 16_384);
number!(Samples, 1, 65_536);

pub(crate) fn default_worker_wait_seconds() -> WaitSeconds {
    WaitSeconds(MAX_WAIT_SECONDS)
}

macro_rules! text {
    ($(#[$schema:meta])* $name:ident, $valid:expr $(, $alias:literal => $full:literal)*) => {
        #[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
        #[serde(try_from = "String")]
        #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
        $(#[$schema])*
        pub struct $name(String);

        string_traits!($name, String);

        impl TryFrom<String> for $name {
            type Error = &'static str;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                $(if value == $alias {
                    return Ok(Self($full.into()));
                })*
                if !$valid(&value) {
                    return Err(concat!("invalid ", stringify!($name)));
                }
                Ok(Self(value))
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

macro_rules! pattern {
    ($name:ident, $pattern:literal $(, $alias:literal => $full:literal)*) => {
        text!(#[cfg_attr(feature = "schemars", schemars(extend("pattern" = $pattern)))] $name, |s: &str| {
            static PATTERN: LazyLock<Result<Regex, regex_lite::Error>> =
                LazyLock::new(|| Regex::new($pattern));
            PATTERN.as_ref().is_ok_and(|regex| regex.is_match(s))
        } $(, $alias => $full)*);
    };
}

pattern!(Sha256, r"^[0-9a-f]{64}$");
pattern!(Md5, r"^[0-9a-f]{32}$");
pattern!(ImageDigest, r"^sha256:[0-9a-f]{64}$");
pattern!(PictureName, r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$");
pattern!(OperationId, r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$");
pattern!(JobId, r"^job-[a-z2-7]{20}$");
pattern!(SessionId, r"^ses-[a-z2-7]{20}$");
pattern!(WorkerId, r"^wrk-[a-z2-7]{20}$");
pattern!(HostId, r"^[a-z0-9][a-z0-9-]{0,63}$");
pattern!(KeyId, r"^[a-z2-7]{12}$");
pattern!(PoolId, r"^[a-z][a-z0-9-]{0,20}$");
pattern!(ProjectId, r"^[a-z][a-z0-9-]{1,30}$");
pattern!(Region, r"^[a-z0-9][a-z0-9-]{0,63}$");
pattern!(Gpu, r"^[a-z][a-z0-9-]{0,63}$", "l4" => "nvidia-l4", "pro6000" => "nvidia-rtx-pro-6000");
pattern!(RunnerCode, r"^[a-z_]{1,40}$");

text!(
    #[cfg_attr(feature = "schemars", schemars(extend("minLength" = 1, "maxLength" = 64)))]
    Label,
    |s: &str| (1..=64).contains(&s.chars().count()) && !s.contains(char::is_control)
);
pub type CameraName = Camera;
text!(
    #[cfg_attr(feature = "schemars", schemars(extend("minLength" = 1, "maxLength" = 63)))]
    Camera,
    |s: &str| (1..=63).contains(&s.chars().count())
);
text!(Url, |s: &str| {
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"));
    rest.is_some_and(|r| !r.is_empty() && !r.contains(char::is_whitespace))
        && s.chars().count() <= 2048
});
text!(BlenderVersion, |s: &str| {
    s.len() <= 16
        && s.split('.').count() == 3
        && s.split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
});
text!(BlobKey, |s: &str| {
    static KEY: LazyLock<Result<Regex, regex_lite::Error>> =
        LazyLock::new(|| Regex::new(r"^[a-z0-9][A-Za-z0-9_-]*(/[A-Za-z0-9_-][A-Za-z0-9._-]*)+$"));
    s.len() <= 512 && KEY.as_ref().is_ok_and(|regex| regex.is_match(s))
});

#[derive(Clone, Eq, PartialEq)]
pub struct Secret<T>(T);

impl<T> Secret<T> {
    pub fn new(value: T) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &T {
        &self.0
    }
}

impl<T> Serialize for Secret<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

pub(crate) fn wire_secret<T: Serialize, S: Serializer>(
    secret: &Secret<T>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    secret.expose().serialize(serializer)
}

pub(crate) fn wire_optional_secret<'a, T: Serialize + 'a, S: Serializer>(
    data: impl Into<Option<&'a Secret<T>>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    data.into().map(Secret::expose).serialize(serializer)
}

impl<T> Debug for Secret<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl<T> Display for Secret<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

trait SecretScalar {}

impl SecretScalar for String {}
impl SecretScalar for Sha256 {}
impl SecretScalar for Url {}
impl SecretScalar for PictureBytes {}

impl<'de, T: SecretScalar + Deserialize<'de>> Deserialize<'de> for Secret<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer)
            .map(Self)
            .map_err(|_| D::Error::custom("invalid secret field"))
    }
}

pub type SecretString = Secret<String>;
pub type ApiToken = SecretString;
pub type WorkerSecret = Secret<Sha256>;
pub type SecretUrl = Secret<Url>;
pub type SecretHeaders = Secret<BTreeMap<String, String>>;
pub type SecretBase64 = Secret<PictureBytes>;

#[derive(Deserialize)]
struct HeaderName(String);

struct HeaderVisitor;

impl<'de> Visitor<'de> for HeaderVisitor {
    type Value = SecretHeaders;

    fn expecting(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("a map of signed headers")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut headers = BTreeMap::new();
        while let Some((HeaderName(name), value)) = map.next_entry::<HeaderName, String>()? {
            headers.insert(name, value);
        }
        Ok(Secret::new(headers))
    }
}

impl<'de> Deserialize<'de> for SecretHeaders {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer
            .deserialize_map(HeaderVisitor)
            .map_err(|_| D::Error::custom("invalid secret field"))
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct PictureBytes(Vec<u8>);

impl TryFrom<Vec<u8>> for PictureBytes {
    type Error = &'static str;

    fn try_from(bytes: Vec<u8>) -> Result<Self, Self::Error> {
        if bytes.len() > INLINE_PICTURE_BYTES_MAX {
            return Err("inline picture too large");
        }
        Ok(Self(bytes))
    }
}

impl PictureBytes {
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

impl AsRef<[u8]> for PictureBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Serialize for PictureBytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&Base64Display::new(&self.0, &STANDARD))
    }
}

impl<'de> Deserialize<'de> for PictureBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        if encoded.len() > INLINE_PICTURE_BYTES_MAX.div_ceil(3) * 4 {
            return Err(D::Error::custom("inline picture too large"));
        }
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|_| D::Error::custom("invalid base64"))?;
        Self::try_from(bytes).map_err(D::Error::custom)
    }
}

impl OperationId {
    pub fn random() -> Result<Self, getrandom::Error> {
        const RANDOM_BYTES: usize = 16;
        let mut bytes = [0; RANDOM_BYTES];
        getrandom::fill(&mut bytes)?;
        Ok(Self(format!("{:032x}", u128::from_be_bytes(bytes))))
    }
}

impl From<[u8; 16]> for Md5 {
    fn from(bytes: [u8; 16]) -> Self {
        Self(format!("{:032x}", u128::from_be_bytes(bytes)))
    }
}
