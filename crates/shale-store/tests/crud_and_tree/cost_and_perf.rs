use super::*;

#[test]
fn compute_cost_summary_aggregates_per_model_and_handles_local_and_cached() {
    let store = mem_store();
    let conv = Conversation::new("Cost Tracking");
    store.create_conversation(&conv).unwrap();

    let u_gpt = TokenUsage {
        input_tokens: 100_000,
        output_tokens: 50_000,
        reasoning_tokens: 0,
        cached_tokens: 20_000,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    };
    let u_claude = TokenUsage {
        input_tokens: 200_000,
        output_tokens: 100_000,
        reasoning_tokens: 10_000,
        cached_tokens: 50_000,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    };
    let u_local = TokenUsage {
        input_tokens: 500_000,
        output_tokens: 100_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    };

    let mut msgs = Vec::new();
    for i in 0..2 {
        let mut m = Message::assistant(
            conv.id,
            None,
            ProviderKind::OpenAi,
            "gpt-4.1",
            format!("gpt reply {i}"),
            MessageStatus::Complete,
        );
        m.usage = Some(u_gpt);
        msgs.push(m);
    }
    let mut claude = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-opus-4-20250514",
        "opus reply",
        MessageStatus::Complete,
    );
    claude.usage = Some(u_claude);
    msgs.push(claude);

    let mut local = Message::assistant(
        conv.id,
        None,
        ProviderKind::Ollama,
        "qwen2.5-coder:14b",
        "local reply",
        MessageStatus::Complete,
    );
    local.usage = Some(u_local);
    msgs.push(local);

    // User message without usage should be ignored.
    msgs.push(Message {
        id: MessageId::new(),
        conversation_id: conv.id,
        parent_id: None,
        role: Role::User,
        content: "hi".into(),
        reasoning: None,
        reasoning_origin: None,
        model_id: None,
        provider_id: None,
        attachments: Vec::new(),
        tool_calls: Vec::new(),
        citations: Vec::new(),
        usage: None,
        latency: None,
        pricing: None,
        created_at: Utc::now(),
        status: MessageStatus::Complete,
        error_kind: None,
        fallback_from_model: None,
        outside_origins: None,
    });

    store.insert_messages(&msgs).unwrap();

    let summary = store.compute_cost_summary().unwrap();
    assert_eq!(summary.total_requests, 4);
    assert_eq!(summary.by_model.len(), 3);
    // Highest-spend model first (claude-opus-4)
    assert_eq!(summary.by_model[0].model_id, "claude-opus-4-20250514");
    assert_eq!(summary.by_model[1].model_id, "gpt-4.1");
    assert_eq!(summary.by_model[1].request_count, 2);
    assert_eq!(summary.by_model[1].usage.input_tokens, 200_000);
    assert_eq!(summary.by_model[1].usage.cached_tokens, 40_000);

    // Local Ollama model has 0.0 USD cost.
    let ollama_row = summary
        .by_model
        .iter()
        .find(|b| b.provider_kind == ProviderKind::Ollama)
        .unwrap();
    assert!((ollama_row.cost_usd - 0.0).abs() < 1e-12);
    assert_eq!(ollama_row.usage.input_tokens, 500_000);

    let expected_gpt =
        estimate_cost_for_model(ProviderKind::OpenAi, "gpt-4.1", &u_gpt).unwrap() * 2.0;
    let expected_claude =
        estimate_cost_for_model(ProviderKind::Anthropic, "claude-opus-4-20250514", &u_claude)
            .unwrap();
    assert!((summary.total_cost_usd - (expected_gpt + expected_claude)).abs() < 1e-9);
}

/// Issue #568: chat replies of a local OpenAI-compatible server cost $0, whatever the model is
/// called. The price is stored with the reply.
#[test]
fn compute_cost_summary_uses_the_price_stored_with_a_reply() {
    use shale_core::{ModelPricing, ReplyPricing};

    let store = mem_store();
    let conv = Conversation::new("Local runtimes");
    store.create_conversation(&conv).unwrap();
    let reply = |pricing| {
        let mut message = Message::assistant(
            conv.id,
            None,
            ProviderKind::OpenAiCompatible,
            "DeepSeek-R1-Distill-Qwen-7B",
            "reply",
            MessageStatus::Complete,
        );
        message.usage = Some(TokenUsage {
            input_tokens: 1_000_000,
            ..TokenUsage::default()
        });
        message.pricing = pricing;
        message
    };
    let totals = || {
        let summary = store.compute_cost_summary().unwrap();
        (
            summary.total_requests,
            summary.unpriced_requests,
            summary.total_cost_usd,
        )
    };

    let mut free = reply(Some(ReplyPricing::Rates(ModelPricing::free())));
    store.insert_message(&free).unwrap();
    assert_eq!(store.get_message(free.id).unwrap().pricing, free.pricing);
    assert_eq!(totals(), (1, 0, 0.0));

    store
        .insert_message(&reply(Some(ReplyPricing::Unknown)))
        .unwrap();
    assert_eq!(totals(), (2, 1, 0.0));

    let own_price = ReplyPricing::Rates(ModelPricing::new(3.0, 0.0));
    store.insert_message(&reply(Some(own_price))).unwrap();
    assert_eq!(totals(), (3, 1, 3.0));

    // The price is usually known only when the reply is finished.
    free.pricing = Some(own_price);
    store.update_message(&free).unwrap();
    assert_eq!(totals(), (3, 1, 6.0));

    // The ledger keeps the price after the chat is gone.
    assert!(store.delete_conversation(conv.id).unwrap());
    assert_eq!(totals(), (3, 1, 6.0));
}

