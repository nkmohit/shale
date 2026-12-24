//! Invariants that every decoded provider stream must satisfy.
//!
//! Shared by `tests/proptest_stream_decoders.rs` and, through `#[path]`, by the
//! `fuzz/` crate, so both check exactly the same properties.

use std::collections::HashMap;

use serde_json::Value;
use shale_core::provider::ProviderKind;
use shale_providers::fuzzing::{fuzz_decode_stream, fuzz_drive_stream};
use shale_providers::{
    FinishReason, MAX_TOOL_CALL_ARG_BYTES, MAX_TOOL_CALLS_PER_TURN, SseEvent, StreamPart,
};

/// Prefix of the ids that decoders mint for calls that arrive without one.
const SYNTHETIC_CALL_PREFIX: &str = "shale_call_";

/// Upper bound on how much a parsed argument object can grow when it is
/// serialized again. The cap applies to the received text, and `serde_json`
/// writes short exponents in full (`1e15` becomes `1000000000000000.0`).
const MAX_REENCODING_GROWTH: usize = 5;

/// Start of what the driver adds to the error of a stream that ended early,
/// before any output.
const NO_REPLY_EXPLANATION: &str = ". No reply had arrived yet.";

/// Decodes `events` for `kind`, checks all invariants, and returns the parts
/// or the error text.
pub fn check_stream(kind: ProviderKind, events: &[SseEvent]) -> Result<Vec<StreamPart>, String> {
    let direct = fuzz_decode_stream(kind, events)
        .map(|mut parts| {
            // The driver passes these on only while nothing else arrives.
            parts.retain(|part| !matches!(part, StreamPart::Progress));
            normalize_synthetic_ids(parts)
        })
        .map_err(|e| e.to_string());

    // The same events must decode identically whether each one arrives in its
    // own network read or all of them arrive in a single read.
    let frames: Vec<Vec<u8>> = events.iter().map(frame).collect();
    let batched = vec![frames.concat()];
    let (single_parts, single_error) = fuzz_drive_stream(kind, frames);
    let (batched_parts, batched_error) = fuzz_drive_stream(kind, batched);
    let single_parts = normalize_synthetic_ids(single_parts);
    let batched_parts = normalize_synthetic_ids(batched_parts);
    let single_error = single_error.map(|e| e.to_string());
    let batched_error = batched_error.map(|e| e.to_string());
    assert_eq!(
        single_parts, batched_parts,
        "{kind:?}: parts depend on how events were batched"
    );
    assert_eq!(
        single_error, batched_error,
        "{kind:?}: error depends on how events were batched"
    );

    // Parts emitted before a mid-stream error reach the user too, so they are
    // held to the same limits as a successful stream.
    check_parts(kind, &single_parts);
    match &direct {
        Ok(parts) => {
            assert_eq!(
                single_error, None,
                "{kind:?}: driver failed, decoder did not"
            );
            assert_eq!(
                parts, &single_parts,
                "{kind:?}: driver and decoder disagree"
            );
            assert!(
                matches!(parts.last(), Some(StreamPart::Finish(_))),
                "{kind:?}: successful stream does not end with Finish"
            );
        }
        Err(error) => {
            // The driver adds an explanation if the stream broke off early.
            let explanation = single_error.as_ref().and_then(|e| e.strip_prefix(error));
            assert!(
                explanation.is_some_and(|e| e.is_empty() || e.starts_with(NO_REPLY_EXPLANATION)),
                "{kind:?}: driver and decoder report different errors: {single_error:?}, {error:?}"
            );
            assert!(
                !single_parts
                    .iter()
                    .any(|p| matches!(p, StreamPart::Finish(_))),
                "{kind:?}: failed stream also reported Finish"
            );
        }
    }
    direct
}

