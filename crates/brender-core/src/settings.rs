pub use crate::models::UnitPrices;
use crate::models::{Checked, NanoUsd, PriceTable, Provider, Refusal, Seconds, SecretString, nano};
use brender_protocol::types::{Gpu, KeyId, PoolId, Region, Sha256};
pub use brender_protocol::worker::RendersOn;
use jiff::tz::TimeZoneDatabase;
use serde::{Deserialize, Deserializer, de::Error};
use serde_json::{Map as JsonMap, Value as JsonValue};
use std::collections::{BTreeMap, BTreeSet};

pub const ENVIRONMENT_PREFIX: &str = "BRENDER_SERVER_";
pub const SETTINGS_FILE_ENV: &str = "BRENDER_SERVER_SETTINGS_FILE";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettingsError(pub String);

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SettingsError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    CloudRun,
    Ec2,
    Metal,
    Container,
    Fake,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StateBackend {
    Firestore,
    Sqlite,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlobBackend {
    Gcs,
    Localfs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usd(pub NanoUsd);
impl<'de> Deserialize<'de> for Usd {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Amount {
            Text(String),
            Whole(u64),
        }
        let s = match Amount::deserialize(d)? {
            Amount::Text(s) => s,
            Amount::Whole(n) => n.to_string(),
        };
        let (whole, fraction) = s.split_once('.').unwrap_or((&s, ""));
        let fraction = fraction.trim_end_matches('0');
        if fraction.len() > 9
            || whole.is_empty()
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return Err(D::Error::custom(
                "invalid USD amount or sub-nanodollar precision",
            ));
        }
        format!("{whole}{fraction:0<9}")
            .parse()
            .map(Self)
            .map_err(D::Error::custom)
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolSettings {
    pub pool_id: String,
    pub backend: Backend,
    pub region: String,
    pub gpu: String,
    pub cpu: u64,
    pub memory_gib: u64,
    pub max_workers: u64,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "yes")]
    pub allow_auto: bool,
    #[serde(default)]
    pub priority: i64,
    pub renders_on: Option<RendersOn>,
    pub machine_type: Option<String>,
    pub usd_per_hour: Option<Usd>,
}
fn yes() -> bool {
    true
}
impl PoolSettings {
    #[must_use]
    pub fn provider(&self) -> Provider {
        match self.backend {
            Backend::CloudRun => Provider::Gcp,
            Backend::Ec2 => Provider::Aws,
            _ => Provider::Local,
        }
    }
    #[must_use]
    pub fn renders_on(&self) -> RendersOn {
        self.renders_on
            .unwrap_or(if self.backend == Backend::Metal {
                RendersOn::Metal
            } else {
                RendersOn::Optix
            })
    }
    fn valid(&self) -> bool {
        let metal = self.backend == Backend::Metal;
        let ec2 = self.backend == Backend::Ec2;
        let free = self.usd_per_hour.is_some_and(|v| i64::from(v.0) == 0);
        PoolId::try_from(self.pool_id.as_str()).is_ok()
            && Region::try_from(self.region.as_str()).is_ok()
            && self.cpu > 0
            && self.memory_gib > 0
            && self.max_workers > 0
            && Gpu::try_from(self.gpu.as_str()).is_ok()
            && metal == (self.renders_on() == RendersOn::Metal)
            && metal == (self.gpu == "metal")
            && (!metal || (self.max_workers == 1 && (free || self.usd_per_hour.is_none())))
            && (self.provider() == Provider::Local
                || (!free && self.renders_on() == RendersOn::Optix))
            && ec2 == self.machine_type.is_some()
            && (!ec2 || self.usd_per_hour.is_some())
            && self
                .machine_type
                .as_ref()
                .is_none_or(|s| s.split_once('.').is_some_and(|(a, b)| slug(a) && slug(b)))
    }
}
fn slug(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

macro_rules! settings {
    ($($field:ident: $ty:ty = $value:expr),* $(,)?) => {
        #[derive(Clone, Debug)]
        pub struct Settings {
            $(pub $field: $ty,)*
        }

        impl<'de> Deserialize<'de> for Settings {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Input {
                    $($field: Option<$ty>,)*
                }
                let input = Input::deserialize(d)?;
                let settings = Self {
                    $($field: match input.$field { Some(v) => v, None => $value },)*
                };
                settings.validate().map_err(D::Error::custom)?;
                Ok(settings)
            }
        }
    };
}

