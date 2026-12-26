//! Tests of the token counts and costs of the next request.

use shale_core::{
    Attachment, AttachmentId, AttachmentKind, BudgetStatus, Conversation, ConversationId,
    ConversationTree, CoreEvent, ImageSize, KnowledgeIndexState, Message, MessageId, MessageStatus,
    ModelInfo, ModelParams, ProviderConfig, ProviderKind, ProviderPrice, TokenMeasurement,
};

use super::super::ShaleUiState;
use super::super::knowledge::KnowledgeFolder;

#[test]
fn next_turn_estimate_follows_the_card_and_the_price_of_the_user() {
    let model_id = "DeepSeek-R1-Distill-Qwen-7B";
    let card = |base_url: &str, account: &str| ProviderConfig {
        base_url: base_url.into(),
        keychain_account: account.into(),
        ..ProviderConfig::for_kind(ProviderKind::OpenAiCompatible)
    };
    let local = card("http://127.0.0.1:8080/v1", "provider:llamacpp");
    let gateway = card("http://127.0.0.1:4000/v1", "provider:litellm");
    let cloud = card("https://llm.example.com/v1", "provider:custom");
    // No model list is loaded, as after a restart.
    let mut state = ShaleUiState {
        providers: vec![local.clone(), gateway.clone(), cloud.clone()],
        active_provider: ProviderKind::OpenAiCompatible,
        active_model_id: model_id.into(),
        ..ShaleUiState::loaded()
    };
    let mut estimate = |card: &ProviderConfig, prices: Vec<ProviderPrice>| {
        state.active_provider_id = Some(card.id);
        state.provider_prices = prices;
        state.estimated_next_turn_cost_usd(1_000)
    };
    assert_eq!(estimate(&local, Vec::new()), Some(0.0));
    assert_eq!(estimate(&gateway, Vec::new()), None);
    assert!(estimate(&cloud, Vec::new()).is_some_and(|usd| usd > 0.0));

    let price = ProviderPrice {
        provider_id: gateway.id,
        base_url: gateway.base_url.clone(),
        rates: shale_core::ModelPricing::new(1_000.0, 0.0),
    };
    assert_eq!(estimate(&gateway, vec![price]), Some(1.0));
}

#[test]
fn next_turn_context_budget_uses_cached_history_tokens_and_prefers_model_params_system_prompt() {
    let mut state = ShaleUiState::default();
    let conv = Conversation::new("Budget Cache Thread");
    let conv_id = conv.id;
    let u1 = Message::user(conv_id, None, "Explain Rust async cancellation in detail.");
    let a1 = Message::assistant(
        conv_id,
        Some(u1.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "",
        MessageStatus::Streaming,
    );
    let a1_id = a1.id;
    let tree = ConversationTree::from_messages(conv, vec![u1, a1]).expect("tree");

    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    let rebuilds_before = state.active_path_cache_rebuilds();

    let b1 = state.next_turn_context_budget("short draft");
    let b2 = state.next_turn_context_budget("much longer follow-up draft prompt text here");
    assert_eq!(
        state.active_path_cache_rebuilds(),
        rebuilds_before,
        "next_turn_context_budget must read cached history_tokens without rebuilding ActivePathCache"
    );
    assert_eq!(b1.breakdown.history_tokens, b2.breakdown.history_tokens);
    assert!(b2.breakdown.draft_tokens > b1.breakdown.draft_tokens);

    // StreamDelta updates cached history_tokens incrementally without rebuilding ActivePathCache.
    state.apply_core_event(CoreEvent::StreamDelta {
        conversation_id: conv_id,
        message_id: a1_id,
        text_delta: "Cancellation drops the Future cleanly at the next await point.".into(),
        reasoning_delta: Some("Let me think carefully about Rust futures.".into()),
    });
    let during_stream = state.next_turn_context_budget("");
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds_before);
    assert!(during_stream.breakdown.history_tokens > b1.breakdown.history_tokens);

    // StreamFinished excludes completed reasoning from next-turn history_tokens.
    state.apply_core_event(CoreEvent::StreamFinished {
        conversation_id: conv_id,
        message_id: a1_id,
        usage: None,
        latency: None,
        pricing: None,
        status: MessageStatus::Complete,
    });
    let after_stream = state.next_turn_context_budget("");
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds_before);
    assert!(after_stream.breakdown.history_tokens < during_stream.breakdown.history_tokens);

    // model_params.system_prompt takes precedence over active_preset().system_prompt.
    state.active_preset_id = state.presets.first().map(|p| p.id);
    state.model_params.system_prompt = Some(
        "Custom per-thread system prompt that is significantly longer than a default preset."
            .repeat(10),
    );
    let with_custom = state.next_turn_context_budget("");
    state.model_params.system_prompt = None;
    let with_preset = state.next_turn_context_budget("");
    assert!(
        with_custom.breakdown.system_tokens > with_preset.breakdown.system_tokens,
        "model_params.system_prompt must be reflected in next_turn_context_budget"
    );
}

