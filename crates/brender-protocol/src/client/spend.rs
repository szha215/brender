use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{LimitsLeft, PeriodLimit};
use crate::types::{Count, NanoUsd};

pub const LEFT_STEP_NANO_USD: i64 = 500_000_000;
pub const NO_ADDRESS: &str = "https://address-left-out.invalid/";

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
