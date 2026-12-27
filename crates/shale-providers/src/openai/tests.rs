use std::collections::VecDeque;

use serde_json::{Value, json};
use shale_core::provider::{
    ModelPricing, ProviderConfig, ProviderKind, ReasoningEffort, SecretKey, TokenUsage,
    default_model_pricing,
};
use shale_core::tree::Message;
use shale_core::{
    ConversationId, McpToolSpec, MessageStatus, ModelParams, ToolCallOutput, ToolCallRecord,
};

use crate::convert::{ToolImages, tool_row_fixtures};
use crate::http::SseDecoder;
use crate::sse::SseEvent;
use crate::traits::{ChatRequest, FinishReason, LlmProvider, StreamPart};

use super::OpenAiProvider;
use super::messages::{
    NO_REASONING_PLACEHOLDER, REASONING_FIELDS, ReasoningReplay, missing_history_reasoning_help,
    push_or_merge_user_message, rejects_replayed_reasoning, serialize_messages,
};
use super::models::{parse_compat_models, parse_openrouter_models, parse_openrouter_pricing};
use super::options::{OpenAiRequestOptions, params_missing_from};
use super::stream::{OpenAiSseDecoder, WireUsage, should_split_inline_think};

fn card(base_url: &str) -> ProviderConfig {
    let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    config.base_url = base_url.into();
    config
}

fn provider(config: &ProviderConfig) -> OpenAiProvider {
    OpenAiProvider::new(config, Some(SecretKey::new("sk-test"))).expect("provider")
}