settings! {
    deployment_name: String = "brender".into(),
    public_url: String = return Err(D::Error::missing_field("public_url")),
    state_backend: StateBackend = StateBackend::Firestore,
    blob_backend: BlobBackend = BlobBackend::Gcs,
    sqlite_path: Option<String> = None,
    blob_folder: Option<String> = None,
    first_admin_key_id: Option<String> = None,
    first_admin_key_hash: Option<SecretString> = None,
    gcp_project: Option<String> = None,
    firestore_database: Option<String> = None,
    bucket: Option<String> = None,
    worker_service_account: Option<String> = None,
    tick_service_account: Option<String> = None,
    billing_export_project: Option<String> = None,
    billing_export_dataset: Option<String> = None,
    billing_export_table: Option<String> = None,
    aws_role_arn: Option<String> = None,
    aws_subnets: BTreeMap<String, Vec<String>> = BTreeMap::new(),
    aws_security_group: BTreeMap<String, String> = BTreeMap::new(),
    aws_vcpus: BTreeMap<String, u64> = BTreeMap::new(),
    daily_limit_usd: Usd = Usd(NanoUsd::try_from(40_000_000_000).map_err(D::Error::custom)?),
    monthly_limit_usd: Usd = Usd(NanoUsd::try_from(200_000_000_000).map_err(D::Error::custom)?),
    time_zone: String = "UTC".into(),
    bill_time_zone: String = "America/Los_Angeles".into(),
    price_tables: Vec<PriceTable> = built_in_prices().map_err(|_| D::Error::custom("invalid prices"))?,
    pools: Vec<PoolSettings> = default_pools(),
    render_time_limit_seconds: Seconds = 3600,
    minimum_time_limit_seconds: Seconds = 300,
    render_allowance_seconds: Seconds = 180,
    session_allowance_seconds: Seconds = 300,
    forced_stop_seconds: Seconds = 60,
    start_deadline_seconds: Seconds = 600,
    lost_launch_seconds: Seconds = 180,
    unknown_machine_seconds: Seconds = 180,
    max_abandoned_launches: u64 = 3,
    image_hold_seconds: Seconds = 3600,
    launch_backoff_seconds: Seconds = 60,
    launch_backoff_max_seconds: Seconds = 900,
    lease_seconds: Seconds = 90,
    heartbeat_seconds: Seconds = 30,
    api_unreachable_seconds: Seconds = 300,
    host_stale_seconds: Seconds = 150,
    host_pickup_seconds: Seconds = 60,
    chunk_frames: u64 = 10,
    max_frames_per_job: u64 = 5000,
    max_open_work_per_pool: u64 = 200,
    frame_timeout_seconds: Seconds = 1200,
    max_frame_timeout_seconds: Seconds = 2700,
    max_charges_per_frame: u64 = 3,
    max_workers_without_frame: u64 = 3,
    yield_after_seconds: Seconds = 600,
    minimum_work_for_another_worker_seconds: Seconds = 180,
    session_minutes: u64 = 60,
    max_session_minutes: u64 = 240,
    session_idle_seconds: Seconds = 600,
    command_timeout_seconds: Seconds = 300,
    max_pending_commands: u64 = 20,
    max_request_bytes: u64 = 1_048_576,
    max_scene_bytes: u64 = 4_294_967_296,
    max_frame_bytes: u64 = 1_073_741_824,
    max_picture_bytes: u64 = 52_428_800,
    job_poll_ms: u64 = 2000,
    session_poll_ms: u64 = 100,
    scene_url_seconds: Seconds = 3600,
    url_seconds: Seconds = 900,
    tick_turn_seconds: Seconds = 120,
    creating_grace_seconds: Seconds = 60,
    leftovers_days: u64 = 1,
    frames_days: u64 = 30,
    saved_session_days: u64 = 30,
    scene_days: u64 = 90,
    marked_scene_days: u64 = 1,
    bill_final_after_days: u64 = 3,
    bill_gap_percent: u64 = 10,
    bill_gap_usd: Usd = Usd(NanoUsd::try_from(1_000_000_000).map_err(D::Error::custom)?),
    bill_max_scan_bytes: u64 = 1_073_741_824,
}
impl Settings {
    fn positive(&self) -> bool {
        ![
            self.render_time_limit_seconds,
            self.minimum_time_limit_seconds,
            self.render_allowance_seconds,
            self.session_allowance_seconds,
            self.forced_stop_seconds,
            self.start_deadline_seconds,
            self.lost_launch_seconds,
            self.unknown_machine_seconds,
            self.max_abandoned_launches,
            self.image_hold_seconds,
            self.launch_backoff_seconds,
            self.launch_backoff_max_seconds,
            self.lease_seconds,
            self.heartbeat_seconds,
            self.api_unreachable_seconds,
            self.host_stale_seconds,
            self.host_pickup_seconds,
            self.chunk_frames,
            self.max_frames_per_job,
            self.max_open_work_per_pool,
            self.frame_timeout_seconds,
            self.max_frame_timeout_seconds,
            self.max_charges_per_frame,
            self.max_workers_without_frame,
            self.yield_after_seconds,
            self.minimum_work_for_another_worker_seconds,
            self.session_minutes,
            self.max_session_minutes,
            self.session_idle_seconds,
            self.command_timeout_seconds,
            self.max_pending_commands,
            self.max_request_bytes,
            self.max_scene_bytes,
            self.max_frame_bytes,
            self.max_picture_bytes,
            self.job_poll_ms,
            self.session_poll_ms,
            self.scene_url_seconds,
            self.url_seconds,
            self.tick_turn_seconds,
            self.creating_grace_seconds,
            self.leftovers_days,
            self.frames_days,
            self.saved_session_days,
            self.scene_days,
            self.marked_scene_days,
            self.bill_max_scan_bytes,
        ]
        .contains(&0)
    }
}