/// Serializes one event as an SSE frame.
///
/// `data` must not contain a carriage return, which SSE treats as a line break.
fn frame(event: &SseEvent) -> Vec<u8> {
    let mut out = String::new();
    if let Some(name) = &event.event {
        out.push_str("event: ");
        out.push_str(name);
        out.push('\n');
    }
    for line in event.data.split('\n') {
        out.push_str("data: ");
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
    out.into_bytes()
}

fn check_parts(kind: ProviderKind, parts: &[StreamPart]) {
    let mut tool_calls = 0usize;
    let mut usages = 0usize;
    for (position, part) in parts.iter().enumerate() {
        match part {
            StreamPart::Text(text) | StreamPart::Reasoning(text) | StreamPart::Refusal(text) => {
                assert!(!text.is_empty(), "{kind:?}: empty text part");
            }
            StreamPart::TextWasReasoning => assert!(
                !parts[..position].iter().any(|p| matches!(
                    p,
                    StreamPart::TextWasReasoning
                        | StreamPart::Reasoning(_)
                        | StreamPart::ToolCall { .. }
                )),
                "{kind:?}: TextWasReasoning is repeated or late"
            ),
            StreamPart::ToolCall {
                provider_call_id,
                arguments,
                ..
            } => {
                tool_calls += 1;
                assert!(
                    !provider_call_id.is_empty(),
                    "{kind:?}: tool call without an id"
                );
                if let Some(raw) = arguments.as_str() {
                    assert!(
                        raw.len() <= MAX_TOOL_CALL_ARG_BYTES,
                        "{kind:?}: raw arguments exceed the cap: {} bytes",
                        raw.len()
                    );
                } else {
                    assert!(
                        arguments.is_object(),
                        "{kind:?}: arguments are neither an object nor raw text"
                    );
                    let encoded = arguments.to_string().len();
                    assert!(
                        encoded <= MAX_TOOL_CALL_ARG_BYTES * MAX_REENCODING_GROWTH,
                        "{kind:?}: parsed arguments exceed the cap: {encoded} bytes"
                    );
                }
            }
            StreamPart::Image(_) => panic!("{kind:?}: unexpected image"),
            StreamPart::Progress => {}
            StreamPart::WebResults | StreamPart::WebCitation(_) => {
                assert_eq!(kind, ProviderKind::Anthropic, "unexpected web result");
            }
            StreamPart::ReplayState {
                provider_call_id: key,
                ..
            } => assert!(
                parts[..position].iter().any(|p| matches!(
                    p,
                    StreamPart::ToolCall { provider_call_id, .. } if provider_call_id == key
                )),
                "{kind:?}: replay state for an unknown tool call"
            ),
            StreamPart::Usage(_) => usages += 1,
            StreamPart::Finish(reason) => {
                assert_eq!(
                    position + 1,
                    parts.len(),
                    "{kind:?}: Finish is not the last part"
                );
                if *reason == FinishReason::Stop {
                    assert_eq!(
                        tool_calls, 0,
                        "{kind:?}: tool calls finished with a plain stop"
                    );
                }
            }
        }
    }
    assert!(
        tool_calls <= MAX_TOOL_CALLS_PER_TURN,
        "{kind:?}: {tool_calls} tool calls exceed the per-turn cap"
    );
    assert!(usages <= 1, "{kind:?}: {usages} usage parts");
}

/// Replaces minted call ids, which are unique per run, with the position of
/// their call. Replay state repeats the ids, both as its key and inside it.
fn normalize_synthetic_ids(mut parts: Vec<StreamPart>) -> Vec<StreamPart> {
    let mut stable_ids = HashMap::new();
    for (position, part) in parts.iter_mut().enumerate() {
        match part {
            StreamPart::ToolCall {
                provider_call_id, ..
            } if provider_call_id.starts_with(SYNTHETIC_CALL_PREFIX) => {
                let stable = format!("{SYNTHETIC_CALL_PREFIX}{position}");
                let minted = std::mem::replace(provider_call_id, stable.clone());
                stable_ids.insert(minted, stable);
            }
            StreamPart::ReplayState {
                provider_call_id,
                state,
            } => {
                if let Some(stable) = stable_ids.get(provider_call_id) {
                    provider_call_id.clone_from(stable);
                }
                replace_ids(state, &stable_ids);
            }
            _ => {}
        }
    }
    parts
}

fn replace_ids(value: &mut Value, stable_ids: &HashMap<String, String>) {
    match value {
        Value::String(text) => {
            if let Some(stable) = stable_ids.get(text) {
                text.clone_from(stable);
            }
        }
        Value::Array(items) => {
            for item in items {
                replace_ids(item, stable_ids);
            }
        }
        Value::Object(fields) => {
            for field in fields.values_mut() {
                replace_ids(field, stable_ids);
            }
        }
        _ => {}
    }
}