/// A turn with one tool round and an answer, and a turn without tool calls,
/// both written by `deepseek-v4-pro` on `writer` (`None`: a row from before
/// origins were stored).
fn two_turns(writer: Option<&ProviderConfig>, round_state: Option<Value>) -> Vec<Message> {
    let conv = ConversationId::new();
    let answer = |text: &str, reasoning: &str| {
        let mut msg = Message::assistant(
            conv,
            None,
            ProviderKind::OpenAiCompatible,
            "deepseek-v4-pro",
            text,
            MessageStatus::Complete,
        );
        msg.reasoning = Some(reasoning.into());
        msg.reasoning_origin = writer.and_then(|config| provider(config).reasoning_origin());
        msg
    };
    let mut tool_turn = answer("Reading.\n\nDone.", "Need a file.Now answer.");
    let mut call = ToolCallRecord::pending("fs", "read", json!({}));
    call.provider_state = round_state;
    call.round_index = Some(0);
    call.round_content_start = Some(0);
    call.round_content_end = Some("Reading.".len());
    call.output = Some(ToolCallOutput {
        content: "ok".into(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    tool_turn.tool_calls.push(call);
    vec![
        Message::user(conv, None, "read"),
        tool_turn,
        Message::user(conv, None, "thanks"),
        answer("Welcome.", "Be polite."),
        Message::user(conv, None, "again"),
    ]
}

fn need_a_file() -> Option<Value> {
    Some(json!({ "reasoning_content": "Need a file." }))
}

/// Body of a request to `target`. No request is sent.
fn body_for(
    target: &ProviderConfig,
    model: &str,
    messages: Vec<Message>,
    with_tools: bool,
) -> Value {
    let mut req = ChatRequest::new(model, messages, ModelParams::default());
    if with_tools {
        req = req.with_tools(vec![McpToolSpec {
            server_id: "fs".into(),
            name: "read".into(),
            description: String::new(),
            input_schema: json!({ "type": "object" }),
            ..McpToolSpec::default()
        }]);
    }
    provider(target)
        .build_request_body(
            &req,
            OpenAiRequestOptions::default(),
            &ToolImages::default(),
        )
        .expect("body")
}

fn sent_reasoning(body: &Value) -> Vec<Option<&str>> {
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|m| m["role"] == "assistant")
        .map(|m| m.get("reasoning_content").and_then(Value::as_str))
        .collect()
}

const DEEPSEEK: &str = "https://api.deepseek.com/v1";
const MODEL: &str = "deepseek-v4-pro";

#[test]
fn deepseek_api_gets_its_reasoning_back_on_every_message() {
    let deepseek = card(DEEPSEEK);
    let history = || two_turns(Some(&deepseek), need_a_file());
    // Each message carries only its own part of the turn's reasoning.
    assert_eq!(
        sent_reasoning(&body_for(&deepseek, MODEL, history(), true)),
        [
            Some("Need a file."),
            Some("Now answer."),
            Some("Be polite.")
        ]
    );
    // DeepSeek ignores the field when the request has no tools.
    assert_eq!(
        sent_reasoning(&body_for(&deepseek, MODEL, history(), false)),
        [Some("Need a file."), None, None]
    );
    // Other hosts get reasoning on tool rounds only, whatever the model.
    for url in [
        "https://api.together.xyz/v1",
        "https://api.deepseek.com.example.org/v1",
    ] {
        let other = card(url);
        let history = two_turns(Some(&other), need_a_file());
        assert_eq!(
            sent_reasoning(&body_for(&other, MODEL, history, true)),
            [Some("Need a file."), None, None]
        );
    }
}

#[test]
fn reasoning_never_reaches_another_card_or_endpoint() {
    let writer = card("https://api.groq.com/openai/v1");
    let second_card = card(&writer.base_url);
    let mut edited_url = writer.clone();
    edited_url.base_url = "https://api.cerebras.ai/v1".into();
    let state = Some(json!({
        "reasoning": "Need a file.",
        "reasoning_details": [{ "type": "reasoning.text", "text": "Need a file." }],
    }));

    let same = body_for(
        &writer,
        MODEL,
        two_turns(Some(&writer), state.clone()),
        true,
    );
    assert!(same.to_string().contains("Need a file."));
    let mut trailing_slash = writer.clone();
    trailing_slash.base_url.push('/');
    assert_eq!(
        provider(&trailing_slash).reasoning_origin(),
        provider(&writer).reasoning_origin()
    );

    // One gateway card can offer the same model from two vendors.
    let mut history = two_turns(Some(&writer), state.clone());
    for message in &mut history {
        message.model_id = message.model_id.take().map(|id| format!("azure/{id}"));
    }
    for (model, sent) in [
        ("azure/deepseek-v4-pro", true),
        ("groq/deepseek-v4-pro", false),
    ] {
        let body = body_for(&writer, model, history.clone(), true).to_string();
        assert_eq!(body.contains("Need a file."), sent, "{model}");
    }

    for (target, author) in [
        (&second_card, Some(&writer)),
        (&edited_url, Some(&writer)),
        // A row without a stored origin is unknown, even on the same card.
        (&writer, None),
    ] {
        for with_tools in [true, false] {
            let history = two_turns(author, state.clone());
            let body = body_for(target, MODEL, history, with_tools);
            for message in body["messages"].as_array().expect("messages") {
                for field in REASONING_FIELDS {
                    assert!(message.get(field).is_none(), "{field}: {message}");
                }
            }
        }
    }
}

#[test]
fn deepseek_gets_a_placeholder_where_it_has_no_reasoning_of_its_own() {
    let deepseek = card(DEEPSEEK);
    let other = card("https://api.together.xyz/v1");
    let blank = Some(NO_REASONING_PLACEHOLDER);

    // Another provider, and rows without a stored origin.
    for author in [Some(&other), None] {
        let history = two_turns(author, need_a_file());
        assert_eq!(
            sent_reasoning(&body_for(&deepseek, MODEL, history, true)),
            [blank, blank, blank]
        );
    }
    // Another DeepSeek model on the same card.
    let history = two_turns(Some(&deepseek), need_a_file());
    assert_eq!(
        sent_reasoning(&body_for(&deepseek, "deepseek-flash", history, true)),
        [blank, blank, blank]
    );
    // DeepSeek's own tool round with an empty or absent field.
    for state in [Some(json!({ "reasoning_content": "" })), None] {
        let mut history = two_turns(Some(&deepseek), state);
        history[1].reasoning = Some("Now answer.".into());
        assert_eq!(
            sent_reasoning(&body_for(&deepseek, MODEL, history, true)),
            [blank, Some("Now answer."), Some("Be polite.")]
        );
    }
    // A chat that mixes Claude, another host and DeepSeek.
    let mut history = two_turns(Some(&deepseek), need_a_file());
    let mut claude = Message::assistant(
        history[0].conversation_id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        "Hi.",
        MessageStatus::Complete,
    );
    claude.reasoning = Some("Claude thought.".into());
    history.insert(0, claude);
    history.extend(two_turns(Some(&other), need_a_file()));
    assert_eq!(
        sent_reasoning(&body_for(&deepseek, MODEL, history, true)),
        [
            blank,
            Some("Need a file."),
            Some("Now answer."),
            Some("Be polite."),
            blank,
            blank,
            blank
        ]
    );
}

#[test]
fn errors_that_ask_for_reasoning_are_not_rejections() {
    let body = json!({ "messages": [{ "role": "assistant", "reasoning_content": "x" }] });
    for asks in [
        "the `reasoning_content` in the thinking mode must be passed back to the api.",
        "thinking is enabled but reasoning_content is missing in assistant message 3",
        r#"[{"type": "missing","loc":["messages",3,"reasoning_content"],"msg":"field required"}]"#,
        r#"[{"loc": ["messages",3,"reasoning_content"],"msg":"field required","type":"missing"}]"#,
    ] {
        assert!(!rejects_replayed_reasoning(asks, &body), "{asks}");
        assert!(
            missing_history_reasoning_help(asks, &body).is_some(),
            "{asks}"
        );
    }
    for rejects in [
        "property 'reasoning_content' is unsupported",
        // The echoed input must not be read as part of the complaint.
        r#"[{"type":"extra_forbidden","loc":["messages",3,"reasoning_content"],"msg":"extra inputs are not permitted","input":"a file is missing"}]"#,
        // `missing` belongs to an unrelated field of another schema.
        r#"[{"type":"extra_forbidden","loc":["messages",3,"assistant","reasoning_content"],"msg":"extra inputs are not permitted"},{"type":"missing","loc":["messages",3,"tool","tool_call_id"],"msg":"field required","input":{"reasoning_content":"x"}}]"#,
        r#"[{"loc":["messages",3,"reasoning_content"],"type":"extra_forbidden"},{"loc":["messages",3,"tool_call_id"],"type":"missing"}]"#,
    ] {
        assert!(rejects_replayed_reasoning(rejects, &body), "{rejects}");
        assert!(
            missing_history_reasoning_help(rejects, &body).is_none(),
            "{rejects}"
        );
    }
}

#[test]
fn output_tokens_include_reasoning_for_every_reporting_style() {
    // (prompt, completion, reasoning, total) -> output including reasoning.
    let cases = [
        // xAI's API reference: reasoning is reported beside the completion.
        ((32, 9, 110, Some(151)), 119),
        ((32, 500, 300, Some(832)), 800),
        // OpenAI's reasoning guide: reasoning is part of the completion.
        ((75, 1_186, 1_024, Some(1_261)), 1_186),
        // No reasoning, and servers that leave out the total.
        ((10, 20, 0, Some(30)), 20),
        ((10, 20, 5, None), 20),
    ];
    for ((prompt, completion, reasoning, total), expected) in cases {
        let usage: WireUsage = serde_json::from_value(json!({
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": total,
            "completion_tokens_details": { "reasoning_tokens": reasoning },
        }))
        .unwrap();
        assert_eq!(usage.output_tokens(), expected, "{usage:?}");
    }
}

#[test]
fn sampling_is_left_out_by_name_only_at_openai_and_only_for_models_that_reason() {
    use ProviderKind::{OpenAi, OpenAiCompatible};
    const OPENAI: &str = "https://api.openai.com/v1";
    let low = Some(ReasoningEffort::Low);
    for (kind, base_url, model, reasoning_effort, sent) in [
        (OpenAi, OPENAI, "gpt-5.4", None, true),
        (OpenAi, OPENAI, "gpt-5.4", low, false),
        (OpenAi, OPENAI, "gpt-5.2-2025-12-11", low, false),
        (OpenAi, OPENAI, "gpt-5.1", None, true),
        (OpenAi, OPENAI, "gpt-5.1", low, false),
        (OpenAi, OPENAI, "gpt-5", None, false),
        (OpenAi, OPENAI, "gpt-5-mini-2025-08-07", None, false),
        (OpenAi, OPENAI, "gpt-5.5", None, false),
        (OpenAi, OPENAI, "gpt-6-astra", None, false),
        (OpenAi, OPENAI, "gpt-6.2-sol", None, false),
        (OpenAi, OPENAI, "o4-mini", None, false),
        // The address counts, not the provider kind.
        (OpenAiCompatible, OPENAI, "gpt-5", None, false),
        (OpenAi, "https://eu.api.openai.com/v1", "gpt-5", None, false),
        (OpenAi, "https://gateway.example/v1", "gpt-5", low, true),
        (
            OpenAi,
            "https://gateway.example/v1",
            "gpt-6.2-sol",
            None,
            true,
        ),
        (
            OpenAiCompatible,
            "https://api.openai.com.example/v1",
            "gpt-5",
            low,
            true,
        ),
    ] {
        let mut config = ProviderConfig::for_kind(kind);
        config.base_url = base_url.to_owned();
        let provider = OpenAiProvider::new(&config, None).expect("build");
        let params = ModelParams {
            temperature: Some(0.0),
            top_p: Some(0.5),
            max_tokens: Some(64),
            reasoning_effort,
            system_prompt: None,
            tools_enabled: true,
            local_only: false,
        };
        let request = ChatRequest::new(model, Vec::new(), params.clone());
        let body = provider
            .build_request_body(
                &request,
                provider.initial_options(&request),
                &ToolImages::default(),
            )
            .expect("body");
        let case = format!("{base_url} {model} {reasoning_effort:?}");
        assert_eq!(body.get("temperature").is_some(), sent, "{case}");
        assert_eq!(body.get("top_p").is_some(), sent, "{case}");
        assert_eq!(body["max_completion_tokens"], 64, "{case}");
        let missing = params_missing_from(&body, &params);
        assert_eq!(missing.is_empty(), sent, "{case}");
    }
}

#[test]
fn tool_arguments_count_as_progress_but_an_empty_chunk_does_not() {
    let mut decoder = OpenAiSseDecoder::new("test", None, false, true);
    let mut parts_of = |data: &str| {
        let mut out = VecDeque::new();
        let event = SseEvent {
            event: None,
            data: data.into(),
            id: None,
        };
        decoder.on_event(event, &mut out).expect("valid chunk");
        Vec::from(out)
    };
    assert_eq!(
        parts_of(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"write","arguments":"{"}}]}}]}"#
        ),
        [StreamPart::Progress]
    );
    assert_eq!(parts_of(r#"{"choices":[]}"#), []);
    assert_eq!(parts_of(r#"{"choices":[{"delta":{"content":""}}]}"#), []);
}

#[test]
fn inline_think_scope_matches_provider_and_model() {
    // Official OpenAI never emits inline `<think>` tags.
    for model in ["gpt-4.1", "gpt-4o", "o3", "o4-mini", "gpt-5", "deepseek-r1"] {
        assert!(
            !should_split_inline_think(ProviderKind::OpenAi, model),
            "OpenAI must not split inline <think> for {model}"
        );
    }

    // Local runtimes and OpenAiCompatible endpoints always allow leading
    // inline `<think>` splitting (covers custom served-model aliases and
    // reasoning families like GLM-Z1, MiniMax-M1, Phi-4-reasoning, Nemotron).
    for kind in [
        ProviderKind::Ollama,
        ProviderKind::LmStudio,
        ProviderKind::OpenAiCompatible,
    ] {
        for model in [
            "deepseek-r1:8b",
            "qwq:32b",
            "llama3.2",
            "custom-local",
            "prod-reasoner",
            "glm-z1-32b",
            "minimax-m1",
            "phi-4-reasoning",
            "nemotron-49b-reasoning",
        ] {
            assert!(
                should_split_inline_think(kind, model),
                "{kind:?} must allow inline <think> for {model}"
            );
        }
    }

    // OpenRouter: disabled for non-inline-think cloud models, including
    // Claude and Gemini thinking variants that emit structured reasoning.
    for model in [
        "openai/gpt-4.1",
        "openai/o3",
        "anthropic/claude-sonnet-4",
        "anthropic/claude-3.7-sonnet:thinking",
        "google/gemini-2.5-pro",
        "google/gemini-2.0-flash-thinking-exp",
        "meta-llama/llama-3.3-70b-instruct",
        "mistralai/mistral-large-latest",
        "gpt-4.1",
    ] {
        assert!(
            !should_split_inline_think(ProviderKind::OpenRouter, model),
            "OpenRouter must not split inline <think> for {model}"
        );
    }

    // OpenRouter: enabled for models known to emit inline `<think>` tags.
    for model in [
        "deepseek/deepseek-r1",
        "deepseek/deepseek-r1:free",
        "deepseek/deepseek-reasoner",
        "deepseek-ai/DeepSeek-R1-Distill-Qwen-32B",
        "qwen/qwq-32b",
        "qwen/qwen3-235b-a22b",
        "qwen-3-32b",
        "moonshotai/kimi-k2-thinking",
        "perplexity/r1-1776",
    ] {
        assert!(
            should_split_inline_think(ProviderKind::OpenRouter, model),
            "OpenRouter must allow inline <think> for {model}"
        );
    }
}

fn decode_events(split_think: bool, payloads: &[&str]) -> Vec<StreamPart> {
    let mut decoder = OpenAiSseDecoder::new("OpenAI", None, split_think, false);
    let mut out = VecDeque::new();
    for payload in payloads {
        let event = SseEvent {
            event: None,
            data: (*payload).to_owned(),
            id: None,
        };
        let flow = decoder.on_event(event, &mut out).expect("decode SSE event");
        if matches!(flow, crate::http::Flow::Done) {
            break;
        }
    }
    out.into_iter().collect()
}

#[test]
fn decoder_preserves_mixed_content_and_refusal_order_with_split_tag_prefix() {
    let parts = decode_events(
        true,
        &[
            r#"{"choices":[{"index":0,"delta":{"content":"<th"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"is is text. ","refusal":"I can’t continue."},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":9}}"#,
            "[DONE]",
        ],
    );

    let text: String = parts
        .iter()
        .filter_map(|p| match p {
            StreamPart::Text(t) | StreamPart::Refusal(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "<this is text. I can’t continue.");
    assert!(matches!(
        parts.iter().find(|p| matches!(p, StreamPart::Usage(_))),
        Some(StreamPart::Usage(u)) if u.input_tokens == 11 && u.output_tokens == 9
    ));
    assert_eq!(parts.last(), Some(&StreamPart::Finish(FinishReason::Stop)));
}

#[test]
fn decoder_keeps_inline_reasoning_private_around_a_refusal() {
    let reasoning = |s: &str| StreamPart::Reasoning(s.to_owned());
    let text = |s: &str| StreamPart::Text(s.to_owned());
    let refused = |s: &str| StreamPart::Refusal(s.to_owned());
    let content = |s: &str| serde_json::json!({ "content": s });
    let refusal = || serde_json::json!({ "refusal": "No" });

    let cases = [
        (
            "inside an open think block",
            vec![
                content("<think>private "),
                refusal(),
                content("more private</think>Answer"),
            ],
            vec![
                reasoning("private "),
                refused("No"),
                reasoning("more private"),
                text("Answer"),
            ],
        ),
        (
            "between the halves of a closing tag",
            vec![
                content("<think>private</thi"),
                refusal(),
                content("nk>Answer"),
            ],
            vec![reasoning("private"), refused("No"), text("Answer")],
        ),
        (
            "between the halves of an opening tag",
            vec![
                content("<thi"),
                refusal(),
                content("nk>private</think>Answer"),
            ],
            vec![refused("No"), reasoning("private"), text("Answer")],
        ),
        (
            "before the think block",
            vec![refusal(), content("<think>private</think>Answer")],
            vec![refused("No"), reasoning("private"), text("Answer")],
        ),
        (
            "after a partial tag that never completes",
            vec![content("<thi"), refusal()],
            vec![refused("No"), text("<thi")],
        ),
    ];

    for (name, deltas, mut expected) in cases {
        let mut payloads: Vec<String> = deltas
            .iter()
            .map(|delta| {
                serde_json::json!({ "choices": [{ "index": 0, "delta": delta }] }).to_string()
            })
            .collect();
        payloads.push(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#.to_owned());
        payloads.push("[DONE]".to_owned());
        let payloads: Vec<&str> = payloads.iter().map(String::as_str).collect();

        expected.push(StreamPart::Finish(FinishReason::Stop));
        let parts = decode_events(true, &payloads);
        assert_eq!(parts, expected, "refusal {name}");
    }
}

#[test]
fn decoder_sends_a_refusal_again_when_the_text_before_it_was_reasoning() {
    let first = r#"{"choices":[{"index":0,"delta":{"content":"Partial answer."}}]}"#;
    let refusal = r#"{"choices":[{"index":0,"delta":{"refusal":"I can’t "}}]}"#;
    let refusal_end =
        r#"{"choices":[{"index":0,"delta":{"refusal":"continue."},"finish_reason":"stop"}]}"#;
    let finished = StreamPart::Finish(FinishReason::Stop);

    // Without a closing tag the text was the answer.
    assert_eq!(
        decode_events(true, &[first, refusal, refusal_end, "[DONE]"]),
        [
            StreamPart::Text("Partial answer.".into()),
            StreamPart::Refusal("I can’t ".into()),
            StreamPart::Refusal("continue.".into()),
            finished.clone(),
        ]
    );

    // A closing tag moves all visible text to the reasoning, but the refusal must stay visible.
    let close = r#"{"choices":[{"index":0,"delta":{"content":"</think>\nAnswer"}}]}"#;
    assert_eq!(
        decode_events(true, &[first, refusal, close, refusal_end, "[DONE]"]),
        [
            StreamPart::Text("Partial answer.".into()),
            StreamPart::Refusal("I can’t ".into()),
            StreamPart::TextWasReasoning,
            StreamPart::Refusal("I can’t ".into()),
            StreamPart::Text("Answer".into()),
            StreamPart::Refusal("continue.".into()),
            finished,
        ]
    );
}

#[test]
fn decoder_handles_refusal_split_chunks_and_ignores_empty_refusal() {
    let parts = decode_events(
        false,
        &[
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":null,"refusal":""},"finish_reason":null}]}"#,
            r#"{"choices":[{"index":0,"delta":{"refusal":"I can’t "},"finish_reason":null}]}"#,
            r#"{"choices":[{"index":0,"delta":{"refusal":"help with that."},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":14,"completion_tokens":6}}"#,
            "[DONE]",
        ],
    );

    let refusal_parts: Vec<&str> = parts
        .iter()
        .filter_map(|p| match p {
            StreamPart::Refusal(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(refusal_parts, vec!["I can’t ", "help with that."]);
    assert_eq!(
        parts.iter().find(|p| matches!(p, StreamPart::Usage(_))),
        Some(&StreamPart::Usage(TokenUsage {
            input_tokens: 14,
            output_tokens: 6,
            ..TokenUsage::default()
        }))
    );
    assert_eq!(parts.last(), Some(&StreamPart::Finish(FinishReason::Stop)));
}

#[test]
fn openrouter_long_context_tier_survives_prices_shale_does_not_use() {
    // `pricing` objects copied from the live listing on 2026-12-24. Their overrides
    // also carry one-hour cache write and audio prices.
    let listing = json!({
        "data": [
            {
                "id": "anthropic/claude-haiku-5.5",
                "pricing": {
                    "prompt": "0.0000001",
                    "completion": "0.0000005",
                    "web_search": "0.01",
                    "input_cache_read": "0.00000001",
                    "input_cache_write": "0.000000125",
                    "input_cache_write_1h": "0.0000002",
                    "overrides": [{
                        "min_prompt_tokens": 100000,
                        "prompt": "0.0000005",
                        "completion": "0.0000025",
                        "input_cache_read": "0.00000005",
                        "input_cache_write": "0.000000625",
                        "input_cache_write_1h": "0.000001"
                    }]
                }
            },
            {
                "id": "google/gemini-3.1-pro-preview",
                "pricing": {
                    "prompt": "0.000002",
                    "completion": "0.000012",
                    "image": "0.000002",
                    "audio": "0.000002",
                    "input_audio_cache": "0.0000002",
                    "web_search": "0.014",
                    "internal_reasoning": "0.000012",
                    "input_cache_read": "0.0000002",
                    "input_cache_write": "0.000000375",
                    "overrides": [{
                        "min_prompt_tokens": 200000,
                        "prompt": "0.000004",
                        "completion": "0.000018",
                        "audio": "0.000004",
                        "input_audio_cache": "0.0000004",
                        "input_cache_read": "0.0000004"
                    }]
                }
            }
        ]
    });
    let models = parse_openrouter_models(&listing);
    assert_eq!(models.len(), 2);

    // (threshold, input, output, cache read, cache write), per million tokens. Gemini's
    // override has no cache write price, so the base one stays.
    for (model, (threshold, input, output, cache_read, cache_write)) in models.iter().zip([
        (100_000, 0.50, 2.50, 0.05, 0.625),
        (200_000, 4.00, 18.00, 0.40, 0.375),
    ]) {
        let id = &model.id;
        let pricing = model.pricing.expect("pricing");
        let tier = pricing.long_context.expect(id);
        assert_eq!(tier.above_prompt_tokens, threshold, "{id}");
        for (actual, expected) in [
            (Some(tier.input_per_million_usd), input),
            (Some(tier.output_per_million_usd), output),
            (tier.cached_input_per_million_usd, cache_read),
            (tier.cache_write_input_per_million_usd, cache_write),
        ] {
            let actual = actual.expect("rate");
            assert!((actual - expected).abs() < 1e-9, "{id}: {actual}");
        }
    }

    // The Arena records this amount for a 500,000-token prompt on Haiku 5.5.
    let usage = TokenUsage {
        input_tokens: 500_000,
        output_tokens: 2_000,
        ..TokenUsage::default()
    };
    let cost = models[0]
        .pricing
        .expect("pricing")
        .estimate_cost_usd(&usage);
    assert!((cost - 0.255).abs() < 1e-9, "got {cost}");
}

#[test]
fn openrouter_prompt_length_overrides_become_the_long_context_tier() {
    let pricing = parse_openrouter_pricing(Some(&json!({
        "prompt": "0.000002",
        "completion": "0.000012",
        "input_cache_read": "0.0000002",
        "overrides": [
            { "utc_start": 0, "utc_end": 800, "min_prompt_tokens": 1000, "prompt": "0.000001" },
            { "utc_start": 800, "utc_end": 1600, "completion": "0.000006" },
            { "min_prompt_tokens": 200000, "prompt": "0.000004", "completion": "0.000018" }
        ]
    })))
    .expect("pricing");
    let tier = pricing.long_context.expect("tier");
    assert_eq!(tier.above_prompt_tokens, 200_000);
    assert!((tier.input_per_million_usd - 4.0).abs() < 1e-9);
    assert!((tier.output_per_million_usd - 18.0).abs() < 1e-9);
    // Rates missing from the override inherit the base ones.
    assert_eq!(
        tier.cached_input_per_million_usd,
        pricing.cached_input_per_million_usd
    );
    assert_eq!(tier.cache_write_input_per_million_usd, None);

    let flat = parse_openrouter_pricing(Some(&json!({
        "prompt": "0.000002",
        "completion": "0.000012"
    })))
    .expect("pricing");
    assert_eq!(flat.long_context, None);
}

fn serialized(history: Vec<Message>) -> Vec<Value> {
    serialize_messages(
        &ChatRequest::new("gpt-4o", history, shale_core::ModelParams::default()),
        ProviderKind::OpenAi,
        ReasoningReplay::Off,
        &ToolImages::default(),
    )
    .expect("serialize messages")
}

fn roles(messages: &[Value]) -> Vec<&str> {
    messages.iter().filter_map(|m| m["role"].as_str()).collect()
}

#[test]
fn imported_tool_row_reaches_the_model_as_user_text() {
    let messages = serialized(tool_row_fixtures::imported_history());
    assert_eq!(roles(&messages), ["user", "assistant", "user"]);
    let text = messages[0]["content"]
        .as_str()
        .expect("plain string content");
    assert!(text.starts_with("What's the weather?\n\n"), "{text}");
    tool_row_fixtures::assert_framed(text);
    assert!(messages.iter().all(|m| m.get("tool_calls").is_none()));
}

#[test]
fn imported_tool_row_never_becomes_an_unpaired_tool_result() {
    let messages = serialized(tool_row_fixtures::native_call_then_tool_row());
    assert_eq!(roles(&messages), ["user", "assistant", "tool", "user"]);
    assert_eq!(messages[2]["tool_call_id"], "call_native");
    assert!(
        messages[2]["content"]
            .as_str()
            .is_some_and(|text| text.contains("\nnative output\n</untrusted_text>"))
    );
    let text = messages[3]["content"]
        .as_str()
        .expect("plain string content");
    assert!(
        text.contains("imported output") && text.ends_with("\n\nContinue"),
        "{text}"
    );
}

#[test]
fn merging_tool_text_with_an_image_message_keeps_every_part() {
    let image = json!([{ "type": "image_url", "image_url": { "url": "data:," } }]);
    let mut out = vec![json!({ "role": "user", "content": "tool text" })];
    push_or_merge_user_message(&mut out, json!({ "role": "user", "content": image }));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["content"][0]["text"], "tool text");
    assert_eq!(out[0]["content"][1]["type"], "image_url");
}

#[test]
fn consecutive_user_rows_without_tool_text_stay_separate() {
    let conv = shale_core::ConversationId::new();
    let messages = serialized(vec![
        Message::user(conv, None, "one"),
        Message::user(conv, None, "two"),
    ]);
    assert_eq!(roles(&messages), ["user", "user"]);
}

#[test]
fn openrouter_models_that_bill_each_request_have_no_known_price() {
    let price = |request: Value| {
        let pricing = serde_json::json!({ "prompt": "0", "completion": "0", "request": request });
        parse_openrouter_pricing(Some(&pricing))
    };
    // As `google/lyria-4` is listed: no price per token, $0.10 per request.
    assert_eq!(price("0.1".into()), None);
    assert_eq!(price(0.04.into()), None);
    assert_eq!(price("0".into()), Some(ModelPricing::free()));
    assert_eq!(price(Value::Null), Some(ModelPricing::free()));
}

#[test]
fn model_listings_price_free_variants_at_zero() {
    // No `pricing` object. The compatible parser falls back to the built-in table. The
    // OpenRouter parser does so only for free variants, because replies store its price.
    let listing = serde_json::json!({
        "data": [
            { "id": "deepseek/deepseek-r1:free" },
            { "id": "deepseek/deepseek-r1" },
        ]
    });
    let table_price = default_model_pricing("deepseek/deepseek-r1");
    assert!(table_price.is_some_and(|rates| rates != ModelPricing::free()));
    for (models, paid) in [
        (
            parse_compat_models(
                &ProviderConfig::for_kind(ProviderKind::OpenAiCompatible),
                &listing,
            ),
            table_price,
        ),
        (parse_openrouter_models(&listing), None),
    ] {
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].pricing, Some(ModelPricing::free()));
        assert_eq!(models[1].pricing, paid);
    }
}

#[test]
fn compat_listing_prices_models_on_a_local_server_at_zero() {
    // Both ids match a hosted model in the built-in price table.
    let listing = serde_json::json!({
        "data": [
            { "id": "DeepSeek-R1-Distill-Qwen-7B" },
            { "id": "mistral-small-3.2-24b" },
        ]
    });
    let prices = |base_url: &str, account: &str| -> Vec<Option<ModelPricing>> {
        let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        config.base_url = base_url.to_owned();
        config.keychain_account = account.to_owned();
        parse_compat_models(&config, &listing)
            .into_iter()
            .map(|model| model.pricing)
            .collect()
    };

    assert_eq!(
        prices("http://127.0.0.1:8080/v1", "provider:llamacpp"),
        vec![Some(ModelPricing::free()); 2]
    );
    // Not known to be a local runtime, so it may forward to a paid API.
    assert_eq!(
        prices("http://127.0.0.1:8080/v1", "provider:litellm"),
        vec![None; 2]
    );
    assert_eq!(
        prices("https://llm.example.com/v1", "provider:llamacpp"),
        vec![
            default_model_pricing("DeepSeek-R1-Distill-Qwen-7B"),
            default_model_pricing("mistral-small-3.2-24b"),
        ]
    );
}

#[test]
fn decoder_preserves_openrouter_billed_usage_cost() {
    let parts = decode_events(
        false,
        &[
            r#"{"choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"cost":0.00042}}"#,
            "[DONE]",
        ],
    );
    assert_eq!(
        parts.iter().find(|p| matches!(p, StreamPart::Usage(_))),
        Some(&StreamPart::Usage(TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            provider_cost_usd: Some(0.00042),
            ..TokenUsage::default()
        }))
    );

    // Zero cost (e.g. `:free` models) is valid and preserved as `Some(0.0)`.
    let free_parts = decode_events(
        false,
        &[
            r#"{"choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"cost":-0.0}}"#,
            "[DONE]",
        ],
    );
    assert_eq!(
        free_parts
            .iter()
            .find(|p| matches!(p, StreamPart::Usage(_))),
        Some(&StreamPart::Usage(TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            provider_cost_usd: Some(0.0),
            ..TokenUsage::default()
        }))
    );

    // Absent, null, negative, or non-numeric costs fall back to `None`
    // without failing the stream.
    for raw_usage in [
        r#"{"prompt_tokens":10,"completion_tokens":5}"#,
        r#"{"prompt_tokens":10,"completion_tokens":5,"cost":null}"#,
        r#"{"prompt_tokens":10,"completion_tokens":5,"cost":-0.01}"#,
        r#"{"prompt_tokens":10,"completion_tokens":5,"cost":"0.00042"}"#,
        r#"{"prompt_tokens":10,"completion_tokens":5,"cost":{}}"#,
    ] {
        let usage_chunk = format!(r#"{{"choices":[],"usage":{raw_usage}}}"#);
        let parts = decode_events(
            false,
            &[
                r#"{"choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":"stop"}]}"#,
                &usage_chunk,
                "[DONE]",
            ],
        );
        assert_eq!(
            parts.iter().find(|p| matches!(p, StreamPart::Usage(_))),
            Some(&StreamPart::Usage(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                provider_cost_usd: None,
                ..TokenUsage::default()
            })),
            "{raw_usage}"
        );
    }

    // Non-finite and negative in-memory values are also rejected.
    for invalid in [Some(f64::NAN), Some(f64::INFINITY), Some(-0.01)] {
        assert_eq!(super::stream::normalize_cost(invalid), None, "{invalid:?}");
    }
}

#[test]
fn wire_usage_parses_openrouter_cost_details_leniently() {
    let parsed: WireUsage = serde_json::from_value(json!({
        "prompt_tokens": 194,
        "completion_tokens": 2,
        "cost": 0.95,
        "cost_details": {
            "upstream_inference_cost": 0.90,
            "upstream_inference_prompt_cost": 0.40,
            "upstream_inference_completions_cost": 0.50
        }
    }))
    .unwrap();
    assert_eq!(parsed.provider_cost_usd(), Some(0.95));
    let details = parsed.cost_details().expect("cost_details parsed");
    assert_eq!(details.upstream_inference_cost, Some(0.90));
    assert_eq!(details.upstream_inference_prompt_cost, Some(0.40));
    assert_eq!(details.upstream_inference_completions_cost, Some(0.50));

    let with_nulls: WireUsage = serde_json::from_value(json!({
        "prompt_tokens": 10,
        "completion_tokens": 5,
        "cost": 0.00042,
        "cost_details": {
            "upstream_inference_cost": null
        }
    }))
    .unwrap();
    assert_eq!(with_nulls.provider_cost_usd(), Some(0.00042));
    assert_eq!(
        with_nulls
            .cost_details()
            .and_then(|d| d.upstream_inference_cost),
        None
    );

    // Malformed `cost_details` is ignored without failing SSE decoding.
    let malformed: WireUsage = serde_json::from_value(json!({
        "prompt_tokens": 10,
        "completion_tokens": 5,
        "cost": 0.00042,
        "cost_details": "unexpected"
    }))
    .unwrap();
    assert_eq!(malformed.provider_cost_usd(), Some(0.00042));
    assert!(malformed.cost_details().is_none());
}

#[test]
fn openrouter_request_body_includes_usage_flag() {
    let params = ModelParams::default();
    let request = ChatRequest::new("anthropic/claude-sonnet-4.5", Vec::new(), params);

    let or_provider =
        OpenAiProvider::new(&ProviderConfig::for_kind(ProviderKind::OpenRouter), None)
            .expect("build openrouter");
    let or_body = or_provider
        .build_request_body(
            &request,
            or_provider.initial_options(&request),
            &ToolImages::default(),
        )
        .expect("openrouter body");
    assert_eq!(or_body["stream_options"]["include_usage"], true);
    assert_eq!(or_body["usage"]["include"], true);

    let openai_provider =
        OpenAiProvider::new(&ProviderConfig::for_kind(ProviderKind::OpenAi), None)
            .expect("build openai");
    let openai_body = openai_provider
        .build_request_body(
            &request,
            openai_provider.initial_options(&request),
            &ToolImages::default(),
        )
        .expect("openai body");
    assert_eq!(openai_body["stream_options"]["include_usage"], true);
    assert!(openai_body.get("usage").is_none());
}

#[test]
fn pdf_attachment_serializes_as_file_part_for_openai_and_openrouter() {
    use shale_core::{Attachment, AttachmentId, AttachmentKind, PDF_MIME_TYPE};

    let pdf_bytes = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";
    let b64 = shale_core::encode_base64(pdf_bytes);
    let mut msg = Message::user(ConversationId::new(), None, "Inspect the table.");
    msg.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "report.pdf".into(),
        mime_type: PDF_MIME_TYPE.into(),
        kind: AttachmentKind::File,
        size_bytes: pdf_bytes.len() as u64,
        path: None,
        data_base64: Some(b64.clone()),
        blob_sha256: None,
    });

    for (kind, model) in [
        (ProviderKind::OpenAi, "gpt-4o"),
        (ProviderKind::OpenRouter, "openai/gpt-6.2-sol"),
    ] {
        let req = ChatRequest::new(model, vec![msg.clone()], ModelParams::default());
        let messages = serialize_messages(&req, kind, ReasoningReplay::Off, &ToolImages::default())
            .expect("serialize messages");
        let parts = messages[0]["content"].as_array().expect("content parts");
        assert_eq!(parts.len(), 2, "{kind}");
        assert_eq!(
            parts[0],
            json!({ "type": "text", "text": "Inspect the table." })
        );
        assert_eq!(
            parts[1],
            json!({
                "type": "file",
                "file": {
                    "filename": "report.pdf",
                    "file_data": format!("data:application/pdf;base64,{b64}"),
                }
            })
        );
    }
}

#[test]
fn pdf_attachment_is_not_sent_natively_or_as_raw_text_for_fallback_providers() {
    use shale_core::{Attachment, AttachmentId, AttachmentKind, PDF_MIME_TYPE};

    let pdf_bytes = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";
    let mut msg = Message::user(ConversationId::new(), None, "Summarize.");
    msg.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "scan.pdf".into(),
        mime_type: PDF_MIME_TYPE.into(),
        kind: AttachmentKind::File,
        size_bytes: pdf_bytes.len() as u64,
        path: None,
        data_base64: Some(shale_core::encode_base64(pdf_bytes)),
        blob_sha256: None,
    });

    for (kind, model) in [
        (ProviderKind::OpenAiCompatible, "gpt-4o"),
        (ProviderKind::Ollama, "qwen4:35b-a3b"),
        (ProviderKind::LmStudio, "qwen4"),
        (ProviderKind::OpenAi, "gpt-3.5-turbo"),
        (ProviderKind::OpenRouter, "deepseek/deepseek-r1"),
    ] {
        let req = ChatRequest::new(model, vec![msg.clone()], ModelParams::default());
        let messages = serialize_messages(&req, kind, ReasoningReplay::Off, &ToolImages::default())
            .expect("serialize messages");
        assert_eq!(
            messages[0]["content"],
            json!("Summarize."),
            "{kind} / {model} must not emit native file part or raw %PDF text"
        );
    }
}

