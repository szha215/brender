use std::fmt::Write;

use brender_client::BrenderApi;
use brender_protocol::{
    client::{ActualReport, ActualRow, PeriodLimit, SpendGroup, SpendLines, SpendReport, SpendRow},
    redact::printable,
};
use serde_json::{Value, json};

use crate::{Result, args::Spend, output::Report};

const NANO_PER_CENT: i128 = 10_000_000;
const NANO_PER_TEN_THOUSANDTH: i128 = 100_000;
const NO_EXPORT: &str = "There is no billing export: every cost is an estimate.";
const EMPTY_ACTUAL: &str =
    "The ledger has no confirmed use and no line of the bill is stored in this time.";

pub async fn run(api: &BrenderApi, args: Spend) -> Result {
    let first = args.first_day.as_deref();
    let last = args.last_day.as_deref();
    if args.lines {
        let lines = api.read_spend_lines(first, last).await?;
        let text = format_lines(&lines);
        return Ok(Report::new(json!(lines), text));
    }
    if args.actual {
        let actual = api.read_spend_actual(first, last).await?;
        let text = format_actual(&actual);
        return Ok(Report::new(json!(actual), text));
    }
    let group_by: SpendGroup = args.by.map_or(SpendGroup::Day, Into::into);
    let report = api.read_spend(first, last, group_by).await?;
    let text = format_report(&report);
    Ok(Report::new(json!(report), text))
}

fn format_dollars(nano_usd: i64) -> String {
    let val = i128::from(nano_usd);
    let neg = val < 0;
    let abs = val.unsigned_abs();
    let unit = NANO_PER_CENT.unsigned_abs();
    let cents = (abs + unit / 2) / unit;
    if cents == 0 && abs > 0 {
        return if neg { ">-0.01".into() } else { "<0.01".into() };
    }
    let sign = if neg { "-" } else { "" };
    format!("{sign}{}.{:02}", cents / 100, cents % 100)
}

fn format_per_frame(row: &SpendRow) -> String {
    let frames = i64::from(row.frames_done);
    if frames <= 0 {
        return "-".into();
    }
    let per_frame = row.render_cost_nano_usd / frames;
    let neg = per_frame < 0;
    let abs = i128::from(per_frame).unsigned_abs();
    let unit = NANO_PER_TEN_THOUSANDTH.unsigned_abs();
    let scaled = (abs + unit / 2) / unit;
    if scaled == 0 && abs > 0 {
        return if neg {
            ">-0.0001".into()
        } else {
            "<0.0001".into()
        };
    }
    let sign = if neg { "-" } else { "" };
    format!("{sign}{}.{:04}", scaled / 10_000, scaled % 10_000)
}

fn format_limit(label: &str, limit: &PeriodLimit) -> String {
    let lim = i64::from(limit.limit_nano_usd);
    let settled = i64::from(limit.settled_nano_usd);
    let reserved = i64::from(limit.reserved_nano_usd);
    let left = lim.saturating_sub(settled).saturating_sub(reserved);
    let state = if left >= 0 {
        format!("{} left", format_dollars(left))
    } else {
        format!("{} over the limit", format_dollars(left.saturating_neg()))
    };
    format!(
        "{label} ({}): {} spent, {} reserved now, {state} of {}",
        limit.period,
        format_dollars(settled),
        format_dollars(reserved),
        format_dollars(lim),
    )
}

fn group_label(name: &str, group_by: SpendGroup) -> String {
    if !name.is_empty() {
        return printable(name);
    }
    match group_by {
        SpendGroup::Label => "(no label)".into(),
        SpendGroup::Job => "(live sessions)".into(),
        SpendGroup::Session => "(render jobs)".into(),
        _ => "(none)".into(),
    }
}

fn format_table(header: &[&str], rows: &[Vec<String>], text_cols: usize) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.len()).collect();
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(idx) {
                *w = (*w).max(cell.len());
            }
        }
    }
    let mut out = String::new();
    append_table_line(
        &mut out,
        &header.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        &widths,
        text_cols,
    );
    for row in rows {
        out.push('\n');
        append_table_line(&mut out, row, &widths, text_cols);
    }
    out
}

