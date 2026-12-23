//! Every interactive custom element must reach the native accessibility tree (#492).
//!
//! GPUI creates an accessibility node only for elements that have a role. A `div` with just an
//! `.aria_label(..)` or a focus handle gets none, and `test_support()` label queries still pass
//! for it, so these tests check the role itself and the tree that assistive technology receives.

use super::helpers::*;
use super::*;

use std::path::Path;

use gpui_kit::test::TestQueryExt as _;
use gpui_kit::{Role as AccessRole, VisualTestContext};
use shale_ui::{KnowledgeFolder, ModelPickerTarget};

/// Builder calls that make an element a control the user can operate.
const INTERACTIVE_CALLS: [&str; 2] = [".on_click(", ".tab_stop(true)"];

/// Finds custom elements in `source` that assistive technology cannot see or name.
///
/// Relies on rustfmt layout (which CI enforces): the calls of one builder chain start at the same
/// indentation, below the expression that creates the element.
fn unexposed_custom_elements(source: &str) -> Vec<String> {
    let lines: Vec<&str> = source.lines().collect();
    let indentation = |line: &str| line.len() - line.trim_start().len();
    let mut problems = Vec::new();

    for (event_ix, line) in lines.iter().enumerate() {
        let call = line.trim_start();
        let interactive = INTERACTIVE_CALLS.iter().any(|name| call.starts_with(name));
        if !interactive && !call.starts_with(".aria_label(") {
            continue;
        }
        let chain_indentation = indentation(line);
        let starts_chain = |candidate: &str| {
            let text = candidate.trim_start();
            !text.is_empty()
                && (indentation(candidate) < chain_indentation
                    || (indentation(candidate) == chain_indentation
                        && !text.starts_with(['.', ')', '}', ']', '/'])))
        };
        let head_ix = (0..event_ix)
            .rev()
            .find(|&ix| starts_chain(lines[ix]))
            .expect("a builder call follows the expression that creates the element");
        let head = lines[head_ix].trim();
        // `Button::new(..)` and the other gpui-kit widgets set their own role. An `if` head
        // chooses between two variants of such a widget.
        if head.contains("::new(") || head.starts_with("if ") {
            continue;
        }

        let calls: Vec<&str> = lines[head_ix + 1..]
            .iter()
            .take_while(|candidate| !starts_chain(candidate))
            .filter(|candidate| indentation(candidate) == chain_indentation)
            .map(|candidate| candidate.trim_start())
            .collect();
        let has = |name: &str| calls.iter().any(|call| call.starts_with(name));
        let mut missing = Vec::new();
        if !has(".role(") && !has(".a11y_") && !head.contains(".role(") {
            missing.push("role");
        }
        if interactive && !has(".aria_label(") && !has(".a11y_static_text(") {
            missing.push("name");
        }
        if !missing.is_empty() {
            problems.push(format!(
                "line {}: `{head}` with `{call}` has no {}",
                event_ix + 1,
                missing.join(" and no ")
            ));
        }
    }
    problems
}

#[test]
fn custom_interactive_elements_declare_a_role_and_a_name() {
    let mut problems = Vec::new();
    let mut scanned = 0usize;
    let mut directories = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).expect("read source directory") {
            let path = entry.expect("read source directory entry").path();
            if path.is_dir() {
                directories.push(path);
                continue;
            }
            if path.extension().is_none_or(|extension| extension != "rs") {
                continue;
            }
            scanned += 1;
            let source = std::fs::read_to_string(&path).expect("read source file");
            let file = path.file_name().unwrap_or_default().to_string_lossy();
            problems.extend(
                unexposed_custom_elements(&source)
                    .into_iter()
                    .map(|problem| format!("{file} {problem}")),
            );
        }
    }
    assert!(scanned > 10, "expected to scan every view, got {scanned}");
    assert!(
        problems.is_empty(),
        "give each element `.role(..)` (or an `AccessibleElementExt` helper) and `.aria_label(..)`:\n{}",
        problems.join("\n")
    );
}

