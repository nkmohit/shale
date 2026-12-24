//! Regression tests for issue #127: a tool call cut off by the output limit
//! must keep `FinishReason::Length` and must not be presented as executable
//! `{}` arguments.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::post;
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{Value, json};
use shale_core::ids::ConversationId;
use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, SecretKey};
use shale_core::tree::Message;
use shale_providers::{ChatRequest, FinishReason, StreamPart, build_provider};
use tokio_util::sync::CancellationToken;

async fn spawn_mock(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn sse_response(body: &'static str) -> Response {
    let stream = futures::stream::iter(std::iter::once(Ok::<Bytes, std::io::Error>(
        Bytes::from_static(body.as_bytes()),
    )));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .expect("sse response")
}

fn provider_cfg(kind: ProviderKind, base_url: String) -> ProviderConfig {
    let mut cfg = ProviderConfig::for_kind(kind);
    cfg.base_url = base_url;
    cfg
}

fn user_msg() -> Message {
    Message::user(ConversationId::new(), None, "write the notes file")
}

struct Collected {
    text: String,
    calls: Vec<(String, Value)>,
    finish: Option<FinishReason>,
}

async fn collect(kind: ProviderKind, base_url: String, model: &str) -> Collected {
    let provider = build_provider(
        &provider_cfg(kind, base_url),
        Some(SecretKey::new("sk-test")),
    )
    .expect("build provider");
    let req = ChatRequest::new(model, vec![user_msg()], ModelParams::default());
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream");
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut finish = None;
    while let Some(item) = stream.next().await {
        match item.expect("stream item") {
            StreamPart::Text(delta) => text.push_str(&delta),
            StreamPart::ToolCall {
                name, arguments, ..
            } => calls.push((name, arguments)),
            StreamPart::Finish(reason) => finish = Some(reason),
            _ => {}
        }
    }
    Collected {
        text,
        calls,
        finish,
    }
}

#[tokio::test]
async fn openai_length_keeps_partial_tool_arguments_unparsed() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            sse_response(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_trunc\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"notes.txt\\\",\\\"content\\\":\\\"hel\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":8,\"completion_tokens\":40}}\n\n",
                "data: [DONE]\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(ProviderKind::OpenAi, format!("{base}/v1"), "gpt-4.1").await;

    assert_eq!(got.finish, Some(FinishReason::Length));
    assert_eq!(got.calls.len(), 1);
    assert_eq!(got.calls[0].0, "write_file");
    assert!(
        !got.calls[0].1.is_object(),
        "partial arguments must not be executed as an object, got {}",
        got.calls[0].1
    );
    assert_ne!(got.calls[0].1, json!({}));
    assert!(
        got.calls[0].1.as_str().unwrap_or("").contains("notes.txt"),
        "raw partial arguments should be preserved, got {}",
        got.calls[0].1
    );
}

#[tokio::test]
async fn openai_length_does_not_coerce_empty_tool_arguments_to_object() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            sse_response(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_empty\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
                "data: [DONE]\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(ProviderKind::OpenAi, format!("{base}/v1"), "gpt-4.1").await;

    assert_eq!(got.finish, Some(FinishReason::Length));
    assert_eq!(got.calls.len(), 1);
    assert_eq!(
        got.calls[0].1,
        Value::String(String::new()),
        "an output-limit cutoff before any arguments must not become {{}}"
    );
}

#[tokio::test]
async fn openai_completed_tool_call_still_finishes_as_tool_calls() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            sse_response(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_ok\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"notes.txt\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(ProviderKind::OpenAi, format!("{base}/v1"), "gpt-4.1").await;

    assert_eq!(got.finish, Some(FinishReason::ToolCalls));
    assert_eq!(
        got.calls,
        vec![("write_file".into(), json!({"path": "notes.txt"}))]
    );
}

#[tokio::test]
async fn anthropic_max_tokens_preserves_length_and_partial_input() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            sse_response(concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_trunc\",\"name\":\"write_file\",\"input\":{}}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"notes.txt\\\",\\\"content\\\":\\\"hel\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":40}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::Anthropic,
        format!("{base}/v1"),
        "claude-sonnet-4-5",
    )
    .await;

    assert_eq!(got.finish, Some(FinishReason::Length));
    assert_eq!(got.calls.len(), 1);
    assert_eq!(got.calls[0].0, "write_file");
    assert!(
        got.calls[0].1.is_string(),
        "truncated input_json must stay raw text, got {}",
        got.calls[0].1
    );
    assert_ne!(got.calls[0].1, json!({}));
}

