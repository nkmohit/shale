//! Property tests for the OpenAI-compatible, Anthropic, and Gemini stream
//! decoders, which turn untrusted SSE event JSON into [`StreamPart`]s.

#![allow(clippy::expect_used, clippy::unwrap_used)]

#[path = "support/stream_oracle.rs"]
mod stream_oracle;

use proptest::prelude::*;
use serde_json::{Value, json};
use shale_core::provider::ProviderKind;
use shale_providers::{
    FinishReason, MAX_TOOL_CALL_ARG_BYTES, MAX_TOOL_CALLS_PER_TURN, SseEvent, StreamPart,
};

use stream_oracle::check_stream;

fn event(data: impl Into<String>) -> SseEvent {
    SseEvent {
        data: data.into(),
        ..SseEvent::default()
    }
}

fn json_events(values: &[Value]) -> Vec<SseEvent> {
    values.iter().map(|v| event(v.to_string())).collect()
}

/// `(id, name, arguments)` of every tool call, in emission order.
fn tool_calls(parts: &[StreamPart]) -> Vec<(String, String, Value)> {
    parts
        .iter()
        .filter_map(|part| match part {
            StreamPart::ToolCall {
                provider_call_id,
                name,
                arguments,
                ..
            } => Some((provider_call_id.clone(), name.clone(), arguments.clone())),
            _ => None,
        })
        .collect()
}

fn visible_text(parts: &[StreamPart]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            StreamPart::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn openai_tool_delta(call: Value) -> Value {
    json!({ "choices": [{ "delta": { "tool_calls": [call] } }] })
}

fn openai_finish(reason: &str) -> Value {
    json!({ "choices": [{ "delta": {}, "finish_reason": reason }] })
}

/// Arguments plus the sizes of the fragments they are streamed in.
#[derive(Debug, Clone)]
struct PlannedCall {
    arguments: Value,
    fragments: Vec<String>,
}

fn planned_call() -> impl Strategy<Value = PlannedCall> {
    (
        prop::collection::btree_map("[a-z]{1,6}", ".{0,12}", 0..4),
        prop::collection::vec(1usize..9, 1..12),
    )
        .prop_map(|(fields, sizes)| {
            let arguments = json!(fields);
            let mut chars = arguments.to_string().chars().collect::<Vec<_>>();
            let mut fragments = Vec::new();
            for size in sizes {
                if chars.is_empty() {
                    break;
                }
                let rest = chars.split_off(size.min(chars.len()));
                fragments.push(chars.into_iter().collect());
                chars = rest;
            }
            if !chars.is_empty() {
                fragments.push(chars.into_iter().collect());
            }
            PlannedCall {
                arguments,
                fragments,
            }
        })
}

/// Interleaves the fragments of all calls, driven by `picks`. Yields
/// `(call, fragment)` positions; fragments of one call stay in order.
fn interleave(calls: &[PlannedCall], picks: &[usize]) -> Vec<(usize, usize)> {
    let mut next = vec![0usize; calls.len()];
    let mut order = Vec::new();
    let mut picks = picks.iter().cycle();
    loop {
        let open: Vec<usize> = (0..calls.len())
            .filter(|&c| next[c] < calls[c].fragments.len())
            .collect();
        if open.is_empty() {
            return order;
        }
        let call = open[picks.next().copied().unwrap_or(0) % open.len()];
        order.push((call, next[call]));
        next[call] += 1;
    }
}

fn small_index() -> impl Strategy<Value = Value> {
    prop_oneof![
        4 => (0u64..4).prop_map(|n| json!(n)),
        1 => Just(Value::Null),
        1 => Just(json!(u64::MAX)),
    ]
}

fn short_id() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        Just(json!("")),
        Just(json!("a")),
        Just(json!("b")),
        Just(json!("c")),
    ]
}

fn argument_text() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        Just("{".to_owned()),
        Just("}".to_owned()),
        Just("{\"k\":".to_owned()),
        Just("1e15}".to_owned()),
        Just("{\"k\":[1,\"\\u0000\"]}".to_owned()),
        Just("[]".to_owned()),
        ".{0,12}",
    ]
}

