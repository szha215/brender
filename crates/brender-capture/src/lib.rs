#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::io::{self, Write};
use std::process::ExitStatus;
use std::time::Duration;

mod relay;
mod session;

pub use relay::relay_streams;
pub use session::CaptureSession;

pub const MAX_CHARACTERS: usize = 60_000;
pub const KEPT_BYTES: usize = 4 * MAX_CHARACTERS + 4;
pub const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
pub const CUT_MARKER: &str = "(cut: only the last 60000 characters are here)\n";

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("missing capture byte count")]
    ShortReport,
    #[error("capture tail exceeds {KEPT_BYTES} bytes")]
    OversizedReport,
    #[error("kept bytes must be in 1..={KEPT_BYTES}")]
    InvalidLimit,
    #[error("expected capture helper PID {expected}, received PID {actual}")]
    PeerMismatch { expected: u32, actual: u32 },
    #[error("capture helper exited before connecting ({0})")]
    HelperExited(ExitStatus),
    #[error("capture helper timed out")]
    HelperTimeout,
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub struct CapturedOutput {
    pub text: String,
    pub truncated: bool,
    pub total_bytes: u64,
}

#[must_use]
pub fn bounded_tail(text: &str) -> &str {
    let start = text
        .char_indices()
        .rev()
        .nth(MAX_CHARACTERS - 1)
        .map_or(0, |(i, _)| i);
    text.split_at(start).1
}

pub fn decode_report(report: &[u8]) -> Result<CapturedOutput, CaptureError> {
    let (count, tail) = report
        .split_first_chunk::<8>()
        .ok_or(CaptureError::ShortReport)?;
    if tail.len() > KEPT_BYTES {
        return Err(CaptureError::OversizedReport);
    }
    let total_bytes = u64::from_be_bytes(*count);
    let text = String::from_utf8_lossy(tail);
    let suffix = bounded_tail(&text);
    let truncated = total_bytes > tail.len() as u64 || suffix.len() < text.len();
    let text = if truncated {
        format!("{CUT_MARKER}{suffix}")
    } else {
        text.into_owned()
    };
    Ok(CapturedOutput {
        text,
        truncated,
        total_bytes,
    })
}

pub struct RingTail {
    bytes: VecDeque<u8>,
    limit: usize,
    total: u64,
}

impl Default for RingTail {
    fn default() -> Self {
        Self::with_limit(KEPT_BYTES)
    }
}

impl RingTail {
    pub fn new(kept_bytes: usize) -> Result<Self, CaptureError> {
        if !(1..=KEPT_BYTES).contains(&kept_bytes) {
            return Err(CaptureError::InvalidLimit);
        }
        Ok(Self::with_limit(kept_bytes))
    }

    fn with_limit(limit: usize) -> Self {
        Self {
            bytes: VecDeque::with_capacity(limit),
            limit,
            total: 0,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        self.total = self.total.saturating_add(chunk.len() as u64);
        let (_, suffix) = chunk.split_at(chunk.len().saturating_sub(self.limit));
        let excess = (self.bytes.len() + suffix.len()).saturating_sub(self.limit);
        self.bytes.drain(..excess);
        self.bytes.extend(suffix);
    }

    pub fn write_report(&self, mut link: impl Write) -> io::Result<()> {
        let (first, second) = self.bytes.as_slices();
        link.write_all(&self.total.to_be_bytes())?;
        link.write_all(first)?;
        link.write_all(second)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_floods_keep_capacity_fixed_and_saturate_the_wire_count() -> Result<(), CaptureError>
    {
        let mut ring = RingTail::new(7)?;
        ring.total = u64::MAX - 100;
        let capacity = ring.bytes.capacity();
        let chunk = vec![0xff; 65_536];
        for _ in 0..100 {
            ring.push(&chunk);
            ring.push(b"end");
            assert_eq!(ring.bytes.capacity(), capacity);
        }
        let mut report = Vec::new();
        ring.write_report(&mut report)?;
        assert_eq!(
            report,
            [u64::MAX.to_be_bytes().as_slice(), b"\xff\xff\xff\xffend"].concat()
        );
        Ok(())
    }
}