#[tokio::test]
async fn gemini_max_tokens_preserves_length_over_function_call() {
    let app = Router::new().route(
        "/v1beta/models/{model_action}",
        post(|| async {
            sse_response(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"write_file\",\"args\":{\"path\":\"notes.txt\"}}}]},\"finishReason\":\"MAX_TOKENS\"}]}\n\n",
            )
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::Google,
        format!("{base}/v1beta"),
        "gemini-2.5-pro",
    )
    .await;

    assert_eq!(got.finish, Some(FinishReason::Length));
    assert_eq!(got.calls.len(), 1);
    assert_eq!(got.calls[0].0, "write_file");
    assert_eq!(got.calls[0].1, json!({"path": "notes.txt"}));
}

#[tokio::test]
async fn gemini_max_tokens_without_args_is_not_an_empty_object() {
    let app = Router::new().route(
        "/v1beta/models/{model_action}",
        post(|| async {
            sse_response(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"write_file\"}}]},\"finishReason\":\"MAX_TOKENS\"}]}\n\n",
            )
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::Google,
        format!("{base}/v1beta"),
        "gemini-2.5-pro",
    )
    .await;

    assert_eq!(got.finish, Some(FinishReason::Length));
    assert_eq!(got.calls.len(), 1);
    assert_eq!(got.calls[0].1, Value::String(String::new()));
}

#[tokio::test]
async fn anthropic_empty_tool_input_cut_off_by_max_tokens_is_not_an_object() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            sse_response(concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_empty\",\"name\":\"write_file\",\"input\":{}}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":8}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::Anthropic,
        format!("{base}/v1"),
        "claude-sonnet-4-5",
    )
    .await;

    assert_eq!(got.finish, Some(FinishReason::Length));
    assert_eq!(
        got.calls,
        vec![("write_file".into(), Value::String(String::new()))]
    );
}

#[tokio::test]
async fn anthropic_unclosed_tool_use_is_emitted_at_message_stop() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            sse_response(concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_open\",\"name\":\"write_file\",\"input\":{}}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"notes.txt\\\"\"}}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":12}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::Anthropic,
        format!("{base}/v1"),
        "claude-sonnet-4-5",
    )
    .await;

    assert_eq!(got.finish, Some(FinishReason::Length));
    assert_eq!(got.calls.len(), 1);
    assert!(
        got.calls[0].1.is_string(),
        "unclosed tool_use must not be dropped, got {}",
        got.calls[0].1
    );
    assert_ne!(got.calls[0].1, json!({}));
}

