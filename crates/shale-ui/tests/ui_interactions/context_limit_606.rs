use super::helpers::*;
use super::layout_audit::*;
use super::*;
use shale_core::{AutoContextMode, ModelInfo, ProviderConfig};

fn rect_of(window: &gpui_kit::Window, id: &'static str) -> Rect {
    Rect::from_bounds(window.find(id).bounds())
}

fn window_rect(window: &gpui_kit::Window) -> Rect {
    let vp = window.viewport_size();
    Rect::from_ltrb(0.0, 0.0, f32::from(vp.width), f32::from(vp.height))
}

fn assert_no_overlap(window: &gpui_kit::Window, first: &'static str, second: &'static str) {
    let a = rect_of(window, first);
    let b = rect_of(window, second);
    assert!(
        !a.collides_horizontally_on_same_row(&b, BOUNDS_EPSILON),
        "{first} {a:?} overlaps {second} {b:?}"
    );
}

fn small_window_over_context_state(
    scale: f32,
) -> (shale_ui::ShaleUiState, shale_core::ConversationId) {
    let mut state = shale_ui::ShaleUiState::default();
    mark_everything_loaded(&mut state);
    state.mode = AppMode::Chat;
    state.ui_font_scale = scale;
    state.sidebar_collapsed = true;
    state.inspector_collapsed = true;
    let card = ProviderConfig {
        base_url: "http://127.0.0.1:8080/v1".into(),
        keychain_account: "provider:ctx-test".into(),
        ..ProviderConfig::for_kind(ProviderKind::OpenAiCompatible)
    };
    state.active_provider_id = Some(card.id);
    state.providers = vec![card];
    state.active_provider = ProviderKind::OpenAiCompatible;
    state.active_model_id = "small-8k".into();
    state.models = vec![ModelInfo {
        id: "small-8k".into(),
        provider_kind: ProviderKind::OpenAiCompatible,
        display_name: "Small 8K".into(),
        context_window: 8_000,
        max_output_tokens: 2_048,
        supports_vision: Some(false),
        supports_tools: false,
        supports_reasoning: false,
        supports_image_output: false,
        pricing: None,
    }];
    let conv = Conversation::new("Over context");
    let conv_id = conv.id;
    // ~10K tokens (> 8K context window).
    let long_prompt = "tokenword ".repeat(4_500);
    let user = Message::user(conv_id, None, long_prompt);
    let reply = Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::OpenAiCompatible,
        "small-8k",
        "Short reply.",
        MessageStatus::Complete,
    );
    state.active_tree =
        Some(ConversationTree::from_messages(conv, vec![user, reply]).expect("valid tree"));
    assert!(state.is_next_turn_over_context("Draft prompt"));
    (state, conv_id)
}

fn drain(commands: &Arc<Mutex<Vec<AppCommand>>>) -> Vec<AppCommand> {
    commands.lock().unwrap().drain(..).collect()
}