#[test]
fn context_budget_counts_tools_knowledge_images_and_reserved_output() {
    let mut state = ShaleUiState::loaded();
    state.select_model(ProviderKind::OpenAi, "gpt-4o");
    state.model_params = ModelParams::default();
    state.models = vec![ModelInfo {
        id: "gpt-4o".into(),
        provider_kind: ProviderKind::OpenAi,
        display_name: "GPT-4o".into(),
        context_window: 128_000,
        max_output_tokens: 16_384,
        supports_vision: Some(true),
        supports_tools: true,
        supports_reasoning: false,
        supports_image_output: false,
        pricing: None,
    }];
    let conversation = Conversation::new("Gauge");
    let mut message = Message::user(conversation.id, None, "What is this?");
    let image_id = AttachmentId::new();
    message.attachments.push(Attachment {
        id: image_id,
        name: "shot.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 1,
        path: None,
        data_base64: Some("AAAA".into()),
        blob_sha256: None,
    });
    state.apply_core_event(CoreEvent::TokensMeasured(TokenMeasurement::Images {
        sizes: vec![(
            image_id,
            ImageSize {
                width: 2_560,
                height: 1_600,
            },
        )],
    }));
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(ConversationTree::from_messages(conversation, vec![message]).expect("tree")),
    });

    let base = state.next_turn_context_budget("draft");
    assert_eq!(base.limit_tokens, 128_000);
    assert!((1_105..1_200).contains(&base.breakdown.history_tokens));
    assert_eq!(base.breakdown.history_tokens, state.active_history_tokens());

    // Asking again, as every frame does, does not compute the budget again.
    let computations = state.context_gauge.computations();
    for _ in 0..3 {
        assert_eq!(state.next_turn_context_budget("draft"), base);
    }
    assert_eq!(state.context_gauge.computations(), computations);

    state.apply_core_event(CoreEvent::TokensMeasured(TokenMeasurement::ToolSchemas {
        tokens: 12_000,
    }));
    let with_tools = state.next_turn_context_budget("draft");
    assert_eq!(with_tools.used_tokens, base.used_tokens + 12_000);

    // A folder without indexed text adds nothing to the request.
    state.knowledge_rag_enabled = true;
    state.knowledge_folders = vec![KnowledgeFolder {
        id: "docs".into(),
        name: "docs".into(),
        path: "./docs".into(),
        indexed_files: 0,
        chunk_count: 0,
        semantic_chunk_count: None,
        enabled: true,
        index_report: None,
        index_state: KnowledgeIndexState::Ready,
        last_indexed_at: None,
        storage_bytes: None,
    }];
    assert_eq!(state.next_turn_context_budget("draft"), with_tools);
    state.knowledge_folders[0].chunk_count = 9;
    let with_knowledge = state.next_turn_context_budget("draft");
    assert_eq!(
        with_knowledge.used_tokens,
        with_tools.used_tokens + shale_core::KNOWLEDGE_RESERVE_TOKENS
    );

    state.model_params.max_tokens = Some(8_000);
    let with_reserve = state.next_turn_context_budget("draft");
    assert_eq!(with_reserve.limit_tokens, 120_000);
    assert!(with_reserve.utilization_pct > with_knowledge.utilization_pct);

    // The provider counted a quarter more than the estimate.
    state.apply_core_event(CoreEvent::TokensMeasured(TokenMeasurement::Request {
        conversation_id: ConversationId::new(),
        message_id: MessageId::new(),
        provider: ProviderKind::OpenAi,
        model_id: "gpt-4o".into(),
        estimated_tokens: 10_000,
        reported_input_tokens: 12_500,
    }));
    let calibrated = state.next_turn_context_budget("draft");
    assert_eq!(calibrated.breakdown.tools_tokens, 15_000);

    // The same image costs more on another model, without a new scan of the path.
    let rebuilds = state.active_path_cache_rebuilds();
    let on_openai = state.active_history_tokens();
    state.select_model(ProviderKind::Anthropic, "claude-opus-5-6");
    assert!(state.active_history_tokens() > on_openai + 3_000);
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds);
}