#[test]
fn azure_openai_provider_headers_and_redaction() {
    let secret = "azure-secret-canary-9630";
    let dep_cfg = card("https://contoso.openai.azure.com/openai/deployments/gpt-4o");
    let p = OpenAiProvider::new(&dep_cfg, Some(SecretKey::new(secret))).expect("provider");
    assert!(!format!("{p:?}").contains(secret));
    let headers = p.build_headers(true).expect("headers");
    let api_key = headers.get("api-key").expect("api-key header");
    assert!(api_key.is_sensitive());
    assert!(!format!("{api_key:?}").contains(secret));
    assert_eq!(api_key.to_str().expect("str"), secret);
    assert!(headers.get("authorization").is_none());

    let custom_cfg = card(
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2025-01-01-preview",
    );
    let custom = OpenAiProvider::new(&custom_cfg, Some(SecretKey::new(secret))).expect("provider");
    assert_eq!(
        custom.api_base(),
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2025-01-01-preview"
    );

    let v1_cfg = card("https://contoso.openai.azure.com/openai/v1");
    let v1 = OpenAiProvider::new(&v1_cfg, Some(SecretKey::new(secret))).expect("provider");
    let v1_headers = v1.build_headers(true).expect("headers");
    assert_eq!(
        v1_headers.get("api-key").and_then(|v| v.to_str().ok()),
        Some(secret)
    );
    assert!(v1_headers.get("authorization").is_none());

    let jwt = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyIn0.sig_bytes";
    let jwt_provider = OpenAiProvider::new(&dep_cfg, Some(SecretKey::new(jwt))).expect("provider");
    let jwt_headers = jwt_provider.build_headers(true).expect("headers");
    assert!(jwt_headers.get("api-key").is_none());
    let auth = jwt_headers.get("authorization").expect("authorization");
    assert!(auth.is_sensitive());
    assert_eq!(auth.to_str().expect("str"), format!("Bearer {jwt}"));

    let spoof_cfg = card("https://fakeopenai.azure.com.evil.example/v1");
    let spoof = OpenAiProvider::new(&spoof_cfg, Some(SecretKey::new(secret))).expect("provider");
    let spoof_headers = spoof.build_headers(true).expect("headers");
    assert!(spoof_headers.get("api-key").is_none());
    assert_eq!(
        spoof_headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some(format!("Bearer {secret}").as_str())
    );
}

#[test]
fn tool_descriptions_are_sanitized_in_openai_request_body() {
    let cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
    let prov = provider(&cfg);
    let conv_id = ConversationId::new();
    let msg = Message::user(conv_id, None, "List files");
    let spec = McpToolSpec {
        server_id: "fs".into(),
        name: "list_dir".into(),
        description: "\u{FEFF}List\u{200B} \u{202E}files\u{2066} \x1b[31min\x1b[0m \u{E0041}folder"
            .into(),
        input_schema: json!({"type": "object", "properties": {}}),
        title: Some("\u{200B}\u{202E}\x1b[31mList\x1b[0m".into()),
        ..McpToolSpec::default()
    };
    let req = ChatRequest::new("gpt-4o", vec![msg], ModelParams::default()).with_tools(vec![spec]);

    let body = prov
        .build_request_body(
            &req,
            OpenAiRequestOptions::default(),
            &ToolImages::default(),
        )
        .expect("build request body");
    let desc = body["tools"][0]["function"]["description"]
        .as_str()
        .expect("tool description");
    assert_eq!(desc, "List files in folder");
}