fn append_table_line(out: &mut String, row: &[String], widths: &[usize], text_cols: usize) {
    let mut line = String::new();
    for (idx, cell) in row.iter().enumerate() {
        if idx > 0 {
            line.push_str("  ");
        }
        let width = widths.get(idx).copied().unwrap_or(0);
        if idx < text_cols {
            let _ = write!(line, "{cell:<width$}");
        } else {
            let _ = write!(line, "{cell:>width$}");
        }
    }
    out.push_str(line.trim_end());
}

fn spend_row_cells(name: String, row: &SpendRow) -> Vec<String> {
    vec![
        name,
        format_dollars(row.cost_nano_usd),
        format_dollars(i64::from(row.reserved_nano_usd)),
        i64::from(row.workers).to_string(),
        i64::from(row.frames_done).to_string(),
        format_per_frame(row),
        format_dollars(i64::from(row.lost_work_nano_usd)),
    ]
}

fn format_report(report: &SpendReport) -> String {
    let mut lines = vec![format!(
        "Spend {} to {}, USD, estimate",
        report.first_day, report.last_day
    )];
    if let Some(today) = &report.today {
        lines.push(format_limit("Today", today));
    }
    if let Some(month) = &report.this_month {
        lines.push(format_limit("This month", month));
    }
    if report.rows.is_empty() {
        lines.push(String::new());
        lines.push("No worker was launched in this time.".into());
    } else {
        let group_hdr = report.group_by.to_string();
        let header = [
            group_hdr.as_str(),
            "cost",
            "reserved",
            "workers",
            "frames",
            "per frame",
            "lost work",
        ];
        let mut table_rows: Vec<Vec<String>> = report
            .rows
            .iter()
            .map(|r| spend_row_cells(group_label(&r.group, report.group_by), r))
            .collect();
        table_rows.push(spend_row_cells("total".into(), &report.total));
        lines.push(String::new());
        lines.push(format_table(&header, &table_rows, 1));
        lines.push(String::new());
        lines.push(format!(
            "GPU {}, CPU {}, memory {}. Frames lost: {}.",
            format_dollars(report.total.gpu_nano_usd),
            format_dollars(report.total.cpu_nano_usd),
            format_dollars(report.total.memory_nano_usd),
            i64::from(report.total.frames_lost),
        ));
        let unconfirmed = i64::from(report.total.unconfirmed_nano_usd);
        if unconfirmed > 0 {
            lines.push(format!(
                "{} of the cost is unconfirmed.",
                format_dollars(unconfirmed)
            ));
        }
    }
    if let Some(left) = &report.limits_left {
        lines.push(format!(
            "Limits left: {} day, {} month",
            format_dollars(i64::from(left.day.left_nano_usd)),
            format_dollars(i64::from(left.month.left_nano_usd)),
        ));
    }
    lines.join("\n")
}

fn format_lines(lines: &SpendLines) -> String {
    if lines.entries.is_empty() && lines.corrections.is_empty() {
        return "No ledger entries or corrections in this time.".into();
    }
    let header = ["line", "worker", "day", "pool", "money", "cost"];
    let mut rows = Vec::new();
    for entry in &lines.entries {
        rows.push(vec![
            "entry".into(),
            str_field(entry, "worker_id"),
            str_field(entry, "day"),
            str_field(entry, "pool_id"),
            str_field(entry, "money"),
            cost_field(entry.get("cost")),
        ]);
    }
    for corr in &lines.corrections {
        rows.push(vec![
            "correction".into(),
            str_field(corr, "worker_id"),
            str_field(corr, "day"),
            String::new(),
            String::new(),
            cost_field(corr.get("change")),
        ]);
    }
    format_table(&header, &rows, 5)
}

fn str_field(obj: &Value, key: &str) -> String {
    obj.get(key)
        .and_then(Value::as_str)
        .map_or_else(String::new, printable)
}

