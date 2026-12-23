//! Property-based adversarial tests for `SseParser` and `InlineThinkSplitter`.

use proptest::prelude::*;
use shale_providers::sse::{SseEvent, SseParser, ThinkSegment, ThinkTagSplitter};

fn parse_with_splits(bytes: &[u8], split_sizes: &[usize]) -> Result<Vec<SseEvent>, String> {
    let mut parser = SseParser::new();
    let mut out = Vec::new();
    let mut offset = 0usize;
    let mut idx = 0usize;
    while offset < bytes.len() {
        let step = split_sizes
            .get(idx)
            .copied()
            .unwrap_or(1)
            .clamp(1, bytes.len() - offset);
        idx += 1;
        match parser.push(&bytes[offset..offset + step]) {
            Ok(mut evs) => out.append(&mut evs),
            Err(e) => return Err(e.to_string()),
        }
        offset += step;
    }
    match parser.finish() {
        Ok(Some(ev)) => out.push(ev),
        Ok(None) => {}
        Err(e) => return Err(e.to_string()),
    }
    Ok(out)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn sse_parser_never_panics_and_is_chunk_boundary_invariant(
        lines in prop::collection::vec(
            prop_oneof![
                Just("data: hello\n".to_owned()),
                Just("data: {\"delta\":\"🦀🚀\"}\r\n".to_owned()),
                Just("event: content_block_delta\n".to_owned()),
                Just(": keep-alive comment\n".to_owned()),
                Just("\n".to_owned()),
                Just("\r\n".to_owned()),
                ".{0,48}".prop_map(|s| format!("data: {s}\n")),
            ],
            0..40
        ),
        splits in prop::collection::vec(1usize..17, 1..64)
    ) {
        let payload = lines.concat();
        let whole = parse_with_splits(payload.as_bytes(), &[payload.len().max(1)]);
        let chunked = parse_with_splits(payload.as_bytes(), &splits);
        prop_assert_eq!(whole, chunked);
    }

    #[test]
    fn sse_parser_handles_arbitrary_raw_bytes_without_panicking(
        raw in prop::collection::vec(any::<u8>(), 0..512),
        splits in prop::collection::vec(1usize..32, 1..32)
    ) {
        let _ = parse_with_splits(&raw, &splits);
    }

    #[test]
    fn inline_think_splitter_preserves_utf8_and_is_chunk_invariant(
        parts in prop::collection::vec(
            prop_oneof![
                Just("<think>".to_owned()),
                Just("</think>".to_owned()),
                Just("<th".to_owned()),
                Just("ink>".to_owned()),
                Just("\n".to_owned()),
                Just("```\n".to_owned()),
                Just("hello 🦀 ".to_owned()),
                ".{0,32}",
            ],
            0..30
        )
    ) {
        let full = parts.concat();
        let mut single = ThinkTagSplitter::new();
        let mut single_out = Vec::new();
        single.push(&full, &mut single_out);
        single.finish(&mut single_out);

        let mut incremental = ThinkTagSplitter::new();
        let mut inc_out = Vec::new();
        for p in &parts {
            incremental.push(p, &mut inc_out);
        }
        incremental.finish(&mut inc_out);

        let flatten = |segs: Vec<ThinkSegment>| -> (String, String) {
            let mut text = String::new();
            let mut think = None;
            for s in segs {
                match s {
                    ThinkSegment::Text(c) => text.push_str(&c),
                    ThinkSegment::Reasoning(r) => {
                        think.get_or_insert_with(String::new).push_str(&r);
                    }
                    ThinkSegment::TextWasReasoning => {
                        shale_core::move_text_to_reasoning(&mut text, &mut think, 0);
                    }
                }
            }
            (text, think.unwrap_or_default())
        };

        prop_assert_eq!(flatten(single_out), flatten(inc_out));
    }
}