fn openai_event() -> impl Strategy<Value = String> {
    let tool = (
        small_index(),
        short_id(),
        prop_oneof![Just(""), Just("read"), Just("write")],
        argument_text(),
    )
        .prop_map(|(index, id, name, arguments)| {
            json!({
                "index": index,
                "id": id,
                "function": { "name": name, "arguments": arguments },
            })
        });
    prop_oneof![
        6 => prop::collection::vec(tool, 0..4)
            .prop_map(|calls| json!({ "choices": [{ "delta": { "tool_calls": calls } }] }).to_string()),
        2 => prop_oneof![
            Just("<think>".to_owned()),
            Just("</think>".to_owned()),
            Just("Done.</think>\n".to_owned()),
            ".{0,8}",
        ]
        .prop_map(|t| json!({ "choices": [{ "delta": { "content": t } }] }).to_string()),
        1 => ".{0,8}"
            .prop_map(|t| json!({ "choices": [{ "delta": { "reasoning_content": t } }] }).to_string()),
        2 => prop_oneof![
            Just("stop"),
            Just("length"),
            Just("tool_calls"),
            Just("content_filter"),
            Just("error"),
            Just("vendor_specific"),
        ]
        .prop_map(|r| openai_finish(r).to_string()),
        1 => any::<u64>().prop_map(|n| {
            json!({ "choices": [], "usage": { "prompt_tokens": n, "completion_tokens": n } })
                .to_string()
        }),
        1 => Just("[DONE]".to_owned()),
    ]
}

fn anthropic_event() -> impl Strategy<Value = String> {
    let block = prop_oneof![
        Just(json!({ "type": "text", "text": "t" })),
        Just(json!({ "type": "thinking", "thinking": "p", "signature": "s" })),
        Just(json!({ "type": "redacted_thinking", "data": "d" })),
        Just(json!({ "type": "tool_use", "id": "toolu", "name": "read", "input": {} })),
        Just(json!({ "type": "tool_use", "name": "read", "input": { "k": 1 } })),
        Just(json!({ "type": "tool_use", "input": [1, 2] })),
        Just(json!({ "type": "server_tool_use" })),
        Just(json!({ "type": "server_tool_use", "id": "srv", "name": "web_search", "input": {} })),
        Just(json!({ "type": "web_search_tool_result", "tool_use_id": "srv", "content": [] })),
    ];
    let delta = prop_oneof![
        3 => argument_text().prop_map(|t| json!({ "type": "input_json_delta", "partial_json": t })),
        1 => ".{0,8}".prop_map(|t| json!({ "type": "text_delta", "text": t })),
        1 => ".{0,8}".prop_map(|t| json!({ "type": "thinking_delta", "thinking": t })),
        1 => ".{0,8}".prop_map(|t| json!({ "type": "signature_delta", "signature": t })),
        1 => ".{0,8}".prop_map(|t| {
            json!({ "type": "citations_delta", "citation": { "url": t, "title": t } })
        }),
    ];
    prop_oneof![
        3 => (small_index(), block).prop_map(|(index, block)| {
            json!({ "type": "content_block_start", "index": index, "content_block": block })
        }),
        4 => (small_index(), delta).prop_map(|(index, delta)| {
            json!({ "type": "content_block_delta", "index": index, "delta": delta })
        }),
        3 => small_index().prop_map(|index| json!({ "type": "content_block_stop", "index": index })),
        1 => any::<u64>().prop_map(|n| {
            json!({ "type": "message_start", "message": { "usage": {
                "input_tokens": n, "cache_read_input_tokens": n, "output_tokens": 1,
            } } })
        }),
        1 => prop_oneof![Just("end_turn"), Just("max_tokens"), Just("tool_use"), Just("refusal")]
            .prop_map(|r| {
                json!({ "type": "message_delta", "delta": { "stop_reason": r }, "usage": { "output_tokens": 9 } })
            }),
        1 => Just(json!({ "type": "message_stop" })),
        1 => Just(json!({ "type": "error", "error": { "type": "overloaded_error" } })),
    ]
    .prop_map(|v| v.to_string())
}

fn gemini_event() -> impl Strategy<Value = String> {
    let part = prop_oneof![
        ".{0,8}".prop_map(|t| json!({ "text": t })),
        ".{0,8}".prop_map(|t| json!({ "text": t, "thought": true })),
        (
            short_id(),
            prop_oneof![
                Just(Value::Null),
                Just(json!({})),
                Just(json!({ "k": 1e15 })),
                Just(json!("raw")),
                Just(json!([1])),
            ],
        )
            .prop_map(|(id, args)| {
                json!({
                    "functionCall": { "id": id, "name": "read", "args": args },
                    "thoughtSignature": "sig",
                })
            }),
    ];
    let finish = prop_oneof![
        3 => Just(Value::Null),
        1 => Just(json!("STOP")),
        1 => Just(json!("MAX_TOKENS")),
        1 => Just(json!("SAFETY")),
        1 => Just(json!("MALFORMED_FUNCTION_CALL")),
    ];
    prop_oneof![
        6 => (prop::collection::vec(part, 0..4), finish).prop_map(|(parts, finish)| {
            json!({ "candidates": [{ "content": { "parts": parts }, "finishReason": finish }] })
        }),
        1 => any::<u64>().prop_map(|n| {
            json!({ "usageMetadata": { "candidatesTokenCount": n, "thoughtsTokenCount": n } })
        }),
        1 => Just(json!({ "promptFeedback": { "blockReason": "SAFETY" } })),
        1 => Just(json!({ "error": { "code": 429, "message": "slow down" } })),
    ]
    .prop_map(|v| v.to_string())
}

