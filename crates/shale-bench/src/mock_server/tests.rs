use std::time::Duration;

use crate::seed::DEFAULT_SEED;

use super::MockFaultInjection;
use super::chat::compute_token_emit_offsets;
use super::client::IncrementalSseParser;

#[test]
fn incremental_sse_parser_handles_split_multibyte_utf8_and_crlf() {
    let mut parser = IncrementalSseParser::new();
    let raw = "\u{FEFF}: OPENROUTER PROCESSING\r\ndata: {\"delta\":\"320 µs — 🦀 ✓\"}\r\n\r\ndata: [DONE]\n\n";
    let bytes = raw.as_bytes();

    let mut events = Vec::new();
    // Feed 1 byte at a time to split every multi-byte UTF-8 sequence across chunks!
    for b in bytes {
        let mut chunk_events = parser
            .push_bytes(std::slice::from_ref(b))
            .expect("valid line decode");
        events.append(&mut chunk_events);
    }
    events.extend(parser.finish_eof().expect("eof decode"));

    assert_eq!(
        events,
        vec![
            "{\"delta\":\"320 µs — 🦀 ✓\"}".to_owned(),
            "[DONE]".to_owned()
        ]
    );
}

#[test]
fn burst_jitter_schedule_is_deterministic_monotonic_and_groups_intra_burst_tokens() {
    let a = compute_token_emit_offsets(200, 80.0, 3, 0.35, DEFAULT_SEED, "shale-mock-alpha");
    let b = compute_token_emit_offsets(200, 80.0, 3, 0.35, DEFAULT_SEED, "shale-mock-alpha");
    assert_eq!(a, b);
    assert_eq!(a.len(), 200);
    assert_eq!(a[0], Duration::ZERO);

    let mut intra_burst_pairs = 0usize;
    for w in a.windows(2) {
        assert!(w[1] >= w[0], "schedule must be monotonic");
        if w[1].saturating_sub(w[0]) < Duration::from_millis(4) {
            intra_burst_pairs += 1;
        }
    }
    assert!(
        intra_burst_pairs >= 80,
        "expected multi-token bursts (< 4ms intra-burst gap) for 8ms coalescing, got {intra_burst_pairs}"
    );

    // Average rate across 200 tokens at 80 tok/s should stay near 2.5 seconds.
    let total_secs = a.last().copied().unwrap_or(Duration::ZERO).as_secs_f64();
    assert!(
        (2.0..=3.0).contains(&total_secs),
        "expected ~2.5s total duration at 80 tok/s, got {total_secs:.3}s"
    );
}

#[test]
fn parses_mock_fault_injection_flags() {
    assert_eq!(
        MockFaultInjection::parse("none").expect("none"),
        MockFaultInjection::None
    );
    assert_eq!(
        MockFaultInjection::parse("http-429").expect("429"),
        MockFaultInjection::Http429
    );
    assert_eq!(
        MockFaultInjection::parse("http-500").expect("500"),
        MockFaultInjection::Http500
    );
    assert_eq!(
        MockFaultInjection::parse("truncate-after=12").expect("truncate"),
        MockFaultInjection::TruncateAfter { after_tokens: 12 }
    );
    assert!(MockFaultInjection::parse("bogus").is_err());
}
