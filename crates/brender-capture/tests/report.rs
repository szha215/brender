#![forbid(unsafe_code)]

use std::error::Error;

use brender_capture::{CUT_MARKER, CaptureError, KEPT_BYTES, RingTail, decode_report};

type Test = Result<(), Box<dyn Error>>;

#[test]
fn report_rejects_incomplete_headers_and_oversized_tails() {
    assert!(matches!(
        decode_report(&[0; 7]),
        Err(CaptureError::ShortReport)
    ));
    assert!(matches!(
        decode_report(&vec![0; 240_013]),
        Err(CaptureError::OversizedReport)
    ));
    for limit in [0, 240_005] {
        assert!(matches!(
            RingTail::new(limit),
            Err(CaptureError::InvalidLimit)
        ));
    }
}

#[test]
fn exact_character_limit_and_one_more_within_the_byte_limit() -> Test {
    let suffix = "界".repeat(60_000);
    let mut report = 180_000_u64.to_be_bytes().to_vec();
    report.extend_from_slice(suffix.as_bytes());
    let exact = decode_report(&report)?;
    assert!(!exact.truncated);
    assert_eq!(exact.text, suffix);

    let mut report = 180_001_u64.to_be_bytes().to_vec();
    report.push(b'x');
    report.extend_from_slice(suffix.as_bytes());
    let cut = decode_report(&report)?;
    assert!(cut.truncated);
    assert_eq!(
        cut.text,
        format!("(cut: only the last 60000 characters are here)\n{suffix}")
    );
    Ok(())
}

#[test]
fn split_scalars_at_both_ring_edges_preserve_the_last_sixty_thousand() -> Test {
    let suffix = format!("{}界", "🦀".repeat(59_999));
    let input = format!("界🦀🦀{suffix}");
    let mut tail = RingTail::new(KEPT_BYTES)?;
    for chunk in input.as_bytes().chunks(4093) {
        tail.push(chunk);
    }
    let mut report = Vec::new();
    tail.write_report(&mut report)?;
    assert_eq!(report.len(), 240_012);
    let output = decode_report(&report)?;
    assert!(output.truncated);
    assert_eq!(output.total_bytes, 240_010);
    assert_eq!(output.text, format!("{CUT_MARKER}{suffix}"));
    Ok(())
}

#[test]
fn short_byte_window_marks_loss_even_with_few_decoded_characters() -> Test {
    let mut tail = RingTail::new(5)?;
    tail.push(b"very long chunk\xffab");
    tail.push(b"\xe2\x82");
    let mut report = Vec::new();
    tail.write_report(&mut report)?;
    assert_eq!(report, b"\0\0\0\0\0\0\0\x14\xffab\xe2\x82");
    let output = decode_report(&report)?;
    assert!(output.truncated);
    assert_eq!(output.text, format!("{CUT_MARKER}�ab�"));
    Ok(())
}
