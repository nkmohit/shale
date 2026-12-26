//! Headless GPUI interaction and layout checks for classified provider errors (#558).

use super::helpers::*;
use super::layout_audit::*;
use super::*;
use shale_core::StreamErrorKind;
use shale_ui::ShaleUiState;

fn conversation_with_failed_reply(
    provider: ProviderKind,
    model_id: &str,
    raw_error: &str,
    kind: StreamErrorKind,
) -> (
    ShaleUiState,
    shale_core::ConversationId,
    shale_core::MessageId,
) {
    let mut state = ShaleUiState::default();
    let conv = Conversation::new("Error recovery test");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let user = Message::user(conv_id, None, "Please help me summarize this.");
    let user_id = tree.insert_message(user).expect("insert user message");
    let reply = Message::assistant(
        conv_id,
        Some(user_id),
        provider,
        model_id,
        "",
        MessageStatus::Streaming,
    );
    let msg_id = reply.id;
    tree.insert_message(reply)
        .expect("insert assistant message");
    state.active_tree = Some(tree);
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers: state.providers.clone(),
        configured_keys: vec![provider],
        configured_provider_ids: state
            .providers
            .iter()
            .filter(|c| c.kind == provider)
            .map(|c| c.id)
            .collect(),
        session_only_provider_ids: Vec::new(),
    });
    let _ = state.apply_core_event(CoreEvent::StreamError {
        conversation_id: conv_id,
        message_id: msg_id,
        error: raw_error.into(),
        error_kind: Some(kind),
        usage: None,
    });
    (state, conv_id, msg_id)
}

#[gpui_kit::test]
fn auth_error_shows_plain_headline_details_disclosure_and_opens_provider_settings(
    cx: &mut TestAppContext,
) {
    let raw = "OpenAI: Incorrect API key provided: [REDACTED]";
    let (state, _, _) = conversation_with_failed_reply(
        ProviderKind::OpenAi,
        "gpt-4o",
        raw,
        StreamErrorKind::Auth {
            provider: Some(ProviderKind::OpenAi),
            missing_key: false,
        },
    );
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let headline = window
            .find(("message-error-text", 1usize))
            .label()
            .expect("headline label")
            .to_owned();
        assert!(
            headline.contains("Invalid API key for OpenAI"),
            "{headline}"
        );
        assert!(window.try_find(("msg-error-details", 1usize)).is_none());

        // Toggle expandable technical details.
        window.click(("msg-error-details-toggle", 1usize), cx);
        window.render_frame(cx);
        let details = window
            .find(("msg-error-details", 1usize))
            .label()
            .expect("details text")
            .to_owned();
        assert_eq!(details, raw);
        assert!(!details.contains("sk-"));

        // Click "Open provider settings" and land in Settings -> Providers -> OpenAI.
        window.click(("msg-add-api-key", 1usize), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Providers);
        let key_input = view
            .read(cx)
            .provider_key_input(ProviderKind::OpenAi)
            .expect("OpenAI key input")
            .clone();
        assert!(key_input.read(cx).focus_handle(cx).is_focused(window));
    })
    .unwrap();
}