#[test]
fn the_source_scan_reports_missing_roles_and_names() {
    let unnamed = "    div()\n        .id(\"x\")\n        .on_click(|_, _, _| {\n            run();\n        })\n        .child(icon)\n";
    assert_eq!(unexposed_custom_elements(unnamed).len(), 1);
    assert!(unexposed_custom_elements(unnamed)[0].ends_with("has no role and no name"));

    let label_only = "    h_flex()\n        .id(\"x\")\n        .aria_label(\"X\")\n";
    assert!(unexposed_custom_elements(label_only)[0].ends_with("has no role"));

    let exposed = "    div()\n        .id(\"x\")\n        .role(AccessRole::Button)\n        .aria_label(\"X\")\n        .tab_stop(true)\n";
    assert!(unexposed_custom_elements(exposed).is_empty());

    let kit_widget = "    Button::new(format!(\n        \"x\"\n    ))\n    .on_click(run)\n";
    assert!(unexposed_custom_elements(kit_widget).is_empty());
}

/// A node of the tree GPUI hands to the platform's assistive technology.
#[derive(Debug)]
struct NativeNode {
    element_id: String,
    role: String,
    /// The accessible name. Static text carries it in the value.
    name: String,
    clickable: bool,
}

fn native_nodes(window: &gpui_kit::Window) -> Vec<NativeNode> {
    let json = window
        .debug_a11y_tree_json()
        .expect("accessibility is active");
    let tree: serde_json::Value = serde_json::from_str(&json).expect("valid tree JSON");
    let text = |value: &serde_json::Value| value.as_str().unwrap_or_default().to_owned();
    tree["nodes"]
        .as_object()
        .expect("tree has nodes")
        .values()
        .map(|node| {
            let aria = &node["aria"];
            NativeNode {
                element_id: text(&node["element_id"]),
                role: text(&aria["role"]),
                name: match text(&aria["label"]) {
                    label if label.is_empty() => text(&aria["value"]),
                    label => label,
                },
                clickable: aria["on_action"]
                    .as_array()
                    .is_some_and(|actions| actions.iter().any(|action| action == "Click")),
            }
        })
        .collect()
}

/// Draws the current state and checks everything in it that a user can operate.
fn assert_frame_is_exposed(scene: &str, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    window.render_frame(cx);
    for element in window.elements() {
        // gpui-kit inputs register an outer frame; the editor inside it carries the role.
        let path = element.path();
        if path
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|parent| format!("{parent:?}").contains("gpui_component::"))
        {
            continue;
        }
        assert!(
            element.role().is_some() || (element.label().is_none() && element.focused().is_none()),
            "{scene}: {:?} is labeled or focusable but has no role",
            path
        );
    }
    let nodes = native_nodes(window);
    assert!(nodes.len() > 5, "{scene}: accessibility tree is empty");
    for node in nodes.iter().filter(|node| node.clickable) {
        assert!(
            !node.name.trim().is_empty(),
            "{scene}: control has no accessible name: {node:?}"
        );
    }
}

fn state_with_context_chips() -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = true;
    state.knowledge_folders = vec![KnowledgeFolder {
        id: "folder-notes".into(),
        name: "notes".into(),
        path: "notes".into(),
        indexed_files: 3,
        chunk_count: 9,
        enabled: true,
    }];
    let attachment = shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        name: "notes.txt".into(),
        mime_type: "text/plain".into(),
        kind: shale_core::AttachmentKind::TextSnippet,
        size_bytes: 5,
        path: None,
        data_base64: Some("aGVsbG8=".into()),
    };
    state.preview_attachment_id = Some(attachment.id);
    state.composer_attachments = vec![attachment];
    state
}

fn activate_accessibility(cx: &mut TestAppContext, handle: WindowHandle<Root>) {
    VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();
}

