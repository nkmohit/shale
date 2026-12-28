//! UI zoom coverage for the title bar, Settings navigation, chat metadata, tool arguments, and composer.

use gpui_kit::test::TestQueryExt as _;

use super::helpers::*;
use super::*;

/// Builds a one-message chat with telemetry and a provider tag.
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
    tree.insert_message(msg).expect("insert message");
    state.active_tree = Some(tree);
    state.show_timestamps = true;
    state.inspector_collapsed = true;
    state
}

/// Appends a streaming assistant message carrying a live pending tool call so
/// tests can inspect both completed-message telemetry and an active approval card.
fn add_streaming_pending_tool_call(
    state: &mut shale_ui::ShaleUiState,
    server_id: &str,
    tool_name: &str,
    arguments: serde_json::Value,
) {
    let tree = state.active_tree.as_mut().expect("chat");
    let conv_id = tree.conversation().id;
    let parent_id = tree.conversation().active_leaf;
    let mut pending = Message::assistant(
        conv_id,
        parent_id,
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        "Waiting for approval.",
        MessageStatus::Streaming,
    );
    pending.tool_calls = vec![ToolCallRecord::pending(server_id, tool_name, arguments)];
    tree.insert_message(pending).expect("insert pending");
    state.invalidate_active_path_cache();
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
    let completed_elements = &[
        "mode-chat",
        "titlebar-conv-title",
        "msg-telemetry-0",
        "msg-timestamp-0",
        "composer-token-estimate",
        "composer-model-picker",
        "composer-context-gauge",
    ];
    let pending_elements = &["mcp-tool-name", "mcp-json-args"];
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
        let base_completed = heights(window, completed_elements);

        view.update(cx, |v, cx| v.set_ui_font_scale(1.40, cx));
        window.render_frame(cx);
        window.render_frame(cx);
        let zoomed_completed = heights(window, completed_elements);

        for ((id, before), after) in completed_elements
            .iter()
            .zip(&base_completed)
            .zip(&zoomed_completed)
        {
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
        for id in ["msg-telemetry-0", "msg-timestamp-0"] {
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

        let scroller = view.read(cx).scroller().clone();
        view.update(cx, |v, cx| {
            v.set_ui_font_scale(1.0, cx);
            add_streaming_pending_tool_call(
                v.state_mut(),
                "filesystem",
                "read_file",
                json!({"path": "Cargo.toml", "max_lines": 120}),
            );
            cx.notify();
        });
        scroller.update(cx, |s, cx| {
            s.reset(2, cx);
            s.scroll_to_end(cx);
        });
        window.render_frame(cx);
        window.render_frame(cx);
        let base_pending = heights(window, pending_elements);

        view.update(cx, |v, cx| v.set_ui_font_scale(1.40, cx));
        window.render_frame(cx);
        window.render_frame(cx);
        let zoomed_pending = heights(window, pending_elements);
        for ((id, before), after) in pending_elements
            .iter()
            .zip(&base_pending)
            .zip(&zoomed_pending)
        {
            assert!(
                after / before >= 1.30,
                "{id} must follow the 140% zoom (before {before:.1}px, after {after:.1}px)"
            );
        }
        let bounds = window.find("mcp-json-args").bounds();
        assert!(
            bounds.left() >= px(240.) && bounds.right() <= px(900.),
            "mcp-json-args {bounds:?} leaves the chat column"
        );
        assert_inside(window, "composer-stop-btn", "shale-composer-card");
        assert_no_overlap(window, "composer-token-estimate", "composer-stop-btn");

        view.update(cx, |v, cx| v.set_ui_font_scale(1.0, cx));
        window.render_frame(cx);
        window.render_frame(cx);
        assert_eq!(heights(window, pending_elements), base_pending);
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
                    tab.nav_id_suffix()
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
    add_streaming_pending_tool_call(
        &mut state,
        "filesystem",
        "read_file",
        json!({"path": "Cargo.toml", "max_lines": 120}),
    );
    let tree = state.active_tree.as_mut().expect("chat");
    let pending_id = tree.conversation().active_leaf.expect("pending message");
    tree.get_mut(pending_id)
        .expect("pending message")
        .tool_calls
        .push(ToolCallRecord::pending(
            "a-server-with-a-rather-long-name",
            "read_multiple_files_and_return_their_metadata",
            json!({"path": "Cargo.toml"}),
        ));
    state.invalidate_active_path_cache();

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

        let scroller = view.read(cx).scroller().clone();
        // Collected over all sizes, so that one run shows every problem.
        let mut problems: Vec<String> = Vec::new();
        for scale in [1.0, 1.2, 1.4] {
            view.update(cx, |v, cx| v.set_ui_font_scale(scale, cx));
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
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
                scroller.update(cx, |s, cx| s.scroll_to_item(0, cx));
                window.render_frame(cx);
                window.render_frame(cx);
                for id in [
                    "context-budget-popover",
                    "context-budget-value-Chat history",
                    "popover-compact-branch-btn",
                    "shale-in-chat-find",
                    "in-chat-find-counter",
                    "in-chat-find-close",
                    "msg-telemetry-0-3",
                    "msg-timestamp-0",
                ] {
                    if window.try_find(id).is_none() {
                        problems.push(format!("{label}: {id} is not shown"));
                    }
                }
                problems.extend(
                    elements_cut_off_in_chat_column(window)
                        .into_iter()
                        .map(|problem| format!("{label} (row 0): {problem}")),
                );

                scroller.update(cx, |s, cx| s.scroll_to_end(cx));
                window.render_frame(cx);
                window.render_frame(cx);
                if window.try_find("mcp-approve-btn").is_none() {
                    problems.push(format!("{label}: mcp-approve-btn is not shown"));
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

/// Every zoom step that the shortcuts and the Settings buttons can reach.
const ZOOM_STEPS: [f32; 12] = [
    0.85, 0.90, 0.95, 1.0, 1.05, 1.10, 1.15, 1.20, 1.25, 1.30, 1.35, 1.40,
];

/// Lists every observed element below `scope` that reaches past the window or past an observed
/// element around it, on any side. Content of a vertically scrolling area may be above or below
/// that area, so for it only the sides count from there on.
fn elements_cut_off_below(
    window: &gpui_kit::Window,
    scope: &'static str,
    scrolling: &[&'static str],
) -> Vec<String> {
    let scope = gpui_kit::ElementId::from(scope);
    let scrolling: Vec<_> = scrolling
        .iter()
        .map(|id| gpui_kit::ElementId::from(*id))
        .collect();
    let elements = window.elements();
    let bounds_by_path: std::collections::HashMap<_, _> = elements
        .iter()
        .map(|element| (element.path(), element.bounds()))
        .collect();
    let window_area = gpui_kit::Bounds::new(point(px(0.), px(0.)), window.viewport_size());
    let slack = px(0.5);

    let mut cut_off = Vec::new();
    for element in &elements {
        let path = element.path();
        let bounds = element.bounds();
        if !path.contains(&scope) || bounds.size.width == px(0.) || bounds.size.height == px(0.) {
            continue;
        }
        let mut check_height = true;
        // From the nearest container outwards. The last one is the window.
        for end in (0..path.len()).rev() {
            if let Some(id) = path.get(end) {
                // The kit names the inner part of its own scrolling containers "area".
                let kit_scroll_area = matches!(
                    id,
                    gpui_kit::ElementId::NamedChild(_, name) if name.as_ref() == "area"
                );
                if end + 1 < path.len() && (kit_scroll_area || scrolling.contains(id)) {
                    check_height = false;
                }
            }
            let (name, area) = if end == 0 {
                ("window".to_owned(), window_area)
            } else if let Some(area) = bounds_by_path.get(&path[..end]) {
                (format!("{:?}", path[end - 1]), *area)
            } else {
                continue;
            };
            let scrolls = end > 0 && scrolling.contains(&path[end - 1]);
            let sides =
                bounds.left() < area.left() - slack || bounds.right() > area.right() + slack;
            let ends = check_height
                && !scrolls
                && (bounds.top() < area.top() - slack || bounds.bottom() > area.bottom() + slack);
            if sides || ends {
                cut_off.push(format!(
                    "{:?} x {:?}..{:?} y {:?}..{:?} leaves {name} x {:?}..{:?} y {:?}..{:?}",
                    path.last(),
                    bounds.left(),
                    bounds.right(),
                    bounds.top(),
                    bounds.bottom(),
                    area.left(),
                    area.right(),
                    area.top(),
                    area.bottom(),
                ));
                break;
            }
        }
    }
    cut_off
}

/// Checks that `row` is completely inside the visible part of the scrolling list around it.
fn outside_list_problem(
    window: &gpui_kit::Window,
    list: &'static str,
    row: &str,
) -> Option<String> {
    let area = window.find(list).bounds();
    let Some(row_element) = window.try_find(gpui_kit::SharedString::from(row.to_owned())) else {
        return Some(format!("{row} is not shown"));
    };
    let bounds = row_element.bounds();
    (bounds.top() < area.top() - px(0.5) || bounds.bottom() > area.bottom() + px(0.5)).then(|| {
        format!(
            "{row} y {:?}..{:?} is outside {list} y {:?}..{:?}",
            bounds.top(),
            bounds.bottom(),
            area.top(),
            area.bottom()
        )
    })
}

/// A chat with everything around the composer that can be opened or removed: attachments, a
/// knowledge folder, a page that is being fetched, and nine rows for the `@file` menu.
fn crowded_chat_state() -> shale_ui::ShaleUiState {
    let mut state = chat_with_metadata_state();
    // Without a key, a notice about it would stand above the composer.
    state.configured_keys = vec![ProviderKind::Anthropic, ProviderKind::OpenAi];
    state.configured_provider_ids = state
        .providers
        .iter()
        .filter(|card| state.configured_keys.contains(&card.kind))
        .map(|card| card.id)
        .collect();
    // Panes open at once, so the column has its final width when it is measured.
    state.reduced_motion = true;
    // Past the budget, because the question is dropped when it no longer applies.
    state.monthly_budget_usd = 10.0;
    state.confirm_over_budget_send = true;
    state.monthly_cost_summary = CostSummary {
        total_cost_usd: 12.5,
        ..CostSummary::default()
    };
    let tree = state.active_tree.as_mut().expect("chat");
    let msg_id = tree.conversation().active_leaf.expect("message");
    let msg = tree.get_mut(msg_id).expect("message");
    msg.content = "Waiting for approval.\n\n```rust\nfn main() {}\n```".into();

    let snippet = "let measured = layout(&column);\n".repeat(12);
    state.composer_attachments = vec![shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        name: "shale_architecture_overview_for_reviewers.md".into(),
        mime_type: "text/markdown".into(),
        kind: shale_core::AttachmentKind::TextSnippet,
        size_bytes: 14_540,
        path: None,
        data_base64: Some(shale_core::encode_base64(snippet.as_bytes())),
        blob_sha256: None,
    }];
    state.knowledge_folders = vec![shale_ui::KnowledgeFolder {
        id: "docs".into(),
        name: "engineering-handbook-and-decisions".into(),
        path: "docs".into(),
        indexed_files: 1_240,
        chunk_count: 9_000,
        semantic_chunk_count: None,
        enabled: true,
        index_report: None,
        index_state: shale_core::KnowledgeIndexState::Ready,
        last_indexed_at: None,
        storage_bytes: None,
    }];
    let files = (0..9)
        .map(|ix| shale_core::IndexedFileEntry {
            folder_id: "docs".into(),
            folder_name: "engineering-handbook-and-decisions".into(),
            relative_path: format!("decisions/layout/font-zoom-and-side-panes-{ix}.md"),
            absolute_path: format!("docs/{ix}.md"),
            size_bytes: 14_540,
        })
        .collect();
    let _ = state.apply_core_event(CoreEvent::IndexedFilesLoaded { files });
    state
}

/// What is open over the chat, or inside the composer, while the layout is checked.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ChatSurface {
    FindBarAndChips,
    SlashMenu,
    MentionMenu,
    ContextBudget,
    AttachmentPreview,
    EditAndBudgetBanners,
    PromptVariables,
    LongDraftWithPreview,
}

impl ChatSurface {
    const ALL: [Self; 8] = [
        Self::FindBarAndChips,
        Self::SlashMenu,
        Self::MentionMenu,
        Self::ContextBudget,
        Self::AttachmentPreview,
        Self::EditAndBudgetBanners,
        Self::PromptVariables,
        Self::LongDraftWithPreview,
    ];

    /// Controls that must be on screen, so that a surface that did not open cannot pass.
    fn required(self) -> &'static [&'static str] {
        match self {
            Self::FindBarAndChips => &["shale-in-chat-find", "in-chat-find-close", "remove-att-0"],
            Self::SlashMenu => &["shale-slash-menu", "slash-cmd-0"],
            Self::MentionMenu => &["shale-mention-menu", "mention-item-0", "mention-item-8"],
            Self::ContextBudget => &["context-budget-popover", "popover-compact-branch-btn"],
            Self::AttachmentPreview => &["composer-att-preview-close", "expand-att-0"],
            Self::EditAndBudgetBanners => &[
                "cancel-edit-branch",
                "composer-over-budget-confirm",
                "composer-over-budget-cancel",
            ],
            Self::PromptVariables => &[
                "shale-prompt-var-bar",
                "prompt-var-insert-btn",
                "prompt-var-cancel-btn",
            ],
            Self::LongDraftWithPreview => &["composer-att-preview", "remove-att-0"],
        }
    }

    fn show(
        self,
        view: &Entity<ShaleRootView>,
        window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::App,
    ) {
        let draft = match self {
            Self::SlashMenu => "/".to_owned(),
            Self::PromptVariables => "/rev".to_owned(),
            Self::LongDraftWithPreview => "One more line of the question\n".repeat(12),
            _ => "Summarize the file before you change it".to_owned(),
        };
        view.update(cx, |v, cx| {
            v.composer_input().clone().update(cx, |input, cx| {
                input.focus(window, cx);
                input.set_value(draft, window, cx);
            });
            let attachment_id = v.state.composer_attachments[0].id;
            let message_id = v
                .state
                .active_tree
                .as_ref()
                .and_then(|tree| tree.conversation().active_leaf);
            let state = v.state_mut();
            state.in_chat_find_open = self == Self::FindBarAndChips;
            state.slash_menu_open = matches!(self, Self::SlashMenu | Self::PromptVariables);
            state.mention_menu_open = self == Self::MentionMenu;
            state.mention_trigger = (self == Self::MentionMenu)
                .then(|| shale_core::parse_mention_trigger("@file", 5))
                .flatten();
            state.context_budget_popover_open = self == Self::ContextBudget;
            state.preview_attachment_id =
                matches!(self, Self::AttachmentPreview | Self::LongDraftWithPreview)
                    .then_some(attachment_id);
            state.editing_message_id = message_id.filter(|_| self == Self::EditAndBudgetBanners);
            state.pending_over_budget_confirm = self == Self::EditAndBudgetBanners;
            state.pending_url_fetches = if self == Self::FindBarAndChips {
                vec!["https://docs.example.com/guides/layout/zoom".into()]
            } else {
                Vec::new()
            };
            cx.notify();
        });
        window.render_frame(cx);
        if self == Self::PromptVariables {
            // Accepts `/review`, whose template has a variable to fill in.
            window.press("tab", cx);
        }
    }

    /// Selects the first or last row of an open menu. Returns its list and the row.
    fn select_row(
        self,
        last: bool,
        view: &Entity<ShaleRootView>,
        cx: &mut gpui_kit::App,
    ) -> Option<(&'static str, String)> {
        view.update(cx, |v, _| match self {
            Self::SlashMenu => {
                let count = v.state.filtered_slash_menu_items("/").len();
                let ix = if last { count - 1 } else { 0 };
                v.state.slash_menu_selected = ix;
                Some(("slash-menu-list", format!("slash-cmd-{ix}")))
            }
            Self::MentionMenu => {
                let count = v.state.mention_entries().len();
                let ix = if last { count - 1 } else { 0 };
                v.state.mention_selected = ix;
                Some(("mention-menu-list", format!("mention-item-{ix}")))
            }
            _ => None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum SidePane {
    None,
    Inspector,
    Artifact,
}

/// Checks all chat surfaces at one window size, at every zoom step and beside every side pane.
fn check_chat_surfaces(cx: &mut TestAppContext, width: f32, height: f32) {
    let (handle, view, _captured) =
        mount_window_with_size(cx, crowded_chat_state(), size(px(width), px(height)));
    // Collected over all states, so that one run shows every problem.
    let mut problems: Vec<String> = Vec::new();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let mut check = |surface: ChatSurface,
                         column_id: &'static str,
                         label: &str,
                         window: &mut gpui_kit::Window,
                         cx: &mut gpui_kit::App| {
            for last in [false, true] {
                let row = surface.select_row(last, &view, cx);
                if last && row.is_none() {
                    break;
                }
                window.render_frame(cx);
                // A new size of the menu list, the text field, or the composer shows one frame later.
                let settles_later = matches!(
                    surface,
                    ChatSurface::SlashMenu
                        | ChatSurface::MentionMenu
                        | ChatSurface::EditAndBudgetBanners
                        | ChatSurface::LongDraftWithPreview
                );
                if settles_later && !last {
                    window.render_frame(cx);
                }
                let mut found: Vec<String> = surface
                    .required()
                    .iter()
                    .filter(|id| window.try_find(**id).is_none())
                    .map(|id| format!("{id} is not shown"))
                    .collect();
                if let Some((list, row)) = row {
                    found.extend(outside_list_problem(window, list, &row));
                }
                let mut scrolling = vec![
                    "slash-menu-list",
                    "mention-menu-list",
                    "context-budget-rows",
                    "shale-message-scroller",
                    "prompt-var-fields",
                ];
                if matches!(
                    surface,
                    ChatSurface::AttachmentPreview
                        | ChatSurface::EditAndBudgetBanners
                        | ChatSurface::PromptVariables
                        | ChatSurface::LongDraftWithPreview
                ) {
                    // The chips and the preview text may scroll. The field and the toolbar may not.
                    scrolling.push("composer-extras");
                }
                if surface == ChatSurface::AttachmentPreview {
                    for id in ["remove-att-0", "expand-att-0", "composer-att-preview-close"] {
                        found.extend(outside_list_problem(window, "composer-extras", id));
                    }
                }
                found.extend(elements_cut_off_below(window, column_id, &scrolling));
                let column = window.find(column_id).bounds();
                let composer = window.find("shale-composer").bounds();
                for id in [
                    "shale-slash-menu",
                    "shale-mention-menu",
                    "context-budget-popover",
                ] {
                    if let Some(menu) = window.try_find(id)
                        && (menu.bounds().top() < column.top()
                            || menu.bounds().bottom() > composer.top())
                    {
                        found.push(format!(
                            "{id} {:?} is not between {:?} and {:?}",
                            menu.bounds(),
                            column.top(),
                            composer.top()
                        ));
                    }
                }
                problems.extend(
                    found
                        .into_iter()
                        .map(|p| format!("{surface:?} {label}: {p}")),
                );
            }
        };

        for surface in ChatSurface::ALL {
            surface.show(&view, window, cx);
            for pane in [SidePane::None, SidePane::Inspector, SidePane::Artifact] {
                let toggle = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
                    view.update(cx, |v, cx| match pane {
                        SidePane::None => {}
                        SidePane::Inspector => v.toggle_inspector(window, cx),
                        SidePane::Artifact => v.toggle_artifact_pane(window, cx),
                    });
                };
                toggle(window, cx);
                for zoom in ZOOM_STEPS {
                    view.update(cx, |v, cx| v.set_ui_font_scale(zoom, cx));
                    let label = format!("{:.0}% beside {pane:?}", zoom * 100.0);
                    check(surface, "shale-thread-pane", &label, window, cx);
                }
                assert_eq!(
                    window
                        .try_find("shale-inspector")
                        .is_some_and(|p| p.visible()),
                    pane == SidePane::Inspector
                );
                assert_eq!(
                    window.try_find("shale-artifact-pane").is_some(),
                    pane == SidePane::Artifact
                );
                toggle(window, cx);
            }
            if surface == ChatSurface::PromptVariables {
                window.click("prompt-var-cancel-btn", cx);
            }
        }

        // An empty chat has its own layout around the same composer.
        view.update(cx, |v, _| v.state.active_tree = None);
        for surface in [ChatSurface::SlashMenu, ChatSurface::MentionMenu] {
            surface.show(&view, window, cx);
            for zoom in ZOOM_STEPS {
                view.update(cx, |v, cx| v.set_ui_font_scale(zoom, cx));
                let label = format!("{:.0}% in an empty chat", zoom * 100.0);
                check(surface, "shale-empty-state", &label, window, cx);
            }
        }
    })
    .unwrap();
    assert!(
        problems.is_empty(),
        "{} problems at {width}x{height}: {problems:#?}",
        problems.len()
    );
}

#[gpui_kit::test]
fn zoom_keeps_every_composer_and_chat_control_in_view_at_900x600(cx: &mut TestAppContext) {
    check_chat_surfaces(cx, 900., 600.);
}

#[gpui_kit::test]
fn zoom_keeps_every_composer_and_chat_control_in_view_at_1024x700(cx: &mut TestAppContext) {
    check_chat_surfaces(cx, 1024., 700.);
}

/// What the composer asks or shows while it also holds a long draft and several chips.
#[derive(Clone, Copy, Debug, PartialEq)]
enum LongDraftCase {
    Plain,
    FolderProposal,
    OverBudget,
    EditingOverBudget,
    Streaming,
    ManyTemplateFields,
    ManyTemplateFieldsOverBudget,
    ImagesNotSupported,
}

impl LongDraftCase {
    const ALL: [Self; 8] = [
        Self::Plain,
        Self::FolderProposal,
        Self::OverBudget,
        Self::EditingOverBudget,
        Self::Streaming,
        Self::ManyTemplateFields,
        Self::ManyTemplateFieldsOverBudget,
        Self::ImagesNotSupported,
    ];

    fn edits(self) -> bool {
        matches!(self, Self::EditingOverBudget)
    }

    fn over_budget(self) -> bool {
        matches!(
            self,
            Self::OverBudget | Self::EditingOverBudget | Self::ManyTemplateFieldsOverBudget
        )
    }

    fn has_fields(self) -> bool {
        matches!(
            self,
            Self::ManyTemplateFields | Self::ManyTemplateFieldsOverBudget
        )
    }

    /// Everything that the user may have to press.
    fn controls(self) -> Vec<&'static str> {
        let mut ids = vec![if self == Self::Streaming {
            "composer-stop-btn"
        } else {
            "composer-send-btn"
        }];
        if self.edits() {
            ids.push("cancel-edit-branch");
        }
        if self.over_budget() {
            ids.extend([
                "composer-over-budget-confirm",
                "composer-over-budget-cancel",
            ]);
        }
        if self == Self::FolderProposal {
            ids.extend([
                "composer-folder-proposal-confirm",
                "composer-folder-proposal-cancel",
            ]);
        }
        if self.has_fields() {
            ids.extend(["prompt-var-insert-btn", "prompt-var-cancel-btn"]);
        }
        if self == Self::ImagesNotSupported {
            ids.extend([
                "composer-images-switch-model",
                "composer-images-drop",
                "composer-images-cancel",
            ]);
        }
        ids
    }
}

/// Lists the `ids` that are not completely inside both the window and the composer.
fn controls_out_of_view(window: &gpui_kit::Window, ids: &[&'static str]) -> Vec<String> {
    let viewport = gpui_kit::Bounds::new(point(px(0.), px(0.)), window.viewport_size());
    let composer = window.find("shale-composer").bounds().intersect(&viewport);
    let slack = px(0.5);
    ids.iter()
        .filter_map(|id| {
            let Some(control) = window.try_find(*id) else {
                return Some(format!("{id} is not shown"));
            };
            let bounds = control.bounds();
            let inside = bounds.top() >= composer.top() - slack
                && bounds.bottom() <= composer.bottom() + slack
                && bounds.left() >= composer.left() - slack
                && bounds.right() <= composer.right() + slack;
            (!inside).then(|| format!("{id} {bounds:?} is not inside {composer:?}"))
        })
        .collect()
}

/// A hosted model that is known by its name not to accept images.
const TEXT_ONLY_MODEL: &str = "gpt-3.5-turbo";

fn attached_image() -> shale_core::Attachment {
    shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        name: "screenshot-of-the-composer.png".into(),
        mime_type: "image/png".into(),
        kind: shale_core::AttachmentKind::Image,
        size_bytes: 8,
        path: None,
        data_base64: Some("iVBORw0KGgo=".into()),
        blob_sha256: None,
    }
}

fn dropped_folder() -> shale_core::KnowledgeFolderProposal {
    shale_core::KnowledgeFolderProposal {
        path: "projects/engineering-handbook".into(),
        name: "engineering-handbook".into(),
        file_count: 1_240,
        file_limit_reached: false,
    }
}

/// Checks every zoom step, prose size, and side pane with a long draft and several chips.
fn check_long_drafts(cx: &mut TestAppContext, cases: &[LongDraftCase]) {
    let mut state = crowded_chat_state();
    let attachment = state.composer_attachments[0].clone();
    for ix in 0..3 {
        state.composer_attachments.push(shale_core::Attachment {
            id: shale_core::AttachmentId::new(),
            name: format!("notes-{ix}.md"),
            ..attachment.clone()
        });
    }
    let fields: String = (0..9).map(|ix| format!("{{{{field_{ix}}}}} ")).collect();
    state.prompt_library =
        shale_core::PromptLibrary::from_templates(vec![shale_core::PromptTemplate::new(
            "/many",
            "Many fields",
            fields,
        )]);
    let (handle, view, _captured) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
    let mut problems: Vec<String> = Vec::new();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        for &case in cases {
            if case.has_fields() {
                composer.update(cx, |input, cx| {
                    input.focus(window, cx);
                    input.set_value("/many", window, cx);
                });
                view.update(cx, |v, _| v.state_mut().slash_menu_open = true);
                window.render_frame(cx);
                window.press("tab", cx);
            }
            composer.update(cx, |input, cx| {
                input.set_value("One more line of the question\n".repeat(12), window, cx);
            });
            view.update(cx, |v, cx| {
                let state = v.state_mut();
                state.slash_menu_open = false;
                let tree = state.active_tree.as_mut().expect("chat");
                let message_id = tree.conversation().active_leaf.expect("message");
                tree.get_mut(message_id).expect("message").status =
                    if case == LongDraftCase::Streaming {
                        MessageStatus::Streaming
                    } else {
                        MessageStatus::Complete
                    };
                state.editing_message_id = case.edits().then_some(message_id);
                state.pending_over_budget_confirm = case.over_budget();
                state.pending_folder_proposals = if case == LongDraftCase::FolderProposal {
                    vec![dropped_folder()]
                } else {
                    Vec::new()
                };
                if case == LongDraftCase::ImagesNotSupported {
                    state.composer_attachments.push(attached_image());
                    state.select_model(ProviderKind::OpenAi, TEXT_ONLY_MODEL);
                    state.pending_text_only_images_confirm = true;
                } else {
                    state
                        .composer_attachments
                        .retain(|attachment| !attachment.has_image_data());
                    state.select_model(ProviderKind::Anthropic, "claude-sonnet-5-5");
                }
                cx.notify();
            });
            let controls = case.controls();
            for pane in [SidePane::None, SidePane::Inspector, SidePane::Artifact] {
                let toggle = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
                    view.update(cx, |v, cx| match pane {
                        SidePane::None => {}
                        SidePane::Inspector => v.toggle_inspector(window, cx),
                        SidePane::Artifact => v.toggle_artifact_pane(window, cx),
                    });
                };
                toggle(window, cx);
                for prose in [12.0, 14.0, 16.0, 18.0, 20.0] {
                    view.update(cx, |v, cx| v.set_prose_size_px(prose, cx));
                    for zoom in ZOOM_STEPS {
                        view.update(cx, |v, cx| v.set_ui_font_scale(zoom, cx));
                        // The text field gets its number of rows one frame after the change.
                        window.render_frame(cx);
                        window.render_frame(cx);
                        let mut found = controls_out_of_view(window, &controls);
                        // The chips give way only when the composer fills the whole column.
                        let column = window.find("shale-thread-pane").bounds().size.height;
                        let composer_height = window.find("shale-composer").bounds().size.height;
                        if composer_height < column - px(1.) {
                            found.extend(outside_list_problem(
                                window,
                                "composer-extras",
                                "composer-knowledge-0",
                            ));
                        }
                        found.extend(elements_cut_off_below(
                            window,
                            "shale-composer",
                            &["composer-extras", "prompt-var-fields"],
                        ));
                        problems.extend(found.into_iter().map(|problem| {
                            format!(
                                "{case:?} {:.0}% prose {prose} beside {pane:?}: {problem}",
                                zoom * 100.0
                            )
                        }));
                    }
                }
                toggle(window, cx);
            }
            if case.has_fields() {
                window.click("prompt-var-cancel-btn", cx);
            }
        }
    })
    .unwrap();
    let count = problems.len();
    problems.truncate(40);
    assert!(problems.is_empty(), "{count} problems: {problems:#?}");
}