/// Arbitrary text without a carriage return, which SSE cannot carry in `data`.
fn noise() -> impl Strategy<Value = String> {
    "[^\r]{0,40}"
}

fn event_stream() -> impl Strategy<Value = Vec<String>> {
    prop_oneof![
        prop::collection::vec(prop_oneof![30 => openai_event(), 1 => noise()], 0..24),
        prop::collection::vec(prop_oneof![30 => anthropic_event(), 1 => noise()], 0..24),
        prop::collection::vec(prop_oneof![30 => gemini_event(), 1 => noise()], 0..24),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(384))]

    /// Every decoder keeps its invariants on plausible and on foreign events.
    #[test]
    fn decoders_uphold_stream_invariants(stream in event_stream()) {
        let events: Vec<SseEvent> = stream.into_iter().map(event).collect();
        for &kind in ProviderKind::ALL {
            let _ = check_stream(kind, &events);
        }
    }

    /// Fragments addressed by `index` are reassembled per call, in the order in
    /// which the calls first appeared.
    #[test]
    fn openai_reassembles_calls_interleaved_by_index(
        calls in prop::collection::vec(planned_call(), 1..6),
        picks in prop::collection::vec(any::<prop::sample::Index>(), 1..24),
        wire_offset in 0usize..5,
    ) {
        let picks: Vec<usize> = picks.iter().map(|p| p.index(1024)).collect();
        let mut order_of_appearance = Vec::new();
        let mut events = Vec::new();
        for (call, fragment) in interleave(&calls, &picks) {
            let mut delta = json!({
                "index": call + wire_offset,
                "function": { "arguments": calls[call].fragments[fragment] },
            });
            if fragment == 0 {
                order_of_appearance.push(call);
                delta["id"] = json!(format!("call_{call}"));
                delta["function"]["name"] = json!(format!("tool_{call}"));
            }
            events.push(openai_tool_delta(delta));
        }
        events.push(openai_finish("tool_calls"));

        let parts = check_stream(ProviderKind::OpenAi, &json_events(&events)).expect("decodes");
        let expected: Vec<_> = order_of_appearance
            .iter()
            .map(|&c| (format!("call_{c}"), format!("tool_{c}"), calls[c].arguments.clone()))
            .collect();
        prop_assert_eq!(tool_calls(&parts), expected);
    }

    /// Without an `index`, a repeated id selects the call, and a fragment with
    /// neither continues the most recently opened call.
    #[test]
    fn openai_reassembles_calls_without_index(
        calls in prop::collection::vec(planned_call(), 1..6),
        picks in prop::collection::vec(any::<prop::sample::Index>(), 1..24),
        repeat_id in any::<bool>(),
    ) {
        // Fragments can only be interleaved when each one names its call.
        let picks: Vec<usize> = if repeat_id {
            picks.iter().map(|p| p.index(1024)).collect()
        } else {
            vec![0]
        };
        let mut order_of_appearance = Vec::new();
        let mut events = Vec::new();
        for (call, fragment) in interleave(&calls, &picks) {
            let mut delta = json!({
                "function": { "arguments": calls[call].fragments[fragment] },
            });
            if fragment == 0 {
                order_of_appearance.push(call);
                delta["function"]["name"] = json!(format!("tool_{call}"));
            }
            if fragment == 0 || repeat_id {
                delta["id"] = json!(format!("call_{call}"));
            }
            events.push(openai_tool_delta(delta));
        }
        events.push(openai_finish("tool_calls"));

        let parts = check_stream(ProviderKind::OpenAi, &json_events(&events)).expect("decodes");
        let expected: Vec<_> = order_of_appearance
            .iter()
            .map(|&c| (format!("call_{c}"), format!("tool_{c}"), calls[c].arguments.clone()))
            .collect();
        prop_assert_eq!(tool_calls(&parts), expected);
    }

    /// Some servers send every call with `index: 0`; a new id starts a new call.
    #[test]
    fn openai_new_id_on_a_reused_index_starts_a_new_call(
        calls in prop::collection::vec(planned_call(), 1..6),
    ) {
        let mut events = Vec::new();
        for (call, planned) in calls.iter().enumerate() {
            for (position, fragment) in planned.fragments.iter().enumerate() {
                let mut delta = json!({ "index": 0, "function": { "arguments": fragment } });
                if position == 0 {
                    delta["id"] = json!(format!("call_{call}"));
                    delta["function"]["name"] = json!("tool");
                }
                events.push(openai_tool_delta(delta));
            }
        }
        events.push(openai_finish("tool_calls"));

        let parts = check_stream(ProviderKind::OpenAi, &json_events(&events)).expect("decodes");
        let expected: Vec<_> = calls
            .iter()
            .enumerate()
            .map(|(c, planned)| (format!("call_{c}"), "tool".to_owned(), planned.arguments.clone()))
            .collect();
        prop_assert_eq!(tool_calls(&parts), expected);
    }

    /// Anthropic blocks that are open at the same time do not mix their input.
    #[test]
    fn anthropic_reassembles_interleaved_tool_blocks(
        calls in prop::collection::vec(planned_call(), 1..6),
        picks in prop::collection::vec(any::<prop::sample::Index>(), 1..24),
    ) {
        let picks: Vec<usize> = picks.iter().map(|p| p.index(1024)).collect();
        let mut events = Vec::new();
        for call in 0..calls.len() {
            events.push(json!({
                "type": "content_block_start",
                "index": call,
                "content_block": {
                    "type": "tool_use", "id": format!("toolu_{call}"), "name": "tool", "input": {},
                },
            }));
        }
        for (call, fragment) in interleave(&calls, &picks) {
            events.push(json!({
                "type": "content_block_delta",
                "index": call,
                "delta": {
                    "type": "input_json_delta",
                    "partial_json": calls[call].fragments[fragment],
                },
            }));
        }
        for call in 0..calls.len() {
            events.push(json!({ "type": "content_block_stop", "index": call }));
        }
        events.push(json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" } }));
        events.push(json!({ "type": "message_stop" }));

        let parts = check_stream(ProviderKind::Anthropic, &json_events(&events)).expect("decodes");
        let expected: Vec<_> = calls
            .iter()
            .enumerate()
            .map(|(c, planned)| (format!("toolu_{c}"), "tool".to_owned(), planned.arguments.clone()))
            .collect();
        prop_assert_eq!(tool_calls(&parts), expected);
    }

    /// Reasoning that ends with a lone `</think>` is reported as reasoning,
    /// wherever the server splits the text, before an answer and before a call.
    #[test]
    fn text_before_a_lone_close_tag_becomes_reasoning(
        reasoning in "[a-z]{1,12}( [a-z]{1,12}){0,4}",
        answer in "[a-z]{1,12}",
        ends_in_call in any::<bool>(),
        size in 1usize..12,
    ) {
        let reasoning = format!("{reasoning}.");
        let mut content = format!("{reasoning}</think>");
        if !ends_in_call {
            content.push('\n');
            content.push_str(&answer);
        }
        let mut events: Vec<Value> = content
            .as_bytes()
            .chunks(size)
            .map(|piece| {
                let piece = std::str::from_utf8(piece).expect("ASCII");
                json!({ "choices": [{ "delta": { "content": piece } }] })
            })
            .collect();
        if ends_in_call {
            events.push(openai_tool_delta(json!({ "index": 0, "function": { "name": "tool" } })));
        }
        events.push(openai_finish("stop"));

        let parts =
            check_stream(ProviderKind::OpenAiCompatible, &json_events(&events)).expect("decodes");
        let moved = parts.iter().position(|p| *p == StreamPart::TextWasReasoning);
        prop_assert!(moved.is_some(), "{:?}", parts);
        let (before, after) = parts.split_at(moved.unwrap_or_default());
        prop_assert_eq!(visible_text(before), reasoning);
        prop_assert_eq!(visible_text(after), if ends_in_call { String::new() } else { answer });
        prop_assert_eq!(tool_calls(&parts).len(), usize::from(ends_in_call));
    }

    /// Arguments cut off by the output limit are never repaired into an object.
    #[test]
    fn truncated_arguments_stay_raw_text(call in planned_call(), cut in any::<prop::sample::Index>()) {
        let full = call.arguments.to_string();
        let mut end = cut.index(full.len());
        while !full.is_char_boundary(end) {
            end -= 1;
        }
        let partial = &full[..end];

        let openai = json_events(&[
            openai_tool_delta(json!({
                "index": 0, "id": "call", "function": { "name": "tool", "arguments": partial },
            })),
            openai_finish("length"),
        ]);
        let anthropic = json_events(&[
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "tool_use", "id": "call", "name": "tool", "input": {} },
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": partial },
            }),
            json!({ "type": "message_delta", "delta": { "stop_reason": "max_tokens" } }),
            json!({ "type": "message_stop" }),
        ]);
        for (kind, events) in [
            (ProviderKind::OpenAi, openai),
            (ProviderKind::Anthropic, anthropic),
        ] {
            let parts = check_stream(kind, &events).expect("decodes");
            prop_assert_eq!(
                tool_calls(&parts),
                vec![("call".to_owned(), "tool".to_owned(), json!(partial))]
            );
            prop_assert_eq!(parts.last(), Some(&StreamPart::Finish(FinishReason::Length)));
        }
    }
}