#[gpui_kit::test]
fn every_workspace_surface_exposes_its_controls(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, state_with_context_chips());
    activate_accessibility(cx, handle);

    cx.update_window(handle.into(), |_, window, cx| {
        assert_frame_is_exposed("chat", window, cx);

        view.update(cx, |v, _| {
            v.state.context_budget_popover_open = true;
            v.state.active_thread_menu_id =
                v.state.active_tree.as_ref().map(|t| t.conversation().id);
            let message_ids: Vec<_> = v
                .state
                .active_tree
                .iter()
                .flat_map(|tree| tree.all_messages())
                .map(|message| message.id)
                .collect();
            v.state.expanded_reasoning.extend(message_ids.iter());
            v.state.expanded_sources.extend(message_ids.iter());
            v.state
                .push_notification(NotificationLevel::Error, "Stream error", "HTTP 503");
        });
        assert_frame_is_exposed("chat with open disclosures", window, cx);

        view.update(cx, |v, _| v.state.slash_menu_open = true);
        assert_frame_is_exposed("slash menu", window, cx);
        view.update(cx, |v, cx| {
            v.state.slash_menu_open = false;
            let message_id = v
                .state
                .active_tree
                .as_ref()
                .and_then(|tree| tree.conversation().active_leaf)
                .expect("the demo conversation has messages");
            v.open_artifact_from_code_block(
                message_id,
                Some("rust:main.rs".into()),
                "fn main() {\n    run();\n}".into(),
                window,
                cx,
            );
            v.state.artifact_pane.dropdown_open = true;
        });
        assert_frame_is_exposed("artifact pane", window, cx);
        assert!(window.try_find("artifact-line-1").is_some());

        view.update(cx, |v, cx| v.open_command_palette(window, cx));
        assert_frame_is_exposed("command palette", window, cx);
        view.update(cx, |v, cx| {
            v.open_model_picker(ModelPickerTarget::ActiveChat, window, cx);
        });
        assert_frame_is_exposed("model picker", window, cx);
        view.update(cx, |v, cx| v.open_global_search(window, cx));
        assert_frame_is_exposed("global search", window, cx);
        view.update(cx, |v, _| {
            v.state.global_search_open = false;
            v.state.keyboard_cheatsheet_open = true;
        });
        assert_frame_is_exposed("cheat sheet", window, cx);
        view.update(cx, |v, cx| {
            v.open_quick_ask(window, cx);
            v.state.quick_ask.model_picker_open = true;
        });
        assert_frame_is_exposed("quick ask", window, cx);

        view.update(cx, |v, cx| {
            v.state.quick_ask_open = false;
            v.set_mode(AppMode::Arena, window, cx);
        });
        assert_frame_is_exposed("arena", window, cx);

        for &tab in SettingsTab::ALL {
            view.update(cx, |v, cx| {
                v.state.settings_tab = tab;
                v.set_mode(AppMode::Settings, window, cx);
            });
            assert_frame_is_exposed(tab.label(), window, cx);
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn tool_approval_cards_expose_their_controls(cx: &mut TestAppContext) {
    let (handle, _, _) = mount_window(cx, pending_approval_state(json!({ "command": "ls" })));
    activate_accessibility(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        assert_frame_is_exposed("tool approval", window, cx);
    })
    .unwrap();
}

#[gpui_kit::test]
fn send_and_stop_are_native_buttons(cx: &mut TestAppContext) {
    // The demo conversation is streaming, so it shows Stop. An empty state shows Send.
    for (state, id, name) in [
        (
            demo_showcase_state(),
            "composer-stop-btn",
            "Stop generation",
        ),
        (
            shale_ui::ShaleUiState::default(),
            "composer-send-btn",
            "Send message",
        ),
    ] {
        let (handle, _, _) = mount_window(cx, state);
        activate_accessibility(cx, handle);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let nodes = native_nodes(window);
            let button = nodes
                .iter()
                .find(|node| node.element_id.contains(id))
                .unwrap_or_else(|| panic!("{id} has no native node in {nodes:#?}"));
            assert_eq!(
                (button.name.as_str(), button.role.as_str(), button.clickable),
                (name, "Button", true)
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn controls_expose_specific_roles_and_states(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, state_with_context_chips());
    activate_accessibility(cx, handle);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        assert_eq!(
            window.find("mode-switcher").role(),
            Some(AccessRole::TabList)
        );
        let chat_tab = window.find("mode-chat");
        assert_eq!(chat_tab.role(), Some(AccessRole::Tab));
        assert_eq!(chat_tab.selected(), Some(true));
        assert_eq!(window.find("mode-arena").selected(), Some(false));

        let model_pill = window.find("composer-model-picker");
        assert_eq!(model_pill.role(), Some(AccessRole::Button));
        assert_eq!(model_pill.expanded(), Some(false));
        assert_eq!(window.find("sources-drawer-toggle").expanded(), Some(false));

        // The active conversation is the selected row, and its menu is named after it.
        let title = view.read(cx).state().active_conversation_title().to_owned();
        let row = window
            .find_all_by_role(AccessRole::ListItem)
            .into_iter()
            .find(|row| row.selected() == Some(true))
            .expect("one sidebar row is selected");
        assert_eq!(row.label(), Some(title.as_str()));
        let menu = window.find_by_label(&format!("Actions for {title}"));
        assert_eq!(menu.role(), Some(AccessRole::Button));
        assert_eq!(menu.expanded(), Some(false));

        view.update(cx, |v, cx| v.open_command_palette(window, cx));
        window.render_frame(cx);
        assert_eq!(window.find("composer-model-picker").expanded(), Some(false));
        let first = window.find("palette-row-0");
        assert_eq!(first.role(), Some(AccessRole::ListBoxOption));
        assert_eq!(first.selected(), Some(true));
        assert!(
            native_nodes(window)
                .iter()
                .any(|node| node.role == "Dialog" && node.name == "Command palette")
        );
        view.update(cx, |v, cx| {
            v.open_model_picker(ModelPickerTarget::ActiveChat, window, cx);
        });
        window.render_frame(cx);
        assert_eq!(window.find("composer-model-picker").expanded(), Some(true));

        view.update(cx, |v, cx| {
            v.state.model_picker_target = None;
            v.state.settings_tab = SettingsTab::General;
            v.set_mode(AppMode::Settings, window, cx);
        });
        window.render_frame(cx);
        let nav = window.find(format!("settings-nav-{}", SettingsTab::General.label()));
        assert_eq!(nav.role(), Some(AccessRole::Tab));
        assert_eq!(nav.selected(), Some(true));
        let send_mode = window.find("send-mode-enter");
        assert_eq!(send_mode.role(), Some(AccessRole::RadioButton));
        assert_eq!(send_mode.checked(), Some(true));
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_highlighted_sidebar_row_is_reported_while_the_list_has_focus(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());
    activate_accessibility(cx, handle);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Clicking a row moves focus to the list and highlights that row.
        window.click("sidebar-thread-0", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().sidebar_focused_index, Some(0));
        let json = window.debug_a11y_tree_json().expect("accessibility tree");
        let tree: serde_json::Value = serde_json::from_str(&json).expect("valid tree JSON");
        let reported = tree["active_descendant_focus"]
            .as_str()
            .expect("the highlighted row is the active descendant");
        assert!(
            tree["nodes"][reported]["element_id"]
                .as_str()
                .is_some_and(|id| id.contains("sidebar-thread-0"))
        );

        // A row that holds focus itself must not also claim to be the active descendant: GPUI
        // rejects that with a panic in debug builds.
        window.press("tab", cx);
        window.render_frame(cx);
    })
    .unwrap();
}

#[gpui_kit::test]
fn folder_and_toast_controls_are_named_after_their_item(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, state_with_context_chips());
    activate_accessibility(cx, handle);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, _| {
            v.state
                .push_notification(NotificationLevel::Error, "Stream error", "HTTP 503");
            v.state
                .push_notification(NotificationLevel::Info, "Sync", "Indexed 12 threads");
        });
        window.render_frame(cx);
        let folder = view.read(cx).state().folders[0].name.clone();
        let nodes = native_nodes(window);
        for name in [
            "Dismiss: Stream error".to_owned(),
            "Dismiss: Sync".to_owned(),
            "Reindex folder notes".to_owned(),
            "Remove folder notes".to_owned(),
            "Use folder notes".to_owned(),
            format!("Rename folder {folder}"),
            format!("Delete folder {folder}"),
        ] {
            assert_eq!(
                nodes
                    .iter()
                    .filter(|node| node.clickable && node.name == name)
                    .count(),
                1,
                "expected exactly one control named {name:?} in {nodes:#?}"
            );
        }
        assert!(
            nodes
                .iter()
                .any(|node| node.name == "Stream error: HTTP 503"),
            "the toast text itself is exposed"
        );
    })
    .unwrap();
}