#[test]
fn cost_summary_prices_openrouter_free_variants_at_zero() {
    let store = mem_store();
    let conv = Conversation::new("OpenRouter free variant");
    store.create_conversation(&conv).unwrap();
    let mut reply = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenRouter,
        "deepseek/deepseek-r1:free",
        "free reply",
        MessageStatus::Complete,
    );
    reply.usage = Some(TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..Default::default()
    });
    store.insert_messages(&[reply]).unwrap();

    let summary = store.compute_cost_summary().unwrap();
    assert_eq!(summary.total_requests, 1);
    assert_eq!(summary.unpriced_requests, 0);
    assert_eq!(summary.total_cost_usd, 0.0);
}

#[test]
fn fork_from_does_not_double_count_usage_or_cost() {
    let store = mem_store();
    let conv = Conversation::new("Cost Dedup Original");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let u1 = tree
        .insert_message(Message::user(conv_id, None, "Summarize this book"))
        .unwrap();
    let mut a1 = Message::assistant(
        conv_id,
        Some(u1),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Here is the summary.",
        MessageStatus::Complete,
    );
    a1.usage = Some(TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    a1.latency = Some(ResponseLatency::from_metrics(120, 1_500, 90));
    let a1_id = tree.insert_message(a1).unwrap();
    store.save_tree(&tree).unwrap();

    let baseline = store.compute_cost_summary().unwrap();
    assert_eq!(baseline.total_requests, 1);
    assert_eq!(baseline.total_usage.input_tokens, 1_000_000);
    assert!((baseline.total_cost_usd - 2.5).abs() < 1e-9);

    // Fork once and persist via save_tree: cost and token counts must NOT double.
    let fork1 = tree.fork_from(a1_id, "Fork 1").unwrap();
    let fork1_id = fork1.conversation().id;
    let fork1_leaf = fork1.conversation().active_leaf.unwrap();
    store.save_tree(&fork1).unwrap();

    let after_fork1 = store.compute_cost_summary().unwrap();
    assert_eq!(after_fork1.total_requests, 1);
    assert_eq!(after_fork1.total_usage.input_tokens, 1_000_000);
    assert!((after_fork1.total_cost_usd - 2.5).abs() < 1e-9);

    // Reloaded forked messages have cleared usage and latency in SQLite.
    let reloaded_fork1 = store.load_tree(fork1_id).unwrap();
    for msg in reloaded_fork1.all_messages() {
        assert_eq!(msg.usage, None);
        assert_eq!(msg.latency, None);
    }

    // Fork a second time (including from the fork itself): still no inflation.
    let fork2 = reloaded_fork1.fork_from(fork1_leaf, "Fork 2").unwrap();
    store.save_tree(&fork2).unwrap();
    let after_fork2 = store.compute_cost_summary().unwrap();
    assert_eq!(after_fork2.total_requests, 1);
    assert_eq!(after_fork2.total_usage.input_tokens, 1_000_000);
    assert!((after_fork2.total_cost_usd - 2.5).abs() < 1e-9);

    // Adding a brand-new reply on the forked conversation counts ONLY the new reply.
    let u2 = Message::user(fork1_id, Some(fork1_leaf), "Follow-up on fork");
    let u2_id = u2.id;
    store.insert_message(&u2).unwrap();
    let mut a2 = Message::assistant(
        fork1_id,
        Some(u2_id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "New forked answer.",
        MessageStatus::Complete,
    );
    a2.usage = Some(TokenUsage {
        input_tokens: 500_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    store.insert_message(&a2).unwrap();

    let after_new_turn = store.compute_cost_summary().unwrap();
    assert_eq!(after_new_turn.total_requests, 2);
    assert_eq!(after_new_turn.total_usage.input_tokens, 1_500_000);
    assert!((after_new_turn.total_cost_usd - 3.75).abs() < 1e-9);
}

#[test]
fn compute_cost_summary_tracks_cache_writes_legacy_json_and_unpriced_requests() {
    let store = mem_store();
    let conv = Conversation::new("Issue 129 Cost Tracking");
    store.create_conversation(&conv).unwrap();

    // 1. Opus 4.7 with cache writes: 100k uncached ($0.50) + 200k cache-read ($0.10)
    //    + 400k cache-write ($2.50 @ 1.25x = $6.25/M) + 20k output ($0.50) = $3.60.
    let mut opus47 = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-opus-4-7",
        "opus 4.7 reply",
        MessageStatus::Complete,
    );
    opus47.usage = Some(TokenUsage {
        input_tokens: 700_000,
        output_tokens: 20_000,
        reasoning_tokens: 0,
        cached_tokens: 200_000,
        cache_creation_tokens: 400_000,
        provider_cost_usd: None,
    });
    store.insert_message(&opus47).unwrap();

    // 2. Unpriced cloud model: must increment unpriced_requests instead of counting as $0.
    let mut unpriced = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-experimental-unpriced",
        "unpriced reply",
        MessageStatus::Complete,
    );
    unpriced.usage = Some(TokenUsage {
        input_tokens: 50_000,
        output_tokens: 10_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    store.insert_message(&unpriced).unwrap();

    // 3. Local model: genuinely free ($0.00), NOT unpriced.
    let mut local = Message::assistant(
        conv.id,
        None,
        ProviderKind::Ollama,
        "my-custom-local-gguf",
        "local reply",
        MessageStatus::Complete,
    );
    local.usage = Some(TokenUsage {
        input_tokens: 10_000,
        output_tokens: 5_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    store.insert_message(&local).unwrap();

    // 4. Legacy SQLite JSON without `cache_creation_tokens` still deserializes cleanly.
    let mut legacy = Message::assistant(
        conv.id,
        None,
        ProviderKind::Google,
        "gemini-3-flash-preview",
        "gemini 3 flash reply",
        MessageStatus::Complete,
    );
    let legacy_usage: TokenUsage = serde_json::from_str(
        r#"{"input_tokens":1000000,"output_tokens":0,"reasoning_tokens":0,"cached_tokens":0}"#,
    )
    .unwrap();
    assert_eq!(legacy_usage.cache_creation_tokens, 0);
    legacy.usage = Some(legacy_usage);
    store.insert_message(&legacy).unwrap();

    // 5. Hosted open-weight models on cloud providers (OpenRouter / Groq / Cerebras)
    //    must NOT silently bill $0 as free local models; they count as unpriced_requests.
    let mut or_llama = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenRouter,
        "meta-llama/llama-3.3-70b-instruct",
        "openrouter llama reply",
        MessageStatus::Complete,
    );
    or_llama.usage = Some(TokenUsage {
        input_tokens: 25_000,
        output_tokens: 5_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    store.insert_message(&or_llama).unwrap();

    let mut groq_llama = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAiCompatible,
        "llama-3.3-70b-versatile",
        "groq llama reply",
        MessageStatus::Complete,
    );
    groq_llama.usage = Some(TokenUsage {
        input_tokens: 30_000,
        output_tokens: 4_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    store.insert_message(&groq_llama).unwrap();

    let summary = store.compute_cost_summary().unwrap();
    assert_eq!(summary.total_requests, 6);
    assert_eq!(summary.unpriced_requests, 3);
    assert_eq!(summary.total_usage.cache_creation_tokens, 400_000);
    // $3.60 (opus 4.7) + $0.50 (gemini-3-flash-preview) = $4.10
    assert!(
        (summary.total_cost_usd - 4.10).abs() < 1e-9,
        "expected $4.10, got {}",
        summary.total_cost_usd
    );

    for unpriced_model in [
        "claude-experimental-unpriced",
        "meta-llama/llama-3.3-70b-instruct",
        "llama-3.3-70b-versatile",
    ] {
        let row = summary
            .by_model
            .iter()
            .find(|r| r.model_id == unpriced_model)
            .unwrap_or_else(|| panic!("missing row for {unpriced_model}"));
        assert_eq!(row.unpriced_requests, 1, "model {unpriced_model}");
        assert!((row.cost_usd - 0.0).abs() < 1e-9, "model {unpriced_model}");
    }

    let local_row = summary
        .by_model
        .iter()
        .find(|r| r.model_id == "my-custom-local-gguf")
        .expect("local row");
    assert_eq!(local_row.unpriced_requests, 0);
    assert!((local_row.cost_usd - 0.0).abs() < 1e-9);
}

#[test]
fn compute_cost_summary_includes_arena_columns_and_merges_with_messages() {
    let store = mem_store();
    let conv = Conversation::new("Chat + Arena");
    store.create_conversation(&conv).unwrap();

    // 1. Baseline chat message on gpt-4o: 1M input => $2.50.
    let mut chat_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4o",
        "chat reply",
        MessageStatus::Complete,
    );
    chat_msg.usage = Some(TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    store.insert_message(&chat_msg).unwrap();

    // 2. Arena session with 4 columns:
    //    - col 0: gpt-4o (cost_usd: None -> falls back to estimate_cost_for_model = $2.25)
    //    - col 1: claude-sonnet-4-6 (explicit cost_usd: Some(1.35))
    //    - col 2: unpriced OpenRouter model (cost_usd: None -> unpriced_requests += 1)
    //    - col 3: failed column with usage: None (ignored)
    let mut col0 = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default());
    col0.content = "arena gpt-4o reply".into();
    col0.status = MessageStatus::Complete;
    col0.usage = Some(TokenUsage {
        input_tokens: 500_000,
        output_tokens: 100_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });

    let mut col1 = ArenaColumn::new(
        ProviderKind::Anthropic,
        "claude-sonnet-4-6",
        ModelParams::default(),
    );
    col1.content = "arena claude reply".into();
    col1.status = MessageStatus::Complete;
    col1.usage = Some(TokenUsage {
        input_tokens: 200_000,
        output_tokens: 50_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    col1.cost_usd = Some(1.35);

    let mut col2 = ArenaColumn::new(
        ProviderKind::OpenRouter,
        "vendor/unpriced-arena-model",
        ModelParams::default(),
    );
    col2.content = "arena unpriced reply".into();
    col2.status = MessageStatus::Complete;
    col2.usage = Some(TokenUsage {
        input_tokens: 10_000,
        output_tokens: 2_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });

    let mut col3 = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o-mini", ModelParams::default());
    col3.status = MessageStatus::Error("timeout".into());

    let mut session =
        ArenaSession::new("Compare models", vec![col0, col1, col2, col3]).expect("valid session");
    store.save_arena_session(&session).unwrap();

    let summary = store.compute_cost_summary().unwrap();
    // 1 chat message + 3 arena columns with usage = 4 requests (failed col3 ignored).
    assert_eq!(summary.total_requests, 4);
    assert_eq!(summary.unpriced_requests, 1);
    assert_eq!(summary.total_usage.input_tokens, 1_710_000);
    assert_eq!(summary.total_usage.output_tokens, 152_000);
    // $2.50 (chat gpt-4o) + $2.25 (arena gpt-4o) + $1.35 (arena claude) = $6.10.
    assert!(
        (summary.total_cost_usd - 6.10).abs() < 1e-9,
        "expected $6.10, got {}",
        summary.total_cost_usd
    );

    let gpt_row = summary
        .by_model
        .iter()
        .find(|r| r.provider_kind == ProviderKind::OpenAi && r.model_id == "gpt-4o")
        .expect("merged gpt-4o row");
    assert_eq!(gpt_row.request_count, 2);
    assert_eq!(gpt_row.usage.input_tokens, 1_500_000);
    assert_eq!(gpt_row.usage.output_tokens, 100_000);
    assert!((gpt_row.cost_usd - 4.75).abs() < 1e-9);

    let unpriced_row = summary
        .by_model
        .iter()
        .find(|r| r.model_id == "vendor/unpriced-arena-model")
        .expect("unpriced arena row");
    assert_eq!(unpriced_row.request_count, 1);
    assert_eq!(unpriced_row.unpriced_requests, 1);
    assert!((unpriced_row.cost_usd - 0.0).abs() < 1e-9);

    // 3. Picking winner and promoting into a chat with usage=None must not double-count.
    session.pick_winner(0).unwrap();
    store.save_arena_session(&session).unwrap();
    let promoted = Conversation::new("Promoted Arena Winner");
    store.create_conversation(&promoted).unwrap();
    let promoted_msg = Message::assistant(
        promoted.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4o",
        "arena gpt-4o reply",
        MessageStatus::Complete,
    );
    store.insert_message(&promoted_msg).unwrap();

    let after_promote = store.compute_cost_summary().unwrap();
    assert_eq!(after_promote.total_requests, 4);
    assert!((after_promote.total_cost_usd - 6.10).abs() < 1e-9);

    // 4. Deleting the arena session keeps its spend: the money was already spent.
    assert!(store.delete_arena_session(session.id).unwrap());
    let after_delete = store.compute_cost_summary().unwrap();
    assert_eq!(after_delete.total_requests, 4);
    assert!((after_delete.total_cost_usd - 6.10).abs() < 1e-9);
}

#[test]
fn compute_cost_summary_filters_by_7d_30d_and_all_time_periods() {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(shale_store::MemorySecretStore::new());
    let store = Store::open_in_memory(secrets).unwrap();
    let now = chrono::Utc::now();

    let conv = Conversation::new("Issue 115 Period Filtering");
    store.create_conversation(&conv).unwrap();

    let make_msg = |days_ago: i64, input_tokens: u64, output_tokens: u64| {
        let mut msg = Message::assistant(
            conv.id,
            None,
            ProviderKind::OpenAi,
            "gpt-5.4",
            format!("reply {days_ago}d ago"),
            MessageStatus::Complete,
        );
        msg.created_at = now - chrono::Duration::days(days_ago);
        msg.usage = Some(TokenUsage {
            input_tokens,
            output_tokens,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        });
        msg
    };

    // Seed messages at 2 days, 15 days, and 60 days ago with distinct token counts.
    let m_2d = make_msg(2, 1_000_000, 0);
    let m_15d = make_msg(15, 2_000_000, 0);
    let m_60d = make_msg(60, 4_000_000, 0);

    let cost_2d = shale_core::estimate_cost_for_model(
        ProviderKind::OpenAi,
        "gpt-5.4",
        m_2d.usage.as_ref().unwrap(),
    )
    .expect("gpt-5.4 priced");
    let cost_15d = shale_core::estimate_cost_for_model(
        ProviderKind::OpenAi,
        "gpt-5.4",
        m_15d.usage.as_ref().unwrap(),
    )
    .expect("gpt-5.4 priced");
    let cost_60d = shale_core::estimate_cost_for_model(
        ProviderKind::OpenAi,
        "gpt-5.4",
        m_60d.usage.as_ref().unwrap(),
    )
    .expect("gpt-5.4 priced");

    store.insert_message(&m_2d).unwrap();
    store.insert_message(&m_15d).unwrap();
    store.insert_message(&m_60d).unwrap();

    let summary_7d = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::Last7Days, now)
        .unwrap();
    assert_eq!(summary_7d.total_requests, 1);
    assert_eq!(summary_7d.total_usage.input_tokens, 1_000_000);
    assert!((summary_7d.total_cost_usd - cost_2d).abs() < 1e-9);

    let summary_30d = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::Last30Days, now)
        .unwrap();
    assert_eq!(summary_30d.total_requests, 2);
    assert_eq!(summary_30d.total_usage.input_tokens, 3_000_000);
    assert!((summary_30d.total_cost_usd - (cost_2d + cost_15d)).abs() < 1e-9);

    let summary_all = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::AllTime, now)
        .unwrap();
    assert_eq!(summary_all.total_requests, 3);
    assert_eq!(summary_all.total_usage.input_tokens, 7_000_000);
    assert!((summary_all.total_cost_usd - (cost_2d + cost_15d + cost_60d)).abs() < 1e-9);

    // Unfiltered convenience method matches AllTime.
    assert_eq!(store.compute_cost_summary().unwrap(), summary_all);

    // Arena sessions must also respect the period cutoff so old Arena spend does not leak.
    let make_arena = |days_ago: i64, cost_usd: f64| {
        let mut col = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default());
        col.content = format!("arena {days_ago}d ago");
        col.status = MessageStatus::Complete;
        col.usage = Some(TokenUsage {
            input_tokens: 100_000,
            output_tokens: 0,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        });
        col.cost_usd = Some(cost_usd);
        let mut session = ArenaSession::new("Arena period test", vec![col]).unwrap();
        session.created_at = now - chrono::Duration::days(days_ago);
        session
    };
    store.save_arena_session(&make_arena(3, 1.0)).unwrap();
    store.save_arena_session(&make_arena(20, 2.0)).unwrap();
    store.save_arena_session(&make_arena(60, 4.0)).unwrap();

    let with_arena_7d = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::Last7Days, now)
        .unwrap();
    assert_eq!(with_arena_7d.total_requests, 2);
    assert!((with_arena_7d.total_cost_usd - (cost_2d + 1.0)).abs() < 1e-9);

    let with_arena_30d = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::Last30Days, now)
        .unwrap();
    assert_eq!(with_arena_30d.total_requests, 4);
    assert!((with_arena_30d.total_cost_usd - (cost_2d + cost_15d + 3.0)).abs() < 1e-9);

    let with_arena_all = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::AllTime, now)
        .unwrap();
    assert_eq!(with_arena_all.total_requests, 6);
    assert!((with_arena_all.total_cost_usd - (cost_2d + cost_15d + cost_60d + 7.0)).abs() < 1e-9);
}

#[test]
fn load_tree_call_count_and_fast_path_message_decoding() {
    let store = mem_store();
    assert_eq!(store.load_tree_call_count(), 0);

    let conv = Conversation::new("Fast-Path Decode Check");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let sys = Message {
        id: MessageId::new(),
        conversation_id: conv_id,
        parent_id: None,
        role: Role::System,
        content: "System prompt".into(),
        reasoning: None,
        reasoning_origin: None,
        model_id: None,
        provider_id: None,
        attachments: Vec::new(),
        tool_calls: Vec::new(),
        citations: Vec::new(),
        usage: None,
        latency: None,
        pricing: None,
        created_at: chrono::Utc::now(),
        status: MessageStatus::Complete,
        error_kind: None,
        fallback_from_model: None,
        outside_origins: None,
    };
    let sys_id = tree.insert_message(sys).unwrap();

    let mut usr = Message::user(conv_id, Some(sys_id), "Hello with attachment");
    usr.attachments.push(shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        name: "note.txt".into(),
        mime_type: "text/plain".into(),
        kind: shale_core::AttachmentKind::TextSnippet,
        size_bytes: 5,
        path: None,
        data_base64: Some("aGVsbG8=".into()),
        blob_sha256: None,
    });
    let usr_id = tree.insert_message(usr).unwrap();

    let mut asst_streaming = Message::assistant(
        conv_id,
        Some(usr_id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "partial",
        MessageStatus::Streaming,
    );
    asst_streaming
        .tool_calls
        .push(shale_core::ToolCallRecord::pending(
            "local",
            "search",
            serde_json::json!({"q": "rust"}),
        ));
    let _asst_streaming_id = tree.insert_message(asst_streaming).unwrap();

    let asst_pending = Message::assistant(
        conv_id,
        Some(usr_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-5",
        "",
        MessageStatus::Pending,
    );
    let _asst_pending_id = tree.insert_message(asst_pending).unwrap();

    let asst_cancelled = Message::assistant(
        conv_id,
        Some(usr_id),
        ProviderKind::Google,
        "gemini-2.5-pro",
        "stopped",
        MessageStatus::Cancelled,
    );
    let _asst_cancelled_id = tree.insert_message(asst_cancelled).unwrap();

    let asst_error = Message::assistant(
        conv_id,
        Some(usr_id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "",
        MessageStatus::Error("upstream timeout".into()),
    );
    let asst_error_id = tree.insert_message(asst_error).unwrap();

    let tool_msg = Message {
        id: MessageId::new(),
        conversation_id: conv_id,
        parent_id: Some(asst_error_id),
        role: Role::Tool,
        content: "tool output".into(),
        reasoning: None,
        reasoning_origin: None,
        model_id: None,
        provider_id: None,
        attachments: Vec::new(),
        tool_calls: Vec::new(),
        citations: Vec::new(),
        usage: None,
        latency: None,
        pricing: None,
        created_at: chrono::Utc::now(),
        status: MessageStatus::Complete,
        error_kind: None,
        fallback_from_model: None,
        outside_origins: None,
    };
    let tool_id = tree.insert_message(tool_msg).unwrap();

    store.save_tree(&tree).unwrap();
    assert_eq!(store.load_tree_call_count(), 0);

    let loaded = store.load_tree(conv_id).unwrap();
    assert_eq!(store.load_tree_call_count(), 1);
    assert_eq!(loaded.len(), 7);
    assert_eq!(loaded.get(sys_id).unwrap().role, Role::System);
    assert_eq!(loaded.get(usr_id).unwrap().attachments.len(), 1);
    assert_eq!(
        loaded.get(asst_error_id).unwrap().status,
        MessageStatus::Error("upstream timeout".into())
    );
    assert_eq!(loaded.get(tool_id).unwrap().role, Role::Tool);

    let _ = store.load_tree(conv_id).unwrap();
    assert_eq!(store.load_tree_call_count(), 2);
}

/// The chat must show the cost that the Arena column showed.
#[test]
fn arena_answers_keep_their_saved_price_in_the_chat() {
    use shale_core::{ModelPricing, ReplyPricing};

    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    let conv = Conversation::new("Arena");
    store.create_conversation(&conv).unwrap();
    let leaf = Message::user(conv.id, None, "earlier");
    store.insert_message(&leaf).unwrap();
    let prices = [
        Some(ReplyPricing::Rates(ModelPricing::new(7.0, 11.0))),
        Some(ReplyPricing::Unknown),
        None,
    ];
    let columns = prices
        .iter()
        .map(|_| {
            ArenaColumn::new(
                ProviderKind::OpenAiCompatible,
                "gpt-4o",
                ModelParams::default(),
            )
        })
        .collect();
    let mut session =
        ArenaSession::new("Prompt", columns)
            .unwrap()
            .with_context(shale_core::ArenaContext {
                conversation_id: conv.id,
                leaf_id: leaf.id,
                user_message_id: shale_core::MessageId::new(),
                use_knowledge: false,
            });
    for (column, pricing) in session.columns.iter_mut().zip(prices) {
        column.status = MessageStatus::Complete;
        column.content = "answer".into();
        column.pricing = pricing;
    }
    let messages = session.branch_messages(Utc::now(), |_| false);
    store
        .insert_arena_branches(conv.id, &messages, None)
        .unwrap();
    let tree = store.load_tree(conv.id).unwrap();
    let stored: Vec<_> = messages[1..]
        .iter()
        .map(|answer| tree.get(answer.id).unwrap().pricing)
        .collect();
    assert_eq!(stored, prices);
}

#[test]
fn retried_arena_columns_and_their_branches_are_counted_once() {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    let usage = TokenUsage {
        input_tokens: 1_000,
        output_tokens: 100,
        ..TokenUsage::default()
    };
    let conv = Conversation::new("Arena");
    store.create_conversation(&conv).unwrap();
    let leaf = Message::user(conv.id, None, "earlier");
    store.insert_message(&leaf).unwrap();

    let column = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default());
    let mut session = ArenaSession::new("Prompt", vec![column])
        .unwrap()
        .with_context(shale_core::ArenaContext {
            conversation_id: conv.id,
            leaf_id: leaf.id,
            user_message_id: shale_core::MessageId::new(),
            use_knowledge: false,
        });
    session.columns[0].status = MessageStatus::Cancelled;
    session.columns[0].usage = Some(usage);
    session.columns[0].cost_usd = Some(1.0);
    session
        .restart_column(0, ProviderKind::OpenAi, "gpt-4o", ModelParams::default())
        .unwrap();
    session.columns[0].status = MessageStatus::Complete;
    session.columns[0].content = "answer".into();
    session.columns[0].usage = Some(usage);
    session.columns[0].cost_usd = Some(2.0);
    store.save_arena_session(&session).unwrap();
    let stored = store.load_arena_session(session.id).unwrap();
    // `created_at` is left out: SQLite keeps microseconds and some clocks are finer.
    assert_eq!(
        (&stored.columns, stored.context, stored.winner),
        (&session.columns, session.context, session.winner)
    );

    let messages = session.branch_messages(Utc::now(), |_| false);
    let answer_id = messages[1].id;
    store
        .insert_arena_branches(conv.id, &messages, Some(answer_id))
        .unwrap();
    let tree = store.load_tree(conv.id).unwrap();
    assert_eq!(tree.conversation().active_leaf, Some(answer_id));
    assert_eq!(tree.get(answer_id).unwrap().usage, Some(usage));
    assert!(
        session
            .branch_messages(Utc::now(), |id| tree.get(id).is_some())
            .is_empty()
    );

    let summary = store.compute_cost_summary().unwrap();
    assert_eq!(summary.total_requests, 2);
    assert!((summary.total_cost_usd - 3.0).abs() < 1e-9);
    assert!(store.delete_conversation(conv.id).unwrap());
    let summary = store.compute_cost_summary().unwrap();
    assert_eq!(summary.total_requests, 2);
    assert!((summary.total_cost_usd - 3.0).abs() < 1e-9);
}

/// Gemini 2.5 Pro got cheaper on 2026-12-01. Usage must be costed at the rates of
/// its own date, whenever the summary is computed, and not from one summed group.
#[test]
fn compute_cost_summary_prices_usage_at_the_rates_of_its_own_date() {
    let store = mem_store();
    let conv = Conversation::new("Price change");
    store.create_conversation(&conv).unwrap();

    let change = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    let usage = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..TokenUsage::default()
    };
    for created_at in [
        change - Duration::days(1),
        change - Duration::microseconds(1),
        change,
    ] {
        let mut msg = Message::assistant(
            conv.id,
            None,
            ProviderKind::Google,
            "gemini-2.5-pro",
            "reply",
            MessageStatus::Complete,
        );
        msg.created_at = created_at;
        msg.usage = Some(usage);
        store.insert_message(&msg).unwrap();
    }

    // The clock at which the summaries are computed: all of this usage is in the past.
    let now = change + Duration::days(7);
    // Two requests at $1.25 + $10.00 and one at $0.75 + $3.75, still one row per model.
    let summary = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::AllTime, now)
        .unwrap();
    assert_eq!(summary.by_model.len(), 1);
    assert_eq!(summary.total_requests, 3);
    assert!((summary.total_cost_usd - 27.00).abs() < 1e-9);

    let since_change = store
        .compute_cost_summary_for_period(shale_core::CostPeriod::Last7Days, now)
        .unwrap();
    assert_eq!(since_change.total_requests, 1);
    assert!((since_change.total_cost_usd - 4.50).abs() < 1e-9);

    // An Arena column without a recorded cost uses the date of its session.
    for (created_at, expected_total) in [(change - Duration::days(1), 38.25), (change, 42.75)] {
        let mut column = ArenaColumn::new(
            ProviderKind::Google,
            "gemini-2.5-pro",
            ModelParams::default(),
        );
        column.usage = Some(usage);
        let mut session = ArenaSession::new("Compare", vec![column]).unwrap();
        session.created_at = created_at;
        store.save_arena_session(&session).unwrap();
        let total = store
            .compute_cost_summary_for_period(shale_core::CostPeriod::AllTime, now)
            .unwrap()
            .total_cost_usd;
        assert!((total - expected_total).abs() < 1e-9, "got {total}");
    }
    // Before the change, the usage dated after it is priced at the old rates.
    let total = store
        .compute_cost_summary_for_period(
            shale_core::CostPeriod::AllTime,
            change - Duration::hours(1),
        )
        .unwrap()
        .total_cost_usd;
    assert!((total - 56.25).abs() < 1e-9, "got {total}");
}

#[test]
fn openrouter_billed_cost_persists_and_wins_in_analytics() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("shale.sqlite");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    let conv = Conversation::new("OpenRouter Billing");
    store.create_conversation(&conv).unwrap();

    // 1. Billed cost wins over higher ReplyPricing::Rates on message persistence and analytics.
    let mut billed_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenRouter,
        "anthropic/claude-sonnet-4.5",
        "billed",
        MessageStatus::Complete,
    );
    billed_msg.pricing = Some(shale_core::ReplyPricing::Rates(
        shale_core::ModelPricing::new(10.0, 20.0),
    ));
    billed_msg.usage = Some(TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        provider_cost_usd: Some(0.00042),
        ..TokenUsage::default()
    });
    store.insert_message(&billed_msg).unwrap();
    let reloaded = store.get_message(billed_msg.id).unwrap();
    assert_eq!(reloaded.usage.unwrap().provider_cost_usd, Some(0.00042));
    assert_eq!(reloaded.estimated_cost_usd(), Some(0.00042));

    // 2. Unpriced model with billed cost is counted at its billed cost, not unpriced.
    let mut unpriced_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenRouter,
        "vendor/custom-unpriced",
        "unpriced with bill",
        MessageStatus::Complete,
    );
    unpriced_msg.pricing = Some(shale_core::ReplyPricing::Unknown);
    unpriced_msg.usage = Some(TokenUsage {
        input_tokens: 500,
        output_tokens: 200,
        provider_cost_usd: Some(0.00019),
        ..TokenUsage::default()
    });
    store.insert_message(&unpriced_msg).unwrap();

    // 3. Zero billed cost (`:free`) counts as $0.00 and priced.
    let mut free_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenRouter,
        "deepseek/deepseek-r1:free",
        "free",
        MessageStatus::Complete,
    );
    free_msg.pricing = Some(shale_core::ReplyPricing::Unknown);
    free_msg.usage = Some(TokenUsage {
        input_tokens: 100,
        output_tokens: 50,
        provider_cost_usd: Some(0.0),
        ..TokenUsage::default()
    });
    store.insert_message(&free_msg).unwrap();

    // 4. Negative billed cost falls back cleanly to ReplyPricing estimate ($30.00).
    let mut invalid_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenRouter,
        "openai/invalid-cost",
        "fallback",
        MessageStatus::Complete,
    );
    invalid_msg.pricing = Some(shale_core::ReplyPricing::Rates(
        shale_core::ModelPricing::new(10.0, 20.0),
    ));
    invalid_msg.usage = Some(TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        provider_cost_usd: Some(-1.0),
        ..TokenUsage::default()
    });
    store.insert_message(&invalid_msg).unwrap();

    // 5. Updating usage via update_message_usage updates usage_ledger.cost_usd.
    let mut updated_msg = Message::assistant(
        conv.id,
        None,
        ProviderKind::OpenRouter,
        "vendor/updated-model",
        "updated",
        MessageStatus::Complete,
    );
    updated_msg.pricing = Some(shale_core::ReplyPricing::Rates(
        shale_core::ModelPricing::new(50.0, 50.0),
    ));
    store.insert_message(&updated_msg).unwrap();
    store
        .update_message_usage(
            updated_msg.id,
            Some(&TokenUsage {
                input_tokens: 1_000,
                output_tokens: 1_000,
                provider_cost_usd: None,
                ..TokenUsage::default()
            }),
        )
        .unwrap();
    store
        .update_message_usage(
            updated_msg.id,
            Some(&TokenUsage {
                input_tokens: 1_000,
                output_tokens: 1_000,
                provider_cost_usd: Some(0.00055),
                ..TokenUsage::default()
            }),
        )
        .unwrap();

    // 6. Arena session prefers usage.provider_cost_usd over conflicting col.cost_usd.
    let mut col = ArenaColumn::new(
        ProviderKind::OpenRouter,
        "vendor/arena-model",
        ModelParams::default(),
    );
    col.usage = Some(TokenUsage {
        input_tokens: 1_000,
        output_tokens: 500,
        provider_cost_usd: Some(0.00077),
        ..TokenUsage::default()
    });
    col.cost_usd = Some(9.99);
    let session = ArenaSession::new("Compare", vec![col]).unwrap();
    store.save_arena_session(&session).unwrap();

    // 7. Direct usage_ledger insert prefers usage.provider_cost_usd over UsageRecord.cost_usd.
    store
        .record_usage(&shale_core::UsageRecord {
            source: shale_core::UsageSource::QuickAsk,
            provider_kind: ProviderKind::OpenRouter,
            model_id: "vendor/quick-ask-model".into(),
            occurred_at: Utc::now(),
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 50,
                provider_cost_usd: Some(0.00033),
                ..TokenUsage::default()
            },
            generated_images: 0,
            cost_usd: Some(9.99),
            pricing: Some(shale_core::ReplyPricing::Unknown),
        })
        .unwrap();

    // 8. A corrupt negative cost_usd already in usage_ledger falls back to pricing_json ($1.00).
    let corrupt_pricing = serde_json::to_string(&shale_core::ReplyPricing::Rates(
        shale_core::ModelPricing::new(1.0, 0.0),
    ))
    .unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "INSERT INTO usage_ledger (source, provider_id, model_id, occurred_at,
             input_tokens, output_tokens, reasoning_tokens, cached_tokens,
             cache_creation_tokens, cost_usd, request_count, generated_images, pricing_json)
         VALUES ('chat', 'open_router', 'vendor/corrupt-ledger', ?1,
             1000000, 0, 0, 0, 0, -5.0, 1, 0, ?2)",
        rusqlite::params![Utc::now().timestamp_micros(), corrupt_pricing],
    )
    .unwrap();

    let summary = store.compute_cost_summary().unwrap();
    assert_eq!(summary.total_requests, 8);
    assert_eq!(summary.unpriced_requests, 0);
    let expected = 0.00042 + 0.00019 + 0.0 + 30.0 + 0.00055 + 0.00077 + 0.00033 + 1.0;
    assert!(
        (summary.total_cost_usd - expected).abs() < 1e-9,
        "got={} expected={expected} breakdown={:#?}",
        summary.total_cost_usd,
        summary.by_model
    );
}
