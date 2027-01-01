use std::{
    collections::{BTreeMap, BTreeSet},
    env, fmt, fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use brender_protocol::types::{KeyId, SecretString, Sha256};
use reqwest::Url;
use serde::Deserialize;

use crate::{ClientError, ConfigProblem, Result};

type TargetMap = BTreeMap<String, Vec<String>>;

#[derive(Clone, Copy)]
enum ProjectScope<'a> {
    Unscoped,
    Scoped(Option<&'a Path>),
}

struct ResolvedPresets {
    default_target: Option<String>,
    targets: TargetMap,
}

#[derive(Clone)]
pub struct ClientConfig {
    pub(crate) api_url: Url,
    pub(crate) api_key: SecretString,
    pub default_target: Option<String>,
    pub targets: TargetMap,
    pub matched_project_rule: Option<usize>,
    pub env_override_note: Option<String>,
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
    projects: Vec<ProjectRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectRule {
    dir: String,
    api_key_file: String,
    api_url: Option<String>,
    #[serde(alias = "default_pool")]
    default_target: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_targets")]
    targets: Option<BTreeMap<String, Vec<String>>>,
}

struct LoadedSettings {
    settings: Settings,
    config_dir: Option<PathBuf>,
}

struct ValidatedProject {
    index: usize,
    dir: PathBuf,
    api_key_file: PathBuf,
    api_url: Option<Url>,
    default_target: Option<String>,
    targets: Option<BTreeMap<String, Vec<String>>>,
}

struct EnvOverrides {
    url: Option<String>,
    key: Option<String>,
    key_file: Option<PathBuf>,
}

impl EnvOverrides {
    fn from_env(get: &impl Fn(&str) -> Option<String>) -> Self {
        Self {
            url: non_empty(get, "BRENDER_API_URL").or_else(|| non_empty(get, "BRENDER_URL")),
            key: get("BRENDER_API_KEY").filter(|s| !s.trim().is_empty()),
            key_file: non_empty(get, "BRENDER_API_KEY_FILE").map(PathBuf::from),
        }
    }

    fn has_key(&self) -> bool {
        self.key.is_some() || self.key_file.is_some()
    }

    fn note(&self) -> Option<String> {
        match (self.url.is_some(), self.has_key()) {
            (true, true) => Some("api_url and api_key overridden by env".into()),
            (true, false) => Some("api_url overridden by env".into()),
            (false, true) => Some("api_key overridden by env".into()),
            (false, false) => None,
        }
    }

    fn resolve_key(&self) -> Result<Option<SecretString>> {
        if let Some(key) = &self.key {
            return validated_key(key).map(Some);
        }
        if let Some(path) = &self.key_file {
            return read_private_key(path).map(Some);
        }
        Ok(None)
    }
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

fn deserialize_optional_targets<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<BTreeMap<String, Vec<String>>>, D::Error> {
    deserialize_targets(deserializer).map(Some)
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
            matched_project_rule: None,
            env_override_note: None,
        })
    }

    pub fn default_path() -> Result<PathBuf> {
        config_path(&|name| env::var(name).ok()).ok_or(ConfigProblem::MissingPath.into())
    }

    pub fn load() -> Result<Self> {
        Self::from_environment(|name| env::var(name).ok())
    }

    pub fn from_environment(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        load_environment(&get, ProjectScope::Unscoped)
    }

    pub fn from_environment_in(
        get: impl Fn(&str) -> Option<String>,
        cwd: Option<&Path>,
    ) -> Result<Self> {
        load_environment(&get, ProjectScope::Scoped(cwd))
    }
}

fn load_environment(
    get: &impl Fn(&str) -> Option<String>,
    scope: ProjectScope<'_>,
) -> Result<ClientConfig> {
    let loaded = read_settings(get)?;
    let overrides = EnvOverrides::from_env(get);
    validate_targets(
        loaded.settings.default_target.as_deref(),
        &loaded.settings.targets,
    )?;
    if let ProjectScope::Scoped(cwd) = scope
        && !loaded.settings.projects.is_empty()
    {
        let projects =
            validate_projects(&loaded.settings.projects, loaded.config_dir.as_deref(), get)?;
        if let Some(rule) = match_project(projects, cwd)? {
            return resolve_matched_project(loaded.settings, &rule, &overrides);
        }
    }
    resolve_global_config(loaded.settings, &overrides)
}

fn resolve_global_config(settings: Settings, overrides: &EnvOverrides) -> Result<ClientConfig> {
    let url = overrides
        .url
        .clone()
        .or(settings.api_url)
        .ok_or(ConfigProblem::MissingUrl)?;
    let api_key = if let Some(key) = overrides.resolve_key()? {
        key
    } else if let Some(path) = settings.api_key_file {
        read_private_key(&path)?
    } else {
        validated_key(&settings.api_key.ok_or(ConfigProblem::MissingKey)?)?
    };
    Ok(ClientConfig {
        targets: settings.targets,
        default_target: settings.default_target,
        api_url: ClientConfig::validate_url(&url)?,
        api_key,
        matched_project_rule: None,
        env_override_note: overrides.note(),
    })
}