#[test]
fn a_picture_or_a_cheap_reply_does_not_shrink_a_large_paste() {
    const MODEL: &str = "mistralai/mistral-small-3.2-24b-instruct";
    let provider = ProviderKind::OpenRouter;
    let mut state = ShaleUiState::loaded();
    state.select_model(provider, MODEL);
    state.model_params = ModelParams::default();
    state.models = vec![ModelInfo {
        id: MODEL.into(),
        provider_kind: provider,
        display_name: MODEL.into(),
        context_window: 131_072,
        max_output_tokens: 16_384,
        supports_vision: Some(true),
        supports_tools: true,
        supports_reasoning: false,
        supports_image_output: false,
        pricing: None,
    }];
    let conversation = Conversation::new("Log");
    let conversation_id = conversation.id;
    let question = Message::user(conversation_id, None, "word ".repeat(4_000));
    let reply = Message::assistant(
        conversation_id,
        Some(question.id),
        provider,
        MODEL,
        "Done.",
        MessageStatus::Complete,
    );
    let reply_id = reply.id;
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(
            ConversationTree::from_messages(conversation, vec![question, reply]).expect("tree"),
        ),
    });
    let estimated_tokens = state.next_turn_context_budget("").used_tokens;
    let measured = |message_id| {
        CoreEvent::TokensMeasured(TokenMeasurement::Request {
            conversation_id,
            message_id,
            provider,
            model_id: MODEL.into(),
            estimated_tokens,
            reported_input_tokens: estimated_tokens as u64 / 2,
        })
    };

    // Measured on another branch: this path was never counted, so nothing is lowered.
    state.apply_core_event(measured(MessageId::new()));
    assert_eq!(
        state.next_turn_context_budget("").used_tokens,
        estimated_tokens
    );

    state.apply_core_event(measured(reply_id));
    let lowered = state.next_turn_context_budget("").used_tokens;
    assert!(lowered.abs_diff(estimated_tokens / 2) <= 2, "{lowered}");

    // The pasted log is new text. It must not be halved too.
    let log = "word ".repeat(140_000);
    let log_tokens = shale_core::estimate_tokens(&log);
    let with_log = state.next_turn_context_budget(&log);
    assert!(with_log.breakdown.draft_tokens >= log_tokens);
    assert_eq!(with_log.status, BudgetStatus::Critical);
}

#[test]
fn chips_and_readout_agree_with_the_gauge() {
    let mut state = ShaleUiState::loaded();
    state.select_model(ProviderKind::OpenAi, "gpt-4o");
    let attachment = |kind, mime_type: &str, data: String| Attachment {
        id: AttachmentId::new(),
        name: "attached".into(),
        mime_type: mime_type.into(),
        kind,
        size_bytes: 1,
        path: None,
        data_base64: Some(data),
        blob_sha256: None,
    };
    let log = shale_core::encode_base64("one line of a log file\n".repeat(500).as_bytes());
    state.composer_attachments = vec![
        attachment(AttachmentKind::TextSnippet, "text/plain", log),
        attachment(AttachmentKind::Image, "image/png", "AAAA".into()),
    ];
    let before = state.next_turn_estimate("Why does this fail?");
    state.apply_core_event(CoreEvent::TokensMeasured(TokenMeasurement::Request {
        conversation_id: ConversationId::new(),
        message_id: MessageId::new(),
        provider: ProviderKind::OpenAi,
        model_id: "gpt-4o".into(),
        estimated_tokens: 10_000,
        reported_input_tokens: 15_000,
    }));
    let after = state.next_turn_estimate("Why does this fail?");

    assert_eq!(after.attachment_tokens.len(), 2);
    assert!(after.attachment_tokens[0].abs_diff(before.attachment_tokens[0] * 3 / 2) <= 1);
    // The cost of a picture follows its own rule and not the ratio learned from text.
    assert_eq!(after.attachment_tokens[1], before.attachment_tokens[1]);
    let breakdown = after.budget.breakdown;
    assert_eq!(
        after.attachment_tokens.iter().sum::<usize>(),
        breakdown.attachment_tokens
    );
    let framing = breakdown.draft_tokens + breakdown.attachment_tokens
        - state.composer_token_estimate("Why does this fail?");
    assert!((5..=7).contains(&framing), "{framing}");

    state.composer_attachments.clear();
    assert_eq!(state.composer_token_estimate(""), 0);
}

#[test]
fn composer_and_token_rate_use_the_core_token_estimator() {
    let mut state = ShaleUiState::default();
    for (text, chars_div_4) in [
        ("你好世界，今天天气很好，我们去公园散步吧。", 6),
        ("日本語のテキストを入力してください。これはテストです。", 7),
        ("Привет мир, это тестовое предложение.", 10),
        ("👨\u{200D}👩\u{200D}👧\u{200D}👦👍🏽🇯🇵", 3),
    ] {
        let estimate = state.composer_token_estimate(text);
        assert_eq!(estimate, shale_core::estimate_tokens(text));
        assert!(estimate > chars_div_4, "{text}: {estimate}");
        // The gauge on the same row adds only the message framing overhead.
        assert_eq!(
            state.next_turn_context_budget(text).breakdown.draft_tokens,
            estimate + shale_core::MESSAGE_OVERHEAD_TOKENS
        );
    }

    // 4 characters: one token by chars/4, four by the core estimator.
    let open = Conversation::new("Open");
    let conversation_id = open.id;
    state.active_tree = Some(ConversationTree::new(open));
    state.apply_core_event(CoreEvent::StreamDelta {
        conversation_id,
        message_id: MessageId::new(),
        text_delta: "你好世界".into(),
        reasoning_delta: None,
    });
    assert_eq!(state.token_rate_samples.last().copied(), Some(4.0 * 22.0));
}