#[gpui_kit::test]
fn over_context_send_shows_inline_banner_and_supports_cancel_send_anyway_and_compact_and_send(
    cx: &mut TestAppContext,
) {
    let (state, conv_id) = small_window_over_context_state(1.0);
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Please summarize.", window, cx);
        });
        window.render_frame(cx);
        drain(&commands);

        // First click on Send must block, preserve draft, and emit no SendMessage.
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-context-banner").is_some());
        assert!(window.try_find("composer-over-context-compact").is_some());
        assert!(
            window
                .try_find("composer-over-context-send-anyway")
                .is_some()
        );
        assert!(window.try_find("composer-over-context-cancel").is_some());
        assert_eq!(composer.read(cx).value().as_ref(), "Please summarize.");
        assert!(
            drain(&commands)
                .iter()
                .all(|cmd| !matches!(cmd, AppCommand::SendMessage { .. }))
        );

        // Cancel dismisses the banner and keeps the draft.
        window.click("composer-over-context-cancel", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-context-banner").is_none());
        assert_eq!(composer.read(cx).value().as_ref(), "Please summarize.");
        assert!(drain(&commands).is_empty());

        // Trigger again, attach a file, and press Escape -> dismisses banner while keeping draft and attachment.
        let att = shale_core::Attachment {
            id: shale_core::AttachmentId::new(),
            name: "notes.txt".into(),
            mime_type: "text/plain".into(),
            kind: shale_core::AttachmentKind::File,
            size_bytes: b"draft note".len() as u64,
            path: None,
            data_base64: None,
            blob_sha256: None,
        };
        view.update(cx, |v, cx| {
            v.state_mut().composer_attachments.push(att.clone());
            cx.notify();
        });
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-context-banner").is_some());
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-context-banner").is_none());
        assert_eq!(composer.read(cx).value().as_ref(), "Please summarize.");
        assert_eq!(view.read(cx).state().composer_attachments.len(), 1);
        assert!(drain(&commands).is_empty());

        // Trigger again and click Send anyway -> emits SendMessage.
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        window.click("composer-over-context-send-anyway", cx);
        window.render_frame(cx);
        let emitted = drain(&commands);
        assert!(emitted.iter().any(|cmd| matches!(
            cmd,
            AppCommand::SendMessage { conversation_id, content, .. }
                if *conversation_id == conv_id && content == "Please summarize."
        )));
        assert!(window.try_find("composer-over-context-banner").is_none());

        // Trigger again and click Compact and send -> emits CompactBranch before SendMessage.
        composer.update(cx, |s, cx| {
            s.set_value("Follow-up after compact.", window, cx);
        });
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        window.click("composer-over-context-compact", cx);
        window.render_frame(cx);
        let emitted = drain(&commands);
        assert_eq!(
            emitted.len(),
            2,
            "expected CompactBranch then SendMessage: {emitted:?}"
        );
        assert!(matches!(
            &emitted[0],
            AppCommand::CompactBranch { conversation_id, .. } if *conversation_id == conv_id
        ));
        assert!(matches!(
            &emitted[1],
            AppCommand::SendMessage { conversation_id, content, .. }
                if *conversation_id == conv_id && content == "Follow-up after compact."
        ));
    })
    .unwrap();
}

