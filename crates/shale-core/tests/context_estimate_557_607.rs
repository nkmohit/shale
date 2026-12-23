//! Issues #557 and #607: the context gauge must count what the next request carries.

use serde_json::json;
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, BudgetStatus, ContextWindowBudget, ConversationId,
    ImageTokenRule, McpToolSpec, Message, ProviderKind, RequestContents, calibration_factor,
    encode_base64, estimate_message_tokens, estimate_message_tokens_for,
    estimate_message_tokens_without_images, estimate_tool_schema_tokens, reserved_output_tokens,
};

fn message_with_screenshot() -> Message {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0DIHDR".to_vec();
    png.extend(2_560u32.to_be_bytes());
    png.extend(1_600u32.to_be_bytes());
    let mut message = Message::user(ConversationId::new(), None, "What is wrong here?");
    message.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "screenshot.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 1_500_000,
        path: None,
        data_base64: Some(encode_base64(&png)),
    });
    message
}

fn tools(count: usize) -> Vec<McpToolSpec> {
    (0..count)
        .map(|index| McpToolSpec {
            server_id: "github".into(),
            name: format!("tool_{index}"),
            description: "Searches issues and pull requests in a repository.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "owner": {"type": "string", "description": "Repository owner"},
                    "query": {"type": "string", "description": "Search terms"},
                },
                "required": ["owner", "query"],
            }),
        })
        .collect()
}

#[test]
fn a_screenshot_costs_what_the_provider_charges() {
    let message = message_with_screenshot();
    let text_only = estimate_message_tokens_without_images(&message);
    let image_tokens = |provider, model| {
        let rule = ImageTokenRule::for_model(provider, model);
        estimate_message_tokens_for(&message, rule) - text_only
    };

    assert_eq!(image_tokens(ProviderKind::OpenAi, "gpt-4o"), 1_105);
    assert!(image_tokens(ProviderKind::Anthropic, "claude-haiku-4-5") >= 1_000);
    assert!(image_tokens(ProviderKind::Anthropic, "claude-opus-5-6") >= 4_000);
    assert!(image_tokens(ProviderKind::Google, "gemini-2.5-flash") >= 1_000);
    // Without a model the estimate must not fall back to a few hundred tokens.
    assert!(estimate_message_tokens(&message) - text_only >= 1_000);
}

#[test]
fn tool_schemas_and_knowledge_raise_the_budget() {
    let without = RequestContents {
        draft_text: "hello",
        ..RequestContents::default()
    };
    let with_tools = RequestContents {
        tools_tokens: estimate_tool_schema_tokens(&tools(50)),
        ..without
    };
    let with_knowledge = RequestContents {
        retrieval_tokens: 2_000,
        ..with_tools
    };

    let base = without.breakdown().total();
    assert_eq!(estimate_tool_schema_tokens(&[]), 0);
    assert!(with_tools.breakdown().total() > base + 50 * 30);
    assert_eq!(
        with_knowledge.breakdown().total(),
        with_tools.breakdown().total() + 2_000
    );
}

#[test]
fn reserved_output_shrinks_the_room_for_the_prompt() {
    let contents = RequestContents {
        history_tokens: 80_000,
        ..RequestContents::default()
    };
    let budget = ContextWindowBudget::for_request(contents.breakdown(), 128_000, 32_000);
    assert_eq!(budget.limit_tokens, 96_000);
    assert_eq!(budget.reserved_output_tokens, 32_000);
    assert_eq!(budget.remaining_tokens, 16_000);
    assert_eq!(budget.status, BudgetStatus::Warning);

    // The reply takes the whole window: one token of prompt is already too much.
    let one_token = RequestContents {
        history_tokens: 1,
        ..RequestContents::default()
    };
    let full = ContextWindowBudget::for_request(one_token.breakdown(), 128_000, 128_000);
    assert_eq!(full.utilization_pct, 100.0);
    assert_eq!(full.status, BudgetStatus::Critical);
    assert!(full.should_suggest_compaction());
}

#[test]
fn only_output_that_the_request_asks_for_is_reserved() {
    let anthropic = ProviderKind::Anthropic;
    assert_eq!(reserved_output_tokens(anthropic, None, 64_000), 64_000);
    assert_eq!(
        reserved_output_tokens(anthropic, Some(8_192), 64_000),
        8_192
    );
    assert_eq!(
        reserved_output_tokens(ProviderKind::OpenAi, None, 64_000),
        0
    );
    let capped = reserved_output_tokens(ProviderKind::OpenAi, Some(500_000), 64_000);
    assert_eq!(capped, 64_000);
    let unknown_model = reserved_output_tokens(ProviderKind::OpenAi, Some(4_096), 0);
    assert_eq!(unknown_model, 4_096);
}

#[test]
fn calibration_ignores_small_requests_and_limits_the_correction() {
    let openai = ProviderKind::OpenAi;
    assert_eq!(calibration_factor(openai, 10, 40), None);
    assert_eq!(calibration_factor(openai, 10_000, 0), None);
    assert_eq!(calibration_factor(openai, 10_000, 12_000), Some(1.2));
    assert_eq!(calibration_factor(openai, 10_000, 90_000), Some(2.0));
    assert_eq!(calibration_factor(openai, 10_000, 100), Some(0.5));
    // A local runtime that cut the prompt must not make the gauge look emptier.
    let ollama = ProviderKind::Ollama;
    assert_eq!(calibration_factor(ollama, 10_000, 2_048), Some(1.0));
}
