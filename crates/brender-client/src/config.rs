use std::{
    collections::BTreeMap,
    env, fmt, fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use brender_protocol::types::{KeyId, SecretString, Sha256};
use reqwest::Url;
use serde::Deserialize;

use crate::{ClientError, Result};

#[derive(Clone)]
pub struct ClientConfig {
    pub(crate) api_url: Url,
    pub(crate) api_key: SecretString,
    pub default_pool: Option<String>,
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
        fmt::Debug::fmt(self, f)
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    api_url: Option<String>,
    api_key: Option<String>,
    default_pool: Option<String>,
    targets: BTreeMap<String, Vec<String>>,
}

impl ClientConfig {
    pub fn new(url: &str, key: &str) -> Result<Self> {
        let api_url = Url::parse(url).map_err(|_| ClientError::InvalidConfig)?;
        require_safe(&api_url, true)?;
        if api_url.path() != "/" || api_url.query().is_some() || api_url.fragment().is_some() {
            return Err(ClientError::InvalidConfig);
        }
        let key = key.trim();
        let (id, secret) = key
            .strip_prefix("brender_")
            .and_then(|s| s.split_once('_'))
            .ok_or(ClientError::InvalidConfig)?;
        KeyId::try_from(id).map_err(|_| ClientError::InvalidConfig)?;
        Sha256::try_from(secret).map_err(|_| ClientError::InvalidConfig)?;
        Ok(Self {
            api_url,
            api_key: SecretString::new(key.to_owned()),
            default_pool: None,
            targets: BTreeMap::new(),
        })
    }

    pub fn load() -> Result<Self> {
        Self::from_environment(|name| env::var(name).ok())
    }

    pub fn from_environment(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let settings = read_settings(&get)?;
        let url = non_empty(&get, "BRENDER_API_URL")
            .or_else(|| non_empty(&get, "BRENDER_URL"))
            .or(settings.api_url)
            .ok_or(ClientError::InvalidConfig)?;
        let key = match non_empty(&get, "BRENDER_API_KEY") {
            Some(key) => key,
            None => match non_empty(&get, "BRENDER_API_KEY_FILE") {
                Some(path) => read_key(&path).map_err(|_| ClientError::InvalidConfig)?,
                None => settings.api_key.ok_or(ClientError::InvalidConfig)?,
            },
        };
        if settings.targets.iter().any(|(name, entries)| {
            name.is_empty()
                || name == "auto"
                || entries.is_empty()
                || entries.iter().any(String::is_empty)
        }) {
            return Err(ClientError::InvalidConfig);
        }
        Ok(Self {
            targets: settings.targets,
            default_pool: settings.default_pool,
            ..Self::new(&url, &key)?
        })
    }
}

fn non_empty(get: &impl Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    get(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn read_settings(get: &impl Fn(&str) -> Option<String>) -> Result<Settings> {
    let explicit = non_empty(get, "BRENDER_CONFIG");
    let path = explicit.as_ref().map(PathBuf::from).or_else(|| {
        non_empty(get, "XDG_CONFIG_HOME")
            .filter(|dir| Path::new(dir).is_absolute())
            .map(PathBuf::from)
            .or_else(|| {
                non_empty(get, "HOME")
                    .filter(|home| Path::new(home).is_absolute())
                    .map(|home| PathBuf::from(home).join(".config"))
            })
            .map(|dir| dir.join("brender/brender.toml"))
    });
    let mut file = match path.map(fs::File::open).transpose() {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(Settings::default()),
        Err(e) if explicit.is_none() && e.kind() == io::ErrorKind::NotFound => {
            return Ok(Settings::default());
        }
        Err(_) => return Err(ClientError::InvalidConfig),
    };
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|_| ClientError::InvalidConfig)?;
    let settings: Settings = toml::from_str(&text).map_err(|_| ClientError::InvalidConfig)?;
    if settings.api_key.is_some() {
        private_file(&file).map_err(|_| ClientError::InvalidConfig)?;
    }
    Ok(settings)
}

fn private_file(file: &fs::File) -> io::Result<fs::Metadata> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(metadata)
}

fn read_key(path: &str) -> io::Result<String> {
    const MAX_KEY_BYTES: u64 = 256;
    let file = fs::File::open(path)?;
    if private_file(&file)?.len() > MAX_KEY_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut key = String::new();
    file.take(MAX_KEY_BYTES + 1).read_to_string(&mut key)?;
    Ok(key)
}

pub(crate) fn require_safe(url: &Url, local: bool) -> Result<()> {
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    if !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || !(url.scheme() == "https" || (local && url.scheme() == "http" && loopback))
    {
        return Err(ClientError::InsecureUrl);
    }
    Ok(())
}