#[gpui_kit::test]
fn long_draft_keeps_send_stop_and_questions_in_view_at_every_zoom_and_prose_size(
    cx: &mut TestAppContext,
) {
    let cases: Vec<_> = LongDraftCase::ALL
        .into_iter()
        .filter(|case| !case.has_fields())
        .collect();
    check_long_drafts(cx, &cases);
}

#[gpui_kit::test]
fn long_draft_keeps_many_template_fields_and_their_buttons_in_view(cx: &mut TestAppContext) {
    let cases: Vec<_> = LongDraftCase::ALL
        .into_iter()
        .filter(|case| case.has_fields())
        .collect();
    check_long_drafts(cx, &cases);
}

#[gpui_kit::test]
fn tab_scrolls_the_focused_template_field_into_view(cx: &mut TestAppContext) {
    let mut state = crowded_chat_state();
    let fields: String = (0..9).map(|ix| format!("{{{{field_{ix}}}}} ")).collect();
    state.prompt_library =
        shale_core::PromptLibrary::from_templates(vec![shale_core::PromptTemplate::new(
            "/many",
            "Many fields",
            fields,
        )]);
    let (handle, view, _captured) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.set_ui_font_scale(1.4, cx);
            v.toggle_inspector(window, cx);
            v.composer_input().clone().update(cx, |input, cx| {
                input.focus(window, cx);
                input.set_value("/many", window, cx);
            });
            v.state_mut().slash_menu_open = true;
        });
        window.render_frame(cx);
        window.press("tab", cx);
        window.render_frame(cx);
        let field_problem = |window: &gpui_kit::Window, ix: usize| {
            outside_list_problem(
                window,
                "prompt-var-fields",
                &format!("prompt-var-input-{ix}"),
            )
        };
        assert_eq!(field_problem(window, 0), None);
        assert!(field_problem(window, 8).is_some(), "the fields must scroll");
        for ix in 1..9 {
            window.press("tab", cx);
            window.render_frame(cx);
            assert_eq!(field_problem(window, ix), None);
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn send_stays_in_view_when_every_banner_is_shown_at_once(cx: &mut TestAppContext) {
    let mut state = crowded_chat_state();
    let chat = state.active_tree.clone();
    // The first of these returns to the composer below, which must be empty for that. It was
    // written for another model, and that model does not accept its image.
    let mut attachments = std::mem::take(&mut state.composer_attachments);
    attachments.push(attached_image());
    state.failed_sends = (0..5)
        .map(|request_id| shale_ui::PendingSend {
            request_id,
            content: "A first message that could not be sent".into(),
            attachments: std::mem::take(&mut attachments),
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: TEXT_ONLY_MODEL.into(),
            params: shale_core::ModelParams::default(),
            use_knowledge: false,
            knowledge_overrides: Default::default(),
        })
        .collect();
    let (handle, view, _captured) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("failed-send-restore-0", cx);
        view.update(cx, |v, cx| {
            let state = v.state_mut();
            state.editing_message_id = chat.as_ref().and_then(|c| c.conversation().active_leaf);
            state.active_tree = chat;
            state.pending_over_budget_confirm = true;
            state.pending_text_only_images_confirm = true;
            state.pending_folder_proposals = vec![dropped_folder()];
            v.set_prose_size_px(20.0, cx);
            v.toggle_inspector(window, cx);
            v.composer_input().clone().update(cx, |input, cx| {
                input.set_value("One more line of the question\n".repeat(12), window, cx);
            });
        });
        for zoom in ZOOM_STEPS {
            view.update(cx, |v, cx| v.set_ui_font_scale(zoom, cx));
            window.render_frame(cx);
            window.render_frame(cx);
            for banner in [
                "cancel-edit-branch",
                "composer-over-budget-confirm",
                "composer-folder-proposal",
                "composer-text-only-images-banner",
                "failed-send-1",
                "composer-draft-model",
            ] {
                assert!(window.try_find(banner).is_some(), "{banner} is not shown");
            }
            let out_of_view = controls_out_of_view(window, &["composer-send-btn"]);
            assert!(out_of_view.is_empty(), "{zoom}: {out_of_view:?}");
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn long_draft_field_shrinks_for_a_question_and_grows_back(cx: &mut TestAppContext) {
    let (handle, view, _captured) =
        mount_window_with_size(cx, crowded_chat_state(), size(px(900.), px(600.)));
    cx.update_window(handle.into(), |_, window, cx| {
        let field_height = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            window.render_frame(cx);
            // Send stays in view in the frame of the change too, before the field has adapted.
            let out_of_view = controls_out_of_view(window, &["composer-send-btn"]);
            assert!(out_of_view.is_empty(), "{out_of_view:?}");
            window.render_frame(cx);
            f32::from(window.find("composer-input-wrap").bounds().size.height)
        };
        view.update(cx, |v, cx| {
            v.composer_input().clone().update(cx, |input, cx| {
                input.set_value("One more line of the question\n".repeat(12), window, cx);
            });
            v.toggle_inspector(window, cx);
        });
        let at_default = field_height(window, cx);
        // Eight rows of 1.25 rem and the padding, when there is space for all of them.
        assert!((at_default - 174.0).abs() < 4.0, "{at_default}");

        view.update(cx, |v, cx| {
            v.set_prose_size_px(20.0, cx);
            v.set_ui_font_scale(1.4, cx);
        });
        let enlarged = field_height(window, cx);
        view.update(cx, |v, cx| {
            v.state_mut().pending_over_budget_confirm = true;
            cx.notify();
        });
        let with_question = field_height(window, cx);
        assert!(with_question < enlarged, "{with_question} {enlarged}");

        view.update(cx, |v, cx| {
            v.state_mut().pending_over_budget_confirm = false;
            v.set_prose_size_px(14.0, cx);
            v.set_ui_font_scale(1.0, cx);
        });
        assert_eq!(field_height(window, cx), at_default);
    })
    .unwrap();
}

/// The overlays cover the whole window, so the side panes do not change their space.
#[gpui_kit::test]
fn zoom_keeps_every_overlay_control_in_view(cx: &mut TestAppContext) {
    let mut problems: Vec<String> = Vec::new();
    for (width, height) in [(900., 600.), (1024., 700.)] {
        let mut state = crowded_chat_state();
        let conversation = Conversation::new("A conversation about layout");
        state.search_hits = (0..20)
            .map(|_| shale_core::SearchHit {
                conversation_id: conversation.id,
                conversation_title: conversation.title.clone(),
                message_id: Some(shale_core::MessageId::new()),
                snippet: "The bounds of each control lie inside its visible area.".into(),
                role: Role::User,
                created_at: conversation.created_at,
                has_code: false,
                source: shale_core::SearchHitSource::Content,
                more_in_conversation: 0,
                archived: false,
                folder_id: None,
                tags: Vec::new(),
            })
            .collect();
        let (handle, view, _captured) =
            mount_window_with_size(cx, state, size(px(width), px(height)));
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            for (scope, required) in [
                (
                    "shale-command-palette",
                    &["palette-search-input"] as &[&str],
                ),
                ("model-picker-backdrop", &["model-picker-search-input"]),
                (
                    "shale-global-search",
                    &["global-search-input", "search-filter-all"],
                ),
                (
                    "shale-quick-ask-overlay",
                    &[
                        "quick-ask-model-chip",
                        "quick-ask-promote",
                        "quick-ask-arena",
                    ],
                ),
                ("shale-toast-stack", &["toast-dismiss-0", "toast-dismiss-2"]),
            ] {
                view.update(cx, |v, cx| match scope {
                    "shale-command-palette" => v.open_command_palette(window, cx),
                    "model-picker-backdrop" => {
                        v.open_model_picker(shale_ui::ModelPickerTarget::ActiveChat, window, cx)
                    }
                    "shale-global-search" => v.open_global_search(window, cx),
                    "shale-quick-ask-overlay" => {
                        v.open_quick_ask(window, cx);
                        // A long answer and the open model list together need more than the window.
                        let quick_ask = &mut v.state.quick_ask;
                        quick_ask.answered_prompt = Some("Why?".into());
                        quick_ask.response = "A paragraph of the answer.\n\n".repeat(60);
                        quick_ask.response_status = Some(MessageStatus::Complete);
                        quick_ask.model_picker_open = true;
                    }
                    _ => {
                        v.state.quick_ask_open = false;
                        for ix in 0..3 {
                            v.state.push_notification(
                                NotificationLevel::Error,
                                format!("The request to provider number {ix} did not finish"),
                                "The server closed the connection before the reply was complete. \
                                 Check the connection, then send the message again.",
                            );
                        }
                    }
                });
                for zoom in ZOOM_STEPS {
                    view.update(cx, |v, cx| v.set_ui_font_scale(zoom, cx));
                    window.render_frame(cx);
                    window.render_frame(cx);
                    let label = format!("{scope} {:.0}% at {width}x{height}", zoom * 100.0);
                    for id in required {
                        if window.try_find(*id).is_none() {
                            problems.push(format!("{label}: {id} is not shown"));
                        }
                    }
                    problems.extend(
                        elements_cut_off_below(
                            window,
                            scope,
                            &["palette-results-scroll", "model-picker-results"],
                        )
                        .into_iter()
                        .map(|problem| format!("{label}: {problem}")),
                    );
                }
            }
        })
        .unwrap();
    }
    assert!(
        problems.is_empty(),
        "{} problems: {problems:#?}",
        problems.len()
    );
}

/// The buttons for dictation and web search stand beside "Attach", which follows the zoom.
#[gpui_kit::test]
fn microphone_and_web_buttons_follow_the_zoom(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, crowded_chat_state());
    cx.update_window(handle.into(), |_, window, cx| {
        for zoom in [0.85, 1.0, 1.4] {
            view.update(cx, |v, cx| v.set_ui_font_scale(zoom, cx));
            window.render_frame(cx);
            let height = |id: &'static str| f32::from(window.find(id).bounds().size.height);
            for id in ["composer-dictate-btn", "composer-web-toggle"] {
                let (button, attach) = (height(id), height("composer-attach-btn"));
                assert!(
                    (button - attach).abs() < 1.0,
                    "{id} at {zoom}: {button} {attach}"
                );
            }
        }
    })
    .unwrap();
}
