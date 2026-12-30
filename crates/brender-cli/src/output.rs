use std::{
    io::{self, Write},
    process::ExitCode,
};

use brender_client::{ClientError, ErrorClass};
use brender_protocol::redact::{format_refusal, printable, redact_text};
use brender_protocol::{client::WorkCost, types::NanoUsd};
use serde_json::{Value, json};

use crate::{Result, args::Output};

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Exit {
    Done = 0,
    Failed = 1,
    Unavailable = 2,
    Usage = 3,
    Unknown = 5,
    Interrupted = 130,
    Terminated = 143,
}

impl From<ErrorClass> for Exit {
    fn from(class: ErrorClass) -> Self {
        match class {
            ErrorClass::Failed => Self::Failed,
            ErrorClass::TransientUnavailable => Self::Unavailable,
            ErrorClass::AuthOrConfig => Self::Usage,
            ErrorClass::OutcomeUnknown => Self::Unknown,
        }
    }
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        Self::from(exit as u8)
    }
}

#[derive(Clone, Copy)]
pub enum Recovery<'a> {
    Creation(&'a str),
    Command(&'a str),
}

pub struct Report {
    pub data: Value,
    pub init_origin: Option<String>,
    pub text: String,
    pub exit: Exit,
    pub diagnostics: Vec<String>,
}

impl Report {
    pub fn insert(&mut self, key: &str, value: Value) -> Result<()> {
        self.data
            .as_object_mut()
            .ok_or(ClientError::Json)?
            .insert(key.into(), value);
        Ok(())
    }

    pub fn new(data: Value, text: String) -> Self {
        Self {
            data,
            init_origin: None,
            text,
            exit: Exit::Done,
            diagnostics: Vec::new(),
        }
    }

    pub fn problem(exit: Exit, code: &str, message: &str) -> Self {
        Self {
            data: json!({"error":{"code":code,"message":message}}),
            init_origin: None,
            text: String::new(),
            exit,
            diagnostics: vec![format!("brender: {message}")],
        }
    }

    fn failure(error: &ClientError) -> Self {
        let exit = error.class().into();
        if let ClientError::Refused(answer) = error {
            let detail = format_refusal(answer);
            return Self {
                data: json!({"error":{
                    "code":answer.code, "message":answer.message, "detail":detail,
                    "possible_seconds":answer.possible_seconds,
                    "needed_nano_usd":answer.needed_nano_usd, "work":answer.work
                }}),
                init_origin: None,
                text: String::new(),
                diagnostics: vec![format!("brender: {detail}")],
                exit,
            };
        }
        let code = match error.class() {
            ErrorClass::OutcomeUnknown => "outcome_unknown",
            ErrorClass::TransientUnavailable => "unavailable",
            ErrorClass::AuthOrConfig => "auth_or_config",
            ErrorClass::Failed => "client_error",
        };
        Self::problem(exit, code, &error.to_string())
    }

    pub fn resume(error: &ClientError, hint: &str, ids: &[(&str, &str)]) -> Self {
        let mut report = Self::failure(error);
        if let Some(fields) = report.data.get_mut("error").and_then(Value::as_object_mut) {
            fields.insert("recovery".into(), json!(hint));
            for &(name, id) in ids {
                fields.insert(name.into(), json!(id));
            }
        }
        report
            .diagnostics
            .push(format!("brender: resume with {hint}"));
        report
    }

    pub fn mutation_error(error: &ClientError, recovery: Recovery<'_>) -> Self {
        let mut report = Self::failure(error);
        if error.is_outcome_unknown() {
            let (field, flag, key) = match recovery {
                Recovery::Creation(key) => ("idempotency_key", "--idempotency-key", key),
                Recovery::Command(id) => ("command_id", "--id", id),
            };
            if let Some(fields) = report.data.get_mut("error").and_then(Value::as_object_mut) {
                fields.insert(field.into(), json!(key));
            }
            report
                .diagnostics
                .push(format!("brender: retry with {flag} {key}"));
        }
        report
    }
}

pub fn usd(value: NanoUsd) -> String {
    dollars(i128::from(i64::from(value)))
}

fn dollars(nanos: i128) -> String {
    const UNIT: i128 = 1_000_000_000;
    format!("${}.{:09}", nanos / UNIT, nanos % UNIT)
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

pub fn cost(value: &WorkCost, active: bool) -> String {
    let mut text = match value.unsettled_estimate_nano_usd {
        Some(estimate) => {
            let total =
                i128::from(i64::from(value.settled_nano_usd)) + i128::from(i64::from(estimate));
            format!("{} estimated", dollars(total))
        }
        None => format!("{} settled", usd(value.settled_nano_usd)),
    };
    if active {
        use std::fmt::Write;
        let _ = write!(text, ", {} reserved", usd(value.reserved_nano_usd));
    }
    text
}

pub fn diagnostic(text: &str) {
    let _ = writeln!(io::stderr().lock(), "{}", redact_text(&printable(text)));
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    Single,
    Stream,
}

impl Output {
    pub fn progress(&self, message: &str) {
        if !self.quiet && !self.json && !self.compact {
            diagnostic(message);
        }
    }

    pub fn prepare_json(&self, data: &mut Value) {
        match data {
            Value::Object(fields) => {
                if self.compact {
                    fields.retain(|_, v| !v.is_null());
                }
                for value in fields.values_mut() {
                    self.prepare_json(value);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| self.prepare_json(v)),
            Value::String(text) => *text = redact_text(text),
            _ => {}
        }
    }

    pub fn finish(&self, result: Result<Option<Report>>, mode: OutputMode) -> ExitCode {
        let mut report = match result {
            Ok(Some(report)) => report,
            Ok(None) => return Exit::Done.into(),
            Err(error) => Report::failure(&error),
        };
        for message in &report.diagnostics {
            diagnostic(message);
        }
        let text = if self.compact || self.json {
            self.prepare_json(&mut report.data);
            if let Some(origin) = report.init_origin
                && let Some(fields) = report.data.as_object_mut()
            {
                fields.insert("api_url".into(), json!(origin));
            }
            if self.compact || mode == OutputMode::Stream {
                report.data.to_string()
            } else {
                format!("{:#}", report.data)
            }
        } else {
            redact_text(&report.text)
        };
        if !text.is_empty()
            && writeln!(io::stdout().lock(), "{text}").is_err()
            && report.exit == Exit::Done
        {
            return Exit::Failed.into();
        }
        report.exit.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_fields_named_api_url_are_redacted_at_every_depth() {
        let output = Output {
            json: true,
            compact: false,
            quiet: false,
        };
        let url = "https://example.com/?signature=secret";
        let mut data = json!({"api_url":url,"items":[{"api_url":url}]});
        output.prepare_json(&mut data);
        assert_eq!(
            data,
            json!({"api_url":"[redacted]","items":[{"api_url":"[redacted]"}]})
        );
    }
}