#[gpui_kit::test]
fn unknown_context_window_never_blocks_send_and_hides_fake_limit(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    mark_everything_loaded(&mut state);
    state.mode = AppMode::Chat;
    let card = ProviderConfig {
        base_url: "http://127.0.0.1:8080/v1".into(),
        keychain_account: "provider:custom-unknown".into(),
        ..ProviderConfig::for_kind(ProviderKind::OpenAiCompatible)
    };
    state.active_provider_id = Some(card.id);
    state.providers = vec![card];
    state.active_provider = ProviderKind::OpenAiCompatible;
    state.active_model_id = "custom-unlisted-model".into();
    state.models.clear();
    let conv = Conversation::new("Unknown window");
    let conv_id = conv.id;
    let long_prompt = "word ".repeat(5_000);
    let user = Message::user(conv_id, None, long_prompt);
    state.active_tree = Some(ConversationTree::from_messages(conv, vec![user]).expect("tree"));

    assert_eq!(state.active_context_window(), 0);
    assert!(!state.is_next_turn_over_context("Hello unknown"));

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Send straight through", window, cx);
        });
        window.render_frame(cx);
        drain(&commands);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-context-banner").is_none());
        let emitted = drain(&commands);
        assert!(emitted.iter().any(|cmd| matches!(
            cmd,
            AppCommand::SendMessage { conversation_id, content, .. }
                if *conversation_id == conv_id && content == "Send straight through"
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn over_context_banner_fits_compact_1024x700_at_140_zoom(cx: &mut TestAppContext) {
    let (state, _) = small_window_over_context_state(1.4);
    let (handle, view, _) = mount_window_with_size(cx, state, size(px(1024.), px(700.)));

    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Compact layout check.", window, cx);
        });
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);

        let viewport = window_rect(window);
        let banner = rect_of(window, "composer-over-context-banner");
        assert!(banner.is_contained_in(&viewport, BOUNDS_EPSILON));

        for id in [
            "composer-over-context-question",
            "composer-over-context-compact",
            "composer-over-context-send-anyway",
            "composer-over-context-cancel",
        ] {
            let rect = rect_of(window, id);
            assert!(
                rect.is_contained_in(&banner, BOUNDS_EPSILON),
                "{id} {rect:?} must stay inside banner {banner:?}"
            );
        }
        assert_no_overlap(
            window,
            "composer-over-context-compact",
            "composer-over-context-send-anyway",
        );
        assert_no_overlap(
            window,
            "composer-over-context-send-anyway",
            "composer-over-context-cancel",
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn trimmed_context_divider_and_auto_context_settings_render_and_persist(cx: &mut TestAppContext) {
    let (mut state, conv_id) = small_window_over_context_state(1.0);
    let reply_id = state
        .active_tree
        .as_ref()
        .unwrap()
        .conversation()
        .active_leaf
        .unwrap();
    state.apply_core_event(CoreEvent::StreamContextTrimmed {
        conversation_id: conv_id,
        message_id: reply_id,
        dropped_count: 3,
    });
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("context-trimmed-divider-1").is_some());

        view.update(cx, |v, cx| v.set_mode(AppMode::Settings, window, cx));
        window.render_frame(cx);
        window.click("settings-nav-General", cx);
        window.render_frame(cx);
        window.scroll(
            "settings-content-pane",
            gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-5000.))),
            cx,
        );
        window.render_frame(cx);
        assert!(window.try_find("general-auto-context-off").is_some());
        assert!(
            window
                .try_find("general-auto-compact-threshold-75")
                .is_none()
        );

        drain(&commands);
        window.click("general-auto-context-compact", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().auto_context_mode,
            AutoContextMode::AutoCompact
        );
        assert!(
            window
                .try_find("general-auto-compact-threshold-75")
                .is_some()
        );

        window.click("general-auto-compact-threshold-75", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().auto_compact_threshold_pct, 75);
        assert!(drain(&commands).iter().any(|cmd| matches!(
            cmd,
            AppCommand::SavePreferences { preferences, .. }
                if preferences.auto_context_mode == AutoContextMode::AutoCompact
                    && preferences.auto_compact_threshold_pct == 75
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn unlisted_model_with_max_input_tokens_does_not_subtract_reserved_output(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    mark_everything_loaded(&mut state);
    state.mode = AppMode::Chat;
    state.active_provider = ProviderKind::OpenAi;
    state.active_model_id = "gpt-5".into();
    state.model_params.max_tokens = Some(16_384);
    state.models.clear();

    assert_eq!(state.active_context_window(), 0);
    let budget = state.next_turn_context_budget("Hello");
    assert_eq!(budget.reserved_output_tokens, 16_384);
    assert_eq!(budget.limit_tokens, 272_000);
    let (handle, _, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("composer-over-context-banner").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn over_budget_and_over_context_confirms_complete_without_looping(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    mark_everything_loaded(&mut state);
    state.mode = AppMode::Chat;
    state.sidebar_collapsed = true;
    state.inspector_collapsed = true;
    state.auto_context_mode = AutoContextMode::Off;
    state.monthly_budget_usd = 10.0;
    state.confirm_over_budget_send = true;
    state.monthly_cost_summary = CostSummary {
        total_cost_usd: 12.50,
        ..CostSummary::default()
    };
    let card = ProviderConfig {
        keychain_account: "provider:paid-ctx-test".into(),
        ..ProviderConfig::for_kind(ProviderKind::OpenAi)
    };
    state.active_provider_id = Some(card.id);
    state.providers = vec![card];
    state.active_provider = ProviderKind::OpenAi;
    state.active_model_id = "small-paid-8k".into();
    state.models = vec![ModelInfo {
        id: "small-paid-8k".into(),
        provider_kind: ProviderKind::OpenAi,
        display_name: "Small Paid 8K".into(),
        context_window: 8_000,
        max_output_tokens: 2_048,
        supports_vision: Some(false),
        supports_tools: false,
        supports_reasoning: false,
        supports_image_output: false,
        pricing: None,
    }];
    let conv = Conversation::new("Over budget and context");
    let conv_id = conv.id;
    // ~10K tokens (> 8K context window).
    let long_prompt = "tokenword ".repeat(4_500);
    let user = Message::user(conv_id, None, long_prompt);
    let reply = Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::OpenAi,
        "small-paid-8k",
        "Short reply.",
        MessageStatus::Complete,
    );
    state.active_tree =
        Some(ConversationTree::from_messages(conv, vec![user, reply]).expect("valid tree"));
    assert!(state.requires_over_budget_confirm(true));
    assert!(!state.active_provider.is_local());
    assert!(state.is_next_turn_over_context("Draft prompt"));

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();

        // Path 1: over-budget confirm -> over-context Send anyway -> emits SendMessage cleanly.
        composer.update(cx, |s, cx| {
            s.set_value("Send over both.", window, cx);
        });
        window.render_frame(cx);
        drain(&commands);

        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_some());
        assert!(window.try_find("composer-over-context-banner").is_none());
        assert!(drain(&commands).is_empty());

        window.click("composer-over-budget-confirm", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_none());
        assert!(window.try_find("composer-over-context-banner").is_some());
        assert!(view.read(cx).state().pending_over_context_confirm);
        assert!(view.read(cx).state().pending_over_context_bypass_budget);
        assert!(drain(&commands).is_empty());

        window.click("composer-over-context-send-anyway", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_none());
        assert!(window.try_find("composer-over-context-banner").is_none());
        assert!(!view.read(cx).state().pending_over_context_confirm);
        assert!(!view.read(cx).state().pending_over_context_bypass_budget);
        let emitted = drain(&commands);
        assert!(emitted.iter().any(|cmd| matches!(
            cmd,
            AppCommand::SendMessage { conversation_id, content, .. }
                if *conversation_id == conv_id && content == "Send over both."
        )));

        // Path 2: over-budget confirm -> over-context Compact and send -> emits CompactBranch then SendMessage.
        composer.update(cx, |s, cx| {
            s.set_value("Compact over both.", window, cx);
        });
        window.render_frame(cx);
        drain(&commands);

        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_some());
        window.click("composer-over-budget-confirm", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_none());
        assert!(window.try_find("composer-over-context-banner").is_some());
        assert!(view.read(cx).state().pending_over_context_bypass_budget);
        assert!(drain(&commands).is_empty());

        window.click("composer-over-context-compact", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_none());
        assert!(window.try_find("composer-over-context-banner").is_none());
        assert!(!view.read(cx).state().pending_over_context_confirm);
        assert!(!view.read(cx).state().pending_over_context_bypass_budget);
        let emitted = drain(&commands);
        assert_eq!(
            emitted.len(),
            2,
            "expected CompactBranch then SendMessage: {emitted:?}"
        );
        assert!(matches!(
            &emitted[0],
            AppCommand::CompactBranch { conversation_id, .. } if *conversation_id == conv_id
        ));
        assert!(matches!(
            &emitted[1],
            AppCommand::SendMessage { conversation_id, content, .. }
                if *conversation_id == conv_id && content == "Compact over both."
        ));

        // Path 3: Cancel and direct re-submit clear pending_over_context_bypass_budget.
        view.update(cx, |v, cx| {
            v.state_mut().compaction_in_progress = false;
            v.state_mut().compacting_conversation_id = None;
            cx.notify();
        });
        composer.update(cx, |s, cx| {
            s.set_value("Cancel check.", window, cx);
        });
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        window.click("composer-over-budget-confirm", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().pending_over_context_bypass_budget);

        window.click("composer-over-context-cancel", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().pending_over_context_confirm);
        assert!(!view.read(cx).state().pending_over_context_bypass_budget);

        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        window.click("composer-over-budget-confirm", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().pending_over_context_bypass_budget);
        // Pressing Send directly must re-open over-budget and drop the stale over-context approval.
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_some());
        assert!(window.try_find("composer-over-context-banner").is_none());
        assert!(!view.read(cx).state().pending_over_context_confirm);
        assert!(!view.read(cx).state().pending_over_context_bypass_budget);

        // clear_over_budget_confirms also clears pending_over_context_bypass_budget.
        view.update(cx, |v, _| {
            v.state_mut().pending_over_context_confirm = true;
            v.state_mut().pending_over_context_bypass_budget = true;
            v.state_mut().clear_over_budget_confirms();
        });
        assert!(!view.read(cx).state().pending_over_context_bypass_budget);
    })
    .unwrap();
}
