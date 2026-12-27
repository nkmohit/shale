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

#[test]
fn pdf_attachment_serializes_as_native_document_block_before_text() {
    use shale_core::{Attachment, AttachmentId, AttachmentKind, PDF_MIME_TYPE};

    let pdf_bytes = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";
    let b64 = shale_core::encode_base64(pdf_bytes);
    let mut msg = Message::user(ConversationId::new(), None, "Summarize figure 2.");
    msg.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "paper.pdf".into(),
        mime_type: PDF_MIME_TYPE.into(),
        kind: AttachmentKind::File,
        size_bytes: pdf_bytes.len() as u64,
        path: None,
        data_base64: Some(b64.clone()),
        blob_sha256: None,
    });

    let messages = serialized(vec![msg]);
    let blocks = messages[0]["content"].as_array().expect("user blocks");
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        blocks[0],
        json!({
            "type": "document",
            "source": {
                "type": "base64",
                "media_type": "application/pdf",
                "data": b64,
            }
        })
    );
    assert_eq!(
        blocks[1],
        json!({ "type": "text", "text": "Summarize figure 2." })
    );
}

#[test]
fn pdf_attachment_enforces_anthropic_platform_size_limit_and_header() {
    use shale_core::{Attachment, AttachmentId, AttachmentKind, PDF_MIME_TYPE};

    let mut msg = Message::user(ConversationId::new(), None, "Read this.");
    msg.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "large.pdf".into(),
        mime_type: PDF_MIME_TYPE.into(),
        kind: AttachmentKind::File,
        size_bytes: 16_000_000,
        path: None,
        data_base64: Some("AAAA".into()),
        blob_sha256: None,
    });
    let req = ChatRequest::new(
        "claude-sonnet-4-20250514",
        vec![msg],
        ModelParams::default(),
    );
    let err = serialize_messages(
        &req,
        RequestOptions::default(),
        "",
        "https://bedrock-mantle.us-east-1.api.aws/anthropic/v1",
    )
    .err()
    .expect("bedrock rejects > 14 MB pdf");
    assert!(err.to_string().contains("14 MB"), "unexpected error: {err}");

    let mut bad = Message::user(ConversationId::new(), None, "Read this.");
    bad.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "fake.pdf".into(),
        mime_type: PDF_MIME_TYPE.into(),
        kind: AttachmentKind::File,
        size_bytes: 5,
        path: None,
        data_base64: Some(shale_core::encode_base64(b"hello")),
        blob_sha256: None,
    });
    let bad_req = ChatRequest::new(
        "claude-sonnet-4-20250514",
        vec![bad],
        ModelParams::default(),
    );
    let header_err = serialize_messages(
        &bad_req,
        RequestOptions::default(),
        "",
        ProviderKind::Anthropic.default_base_url(),
    )
    .err()
    .expect("non-pdf header rejected");
    assert!(
        header_err.to_string().contains("valid PDF header"),
        "unexpected error: {header_err}"
    );
}

#[test]
fn tool_descriptions_are_sanitized_in_anthropic_request_body() {
    use shale_core::McpToolSpec;

    let cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    let provider = AnthropicProvider::new(&cfg, None).expect("build anthropic provider");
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
    let req = ChatRequest::new(
        "claude-sonnet-4-20250514",
        vec![msg],
        ModelParams::default(),
    )
    .with_tools(vec![spec]);

    let built = provider
        .build_request_body(&req, RequestOptions::default())
        .expect("build request body");
    let desc = built.body["tools"][0]["description"]
        .as_str()
        .expect("tool description");
    assert_eq!(desc, "List files in folder");
}