fn cost_field(cost: Option<&Value>) -> String {
    let Some(obj) = cost.and_then(Value::as_object) else {
        return "-".into();
    };
    let gpu = obj.get("gpu_nano_usd").and_then(Value::as_i64).unwrap_or(0);
    let cpu = obj.get("cpu_nano_usd").and_then(Value::as_i64).unwrap_or(0);
    let mem = obj
        .get("memory_nano_usd")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    format_dollars(gpu.saturating_add(cpu).saturating_add(mem))
}

fn format_actual(report: &ActualReport) -> String {
    if !report.available {
        let mut out = vec![NO_EXPORT.to_owned()];
        for pool in &report.not_read {
            out.push(format!(
                "AWS's bill is not read yet: pool {pool} is not compared"
            ));
        }
        return out.join("\n");
    }
    let mut lines = vec![format!(
        "Ledger and bill by day of use ({}), USD at list prices",
        report.time_zone
    )];
    let compared: Vec<&ActualRow> = report
        .rows
        .iter()
        .filter(|r| r.ledger_nano_usd.is_some())
        .collect();
    let others: Vec<&ActualRow> = report
        .rows
        .iter()
        .filter(|r| r.ledger_nano_usd.is_none())
        .collect();
    if report.rows.is_empty() {
        lines.push(String::new());
        lines.push(EMPTY_ACTUAL.into());
    }
    if !compared.is_empty() {
        let header = ["day", "pool", "part", "ledger", "bill", "state", "currency"];
        let rows: Vec<Vec<String>> = compared.iter().map(|r| compared_cells(r)).collect();
        lines.push(String::new());
        lines.push(format_table(&header, &rows, 3));
    }
    if !others.is_empty() {
        let header = ["day", "other costs", "bill", "state", "currency"];
        let rows: Vec<Vec<String>> = others.iter().map(|r| other_cells(r)).collect();
        lines.push(String::new());
        lines.push(format_table(&header, &rows, 2));
    }
    append_actual_notes(report, &mut lines);
    lines.join("\n")
}

fn compared_cells(row: &ActualRow) -> Vec<String> {
    vec![
        row.day.clone(),
        row.pool.clone().unwrap_or_default(),
        row.item.clone().unwrap_or_else(|| row.part.to_string()),
        format_dollars(row.ledger_nano_usd.unwrap_or(0)),
        bill_dollars(row),
        bill_state(row),
        bill_amounts(row),
    ]
}

fn other_cells(row: &ActualRow) -> Vec<String> {
    let item = match (&row.pool, &row.item) {
        (Some(pool), Some(item)) => format!("{pool}: {item}"),
        (_, Some(item)) => item.clone(),
        _ => String::new(),
    };
    vec![
        row.day.clone(),
        printable(&item),
        bill_dollars(row),
        bill_state(row),
        bill_amounts(row),
    ]
}

fn bill_dollars(row: &ActualRow) -> String {
    match row.bill_nano_usd {
        None if !row.bill.is_empty() => "not comparable".into(),
        None => "not read".into(),
        Some(n) if !row.bill.is_empty() => format_dollars(n),
        Some(_) => "nothing".into(),
    }
}

fn bill_state(row: &ActualRow) -> String {
    let mut parts = Vec::new();
    if row.gap {
        parts.push("GAP");
    }
    if !row.is_final {
        parts.push("not final");
    }
    if row.project_wide {
        parts.push("project-wide");
    }
    parts.join(", ")
}

fn bill_amounts(row: &ActualRow) -> String {
    row.bill
        .iter()
        .map(|a| match &a.per_usd {
            Some(rate) => format!("{} {} at {rate}", a.list_amount, a.currency),
            None => format!("{} {} not comparable", a.list_amount, a.currency),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn append_actual_notes(report: &ActualReport, lines: &mut Vec<String>) {
    if !report.overdue.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "No final bill is stored for {}.",
            report.overdue.join(", ")
        ));
    }
    if !report.unconfirmed.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "Without a confirmed time, so not compared: {}",
            report.unconfirmed.join(", ")
        ));
    }
    for pool in &report.not_read {
        lines.push(String::new());
        lines.push(format!(
            "AWS's bill is not read yet: pool {pool} is not compared"
        ));
    }
}
