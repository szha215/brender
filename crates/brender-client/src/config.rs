use std::{
    collections::BTreeMap,
    env, fmt, fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use brender_protocol::types::{KeyId, SecretString, Sha256};
use reqwest::Url;
use serde::Deserialize;

use crate::{ClientError, ConfigProblem, Result};

#[derive(Clone)]
pub struct ClientConfig {
    pub(crate) api_url: Url,
    pub(crate) api_key: SecretString,
    pub default_target: Option<String>,
    pub targets: BTreeMap<String, Vec<String>>,
}

impl fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientConfig")
            .field("api_key", &self.api_key)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for ClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("client configuration [redacted]")
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    api_url: Option<String>,
    api_key: Option<String>,
    api_key_file: Option<PathBuf>,
    #[serde(alias = "default_pool")]
    default_target: Option<String>,
    #[serde(deserialize_with = "deserialize_targets")]
    targets: BTreeMap<String, Vec<String>>,
}

fn deserialize_targets<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, Vec<String>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entries {
        One(String),
        Many(Vec<String>),
    }
    let targets = BTreeMap::<String, Entries>::deserialize(deserializer)?;
    Ok(targets
        .into_iter()
        .map(|(name, entries)| {
            let entries = match entries {
                Entries::One(entry) => vec![entry],
                Entries::Many(entries) => entries,
            };
            (name, entries)
        })
        .collect())
}

impl ClientConfig {
    pub fn validate_url(url: &str) -> Result<Url> {
        let api_url = Url::parse(url).map_err(|_| ConfigProblem::InvalidUrl)?;
        require_safe(&api_url, &api_url)?;
        if api_url.path() != "/" || api_url.query().is_some() || api_url.fragment().is_some() {
            return Err(ConfigProblem::InvalidUrl.into());
        }
        Ok(api_url)
    }

    pub fn new(url: &str, key: &str) -> Result<Self> {
        Ok(Self {
            api_url: Self::validate_url(url)?,
            api_key: validated_key(key)?,
            default_target: None,
            targets: BTreeMap::new(),
        })
    }

    pub fn default_path() -> Result<PathBuf> {
        config_path(&|name| env::var(name).ok()).ok_or(ConfigProblem::MissingPath.into())
    }

    pub fn load() -> Result<Self> {
        Self::from_environment(|name| env::var(name).ok())
    }

    pub fn from_environment(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let settings = read_settings(&get)?;
        let url = non_empty(&get, "BRENDER_API_URL")
            .or_else(|| non_empty(&get, "BRENDER_URL"))
            .or(settings.api_url)
            .ok_or(ConfigProblem::MissingUrl)?;
        let api_key = if let Some(key) = get("BRENDER_API_KEY").filter(|s| !s.trim().is_empty()) {
            validated_key(&key)?
        } else if let Some(path) = non_empty(&get, "BRENDER_API_KEY_FILE")
            .map(PathBuf::from)
            .or(settings.api_key_file)
        {
            read_private_key(&path)?
        } else {
            validated_key(&settings.api_key.ok_or(ConfigProblem::MissingKey)?)?
        };
        if settings
            .default_target
            .as_ref()
            .is_some_and(|v| v.trim().is_empty())
            || settings.targets.iter().any(|(name, entries)| {
                name.trim().is_empty()
                    || name == "auto"
                    || entries.is_empty()
                    || entries
                        .iter()
                        .any(|v| v.trim().is_empty() || settings.targets.contains_key(v))
            })
        {
            return Err(ConfigProblem::InvalidTarget.into());
        }
        Ok(Self {
            targets: settings.targets,
            default_target: settings.default_target,
            api_url: Self::validate_url(&url)?,
            api_key,
        })
    }
}

fn validated_key(key: &str) -> Result<SecretString> {
    let mut parts = key.split('_');
    let (Some(prefix), Some(id), Some(secret), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ConfigProblem::InvalidApiKey.into());
    };
    let mut bytes = prefix.bytes();
    if prefix.len() > 16
        || !matches!(bytes.next(), Some(b'a'..=b'z'))
        || !bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        return Err(ConfigProblem::InvalidApiKey.into());
    }
    KeyId::try_from(id).map_err(|_| ConfigProblem::InvalidApiKey)?;
    Sha256::try_from(secret).map_err(|_| ConfigProblem::InvalidApiKey)?;
    Ok(SecretString::new(key.to_owned()))
}

