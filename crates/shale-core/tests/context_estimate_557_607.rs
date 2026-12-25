//! Issues #557 and #607: the context gauge must count what the next request carries.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use serde_json::json;
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, BudgetStatus, ContextBudgetBreakdown,
    ContextWindowBudget, ConversationId, ImageTokenRule, McpToolSpec, Message, ProviderKind,
    RequestContents, TokenCalibration, encode_base64, estimate_message_tokens,
    estimate_message_tokens_for, estimate_message_tokens_without_images,
    estimate_tool_schema_tokens, max_input_tokens, reserved_output_tokens,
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
        blob_sha256: None,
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
            ..McpToolSpec::default()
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
    let budget = ContextWindowBudget::for_request(contents.breakdown(), 128_000, 32_000, None);
    assert_eq!(budget.limit_tokens, 96_000);
    assert_eq!(budget.reserved_output_tokens, 32_000);
    assert_eq!(budget.remaining_tokens, 16_000);
    assert_eq!(budget.status, BudgetStatus::Warning);

    // The reply takes the whole window: one token of prompt is already too much.
    let one_token = RequestContents {
        history_tokens: 1,
        ..RequestContents::default()
    };
    let full = ContextWindowBudget::for_request(one_token.breakdown(), 128_000, 128_000, None);
    assert_eq!(full.utilization_pct, 100.0);
    assert_eq!(full.status, BudgetStatus::Critical);
    // No room is left even for a summary, so compaction would not help.
    assert!(!full.should_suggest_compaction());
}

#[test]
fn only_output_that_the_request_asks_for_is_reserved() {
    let anthropic = ProviderKind::Anthropic;
    assert_eq!(
        reserved_output_tokens(anthropic, "claude-opus-5-6", None, 64_000),
        64_000
    );
    assert_eq!(
        reserved_output_tokens(anthropic, "claude-opus-5-6", Some(8_192), 64_000),
        8_192
    );
    assert_eq!(
        reserved_output_tokens(ProviderKind::OpenAi, "gpt-4o", None, 64_000),
        0
    );
    let capped = reserved_output_tokens(ProviderKind::OpenAi, "gpt-4o", Some(500_000), 64_000);
    assert_eq!(capped, 64_000);
    let unknown_model = reserved_output_tokens(ProviderKind::OpenAi, "gpt-4o", Some(4_096), 0);
    assert_eq!(unknown_model, 4_096);
}

#[test]
fn gemini_with_a_separate_output_budget_reserves_nothing() {
    let reserve = |provider, model| reserved_output_tokens(provider, model, Some(8_000), 65_536);
    let google = ProviderKind::Google;
    assert_eq!(reserve(google, "gemini-2.5-pro"), 0);
    assert_eq!(reserve(google, "gemini-3.6-flash"), 0);
    assert_eq!(
        reserve(ProviderKind::OpenRouter, "google/gemini-2.5-flash"),
        0
    );
    // Gemini 4 shares one window between input and output.
    assert_eq!(reserve(google, "gemini-4-neon"), 8_000);
}

#[test]
fn openai_prompts_are_measured_against_the_documented_maximum_input() {
    for (model, expected) in [
        ("gpt-6.2-sol", Some(922_000)),
        ("gpt-6-luna", Some(922_000)),
        ("openai/gpt-6.2-sol", Some(922_000)),
        ("gpt-5.4-mini", Some(272_000)),
        ("gpt-5.4-nano-2026-03-17", Some(272_000)),
        ("openai/gpt-5-mini", Some(272_000)),
        ("gpt-5-chat-latest", Some(128_000)),
        ("gpt-4o", None),
        ("o3", None),
        ("openai/gpt-oss-120b", None),
        ("anthropic/claude-opus-5.5", None),
    ] {
        assert_eq!(max_input_tokens(model), expected, "{model}");
    }

    let chat = RequestContents {
        history_tokens: 275_000,
        ..RequestContents::default()
    };
    // A limit on the reply does not lift the maximum input.
    for reserved in [0, 8_000] {
        let budget = ContextWindowBudget::for_request(
            chat.breakdown(),
            400_000,
            reserved,
            max_input_tokens("gpt-5.4-mini"),
        );
        assert_eq!(budget.limit_tokens, 272_000);
        assert_eq!(budget.status, BudgetStatus::Critical);
        assert!(budget.is_over_budget() && budget.should_suggest_compaction());
    }
    // A large reply can leave less room than the maximum input.
    let long_reply =
        ContextWindowBudget::for_request(chat.breakdown(), 400_000, 200_000, Some(272_000));
    assert_eq!(long_reply.limit_tokens, 200_000);
}

#[test]
fn compaction_is_offered_only_when_it_helps() {
    let suggests = |tools_tokens, history_tokens| {
        let contents = RequestContents {
            tools_tokens,
            history_tokens,
            ..RequestContents::default()
        };
        ContextWindowBudget::for_request(contents.breakdown(), 8_192, 0, None)
            .should_suggest_compaction()
    };
    assert!(!suggests(7_000, 60));
    // The history is smaller than the summary that would replace it.
    assert!(!suggests(6_800, 300));
    assert!(suggests(3_000, 5_000));
    // Tools alone fill 85%, but without the history the prompt fits again.
    assert!(suggests(7_000, 3_000));
    assert!(!suggests(9_000, 3_000));
    // The history alone is too long, whatever else is removed.
    assert!(suggests(9_000, 9_000));
    assert!(!suggests(3_000, 2_000));
}

#[test]
fn calibration_never_shrinks_text_that_the_provider_has_not_counted() {
    let openai = ProviderKind::OpenAi;
    assert_eq!(TokenCalibration::new(openai, 10, 40), None);
    assert_eq!(TokenCalibration::new(openai, 10_000, 0), None);

    let history = RequestContents {
        history_tokens: 10_000,
        ..RequestContents::default()
    }
    .breakdown();
    let corrected = |provider, reported, text, same_path| {
        TokenCalibration::new(provider, 10_000, reported)
            .expect("large enough")
            .correct(text, same_path)
            .total()
    };
    // The same request again gives what the provider reported, however far off the estimate was.
    assert_eq!(corrected(openai, 12_000, history, true), 12_000);
    assert_eq!(corrected(openai, 6_000, history, true), 6_000);
    assert_eq!(corrected(openai, 30_000, history, true), 30_000);
    // Other text can only be raised, and by no more than two.
    assert_eq!(corrected(openai, 12_000, history, false), 12_000);
    assert_eq!(corrected(openai, 6_000, history, false), 10_000);
    assert_eq!(corrected(openai, 30_000, history, false), 20_000);
    // A large paste after a request that cost less than estimated counts in full.
    let with_paste = ContextBudgetBreakdown {
        draft_tokens: 140_000,
        ..history
    };
    assert_eq!(corrected(openai, 6_000, with_paste, true), 146_000);
    // A local runtime that cut the prompt must not make the gauge look emptier.
    let ollama = ProviderKind::Ollama;
    assert_eq!(corrected(ollama, 2_048, history, true), 10_000);
}