fn same_origin(left: &Url, right: &Url) -> bool {
    left.origin().ascii_serialization() == right.origin().ascii_serialization()
}

fn resolve_matched_project(
    settings: Settings,
    rule: &ValidatedProject,
    overrides: &EnvOverrides,
) -> Result<ClientConfig> {
    let global_url = settings
        .api_url
        .as_deref()
        .map(ClientConfig::validate_url)
        .transpose()?;
    let env_url = overrides
        .url
        .as_deref()
        .map(ClientConfig::validate_url)
        .transpose()?;
    let rule_changed_from_global = rule
        .api_url
        .as_ref()
        .is_some_and(|ru| global_url.as_ref().is_none_or(|gu| !same_origin(gu, ru)));
    let rule_effective_url = rule.api_url.as_ref().or(global_url.as_ref());
    if let Some(eu) = &env_url
        && !overrides.has_key()
        && rule_effective_url.is_none_or(|ru| !same_origin(eu, ru))
    {
        return Err(ConfigProblem::OriginMismatch.into());
    }
    if overrides.has_key() && env_url.is_none() && rule_changed_from_global {
        return Err(ConfigProblem::OriginMismatch.into());
    }
    let api_url = env_url
        .clone()
        .or_else(|| rule_effective_url.cloned())
        .ok_or(ConfigProblem::MissingUrl)?;
    let override_changed_origin = env_url.is_some()
        && overrides.has_key()
        && rule_effective_url.is_none_or(|ru| !same_origin(&api_url, ru));
    let presets = resolve_project_presets(
        settings,
        rule,
        global_url.is_some(),
        rule_changed_from_global,
        override_changed_origin,
    )?;
    let api_key = match overrides.resolve_key()? {
        Some(key) => key,
        None => read_private_key(&rule.api_key_file)?,
    };
    Ok(ClientConfig {
        api_url,
        api_key,
        default_target: presets.default_target,
        targets: presets.targets,
        matched_project_rule: Some(rule.index),
        env_override_note: overrides.note(),
    })
}

fn resolve_project_presets(
    settings: Settings,
    rule: &ValidatedProject,
    has_global_url: bool,
    rule_changed_from_global: bool,
    override_changed_origin: bool,
) -> Result<ResolvedPresets> {
    if override_changed_origin {
        return Ok(ResolvedPresets {
            default_target: None,
            targets: TargetMap::new(),
        });
    }
    if rule_changed_from_global {
        let had_global_context =
            has_global_url || settings.default_target.is_some() || !settings.targets.is_empty();
        if had_global_context && rule.default_target.is_none() {
            return Err(ConfigProblem::InvalidProject.into());
        }
        return Ok(ResolvedPresets {
            default_target: rule.default_target.clone(),
            targets: rule.targets.clone().unwrap_or_default(),
        });
    }
    Ok(ResolvedPresets {
        default_target: rule.default_target.clone().or(settings.default_target),
        targets: rule.targets.clone().unwrap_or(settings.targets),
    })
}

fn validate_targets(
    default_target: Option<&str>,
    targets: &BTreeMap<String, Vec<String>>,
) -> Result<()> {
    if default_target.is_some_and(|v| v.trim().is_empty())
        || targets.iter().any(|(name, entries)| {
            name.trim().is_empty()
                || name == "auto"
                || entries.is_empty()
                || entries
                    .iter()
                    .any(|v| v.trim().is_empty() || targets.contains_key(v))
        })
    {
        return Err(ConfigProblem::InvalidTarget.into());
    }
    Ok(())
}