fn default_pools() -> Vec<PoolSettings> {
    [
        ("l4", "nvidia-l4", 4, 16, 3, true),
        ("pro6000", "nvidia-rtx-pro-6000", 20, 80, 1, false),
    ]
    .into_iter()
    .map(
        |(id, gpu, cpu, memory_gib, max_workers, enabled)| PoolSettings {
            pool_id: id.into(),
            gpu: gpu.into(),
            cpu,
            memory_gib,
            max_workers,
            enabled,
            region: "us-central1".into(),
            backend: Backend::CloudRun,
            allow_auto: true,
            priority: 0,
            renders_on: None,
            machine_type: None,
            usd_per_hour: None,
        },
    )
    .collect()
}
fn built_in_prices() -> Checked<Vec<PriceTable>> {
    let l4 = UnitPrices {
        gpu_nano_usd_per_second: nano(186_700)?,
        cpu_nano_usd_per_second: nano(18000)?,
        memory_nano_usd_per_second: nano(2000)?,
        minimum_billed_ms: 60000,
        billed_step_ms: 100,
    };
    let pro = UnitPrices {
        gpu_nano_usd_per_second: nano(365_220)?,
        ..l4
    };
    let mut pools = BTreeMap::from([("l4".into(), l4), ("pro6000".into(), pro)]);
    let first = PriceTable {
        version: 1,
        pools: pools.clone(),
    };
    pools.insert("l4-east".into(), l4);
    Ok(vec![first, PriceTable { version: 2, pools }])
}

fn quote_toml_floats(text: &str) -> Result<String, toml::de::Error> {
    #[derive(Deserialize)]
    struct Amounts {
        daily_limit_usd: Option<toml::Spanned<toml::Value>>,
        monthly_limit_usd: Option<toml::Spanned<toml::Value>>,
        bill_gap_usd: Option<toml::Spanned<toml::Value>>,
        #[serde(default)]
        pools: Vec<Hourly>,
    }
    #[derive(Deserialize)]
    struct Hourly {
        usd_per_hour: Option<toml::Spanned<toml::Value>>,
    }
    let amounts: Amounts = toml::from_str(text)?;
    let mut spans: Vec<_> = [
        amounts.daily_limit_usd,
        amounts.monthly_limit_usd,
        amounts.bill_gap_usd,
    ]
    .into_iter()
    .chain(amounts.pools.into_iter().map(|p| p.usd_per_hour))
    .flatten()
    .filter(|a| a.get_ref().is_float())
    .map(|a| a.span())
    .collect();
    spans.sort_by_key(|s| std::cmp::Reverse(s.start));
    let mut exact = text.to_owned();
    for span in spans {
        if let Some(value) = text.get(span.clone()) {
            exact.replace_range(span, &format!("'{}'", value.replace('_', "")));
        }
    }
    Ok(exact)
}

