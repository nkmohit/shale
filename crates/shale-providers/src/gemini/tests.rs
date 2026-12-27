use std::collections::VecDeque;

use serde_json::{Value, json};
use shale_core::provider::{ProviderConfig, ProviderKind};
use shale_core::tree::Message;

use crate::convert::{ToolImages, tool_row_fixtures};
use crate::http::{SseDecoder, join_url};
use crate::sse::SseEvent;
use crate::traits::{ChatRequest, FinishReason, StreamPart};

use super::GeminiProvider;
use super::contents::{ThinkingMode, serialize_contents};
use super::schema::sanitize_openapi_schema;
use super::stream::GeminiSseDecoder;

#[test]
fn stream_url_adds_v1beta_only_when_the_base_has_no_version() {
    const HOST: &str = "https://generativelanguage.googleapis.com";
    const VERTEX: &str = "https://aiplatform.googleapis.com/v1/publishers/google";
    const VERTEX_PROJECT: &str =
        "https://aiplatform.googleapis.com/v1/projects/p/locations/global/publishers/google";
    // LiteLLM's Vertex pass-through puts its own prefix before the version.
    const VERTEX_PROXY: &str =
        "https://gw.example.com/vertex_ai/v1/projects/p/locations/us-central1/publishers/google";
    for (base, expected_base) in [
        (HOST.to_owned(), format!("{HOST}/v1beta")),
        (format!("{HOST}/"), format!("{HOST}/v1beta")),
        (format!("{HOST}/v1beta"), format!("{HOST}/v1beta")),
        (format!("{HOST}/v1"), format!("{HOST}/v1")),
        (VERTEX.to_owned(), VERTEX.to_owned()),
        (VERTEX_PROJECT.to_owned(), VERTEX_PROJECT.to_owned()),
        (VERTEX_PROXY.to_owned(), VERTEX_PROXY.to_owned()),
    ] {
        let mut cfg = ProviderConfig::for_kind(ProviderKind::Google);
        cfg.base_url = base.clone();
        let provider = GeminiProvider::new(&cfg, None).expect("build gemini provider");
        assert_eq!(
            join_url(
                provider.chat_base.current(),
                &provider.stream_path("gemini-2.5-pro").expect("stream path")
            ),
            format!("{expected_base}/models/gemini-2.5-pro:streamGenerateContent?alt=sse"),
            "base {base}"
        );
    }
}

#[test]
fn finish_part_names_the_gemini_stop_reason() {
    let cases = [
        ("STOP", FinishReason::Stop),
        ("SAFETY", FinishReason::ContentFilter("SAFETY".into())),
        (
            "IMAGE_SAFETY",
            FinishReason::ContentFilter("IMAGE_SAFETY".into()),
        ),
        (
            "UNEXPECTED_TOOL_CALL",
            FinishReason::Other("UNEXPECTED_TOOL_CALL".into()),
        ),
    ];
    for (reason, expected) in cases {
        let mut decoder = GeminiSseDecoder::new(None);
        let mut out = VecDeque::new();
        let event = SseEvent {
            event: None,
            data: json!({"candidates": [{"finishReason": reason}]}).to_string(),
            id: None,
        };
        decoder.on_event(event, &mut out).unwrap();
        decoder.on_eof(&mut out).unwrap();
        assert_eq!(out, [StreamPart::Finish(expected)]);
    }
}

#[test]
fn sanitizes_openapi_schema() {
    let input = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "path": {
                "type": "string",
                "description": "File path",
                "default": "README.md",
                "minLength": 1
            },
            "encoding": {
                "anyOf": [{"type": "string"}, {"type": "null"}],
                "description": "Optional encoding"
            },
            "ts": {
                "type": "string",
                "format": "date-time"
            },
            "uri": {
                "type": "string",
                "format": "uri"
            }
        },
        "required": ["path"]
    });
    let out = sanitize_openapi_schema(&input);
    assert!(out.get("$schema").is_none());
    assert!(out.get("additionalProperties").is_none());
    assert_eq!(out["properties"]["path"]["type"], "string");
    assert!(out["properties"]["path"].get("default").is_none());
    assert_eq!(out["properties"]["encoding"]["type"], "string");
    assert_eq!(out["properties"]["encoding"]["nullable"], true);
    assert_eq!(out["properties"]["ts"]["format"], "date-time");
    assert!(out["properties"]["uri"].get("format").is_none());
}