#[gpui_kit::test]
fn context_too_long_offers_compact_branch_and_switch_model(cx: &mut TestAppContext) {
    let (state, conv_id, _) = conversation_with_failed_reply(
        ProviderKind::Anthropic,
        "claude-sonnet-4-5-20250929",
        "Anthropic: prompt is too long: 210345 tokens > 200000 maximum",
        StreamErrorKind::ContextTooLong,
    );
    let (handle, _, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let headline = window
            .find(("message-error-text", 1usize))
            .label()
            .expect("headline")
            .to_owned();
        assert!(headline.contains("too long"), "{headline}");

        window.click(("msg-error-compact", 1usize), cx);
        window.render_frame(cx);
        assert!(
            commands.lock().unwrap().iter().any(|cmd| matches!(
                cmd,
                AppCommand::CompactBranch { conversation_id, .. } if *conversation_id == conv_id
            )),
            "Compact branch button must emit AppCommand::CompactBranch"
        );

        window.click(("msg-switch-model", 1usize), cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn rate_limit_shows_wait_time_and_retry_emits_regenerate(cx: &mut TestAppContext) {
    let (state, conv_id, msg_id) = conversation_with_failed_reply(
        ProviderKind::OpenAi,
        "gpt-4o",
        "OpenAI: Rate limit reached (retry after 60s)",
        StreamErrorKind::RateLimited {
            retry_after_secs: Some(60),
        },
    );
    let (handle, _, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let headline = window
            .find(("message-error-text", 1usize))
            .label()
            .expect("headline")
            .to_owned();
        assert!(headline.contains("60s"), "{headline}");

        window.click(("msg-error-retry", 1usize), cx);
        window.render_frame(cx);
        assert!(
            commands.lock().unwrap().iter().any(|cmd| matches!(
                cmd,
                AppCommand::Regenerate {
                    conversation_id,
                    assistant_message_id,
                    ..
                } if *conversation_id == conv_id && *assistant_message_id == msg_id
            )),
            "Retry button must emit AppCommand::Regenerate"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn local_ollama_unreachable_offers_rescan_retry_and_settings(cx: &mut TestAppContext) {
    let (state, _, _) = conversation_with_failed_reply(
        ProviderKind::Ollama,
        "qwen3:8b",
        "Ollama: connection refused",
        StreamErrorKind::Unreachable {
            base_url: Some("http://localhost:11434".into()),
            is_local: true,
        },
    );
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let headline = window
            .find(("message-error-text", 1usize))
            .label()
            .expect("headline")
            .to_owned();
        assert!(headline.contains("ollama serve"), "{headline}");
        assert!(headline.contains("http://localhost:11434"), "{headline}");
        assert!(window.try_find(("msg-error-retry", 1usize)).is_some());
        assert!(window.try_find(("msg-add-api-key", 1usize)).is_some());

        window.click(("msg-error-rescan", 1usize), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().local_discovery_in_progress);
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|cmd| matches!(cmd, AppCommand::DiscoverLocalRuntimes))
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_and_quick_ask_show_classified_errors_with_recovery_actions(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    let session = state.arena_session.as_mut().expect("arena session");
    let session_id = session.id;
    session.columns[0].provider_kind = ProviderKind::OpenAi;
    session.columns[0].status = MessageStatus::Streaming;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: 0,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    status: MessageStatus::Error("OpenAI: Incorrect API key: [REDACTED]".into()),
                    error_kind: Some(StreamErrorKind::Auth {
                        provider: Some(ProviderKind::OpenAi),
                        missing_key: false,
                    }),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let headline = window
            .find("arena-col-error-msg-0")
            .label()
            .expect("arena headline")
            .to_owned();
        assert!(
            headline.contains("Invalid API key for OpenAI"),
            "{headline}"
        );
        assert!(window.try_find("arena-col-error-details-0").is_none());
        window.click("arena-col-error-details-toggle-0", cx);
        window.render_frame(cx);
        assert!(window.try_find("arena-col-error-details-0").is_some());
        window.click("arena-col-configure-provider-0", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);

        // Quick Ask classified error with Retry, Switch model, and Details toggle.
        view.update(cx, |v, cx| {
            v.state_mut().quick_ask_open = true;
            v.state_mut().quick_ask.prompt = "Hi".into();
            v.state_mut().quick_ask.answered_prompt = Some("Hi".into());
            v.state_mut().quick_ask.active_request_id = Some(42);
            v.state_mut().quick_ask.is_streaming = true;
            let window_id = v.state().window_id;
            v.apply_core_event(
                CoreEvent::QuickAskError {
                    window_id,
                    request_id: 42,
                    error: "Anthropic: Overloaded".into(),
                    error_kind: Some(StreamErrorKind::Overloaded {
                        retry_after_secs: None,
                    }),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window
                .find("quick-ask-error-text")
                .label()
                .is_some_and(|t| t.contains("temporarily overloaded"))
        );
        assert!(window.try_find("quick-ask-error-retry").is_some());
        assert!(window.try_find("quick-ask-error-switch-model").is_some());
        window.click("quick-ask-error-details-toggle", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("quick-ask-error-details").label(),
            Some("Anthropic: Overloaded")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn compact_and_large_text_error_banner_wraps_without_overflow(cx: &mut TestAppContext) {
    for (width, height, scale) in [(900.0, 600.0, 1.0), (900.0, 600.0, 1.4)] {
        let (mut state, _, _) = conversation_with_failed_reply(
            ProviderKind::Ollama,
            "qwen3:8b",
            "Ollama: connection refused while contacting local endpoint for completion",
            StreamErrorKind::Unreachable {
                base_url: Some("http://localhost:11434".into()),
                is_local: true,
            },
        );
        state.ui_font_scale = scale;
        state.sidebar_collapsed = true;
        let (handle, _, _) = mount_state(cx, state, size(px(width), px(height)));

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(("msg-error-details-toggle", 1usize), cx);
            window.render_frame(cx);
            let banner = Rect::from_bounds(window.find(("message-error", 1usize)).bounds());
            let headline = Rect::from_bounds(window.find(("message-error-text", 1usize)).bounds());
            let details = Rect::from_bounds(window.find(("msg-error-details", 1usize)).bounds());
            assert!(
                headline.is_contained_in(&banner, BOUNDS_EPSILON),
                "headline escaped banner at {width}x{height}@{scale}: {headline:?} vs {banner:?}"
            );
            assert!(
                details.is_contained_in(&banner, BOUNDS_EPSILON),
                "details escaped banner at {width}x{height}@{scale}: {details:?} vs {banner:?}"
            );
            for btn in [
                "msg-error-rescan",
                "msg-error-retry",
                "msg-add-api-key",
                "msg-error-details-toggle",
            ] {
                let bounds = Rect::from_bounds(window.find((btn, 1usize)).bounds());
                assert!(
                    bounds.is_contained_in(&banner, BOUNDS_EPSILON),
                    "{btn} escaped banner at {width}x{height}@{scale}: {bounds:?} vs {banner:?}"
                );
            }
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn quick_ask_switching_from_rate_limit_to_missing_key_model_clears_stale_error_kind(
    cx: &mut TestAppContext,
) {
    let mut state = ShaleUiState::default();
    mark_everything_loaded(&mut state);
    // Configure Anthropic so the initial request succeeds to the point of hitting a rate limit;
    // leave OpenAI unconfigured so switching to it triggers the local missing-key error.
    let providers = state.providers.clone();
    let anthropic_id = providers
        .iter()
        .find(|p| p.kind == ProviderKind::Anthropic)
        .expect("Anthropic provider")
        .id;
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: vec![ProviderKind::Anthropic],
        configured_provider_ids: vec![anthropic_id],
        session_only_provider_ids: Vec::new(),
    });
    state.quick_ask_open = true;
    state.quick_ask.prompt = "Summarize this".into();
    state.quick_ask.answered_prompt = Some("Summarize this".into());
    state.quick_ask.provider_id = Some(anthropic_id);
    state.quick_ask.provider = ProviderKind::Anthropic;
    state.quick_ask.model_id = "claude-sonnet-4-5-20250929".into();
    state.quick_ask.active_request_id = Some(7);
    state.quick_ask.is_streaming = true;
    let window_id = state.window_id;
    let _ = state.apply_core_event(CoreEvent::QuickAskError {
        window_id,
        request_id: 7,
        error: "Anthropic: Rate limit reached (retry after 60s)".into(),
        error_kind: Some(StreamErrorKind::RateLimited {
            retry_after_secs: Some(60),
        }),
    });

    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("quick-ask-error-details-toggle", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask.error_details_open);
        assert!(
            window
                .find("quick-ask-error-text")
                .label()
                .is_some_and(|t| t.contains("60s"))
        );

        // Switch to an unconfigured OpenAI model via the recovery button and submit.
        window.click("quick-ask-error-switch-model", cx);
        window.render_frame(cx);
        let openai_idx = view
            .read(cx)
            .state()
            .quick_ask_model_options()
            .iter()
            .position(|opt| opt.provider == ProviderKind::OpenAi && !opt.is_configured)
            .expect("unconfigured OpenAI option in Quick Ask picker");
        window.click(
            gpui_kit::SharedString::from(format!("quick-ask-model-option-{openai_idx}")),
            cx,
        );
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().quick_ask.error_kind, None);
        assert!(!view.read(cx).state().quick_ask.error_details_open);

        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().quick_ask.error_kind, None);
        assert!(!view.read(cx).state().quick_ask.error_details_open);
        let headline = window
            .find("quick-ask-error-text")
            .label()
            .expect("missing-key headline")
            .to_owned();
        assert!(
            headline.contains("API key is not configured"),
            "stale RateLimited headline leaked: {headline}"
        );
        assert!(window.try_find("quick-ask-error-settings").is_some());
        assert!(window.try_find("quick-ask-error-retry").is_none());
        assert!(window.try_find("quick-ask-error-details-toggle").is_none());
    })
    .unwrap();

    // Standalone QuickAskPromotionFailed must also clear stale error_kind and details disclosure.
    let mut standalone_state = ShaleUiState::default();
    mark_everything_loaded(&mut standalone_state);
    standalone_state.standalone_quick_ask = true;
    standalone_state.quick_ask_open = true;
    standalone_state.quick_ask.prompt = "Save me".into();
    standalone_state.quick_ask.answered_prompt = Some("Save me".into());
    standalone_state.quick_ask.response = "Draft answer".into();
    standalone_state.quick_ask.set_error(
        Some("Anthropic: Rate limit reached".into()),
        Some(StreamErrorKind::RateLimited {
            retry_after_secs: Some(60),
        }),
    );
    standalone_state.quick_ask.error_details_open = true;
    let (handle2, view2, commands2) = mount_window(cx, standalone_state);
    cx.update_window(handle2.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("quick-ask-promote", cx);
        window.render_frame(cx);
        let conv_id = commands2
            .lock()
            .unwrap()
            .iter()
            .find_map(|cmd| match cmd {
                AppCommand::PromoteQuickAsk {
                    conversation_id: Some(id),
                    ..
                } => Some(*id),
                _ => None,
            })
            .expect("PromoteQuickAsk command");
        view2.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskPromotionFailed {
                    conversation_id: conv_id,
                    error: "disk full".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view2.read(cx).state().quick_ask.error_kind, None);
        assert!(!view2.read(cx).state().quick_ask.error_details_open);
        assert_eq!(
            window.find("quick-ask-error-text").label(),
            Some("Could not save this chat: disk full")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_and_quick_ask_compact_large_text_wrap_without_overflow(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    state.ui_font_scale = 1.4;
    state.sidebar_collapsed = true;
    let session = state.arena_session.as_mut().expect("arena session");
    let session_id = session.id;
    session.columns[0].provider_kind = ProviderKind::Ollama;
    session.columns[0].content.clear();
    session.columns[0].reasoning = None;
    session.columns[0].status = MessageStatus::Streaming;
    let (handle, view, _) = mount_state(cx, state, size(px(900.0), px(600.0)));

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: 0,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    status: MessageStatus::Error(
                        "Ollama: connection refused while contacting local endpoint for completion"
                            .into(),
                    ),
                    error_kind: Some(StreamErrorKind::Unreachable {
                        base_url: Some("http://localhost:11434".into()),
                        is_local: true,
                    }),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.click("arena-col-error-details-toggle-0", cx);
        window.render_frame(cx);
        let arena_banner = Rect::from_bounds(window.find("arena-col-error-0").bounds());
        for id in [
            "arena-col-error-msg-0",
            "arena-col-error-details-0",
            "arena-col-error-rescan-0",
            "arena-col-error-retry-0",
            "arena-col-configure-provider-0",
            "arena-col-error-details-toggle-0",
        ] {
            let bounds = Rect::from_bounds(window.find(id).bounds());
            assert!(
                bounds.is_contained_in(&arena_banner, BOUNDS_EPSILON),
                "{id} escaped arena banner at 900x600@1.4: {bounds:?} vs {arena_banner:?}"
            );
        }

        // Quick Ask compact wrap check at 900x600@1.4.
        view.update(cx, |v, cx| {
            v.state_mut().quick_ask_open = true;
            v.state_mut().quick_ask.prompt = "Hi".into();
            v.state_mut().quick_ask.answered_prompt = Some("Hi".into());
            v.state_mut().quick_ask.provider = ProviderKind::Ollama;
            v.state_mut().quick_ask.active_request_id = Some(99);
            v.state_mut().quick_ask.is_streaming = true;
            let window_id = v.state().window_id;
            v.apply_core_event(
                CoreEvent::QuickAskError {
                    window_id,
                    request_id: 99,
                    error:
                        "Ollama: connection refused while contacting local endpoint for completion"
                            .into(),
                    error_kind: Some(StreamErrorKind::Unreachable {
                        base_url: Some("http://localhost:11434".into()),
                        is_local: true,
                    }),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.click("quick-ask-error-details-toggle", cx);
        window.render_frame(cx);
        let qa_banner = Rect::from_bounds(window.find("quick-ask-error").bounds());
        for id in [
            "quick-ask-error-text",
            "quick-ask-error-details",
            "quick-ask-error-rescan",
            "quick-ask-error-retry",
            "quick-ask-error-settings",
            "quick-ask-error-details-toggle",
        ] {
            let bounds = Rect::from_bounds(window.find(id).bounds());
            assert!(
                bounds.is_contained_in(&qa_banner, BOUNDS_EPSILON),
                "{id} escaped quick-ask banner at 900x600@1.4: {bounds:?} vs {qa_banner:?}"
            );
        }
    })
    .unwrap();
}