fn is_json_env_field(field: &str) -> bool {
    matches!(
        field,
        "pools" | "price_tables" | "aws_subnets" | "aws_security_group" | "aws_vcpus"
    )
}

fn is_u64_env_field(field: &str) -> bool {
    matches!(
        field,
        "render_time_limit_seconds"
            | "minimum_time_limit_seconds"
            | "render_allowance_seconds"
            | "session_allowance_seconds"
            | "forced_stop_seconds"
            | "start_deadline_seconds"
            | "lost_launch_seconds"
            | "unknown_machine_seconds"
            | "max_abandoned_launches"
            | "image_hold_seconds"
            | "launch_backoff_seconds"
            | "launch_backoff_max_seconds"
            | "lease_seconds"
            | "heartbeat_seconds"
            | "api_unreachable_seconds"
            | "host_stale_seconds"
            | "host_pickup_seconds"
            | "chunk_frames"
            | "max_frames_per_job"
            | "max_open_work_per_pool"
            | "frame_timeout_seconds"
            | "max_frame_timeout_seconds"
            | "max_charges_per_frame"
            | "max_workers_without_frame"
            | "yield_after_seconds"
            | "minimum_work_for_another_worker_seconds"
            | "session_minutes"
            | "max_session_minutes"
            | "session_idle_seconds"
            | "command_timeout_seconds"
            | "max_pending_commands"
            | "max_request_bytes"
            | "max_scene_bytes"
            | "max_frame_bytes"
            | "max_picture_bytes"
            | "job_poll_ms"
            | "session_poll_ms"
            | "scene_url_seconds"
            | "url_seconds"
            | "tick_turn_seconds"
            | "creating_grace_seconds"
            | "leftovers_days"
            | "frames_days"
            | "saved_session_days"
            | "scene_days"
            | "marked_scene_days"
            | "bill_final_after_days"
            | "bill_gap_percent"
            | "bill_max_scan_bytes"
    )
}

fn parse_env_value(name: &str, field: &str, raw: &str) -> Result<JsonValue, SettingsError> {
    if is_json_env_field(field) {
        return serde_json::from_str(raw)
            .map_err(|_| SettingsError(format!("{name} is not valid JSON")));
    }
    if is_u64_env_field(field) {
        let num = raw
            .parse::<u64>()
            .map_err(|_| SettingsError(format!("{name} must be a non-negative integer")))?;
        return Ok(JsonValue::Number(num.into()));
    }
    Ok(JsonValue::String(raw.to_owned()))
}

impl Settings {
    pub fn from_toml(text: &str) -> Result<Self, toml::de::Error> {
        let exact = quote_toml_floats(text)?;
        toml::from_str(&exact)
    }

    pub fn from_env() -> Result<Self, SettingsError> {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let toml_base = match env.get(SETTINGS_FILE_ENV) {
            Some(path) if !path.is_empty() => Some(
                std::fs::read_to_string(path)
                    .map_err(|_| SettingsError(format!("could not read {SETTINGS_FILE_ENV}")))?,
            ),
            _ => None,
        };
        Self::from_toml_and_env_map(toml_base.as_deref(), &env)
    }

    pub fn from_env_map<K, V, I>(env: I) -> Result<Self, SettingsError>
    where
        K: AsRef<str>,
        V: AsRef<str>,
        I: IntoIterator<Item = (K, V)>,
    {
        Self::from_toml_and_env_map(None, env)
    }