/// A complete stream with `count` tool calls for each decoder family.
fn streams_with_tool_calls(count: usize) -> [(ProviderKind, Vec<SseEvent>); 3] {
    let mut openai: Vec<Value> = (0..count)
        .map(|n| openai_tool_delta(json!({ "index": n, "function": { "name": "tool" } })))
        .collect();
    openai.push(openai_finish("tool_calls"));

    let mut anthropic: Vec<Value> = (0..count)
        .flat_map(|_| {
            [
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": { "type": "tool_use", "name": "tool" },
                }),
                json!({ "type": "content_block_stop", "index": 0 }),
            ]
        })
        .collect();
    anthropic.push(json!({ "type": "message_stop" }));

    let mut gemini: Vec<Value> = (0..count)
        .map(|_| {
            json!({ "candidates": [{ "content": { "parts": [{ "functionCall": { "name": "tool" } }] } }] })
        })
        .collect();
    gemini.push(json!({ "candidates": [{ "finishReason": "STOP" }] }));

    [
        (ProviderKind::OpenAi, json_events(&openai)),
        (ProviderKind::Anthropic, json_events(&anthropic)),
        (ProviderKind::Google, json_events(&gemini)),
    ]
}

#[test]
fn tool_call_count_cap_is_exact() {
    for (kind, events) in streams_with_tool_calls(MAX_TOOL_CALLS_PER_TURN) {
        let parts = check_stream(kind, &events).expect("a full turn decodes");
        assert_eq!(
            tool_calls(&parts).len(),
            MAX_TOOL_CALLS_PER_TURN,
            "{kind:?}"
        );
    }
    for (kind, events) in streams_with_tool_calls(MAX_TOOL_CALLS_PER_TURN + 1) {
        let error = check_stream(kind, &events).expect_err("one call too many must fail");
        assert!(
            error.contains("tool calls per turn exceed"),
            "{kind:?}: {error}"
        );
    }
}

