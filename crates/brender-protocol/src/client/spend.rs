use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::{LimitsLeft, PeriodLimit};
use crate::types::{Count, NanoUsd};

pub const LEFT_STEP_NANO_USD: i64 = 500_000_000;
pub const NO_ADDRESS: &str = "https://address-left-out.invalid/";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BillPart {
    Gpu,
    Cpu,
    Memory,
    Other,
}

impl std::fmt::Display for BillPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
            Self::Memory => "memory",
            Self::Other => "other",
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendGroup {
    #[default]
    Day,
    Month,
    Project,
    Job,
    Session,
    Label,
    Pool,
    Gpu,
}

impl std::fmt::Display for SpendGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Day => "day",
            Self::Month => "month",
            Self::Project => "project",
            Self::Job => "job",
            Self::Session => "session",
            Self::Label => "label",
            Self::Pool => "pool",
            Self::Gpu => "gpu",
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SpendRow {
    pub group: String,
    pub cost_nano_usd: i64,
    pub render_cost_nano_usd: i64,
    pub gpu_nano_usd: i64,
    pub cpu_nano_usd: i64,
    pub memory_nano_usd: i64,
    pub reserved_nano_usd: NanoUsd,
    pub unconfirmed_nano_usd: NanoUsd,
    pub workers: Count,
    pub frames_done: Count,
    pub frames_lost: Count,
    pub starting_nano_usd: NanoUsd,
    pub loading_nano_usd: NanoUsd,
    pub idle_nano_usd: NanoUsd,
    pub lost_work_nano_usd: NanoUsd,
    pub rendering_nano_usd: Option<NanoUsd>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SpendReport {
    pub first_day: String,
    pub last_day: String,
    pub group_by: SpendGroup,
    pub rows: Vec<SpendRow>,
    pub total: SpendRow,
    pub today: Option<PeriodLimit>,
    pub this_month: Option<PeriodLimit>,
    pub limits_left: Option<LimitsLeft>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SpendLines {
    pub entries: Vec<Value>,
    pub corrections: Vec<Value>,
    pub next_page: Option<String>,
}

fn deserialize_decimal_str<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawDecimal {
        Text(String),
        Num(serde_json::Number),
    }
    match RawDecimal::deserialize(d)? {
        RawDecimal::Text(s) => Ok(s),
        RawDecimal::Num(n) => Ok(n.to_string()),
    }
}

fn deserialize_opt_decimal_str<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawOptDecimal {
        Text(String),
        Num(serde_json::Number),
    }
    match Option::<RawOptDecimal>::deserialize(d)? {
        None => Ok(None),
        Some(RawOptDecimal::Text(s)) => Ok(Some(s)),
        Some(RawOptDecimal::Num(n)) => Ok(Some(n.to_string())),
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BillAmount {
    pub currency: String,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_str")]
    pub per_usd: Option<String>,
    #[serde(deserialize_with = "deserialize_decimal_str")]
    pub list_amount: String,
    #[serde(deserialize_with = "deserialize_decimal_str")]
    pub credit_amount: String,
    #[serde(deserialize_with = "deserialize_decimal_str")]
    pub to_pay_amount: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ActualRow {
    pub day: String,
    pub pool: Option<String>,
    pub part: BillPart,
    pub item: Option<String>,
    #[serde(default)]
    pub project_wide: bool,
    pub ledger_nano_usd: Option<i64>,
    #[serde(default)]
    pub bill: Vec<BillAmount>,
    pub bill_nano_usd: Option<i64>,
    #[serde(rename = "final")]
    pub is_final: bool,
    #[serde(default)]
    pub gap: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ActualReport {
    pub available: bool,
    pub time_zone: String,
    #[serde(default)]
    pub rows: Vec<ActualRow>,
    #[serde(default)]
    pub unconfirmed: Vec<String>,
    #[serde(default)]
    pub overdue: Vec<String>,
    #[serde(default)]
    pub not_read: Vec<String>,
}