    pub fn from_toml_and_env_map<K, V, I>(
        toml_base: Option<&str>,
        env: I,
    ) -> Result<Self, SettingsError>
    where
        K: AsRef<str>,
        V: AsRef<str>,
        I: IntoIterator<Item = (K, V)>,
    {
        let mut map = JsonMap::new();
        if let Some(text) = toml_base {
            let exact = quote_toml_floats(text)
                .map_err(|e| SettingsError(format!("invalid TOML settings: {e}")))?;
            let table: toml::Table = toml::from_str(&exact)
                .map_err(|e| SettingsError(format!("invalid TOML settings: {e}")))?;
            let JsonValue::Object(obj) = serde_json::to_value(table)
                .map_err(|_| SettingsError("could not convert TOML settings".into()))?
            else {
                return Err(SettingsError("TOML settings must be a table".into()));
            };
            map = obj;
        }
        for (raw_name, raw_val) in env {
            let name = raw_name.as_ref();
            if name == SETTINGS_FILE_ENV {
                continue;
            }
            let Some(suffix) = name.strip_prefix(ENVIRONMENT_PREFIX) else {
                continue;
            };
            let field = suffix.to_ascii_lowercase();
            let parsed = parse_env_value(name, &field, raw_val.as_ref())?;
            map.insert(field, parsed);
        }
        let settings: Self = serde_json::from_value(JsonValue::Object(map)).map_err(|err| {
            SettingsError(brender_protocol::redact::redact_text(&err.to_string()))
        })?;
        settings
            .validate()
            .map_err(|msg| SettingsError(msg.to_owned()))?;
        Ok(settings)
    }
    #[must_use]
    pub fn pool(&self, id: &str) -> Option<&PoolSettings> {
        self.pools.iter().find(|p| p.pool_id == id)
    }
    pub fn unit_prices(&self, id: &str) -> Checked<UnitPrices> {
        let pool = self.pool(id).ok_or(Refusal::InvalidSettings)?;
        let rate = match (pool.backend, pool.usd_per_hour) {
            (Backend::Metal, _) => 0,
            (_, Some(usd)) => u64::try_from(i64::from(usd.0))
                .map_err(|_| Refusal::Overflow)?
                .div_ceil(3600),
            (_, None) => {
                return self
                    .price_tables
                    .last()
                    .and_then(|t| t.pools.get(id))
                    .copied()
                    .ok_or(Refusal::InvalidSettings);
            }
        };
        Ok(UnitPrices {
            gpu_nano_usd_per_second: nano(i64::try_from(rate).map_err(|_| Refusal::Overflow)?)?,
            cpu_nano_usd_per_second: NanoUsd::default(),
            memory_nano_usd_per_second: NanoUsd::default(),
            minimum_billed_ms: 60000,
            billed_step_ms: 1000,
        })
    }
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.positive()
            || self.heartbeat_seconds > self.lease_seconds / 2
            || self.frame_timeout_seconds > self.max_frame_timeout_seconds
            || self.max_frame_timeout_seconds >= self.render_time_limit_seconds
            || self.minimum_time_limit_seconds > self.render_time_limit_seconds
            || self.session_minutes > self.max_session_minutes
            || self.scene_days < self.saved_session_days
            || self.lost_launch_seconds >= self.start_deadline_seconds
            || self.chunk_frames > 100
            || self.max_frames_per_job > 20000
            || self.max_charges_per_frame > 10
            || self.max_pending_commands > 30
            || self.scene_url_seconds.max(self.url_seconds) > 604_800
        {
            return Err("invalid time, size or work limits");
        }
        if !slug(&self.deployment_name)
            || self.deployment_name.len() > 20
            || !self
                .deployment_name
                .starts_with(|c: char| c.is_ascii_lowercase())
        {
            return Err("invalid deployment name");
        }
        for zone in [&self.time_zone, &self.bill_time_zone] {
            TimeZoneDatabase::bundled()
                .get(zone)
                .map_err(|_| "unknown time zone")?;
        }
        self.validate_prices()?;
        self.validate_places()
    }
    fn validate_prices(&self) -> Result<(), &'static str> {
        let mut version = 0;
        for table in &self.price_tables {
            if table.version <= version || table.pools.values().any(|p| p.billed_step_ms == 0) {
                return Err("invalid price table");
            }
            version = table.version;
        }
        let newest = self.price_tables.last().ok_or("missing price table")?;
        let built_in = built_in_prices()
            .map_err(|_| "invalid price")?
            .contains(newest);
        let mut seen = BTreeSet::new();
        if self.pools.is_empty() {
            return Err("no pools");
        }
        for pool in &self.pools {
            if !pool.valid() || !seen.insert(&pool.pool_id) {
                return Err("invalid or duplicate pool");
            }
            let p = self
                .unit_prices(&pool.pool_id)
                .map_err(|_| "missing pool price")?;
            if pool.backend == Backend::CloudRun && pool.usd_per_hour.is_none() {
                if [
                    p.gpu_nano_usd_per_second,
                    p.cpu_nano_usd_per_second,
                    p.memory_nano_usd_per_second,
                ]
                .contains(&NanoUsd::default())
                {
                    return Err("missing cloud price component");
                }
                let expected = match pool.pool_id.as_str() {
                    "l4" => ("us-central1", "nvidia-l4"),
                    "l4-east" => ("us-east4", "nvidia-l4"),
                    _ => ("us-central1", "nvidia-rtx-pro-6000"),
                };
                if built_in && (pool.region.as_str(), pool.gpu.as_str()) != expected {
                    return Err("built-in price does not cover this GPU or region");
                }
            }
        }
        Ok(())
    }
    fn validate_places(&self) -> Result<(), &'static str> {
        let url = url::Url::parse(&self.public_url).map_err(|_| "invalid public URL")?;
        let host = url.host_str().ok_or("missing host")?;
        let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
        if !(url.scheme() == "https" || local && url.scheme() == "http")
            || self.public_url.len() > 2048
            || self.public_url.contains(char::is_whitespace)
        {
            return Err("public URL requires HTTPS outside loopback");
        }
        let missing = |v: &Option<String>| v.as_ref().is_none_or(String::is_empty);
        if self.state_backend == StateBackend::Sqlite && missing(&self.sqlite_path)
            || self.state_backend == StateBackend::Firestore
                && (missing(&self.gcp_project) || missing(&self.firestore_database))
            || self.blob_backend == BlobBackend::Localfs && missing(&self.blob_folder)
            || self.blob_backend == BlobBackend::Gcs && missing(&self.bucket)
            || self.firestore_database.as_deref() == Some("(default)")
        {
            return Err("invalid state or blob store");
        }
        if self.first_admin_key_id.is_some() != self.first_admin_key_hash.is_some()
            || self
                .first_admin_key_id
                .as_deref()
                .is_some_and(|s| KeyId::try_from(s).is_err())
            || self
                .first_admin_key_hash
                .as_ref()
                .is_some_and(|s| Sha256::try_from(s.expose().as_str()).is_err())
        {
            return Err("invalid initial key");
        }
        let export = [
            &self.billing_export_project,
            &self.billing_export_dataset,
            &self.billing_export_table,
        ];
        if export.into_iter().any(missing) && !export.into_iter().all(missing) {
            return Err("incomplete billing export");
        }
        if self.worker_service_account.is_some()
            && self.worker_service_account == self.tick_service_account
        {
            return Err("worker and tick accounts must differ");
        }
        self.validate_aws()?;
        self.validate_backends(host, local)
    }
    fn validate_aws(&self) -> Result<(), &'static str> {
        if let Some(arn) = &self.aws_role_arn {
            let (account, name) = arn
                .strip_prefix("arn:aws:iam::")
                .and_then(|v| v.split_once(":role/"))
                .ok_or("invalid role")?;
            if account.len() != 12
                || !account.bytes().all(|b| b.is_ascii_digit())
                || name.is_empty()
            {
                return Err("invalid role");
            }
        }
        let valid = |id: &str, prefix: &str| {
            id.strip_prefix(prefix).is_some_and(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
        };
        if self
            .aws_subnets
            .values()
            .any(|ids| ids.is_empty() || ids.iter().any(|id| !valid(id, "subnet-")))
            || self.aws_security_group.values().any(|id| !valid(id, "sg-"))
        {
            return Err("invalid subnet or security group");
        }
        Ok(())
    }
    fn validate_backends(&self, host: &str, local: bool) -> Result<(), &'static str> {
        let missing = |v: &Option<String>| v.as_ref().is_none_or(String::is_empty);
        for p in &self.pools {
            if p.enabled && p.provider() != Provider::Local && local {
                return Err("cloud pool requires a public host");
            }
            if p.backend == Backend::Container && !matches!(host, "localhost" | "127.0.0.1") {
                return Err("container requires loopback");
            }
            if p.enabled
                && p.backend == Backend::CloudRun
                && [
                    &self.gcp_project,
                    &self.worker_service_account,
                    &self.tick_service_account,
                ]
                .into_iter()
                .any(missing)
            {
                return Err("missing cloud account");
            }
            if p.backend == Backend::Ec2
                && (missing(&self.aws_role_arn)
                    || self.aws_subnets.get(&p.region).is_none_or(Vec::is_empty)
                    || !self.aws_security_group.contains_key(&p.region)
                    || p.enabled && self.aws_vcpus.get(&p.region).is_some_and(|n| *n < p.cpu))
            {
                return Err("invalid EC2 configuration");
            }
        }
        if self.aws_vcpus.iter().any(|(r, n)| {
            *n == 0
                || !self
                    .pools
                    .iter()
                    .any(|p| p.backend == Backend::Ec2 && p.region == *r)
        }) {
            return Err("invalid vCPU region or limit");
        }
        Ok(())
    }
}