#[test]
fn compacted_system_summary_is_preserved_in_gemini_request() {
    use shale_core::{ConversationId, ModelParams};

    let cfg = ProviderConfig::for_kind(ProviderKind::Google);
    let provider = GeminiProvider::new(&cfg, None).expect("build gemini provider");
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
    let req = ChatRequest::new("gemini-2.5-flash", vec![summary, follow_up], params);

    let body = provider
        .build_request_body(&req, ThinkingMode::Disabled, &ToolImages::default())
        .expect("build request body");
    let sys_text = body["systemInstruction"]["parts"][0]["text"]
        .as_str()
        .expect("systemInstruction text");
    assert!(
        sys_text.contains("You are a concise Rust architect."),
        "base system prompt missing: {sys_text}"
    );
    assert!(
        sys_text.contains("Compacted Branch Summary") && sys_text.contains("Keep O(1) cache"),
        "compacted branch summary must be preserved in Gemini systemInstruction: {sys_text}"
    );
    let contents = body["contents"].as_array().expect("contents array");
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0]["role"], "user");
}

fn serialized(history: Vec<Message>) -> Vec<Value> {
    let params = shale_core::ModelParams::default();
    serialize_contents(
        &ChatRequest::new("gemini-2.5-flash", history, params),
        "",
        &ToolImages::default(),
    )
    .expect("serialize contents")
}

#[test]
fn imported_tool_row_reaches_the_model_as_user_text() {
    let contents = serialized(tool_row_fixtures::imported_history());
    let roles: Vec<_> = contents.iter().filter_map(|m| m["role"].as_str()).collect();
    assert_eq!(roles, ["user", "model", "user"]);
    tool_row_fixtures::assert_framed(contents[0]["parts"][1]["text"].as_str().expect("tool text"));
    let parts = contents
        .iter()
        .filter_map(|m| m["parts"].as_array())
        .flatten();
    assert!(parts.into_iter().all(|p| p.get("text").is_some()));
}

#[test]
fn imported_tool_row_never_becomes_an_unpaired_function_response() {
    let contents = serialized(tool_row_fixtures::native_call_then_tool_row());
    assert_eq!(contents.len(), 3);
    let parts = contents[2]["parts"].as_array().expect("user parts");
    assert_eq!(parts.len(), 3);
    let output = &parts[0]["functionResponse"]["response"]["output"];
    assert!(
        output
            .as_str()
            .is_some_and(|text| text.contains("\nnative output\n</untrusted_text>"))
    );
    assert!(
        parts[1]["text"]
            .as_str()
            .is_some_and(|t| t.contains("imported output"))
    );
    assert_eq!(parts[2]["text"], "Continue");
}

#[test]
fn pdf_attachment_serializes_as_gemini_inline_data_without_raw_text_leak() {
    use shale_core::{Attachment, AttachmentId, AttachmentKind, ConversationId, PDF_MIME_TYPE};

    let pdf_bytes = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";
    let b64 = shale_core::encode_base64(pdf_bytes);
    let mut msg = Message::user(ConversationId::new(), None, "Check the chart.");
    msg.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "deck.pdf".into(),
        mime_type: PDF_MIME_TYPE.into(),
        kind: AttachmentKind::File,
        size_bytes: pdf_bytes.len() as u64,
        path: None,
        data_base64: Some(b64.clone()),
        blob_sha256: None,
    });

    let contents = serialized(vec![msg]);
    let parts = contents[0]["parts"].as_array().expect("user parts");
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0], json!({ "text": "Check the chart." }));
    assert_eq!(
        parts[1],
        json!({
            "inlineData": {
                "mimeType": "application/pdf",
                "data": b64,
            }
        })
    );
}

#[test]
fn pdf_attachment_exceeding_gemini_inline_limit_is_rejected() {
    use shale_core::{
        Attachment, AttachmentId, AttachmentKind, ConversationId, ModelParams, PDF_MIME_TYPE,
    };

    let mut msg = Message::user(ConversationId::new(), None, "Read this.");
    msg.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "huge.pdf".into(),
        mime_type: PDF_MIME_TYPE.into(),
        kind: AttachmentKind::File,
        size_bytes: 15_000_000,
        path: None,
        data_base64: Some("AAAA".into()),
        blob_sha256: None,
    });
    let req = ChatRequest::new("gemini-4-hydrogen", vec![msg], ModelParams::default());
    let err = serialize_contents(&req, "", &ToolImages::default())
        .expect_err("gemini rejects > 14 MB pdf");
    assert!(err.to_string().contains("14 MB"), "unexpected error: {err}");
}

#[test]
fn tool_descriptions_are_sanitized_in_gemini_request_body() {
    use shale_core::{ConversationId, McpToolSpec, ModelParams};

    let cfg = ProviderConfig::for_kind(ProviderKind::Google);
    let provider = GeminiProvider::new(&cfg, None).expect("build gemini provider");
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
    let req = ChatRequest::new("gemini-2.5-pro", vec![msg], ModelParams::default())
        .with_tools(vec![spec]);

    let body = provider
        .build_request_body(&req, ThinkingMode::Disabled, &ToolImages::default())
        .expect("build request body");
    let desc = body["tools"][0]["functionDeclarations"][0]["description"]
        .as_str()
        .expect("tool description");
    assert_eq!(desc, "List files in folder");
}
