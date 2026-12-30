use crate::wire::ErrorAnswer;
use regex_lite::Regex;
use std::{fmt::Write, sync::LazyLock};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

const REDACTED: &str = "[redacted]";
type Pattern = LazyLock<Result<Regex, regex_lite::Error>>;

static SECRET: Pattern = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)(?:(?:brender_)?api[_-]?key|authorization|signed[_ -]?headers?|x-(?:goog|amz|signed)[\w-]*)["']?\s*[:=]\s*[^\r\n]*"#,
        r"|(?:https?://|br[tw]_|brender_[a-z2-7]{12}_)\S*",
        r"|(?-i:brender_[a-z0-9-]+_\S*)",
        r"|\b[a-z][a-z0-9-]{0,15}_[a-z2-7]{12}_[0-9a-f]{64}\b",
    ))
});
static ESCAPE: Pattern = LazyLock::new(|| {
    Regex::new(
        r"(?:\x1b\[|\u{009b})[0-?]*[ -/]*[@-~]|(?:\x1b\]|\u{009d})[^\x07\x1b\r\n]*(?:\x07|\x1b\\)?",
    )
});

#[must_use]
pub fn printable(text: &str) -> String {
    let Ok(escape) = ESCAPE.as_ref() else {
        return REDACTED.into();
    };
    escape
        .replace_all(text, "")
        .replace("\r\n", "\n")
        .chars()
        .filter(|c| {
            matches!(c, '\n' | '\t')
                || !matches!(
                    c.general_category(),
                    GeneralCategory::Control
                        | GeneralCategory::Format
                        | GeneralCategory::LineSeparator
                        | GeneralCategory::ParagraphSeparator
                )
        })
        .collect()
}

#[must_use]
pub fn redact_text(text: &str) -> String {
    let Ok(secret) = SECRET.as_ref() else {
        return REDACTED.into();
    };
    secret.replace_all(&printable(text), REDACTED).into_owned()
}

#[must_use]
pub fn format_refusal(answer: &ErrorAnswer) -> String {
    const SECONDS_PER_MINUTE: i64 = 60;
    let mut text = format!(
        "[{}] {}",
        redact_text(&answer.code),
        redact_text(&answer.message)
    );
    if let Some(seconds) = answer.possible_seconds {
        let minutes = i64::from(seconds) / SECONDS_PER_MINUTE;
        let _ = write!(
            text,
            " ({seconds} seconds available, {minutes} whole minutes)"
        );
    }
    if let Some(cost) = answer.needed_nano_usd {
        let _ = write!(text, " ({cost} nano-USD needed)");
    }
    if let Some(work) = answer.work {
        let _ = write!(text, " ({work} work items)");
    }
    text
}