fn validate_projects(
    rules: &[ProjectRule],
    config_dir: Option<&Path>,
    get: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<ValidatedProject>> {
    let mut seen = BTreeSet::new();
    let mut validated = Vec::with_capacity(rules.len());
    for (idx, rule) in rules.iter().enumerate() {
        let dir = normalize_project_dir(&rule.dir, get)?;
        if !seen.insert(dir.clone()) {
            return Err(ConfigProblem::DuplicateProject.into());
        }
        if rule.api_key_file.trim().is_empty() || rule.api_key_file.chars().any(char::is_control) {
            return Err(ConfigProblem::InvalidProject.into());
        }
        let api_key_file = config_dir.map_or_else(
            || PathBuf::from(&rule.api_key_file),
            |base| base.join(&rule.api_key_file),
        );
        let api_url = rule
            .api_url
            .as_deref()
            .map(ClientConfig::validate_url)
            .transpose()?;
        if let Some(targets) = &rule.targets {
            validate_targets(rule.default_target.as_deref(), targets)?;
        } else if rule
            .default_target
            .as_deref()
            .is_some_and(|v| v.trim().is_empty())
        {
            return Err(ConfigProblem::InvalidTarget.into());
        }
        validated.push(ValidatedProject {
            index: idx + 1,
            dir,
            api_key_file,
            api_url,
            default_target: rule.default_target.clone(),
            targets: rule.targets.clone(),
        });
    }
    Ok(validated)
}

fn match_project(
    projects: Vec<ValidatedProject>,
    cwd: Option<&Path>,
) -> Result<Option<ValidatedProject>> {
    let cwd = cwd.ok_or(ConfigProblem::InvalidProject)?;
    let canonical = fs::canonicalize(cwd).map_err(|_| ConfigProblem::InvalidProject)?;
    Ok(projects
        .into_iter()
        .filter(|rule| canonical.starts_with(&rule.dir))
        .max_by_key(|rule| rule.dir.components().count()))
}

fn expand_project_dir(raw: &str, get: &impl Fn(&str) -> Option<String>) -> Result<PathBuf> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(ConfigProblem::InvalidProject.into());
    }
    if raw == "~" || raw.starts_with("~/") {
        let home = non_empty(get, "HOME")
            .filter(|h| !h.chars().any(char::is_control))
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or(ConfigProblem::InvalidProject)?;
        if let Some(rest) = raw.strip_prefix("~/") {
            let tail = Path::new(rest);
            if rest.starts_with('/')
                || tail
                    .components()
                    .any(|c| matches!(c, Component::RootDir | Component::Prefix(_)))
            {
                return Err(ConfigProblem::InvalidProject.into());
            }
            return Ok(home.join(tail));
        }
        return Ok(home);
    }
    if raw.starts_with('/') {
        return Ok(PathBuf::from(raw));
    }
    Err(ConfigProblem::InvalidProject.into())
}

fn normalize_project_dir(raw: &str, get: &impl Fn(&str) -> Option<String>) -> Result<PathBuf> {
    let expanded = expand_project_dir(raw, get)?;
    let mut clean = PathBuf::new();
    for component in expanded.components() {
        match component {
            Component::ParentDir => return Err(ConfigProblem::InvalidProject.into()),
            Component::CurDir => {}
            other => clean.push(other.as_os_str()),
        }
    }
    match fs::symlink_metadata(&clean) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(ConfigProblem::InvalidProject.into());
            }
            fs::canonicalize(&clean).map_err(|_| ConfigProblem::InvalidProject.into())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => canonicalize_nonexistent(&clean),
        Err(_) => Err(ConfigProblem::InvalidProject.into()),
    }
}

fn canonicalize_nonexistent(clean: &Path) -> Result<PathBuf> {
    let mut remainder = Vec::new();
    let mut cursor = clean;
    loop {
        let Some(name) = cursor.file_name() else {
            return Err(ConfigProblem::InvalidProject.into());
        };
        let Some(parent) = cursor.parent() else {
            return Err(ConfigProblem::InvalidProject.into());
        };
        remainder.push(name.to_owned());
        cursor = parent;
        match fs::symlink_metadata(cursor) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(ConfigProblem::InvalidProject.into()),
            Ok(_) => {}
        }
        let meta = fs::metadata(cursor).map_err(|_| ConfigProblem::InvalidProject)?;
        if !meta.is_dir() {
            return Err(ConfigProblem::InvalidProject.into());
        }
        let mut base = fs::canonicalize(cursor).map_err(|_| ConfigProblem::InvalidProject)?;
        for part in remainder.into_iter().rev() {
            base.push(part);
        }
        return Ok(base);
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

fn read_settings(get: &impl Fn(&str) -> Option<String>) -> Result<LoadedSettings> {
    let Some(path) = config_path(get) else {
        return Ok(LoadedSettings {
            settings: Settings::default(),
            config_dir: None,
        });
    };
    let mut file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(e)
            if non_empty(get, "BRENDER_CONFIG").is_none()
                && e.kind() == io::ErrorKind::NotFound =>
        {
            return Ok(LoadedSettings {
                settings: Settings::default(),
                config_dir: None,
            });
        }
        Err(_) => return Err(ConfigProblem::ReadConfig.into()),
    };
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|_| ConfigProblem::ReadConfig)?;
    let mut settings: Settings = toml::from_str(&text).map_err(|_| ConfigProblem::InvalidToml)?;
    #[cfg(unix)]
    if !settings.projects.is_empty() {
        check_config_permissions(&file)?;
    }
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
    let config_dir = path.parent().map(Path::to_path_buf);
    if let (Some(dir), Some(key)) = (config_dir.as_deref(), &mut settings.api_key_file) {
        *key = dir.join(&*key);
    }
    Ok(LoadedSettings {
        settings,
        config_dir,
    })
}

#[cfg(unix)]
fn check_config_permissions(file: &fs::File) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = file.metadata().map_err(|_| ConfigProblem::ReadConfig)?;
    if !metadata.is_file() {
        return Err(ConfigProblem::NotRegular.into());
    }
    if metadata.permissions().mode() & 0o022 != 0 {
        return Err(ConfigProblem::InsecurePermissions.into());
    }
    Ok(())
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