fn non_empty(get: &impl Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    get(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn config_path(get: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    non_empty(get, "BRENDER_CONFIG")
        .map(PathBuf::from)
        .or_else(|| {
            non_empty(get, "XDG_CONFIG_HOME")
                .filter(|dir| Path::new(dir).is_absolute())
                .map(PathBuf::from)
                .or_else(|| {
                    non_empty(get, "HOME")
                        .filter(|home| Path::new(home).is_absolute())
                        .map(|home| PathBuf::from(home).join(".config"))
                })
                .map(|dir| dir.join("brender/brender.toml"))
        })
}

fn read_settings(get: &impl Fn(&str) -> Option<String>) -> Result<Settings> {
    let Some(path) = config_path(get) else {
        return Ok(Settings::default());
    };
    let mut file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(e)
            if non_empty(get, "BRENDER_CONFIG").is_none()
                && e.kind() == io::ErrorKind::NotFound =>
        {
            return Ok(Settings::default());
        }
        Err(_) => return Err(ConfigProblem::ReadConfig.into()),
    };
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|_| ConfigProblem::ReadConfig)?;
    let mut settings: Settings = toml::from_str(&text).map_err(|_| ConfigProblem::InvalidToml)?;
    if settings.api_key.is_some() {
        if settings.api_key_file.is_some() {
            return Err(ConfigProblem::ConflictingKeySources.into());
        }
        if non_empty(get, "BRENDER_API_KEY").is_none()
            && non_empty(get, "BRENDER_API_KEY_FILE").is_none()
        {
            private_file(&file)?;
        }
    }
    if let (Some(dir), Some(key)) = (path.parent(), &mut settings.api_key_file) {
        *key = dir.join(&*key);
    }
    Ok(settings)
}

fn private_file(file: &fs::File) -> Result<fs::Metadata> {
    let metadata = file.metadata().map_err(|_| ConfigProblem::ReadKey)?;
    if !metadata.is_file() {
        return Err(ConfigProblem::NotRegular.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        const MODE_MASK: u32 = 0o7777;
        const PRIVATE: u32 = 0o600;
        if metadata.permissions().mode() & MODE_MASK != PRIVATE {
            return Err(ConfigProblem::KeyPermissions.into());
        }
    }
    Ok(metadata)
}

pub fn read_private_key(path: &Path) -> Result<SecretString> {
    const MAX_KEY_BYTES: u64 = 256;
    if !fs::symlink_metadata(path)
        .map_err(|_| ConfigProblem::ReadKey)?
        .is_file()
    {
        return Err(ConfigProblem::NotRegular.into());
    }
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        fs::File::from(open(path, flags, Mode::empty()).map_err(|_| ConfigProblem::ReadKey)?)
    };
    #[cfg(not(unix))]
    let file = fs::File::open(path).map_err(|_| ConfigProblem::ReadKey)?;
    if private_file(&file)?.len() > MAX_KEY_BYTES {
        return Err(ConfigProblem::InvalidApiKey.into());
    }
    let mut key = String::new();
    file.take(MAX_KEY_BYTES + 1)
        .read_to_string(&mut key)
        .map_err(|_| ConfigProblem::ReadKey)?;
    if key.len() as u64 > MAX_KEY_BYTES {
        return Err(ConfigProblem::InvalidApiKey.into());
    }
    let key = key
        .strip_suffix("\r\n")
        .or_else(|| key.strip_suffix('\n'))
        .unwrap_or(&key);
    validated_key(key)
}

pub(crate) fn require_safe(url: &Url, origin: &Url) -> Result<()> {
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    if !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || !(url.scheme() == "https"
            || (origin.scheme() == "http" && url.scheme() == "http" && loopback))
    {
        return Err(ClientError::InsecureUrl);
    }
    Ok(())
}
