//! UI zoom coverage for the title bar, Settings navigation, chat metadata, tool arguments, and composer.

use gpui_kit::test::TestQueryExt as _;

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

/// Lists the observed elements of the chat column that reach past the column, or past the
/// nearest observed element around them, on the left or right.
fn elements_cut_off_in_chat_column(window: &gpui_kit::Window) -> Vec<String> {
    let column_id = gpui_kit::ElementId::from("shale-thread-pane");
    let column = window.find(column_id.clone()).bounds();
    let elements: Vec<_> = window
        .elements()
        .into_iter()
        .filter(|element| element.path().contains(&column_id))
        .collect();
    let slack = px(0.5);
    let mut cut_off = Vec::new();
    for element in &elements {
        let bounds = element.bounds();
        let container = elements
            .iter()
            .filter(|other| {
                other.path().len() < element.path().len()
                    && element.path().starts_with(other.path())
            })
            .max_by_key(|other| other.path().len())
            .map_or(column, |other| other.bounds());
        for (name, area) in [("column", column), ("container", container)] {
            if bounds.left() < area.left() - slack || bounds.right() > area.right() + slack {
                cut_off.push(format!(
                    "{:?} [{:?}..{:?}] leaves its {name} [{:?}..{:?}]",
                    element.path().last(),
                    bounds.left(),
                    bounds.right(),
                    area.left(),
                    area.right(),
                ));
            }
        }
    }
    cut_off
}

#[gpui_kit::test]
fn zoom_keeps_chat_text_and_buttons_inside_a_column_narrowed_by_a_side_pane(
    cx: &mut TestAppContext,
) {
    let mut state = chat_with_metadata_state();
    // Panes open at once, so the column has its final width when it is measured.
    state.reduced_motion = true;
    let tree = state.active_tree.as_mut().expect("chat");
    let msg_id = tree.conversation().active_leaf.expect("message");
    let msg = tree.get_mut(msg_id).expect("message");
    msg.reasoning = Some("Check the manifest first.".into());
    msg.content = "Waiting for approval.\n\n```rust\nfn main() {}\n```".into();
    msg.tool_calls.push(ToolCallRecord::pending(
        "a-server-with-a-rather-long-name",
        "read_multiple_files_and_return_their_metadata",
        json!({"path": "Cargo.toml"}),
    ));

    let (handle, view, _captured) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("f"), cx);
        view.update(cx, |v, cx| {
            v.in_chat_find_input()
                .clone()
                .update(cx, |input, cx| input.set_value("approval", window, cx));
        });
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.state.context_budget_popover_open = true;
            cx.notify();
        });

        // Collected over all sizes, so that one run shows every problem.
        let mut problems: Vec<String> = Vec::new();
        for scale in [1.0, 1.2, 1.4] {
            view.update(cx, |v, cx| v.set_ui_font_scale(scale, cx));
            window.render_frame(cx);
            window.render_frame(cx);
            let full_tool_name = window.find("mcp-tool-name").bounds().size.width;

            for pane in ["shale-inspector", "shale-artifact-pane"] {
                let toggle = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
                    view.update(cx, |v, cx| {
                        if pane == "shale-inspector" {
                            v.toggle_inspector(window, cx);
                        } else {
                            v.toggle_artifact_pane(window, cx);
                        }
                    });
                    window.render_frame(cx);
                    window.render_frame(cx);
                };
                toggle(window, cx);
                let label = format!("{}% beside {pane}", (scale * 100.0_f32).round());
                let column = window.find("shale-thread-pane").bounds();
                if window.try_find(pane).is_none() || column.size.width > px(400.) {
                    problems.push(format!("{label}: pane is not open beside {column:?}"));
                }

                // Every surface that was cut off before must be part of the check.
                for id in [
                    "context-budget-popover",
                    "context-budget-value-Conversation history",
                    "popover-compact-branch-btn",
                    "shale-in-chat-find",
                    "in-chat-find-counter",
                    "in-chat-find-close",
                    "msg-telemetry-0-3",
                    "msg-timestamp-0",
                    "mcp-approve-btn",
                ] {
                    if window.try_find(id).is_none() {
                        problems.push(format!("{label}: {id} is not shown"));
                    }
                }
                for id in ["mode-switcher", "toggle-inspector", "titlebar-settings"] {
                    let button = window.find(id);
                    if !button.visible() || button.bounds().right() > px(900.) {
                        problems.push(format!("{label}: {id} is cut off at {:?}", button.bounds()));
                    }
                }
                problems.extend(
                    elements_cut_off_in_chat_column(window)
                        .into_iter()
                        .map(|problem| format!("{label}: {problem}")),
                );

                let popover = window.find("context-budget-popover").bounds();
                if popover.top() < px(34.) {
                    problems.push(format!("{label}: popover is under the title bar"));
                }
                let field = window.find("in-chat-find-field").bounds().size.width;
                if field < px(110.) {
                    problems.push(format!("{label}: query field is only {field:?} wide"));
                }
                let tool_name = window.find("mcp-tool-name").bounds().size.width;
                if tool_name < full_tool_name - px(0.5) {
                    problems.push(format!(
                        "{label}: tool name shows {tool_name:?} of {full_tool_name:?}"
                    ));
                }
                toggle(window, cx);
            }
        }
        assert!(problems.is_empty(), "{problems:#?}");
    })
    .unwrap();
}

