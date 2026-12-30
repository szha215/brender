use std::fmt::Write;

use brender_client::BrenderApi;
use serde_json::json;

use crate::{
    Result,
    output::{Report, usd},
};

const SECONDS_PER_HOUR: i128 = 3_600;
const NANO_USD_PER_CENT: i128 = 10_000_000;
const CENTS_PER_DOLLAR: i128 = 100;

pub async fn run(api: &BrenderApi) -> Result {
    let answer = api.list_pools().await?;
    let mut text = String::new();
    if answer.pools.is_empty() {
        text.push_str("No pools\n");
    } else {
        text.push_str("POOL                  PROVIDER  REGION            GPU                   STATUS         AUTO   WORKERS  USD/HR\n");
    }
    for pool in &answer.pools {
        let cents = (i128::from(i64::from(pool.price_nano_usd_per_second)) * SECONDS_PER_HOUR
            + NANO_USD_PER_CENT / 2)
            / NANO_USD_PER_CENT;
        let _ = writeln!(
            text,
            "{:<21} {:<9} {:<17} {:<21} {:<14} {:<6} {:<8} {}.{:02}",
            pool.pool,
            pool.provider.to_string(),
            pool.region,
            pool.gpu,
            pool.status.to_string(),
            if pool.allow_auto { "yes" } else { "no" },
            pool.max_workers,
            cents / CENTS_PER_DOLLAR,
            cents % CENTS_PER_DOLLAR
        );
    }
    let order = answer
        .default_pool_order
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(", ");
    let _ = write!(text, "Default order: {order}\nPaused: {}", answer.paused);
    if let Some(left) = &answer.limits_left {
        let _ = write!(
            text,
            "\nBudget left: {}/{} day, {}/{} month",
            usd(left.day.left_nano_usd),
            usd(left.day.limit_nano_usd),
            usd(left.month.left_nano_usd),
            usd(left.month.limit_nano_usd)
        );
    }
    Ok(Report::new(json!(answer), text))
}
