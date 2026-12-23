//! UI zoom coverage for the title bar, Settings navigation, chat metadata, tool arguments, and composer.

use super::helpers::*;
use super::*;

/// Elements whose fixed-size text must follow the zoom, in the state each surface needs.
const CHAT_ELEMENTS: &[&str] = &[
    "mode-chat",
    "titlebar-conv-title",
    "mcp-tool-name",
    "mcp-json-args",
    "msg-telemetry-0",
    "msg-timestamp-0",
    "composer-token-estimate",
    "composer-model-picker",
    "composer-context-gauge",
];

/// Builds a one-message chat with telemetry, a provider tag, and a tool call awaiting approval.
fn chat_with_metadata_state() -> shale_ui::ShaleUiState {
    let mut state = shale_ui::ShaleUiState::default();
    let conv = Conversation::new("A long conversation title that has to share the title bar");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let mut msg = Message::assistant(
        conv_id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        "Waiting for approval.",
        MessageStatus::Complete,
    );
    msg.latency = Some(ResponseLatency {
        ttft_ms: 1_240,
        total_ms: 9_000,
        tokens_per_sec: 128.0,
    });
    msg.usage = Some(TokenUsage {
        input_tokens: 120_000,
        output_tokens: 4_000,
        ..TokenUsage::default()
    });
    msg.tool_calls = vec![ToolCallRecord::pending(
        "filesystem",
        "read_file",
        json!({"path": "Cargo.toml", "max_lines": 120}),
    )];
    tree.insert_message(msg).expect("insert message");
    state.active_tree = Some(tree);
    state.show_timestamps = true;
    state.inspector_collapsed = true;
    state
}

fn heights(window: &gpui_kit::Window, ids: &[&'static str]) -> Vec<f32> {
    ids.iter()
        .map(|id| window.find(*id).bounds().size.height.into())
        .collect()
}

fn assert_inside(window: &gpui_kit::Window, child: &'static str, parent: &'static str) {
    let c = window.find(child).bounds();
    let p = window.find(parent).bounds();
    let slack = px(0.5);
    assert!(
        c.left() >= p.left() - slack
            && c.right() <= p.right() + slack
            && c.top() >= p.top() - slack
            && c.bottom() <= p.bottom() + slack,
        "{child} {c:?} is cut off by {parent} {p:?}"
    );
}

fn assert_no_overlap(window: &gpui_kit::Window, first: &'static str, second: &'static str) {
    let a = window.find(first).bounds();
    let b = window.find(second).bounds();
    assert!(!a.intersects(&b), "{first} {a:?} overlaps {second} {b:?}");
}

#[gpui_kit::test]
fn zoom_scales_titlebar_chat_metadata_tool_arguments_and_composer_at_minimum_size(
    cx: &mut TestAppContext,
) {
    let (handle, view, _captured) =
        mount_window_with_size(cx, chat_with_metadata_state(), size(px(900.), px(600.)));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.composer_input().clone().update(cx, |input, cx| {
                input.set_value("Summarize the file before you change it", window, cx);
            });
            cx.notify();
        });
        window.render_frame(cx);
        let base = heights(window, CHAT_ELEMENTS);

        view.update(cx, |v, cx| v.set_ui_font_scale(1.40, cx));
        window.render_frame(cx);
        window.render_frame(cx);
        let zoomed = heights(window, CHAT_ELEMENTS);

        for ((id, before), after) in CHAT_ELEMENTS.iter().zip(&base).zip(&zoomed) {
            // The mode segment stops at 26px because the title bar height is fixed.
            let expected = if *id == "mode-chat" { 1.15 } else { 1.30 };
            assert!(
                after / before >= expected,
                "{id} must follow the 140% zoom (before {before:.1}px, after {after:.1}px)"
            );
        }

        let title_bar_bottom = px(34.);
        assert!(window.find("mode-switcher").bounds().bottom() <= title_bar_bottom);
        assert_no_overlap(window, "titlebar-conv-title", "mode-switcher");
        for id in ["msg-telemetry-0", "msg-timestamp-0", "mcp-json-args"] {
            let bounds = window.find(id).bounds();
            assert!(
                bounds.left() >= px(240.) && bounds.right() <= px(900.),
                "{id} {bounds:?} leaves the chat column"
            );
        }
        for id in [
            "composer-model-picker",
            "composer-preset-pill",
            "composer-mcp-toggle",
            "composer-context-gauge",
            "composer-token-estimate",
            "composer-send-btn",
        ] {
            assert_inside(window, id, "shale-composer-card");
        }
        assert_no_overlap(window, "composer-mcp-toggle", "composer-context-gauge");
        assert_no_overlap(window, "composer-token-estimate", "composer-send-btn");

        view.update(cx, |v, cx| v.set_ui_font_scale(1.0, cx));
        window.render_frame(cx);
        window.render_frame(cx);
        assert_eq!(heights(window, CHAT_ELEMENTS), base);
    })
    .unwrap();
}

#[gpui_kit::test]
fn zoom_scales_settings_navigation_and_keeps_every_tab_reachable(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    let (handle, view, _captured) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let row = |window: &gpui_kit::Window, tab: &SettingsTab| {
            window
                .find(gpui_kit::SharedString::from(format!(
                    "settings-nav-{}",
                    tab.label()
                )))
                .bounds()
        };
        let before = row(window, &SettingsTab::General).size;

        view.update(cx, |v, cx| v.set_ui_font_scale(1.40, cx));
        window.render_frame(cx);
        let after = row(window, &SettingsTab::General).size;
        assert!(after.height >= before.height * 1.39 && after.width >= before.width * 1.3);

        let mut previous_bottom = px(34.);
        for tab in SettingsTab::ALL {
            let bounds = row(window, tab);
            assert!(bounds.top() >= previous_bottom, "{} overlaps", tab.label());
            assert!(bounds.bottom() <= px(600.), "{} is cut off", tab.label());
            previous_bottom = bounds.bottom();
        }
        let pane = window.find("settings-content-pane").bounds();
        assert!(pane.right() <= px(900.) && pane.size.width >= px(300.));
    })
    .unwrap();
}

#[gpui_kit::test]
fn zoom_scales_sidebar_empty_state_inside_the_fixed_sidebar_width(cx: &mut TestAppContext) {
    let (handle, view, _captured) =
        mount_window_with_size(cx, demo_showcase_state(), size(px(900.), px(600.)));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.sidebar_search_input().clone().update(cx, |input, cx| {
                input.set_value("zzqx", window, cx);
            });
        });
        window.render_frame(cx);
        let before = window.find("sidebar-no-matches").bounds().size;

        view.update(cx, |v, cx| v.set_ui_font_scale(1.40, cx));
        window.render_frame(cx);
        window.render_frame(cx);
        let after = window.find("sidebar-no-matches").bounds().size;
        assert!(
            after.height >= before.height * 1.3,
            "empty-state text must follow the zoom ({before:?} to {after:?})"
        );
        // The sidebar keeps its width at every zoom, so a wider block would be cut off.
        assert_inside(window, "sidebar-no-matches", "shale-sidebar");
        assert_inside(window, "sidebar-clear-search", "sidebar-no-matches");
        assert_no_overlap(window, "sidebar-no-matches", "sidebar-footer");
    })
    .unwrap();
}