#[tokio::test]
async fn gemini_max_tokens_in_a_later_chunk_does_not_coerce_missing_args() {
    let app = Router::new().route(
        "/v1beta/models/{model_action}",
        post(|| async {
            sse_response(concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"write_file\"}}]}}]}\n\n",
                "data: {\"candidates\":[{\"finishReason\":\"MAX_TOKENS\"}]}\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::Google,
        format!("{base}/v1beta"),
        "gemini-2.5-pro",
    )
    .await;

    assert_eq!(got.finish, Some(FinishReason::Length));
    assert_eq!(
        got.calls,
        vec![("write_file".into(), Value::String(String::new()))]
    );
}

#[tokio::test]
async fn content_filter_with_tool_fragments_is_not_a_tool_call_finish() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            sse_response(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_filt\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"notes.txt\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n",
                "data: [DONE]\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(ProviderKind::OpenAi, format!("{base}/v1"), "gpt-4.1").await;

    assert_eq!(
        got.finish,
        Some(FinishReason::ContentFilter("content_filter".into()))
    );
    assert_eq!(got.calls.len(), 1);
    assert_eq!(got.calls[0].1, json!({"path": "notes.txt"}));
}

#[tokio::test]
async fn anthropic_refusal_with_tool_use_stays_content_filter() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            sse_response(concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_ref\",\"name\":\"write_file\",\"input\":{}}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"notes.txt\\\"}\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"},\"usage\":{\"output_tokens\":6}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::Anthropic,
        format!("{base}/v1"),
        "claude-sonnet-4-5",
    )
    .await;

    assert_eq!(
        got.finish,
        Some(FinishReason::ContentFilter("refusal".into()))
    );
    assert_eq!(
        got.calls,
        vec![("write_file".into(), json!({"path": "notes.txt"}))]
    );
}

#[tokio::test]
async fn gemini_safety_in_a_later_chunk_stays_content_filter() {
    let app = Router::new().route(
        "/v1beta/models/{model_action}",
        post(|| async {
            sse_response(concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"write_file\",\"args\":{\"path\":\"notes.txt\"}}}]}}]}\n\n",
                "data: {\"candidates\":[{\"finishReason\":\"SAFETY\"}]}\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::Google,
        format!("{base}/v1beta"),
        "gemini-2.5-pro",
    )
    .await;

    assert_eq!(
        got.finish,
        Some(FinishReason::ContentFilter("SAFETY".into()))
    );
    assert_eq!(
        got.calls,
        vec![("write_file".into(), json!({"path": "notes.txt"}))]
    );
}

#[tokio::test]
async fn anthropic_context_window_exceeded_with_valid_tool_use_stays_truncated() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            sse_response(concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_ctx\",\"name\":\"write_file\",\"input\":{}}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"notes.txt\\\"}\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"model_context_window_exceeded\"},\"usage\":{\"output_tokens\":40}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::Anthropic,
        format!("{base}/v1"),
        "claude-sonnet-4-5",
    )
    .await;

    assert_eq!(got.finish, Some(FinishReason::ContextWindow));
    assert_eq!(
        got.calls,
        vec![("write_file".into(), json!({"path": "notes.txt"}))]
    );
}

#[tokio::test]
async fn anthropic_empty_tool_input_cut_off_by_context_window_is_not_an_object() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            sse_response(concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_ctx_empty\",\"name\":\"write_file\",\"input\":{}}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"model_context_window_exceeded\"},\"usage\":{\"output_tokens\":8}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::Anthropic,
        format!("{base}/v1"),
        "claude-sonnet-4-5",
    )
    .await;

    assert_eq!(got.finish, Some(FinishReason::ContextWindow));
    assert_eq!(
        got.calls,
        vec![("write_file".into(), Value::String(String::new()))]
    );
}

#[tokio::test]
async fn anthropic_context_window_exceeded_text_only_finishes_as_truncated() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            sse_response(concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Partial answer before window limit\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"model_context_window_exceeded\"},\"usage\":{\"output_tokens\":16}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::Anthropic,
        format!("{base}/v1"),
        "claude-sonnet-4-5",
    )
    .await;

    assert_eq!(got.finish, Some(FinishReason::ContextWindow));
    assert_eq!(got.text, "Partial answer before window limit");
    assert!(got.calls.is_empty());
}

#[tokio::test]
async fn anthropic_completed_tool_use_still_finishes_as_tool_calls() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            sse_response(concat!(
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_ok\",\"name\":\"write_file\",\"input\":{}}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"notes.txt\\\"}\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":12}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::Anthropic,
        format!("{base}/v1"),
        "claude-sonnet-4-5",
    )
    .await;

    assert_eq!(got.finish, Some(FinishReason::ToolCalls));
    assert_eq!(
        got.calls,
        vec![("write_file".into(), json!({"path": "notes.txt"}))]
    );
}

#[tokio::test]
async fn openai_compat_context_window_exceeded_is_not_an_output_limit() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            sse_response(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_ctx\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"notes.txt\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"model_context_window_exceeded\"}]}\n\n",
                "data: [DONE]\n\n"
            ))
        }),
    );
    let base = spawn_mock(app).await;
    let got = collect(
        ProviderKind::OpenAi,
        format!("{base}/v1"),
        "claude-sonnet-4-5",
    )
    .await;

    assert_eq!(got.finish, Some(FinishReason::ContextWindow));
    assert_eq!(
        got.calls,
        vec![("write_file".into(), json!({"path": "notes.txt"}))]
    );
}