#[gpui_kit::test]
fn zoom_change_measures_messages_again_and_keeps_the_same_message_in_view(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let conv = Conversation::new("Long replies");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let long_reply = "A paragraph that is long enough to wrap onto more lines at a larger zoom \
                      than it needs at the normal size, so its height changes a lot.\n\n"
        .repeat(40);
    let mut parent = None;
    for _ in 0..4 {
        let msg = Message::assistant(
            conv_id,
            parent,
            ProviderKind::Anthropic,
            "claude-sonnet-5-5",
            long_reply.clone(),
            MessageStatus::Complete,
        );
        parent = Some(msg.id);
        tree.insert_message(msg).expect("insert message");
    }
    state.active_tree = Some(tree);

    let (handle, view, _captured) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
    // Markdown is parsed in the background, so message heights settle over a few frames.
    let settle = |cx: &mut TestAppContext| {
        for _ in 0..4 {
            cx.update_window(handle.into(), |_, window, cx| window.render_frame(cx))
                .unwrap();
            cx.run_until_parked();
        }
    };
    let scroller = cx.read(|cx| view.read(cx).scroller().clone());
    // Returns the height of the long reply and how far into it the view starts.
    let reading_place = |cx: &mut TestAppContext, step: &str| -> (f32, f32) {
        cx.update_window(handle.into(), |_, window, cx| {
            let top = scroller.read(cx).logical_scroll_top();
            assert_eq!(top.item_ix, 1, "{step}: another message is at the top");
            let height = f32::from(window.find(("msg-row", 1_usize)).bounds().size.height);
            (height, f32::from(top.offset_in_item) / height)
        })
        .unwrap()
    };

    view.update(cx, |v, cx| v.set_ui_font_scale(1.40, cx));
    settle(cx);
    scroller.update(cx, |s, cx| s.scroll_to_item(1, cx));
    settle(cx);
    let (zoomed_height, _) = reading_place(cx, "scrolled to the reply");
    scroller.update(cx, |s, cx| {
        s.scroll_to_offset(
            gpui_kit::ListOffset {
                item_ix: 1,
                offset_in_item: px(zoomed_height * 0.75),
            },
            cx,
        )
    });
    settle(cx);

    view.update(cx, |v, cx| v.set_ui_font_scale(1.0, cx));
    settle(cx);
    let (height, progress) = reading_place(cx, "zoom reset");
    assert!(
        height < zoomed_height * 0.75,
        "the old offset must lie past the end of the smaller message ({zoomed_height} to {height})"
    );
    assert!((progress - 0.75).abs() < 0.03, "zoom reset: {progress}");

    // Other windows receive the new zoom with the saved preferences.
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded {
                    preferences: shale_core::AppPreferences {
                        ui_font_scale: 1.40,
                        ..Default::default()
                    },
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    settle(cx);
    let (_, progress) = reading_place(cx, "zoom from preferences");
    assert!((progress - 0.75).abs() < 0.03, "preferences: {progress}");
}