/// A complete stream with one call whose raw argument text has `bytes` bytes.
fn streams_with_argument_bytes(bytes: usize) -> [(ProviderKind, Vec<SseEvent>); 3] {
    let text = "x".repeat(bytes);
    let (head, tail) = text.split_at(bytes / 2);
    let openai = [
        openai_tool_delta(json!({ "index": 0, "function": { "name": "tool", "arguments": head } })),
        openai_tool_delta(json!({ "index": 0, "function": { "arguments": tail } })),
        openai_finish("tool_calls"),
    ];
    let anthropic_delta = |part: &str| {
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "input_json_delta", "partial_json": part },
        })
    };
    let anthropic = [
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "tool_use", "name": "tool" },
        }),
        anthropic_delta(head),
        anthropic_delta(tail),
        json!({ "type": "message_stop" }),
    ];
    // Gemini sends arguments as one JSON value, whose encoding includes quotes.
    let gemini = [json!({ "candidates": [{
        "content": { "parts": [{ "functionCall": { "name": "tool", "args": &text[2..] } }] },
        "finishReason": "STOP",
    }] })];
    [
        (ProviderKind::OpenAi, json_events(&openai)),
        (ProviderKind::Anthropic, json_events(&anthropic)),
        (ProviderKind::Google, json_events(&gemini)),
    ]
}

#[test]
fn tool_argument_byte_cap_is_exact() {
    for (kind, events) in streams_with_argument_bytes(MAX_TOOL_CALL_ARG_BYTES) {
        let parts = check_stream(kind, &events).expect("arguments at the cap decode");
        assert_eq!(tool_calls(&parts).len(), 1, "{kind:?}");
    }
    for (kind, events) in streams_with_argument_bytes(MAX_TOOL_CALL_ARG_BYTES + 1) {
        let error = check_stream(kind, &events).expect_err("arguments over the cap must fail");
        assert!(
            error.contains("arguments exceed limit"),
            "{kind:?}: {error}"
        );
    }
}
