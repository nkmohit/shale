use serde_json::{Value, json};
use shale_core::provider::ProviderKind;
use shale_core::tree::Message;
use shale_core::{ConversationId, ModelParams, ProviderConfig};

use crate::convert::tool_row_fixtures;
use crate::traits::ChatRequest;

use super::AnthropicProvider;
use super::messages::{holds_fetched_text, serialize_messages};
use super::options::RequestOptions;

#[test]
fn only_server_tool_results_with_content_count_as_fetched_text() {
    let search = |content: Value| json!({"type": "web_search_tool_result", "content": content});
    for fetched in [
        search(json!([{"type": "web_search_result"}])),
        json!({"type": "web_fetch_tool_result", "content": {"type": "web_fetch_result"}}),
    ] {
        assert!(holds_fetched_text(&fetched), "{fetched}");
    }
    for without in [
        json!({"type": "text", "text": "web_search_tool_result"}),
        json!({"type": "tool_use"}),
        json!({"type": "server_tool_use"}),
        search(json!([])),
        search(json!({"type": "web_search_tool_result_error"})),
        json!({"type": "web_search_tool_result"}),
    ] {
        assert!(!holds_fetched_text(&without), "{without}");
    }
}

#[test]
fn versionless_base_urls_resolve_to_v1() {
    for base in [
        "https://api.anthropic.com",
        "https://api.anthropic.com/",
        "https://api.anthropic.com/v1",
    ] {
        let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
        cfg.base_url = base.into();
        let provider = AnthropicProvider::new(&cfg, None).expect("build anthropic provider");
        assert_eq!(
            provider.chat_base.current(),
            "https://api.anthropic.com/v1",
            "base {base}"
        );
    }
}

#[test]
fn compacted_system_summary_is_preserved_in_anthropic_request() {
    let cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    let provider = AnthropicProvider::new(&cfg, None).expect("build anthropic provider");
    let conv_id = ConversationId::new();
    let summary = Message::system(
        conv_id,
        None,
        "### Compacted Branch Summary\n## Key Decisions\n- Keep O(1) cache",
    );
    let follow_up = Message::user(conv_id, Some(summary.id), "What should we do next?");
    let params = ModelParams {
        system_prompt: Some("You are a concise Rust architect.".into()),
        ..ModelParams::default()
    };
    let req = ChatRequest::new("claude-sonnet-4-20250514", vec![summary, follow_up], params);

    let built = provider
        .build_request_body(&req, RequestOptions::default())
        .expect("build request body");
    let system = built.body["system"][0]["text"]
        .as_str()
        .expect("system text block");
    assert!(
        system.contains("You are a concise Rust architect."),
        "base system prompt missing: {system}"
    );
    assert!(
        system.contains("Compacted Branch Summary") && system.contains("Keep O(1) cache"),
        "compacted branch summary must be preserved in Anthropic system prompt: {system}"
    );
    let messages = built.body["messages"].as_array().expect("messages array");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
}

fn serialized(history: Vec<Message>) -> Vec<Value> {
    let req = ChatRequest::new("claude-sonnet-4-20250514", history, ModelParams::default());
    serialize_messages(
        &req,
        RequestOptions::default(),
        "",
        ProviderKind::Anthropic.default_base_url(),
    )
    .expect("serialize messages")
    .messages
}

#[test]
fn imported_tool_row_reaches_the_model_as_user_text() {
    let messages = serialized(tool_row_fixtures::imported_history());
    let roles: Vec<_> = messages.iter().filter_map(|m| m["role"].as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "user"]);
    assert_eq!(messages[0]["content"][1]["type"], "text");
    tool_row_fixtures::assert_framed(
        messages[0]["content"][1]["text"]
            .as_str()
            .expect("tool text"),
    );
    let blocks = messages
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten();
    assert!(blocks.into_iter().all(|b| b["type"] == "text"));
}

#[test]
fn imported_tool_row_never_becomes_an_unpaired_tool_result() {
    let messages = serialized(tool_row_fixtures::native_call_then_tool_row());
    assert_eq!(messages.len(), 3);
    let blocks = messages[2]["content"].as_array().expect("user blocks");
    let types: Vec<_> = blocks.iter().filter_map(|b| b["type"].as_str()).collect();
    assert_eq!(types, ["tool_result", "text", "text"]);
    assert_eq!(blocks[0]["tool_use_id"], "call_native");
    assert!(
        blocks[0]["content"]
            .as_str()
            .is_some_and(|text| text.contains("\nnative output\n</untrusted_text>"))
    );
    assert!(
        blocks[1]["text"]
            .as_str()
            .is_some_and(|t| t.contains("imported output"))
    );
}
