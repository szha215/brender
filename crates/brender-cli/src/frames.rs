use std::str::FromStr;

use brender_protocol::types::FrameNumber;

const MAX_FRAMES_PER_JOB: usize = 20_000;

#[derive(Clone, Debug, PartialEq)]
pub struct Frames(pub Vec<FrameNumber>);

impl FromStr for Frames {
    type Err = String;

    fn from_str(spec: &str) -> Result<Self, Self::Err> {
        let mut ranges = Vec::new();
        for part in spec.split(',') {
            let (start, end) = part.split_once('-').unwrap_or((part, part));
            let parse = |text: &str| {
                if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(format!("'{part}' is not a frame or a range"));
                }
                text.parse::<FrameNumber>()
                    .map(i64::from)
                    .map_err(|_| format!("'{part}' is outside the supported frame range"))
            };
            let (first, last) = (parse(start)?, parse(end)?);
            if first > last {
                return Err(format!("inverted frame range '{part}'"));
            }
            ranges.push((first, last));
        }
        ranges.sort_unstable();
        let mut count = 0;
        let mut next = 0;
        for (first, last) in &mut ranges {
            *first = (*first).max(next);
            next = next.max(*last + 1);
            count += usize::try_from(next - *first).map_err(|_| "invalid range")?;
            if count > MAX_FRAMES_PER_JOB {
                return Err(format!("at most {MAX_FRAMES_PER_JOB} frames per job"));
            }
        }
        let mut frames = Vec::with_capacity(count);
        for (first, last) in ranges {
            for number in first..=last {
                frames.push(FrameNumber::try_from(number)?);
            }
        }
        Ok(Self(frames))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_sorted_unique_and_inclusive() -> Result<(), String> {
        for (spec, expected) in [
            ("1", vec![1]),
            ("0-2", vec![0, 1, 2]),
            ("8,1,3,5-8,6,1", vec![1, 3, 5, 6, 7, 8]),
            ("1048574", vec![1_048_574]),
        ] {
            let frames = spec.parse::<Frames>()?;
            assert_eq!(
                frames.0.into_iter().map(i64::from).collect::<Vec<_>>(),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn frame_limit_counts_the_union_before_expansion() -> Result<(), String> {
        let frames = "0-19999,1-100,50-19999".parse::<Frames>()?;
        assert_eq!(frames.0.len(), 20_000);
        for spec in ["0-1048574", "0-9999,20000-30000"] {
            assert_eq!(
                spec.parse::<Frames>(),
                Err("at most 20000 frames per job".into())
            );
        }
        Ok(())
    }

    #[test]
    fn invalid_ranges_report_the_offending_part() {
        for (spec, error) in [
            ("", "'' is not a frame or a range"),
            ("1,,2", "'' is not a frame or a range"),
            ("+1", "'+1' is not a frame or a range"),
            ("1,4-3", "inverted frame range '4-3'"),
            ("1-2-3", "'1-2-3' is not a frame or a range"),
            ("1-", "'1-' is not a frame or a range"),
            ("abc", "'abc' is not a frame or a range"),
            ("1048575", "'1048575' is outside the supported frame range"),
        ] {
            assert_eq!(spec.parse::<Frames>(), Err(error.to_owned()));
        }
    }
}
