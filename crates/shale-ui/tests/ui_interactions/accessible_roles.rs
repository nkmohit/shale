//! Every interactive custom element must reach the native accessibility tree (#492).
//!
//! GPUI creates an accessibility node only for elements that have a role. A `div` with just an
//! `.aria_label(..)` or a focus handle gets none, and `test_support()` label queries still pass
//! for it, so these tests check the role itself and the tree that assistive technology receives.

use super::helpers::*;
use super::*;

use std::path::Path;

use gpui_kit::base::test_support;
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
        // chooses between two variants of such a widget. A focus handle is not an element.
        if head.contains("::new(")
            || head.starts_with("if ")
            || head.contains("keyed_focus_handle(")
        {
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
        // `.a11y_disabled(..)` only marks a state, unlike the helpers that set a role.
        let has_role_helper = calls
            .iter()
            .any(|call| call.starts_with(".a11y_") && !call.starts_with(".a11y_disabled("));
        if !has(".role(") && !has_role_helper && !head.contains(".role(") {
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
#[expect(clippy::disallowed_methods, reason = "a test may read the sources")]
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

/// Longest name a control or a group may have. Names are read in full each time the element or
/// something inside it gets focus, so text of any length belongs in a static text node.
const MAX_NAME_CHARS: usize = 120;

/// Checks that only static text nodes hold text that can be of any length.
fn assert_names_are_short(scene: &str, nodes: &[NativeNode]) {
    for node in nodes
        .iter()
        .filter(|node| !matches!(node.role.as_str(), "Label" | "Status"))
    {
        assert!(
            node.label.chars().count() <= MAX_NAME_CHARS,
            "{scene}: a {} is named after a long text: {node:?}",
            node.role
        );
    }
}

/// A node of the tree GPUI hands to the platform's assistive technology.
#[derive(Debug)]
struct NativeNode {
    element_id: String,
    role: String,
    /// The accessible name. Static text carries it in the value.
    name: String,
    /// The label alone, which is the name of every node that is not static text.
    label: String,
    /// The accessible description (for `Button`, populated from `.tooltip(...)`).
    description: String,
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
                label: text(&aria["label"]),
                description: text(&aria["description"]),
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
    assert_names_are_short(scene, &nodes);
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
        semantic_chunk_count: None,
        last_indexed_at: None,
        index_report: None,
        index_state: shale_core::KnowledgeIndexState::Ready,
        storage_bytes: None,
    }];
    let attachment = shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        name: "notes.txt".into(),
        mime_type: "text/plain".into(),
        kind: shale_core::AttachmentKind::TextSnippet,
        size_bytes: 5,
        path: None,
        data_base64: Some("aGVsbG8=".into()),
        blob_sha256: None,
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

/// Names of the static text nodes whose element id contains `id`.
fn static_text(nodes: &[NativeNode], id: &str) -> Vec<String> {
    nodes
        .iter()
        .filter(|node| node.role == "Label" && node.element_id.contains(id))
        .map(|node| node.name.clone())
        .collect()
}

#[gpui_kit::test]
fn messages_expose_their_author_and_a_failed_reply_its_error(cx: &mut TestAppContext) {
    let conversation = Conversation::new("Failed reply");
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let question = Message::user(conversation_id, None, "Hello?");
    let question_id = question.id;
    tree.insert_message(question).expect("insert question");
    tree.insert_message(Message::assistant(
        conversation_id,
        Some(question_id),
        ProviderKind::Anthropic,
        "local-test-model",
        "",
        MessageStatus::Error("HTTP 503: overloaded".into()),
    ))
    .expect("insert failed reply");
    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);

    let (handle, _, _) = mount_window(cx, state);
    activate_accessibility(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        assert_frame_is_exposed("failed reply", window, cx);
        let nodes = native_nodes(window);
        let mut authors = static_text(&nodes, "msg-author");
        authors.sort_unstable();
        assert_eq!(authors.len(), 2, "{nodes:#?}");
        assert!(authors.contains(&"You".to_owned()), "{authors:?}");
        assert!(
            authors
                .iter()
                .any(|author| author.to_lowercase().contains("local")),
            "the reply is attributed to its model: {authors:?}"
        );
        assert_eq!(
            static_text(&nodes, "message-error-text"),
            ["HTTP 503: overloaded"]
        );
    })
    .unwrap();
}

/// Text from a model, a provider, a tool or a file can be of any length. It must be readable as
/// static text, and must never become the name of the group or control around it.
#[gpui_kit::test]
fn long_text_never_becomes_the_name_of_a_control_or_group(cx: &mut TestAppContext) {
    let long_text = "unbounded text ".repeat(20).trim().to_owned();
    let long_formula = vec!["x"; 200].join(" + ");
    let address_token = "token-that-is-not-on-screen";

    let conversation = Conversation::new("Long texts");
    let conversation_id = conversation.id;
    let question = Message::user(conversation_id, None, "Hello?");
    let assistant = |parent, content: &str, status| {
        Message::assistant(
            conversation_id,
            Some(parent),
            ProviderKind::Anthropic,
            "local-test-model",
            content,
            status,
        )
    };
    let formula_reply = assistant(
        question.id,
        &format!("$$\n{long_formula}\n$$"),
        MessageStatus::Complete,
    );
    let mut tool_reply = assistant(question.id, "Done.", MessageStatus::Complete);
    let mut call = ToolCallRecord::pending("files-server", "read_file", json!({}));
    call.approval = ToolApprovalState::Approved;
    call.output = Some(shale_core::ToolCallOutput {
        content: long_text.clone(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    let call_id = call.id;
    tool_reply.tool_calls.push(call);
    let failed_reply = assistant(
        question.id,
        &long_text,
        MessageStatus::Error(long_text.clone()),
    );

    // Each reply is shown alone, so that the virtualized timeline renders it in full.
    for (scene, reply, text_id) in [
        ("formula", formula_reply, "math-scroll"),
        ("tool output", tool_reply, "mcp-out-scroll"),
        ("failed reply", failed_reply, "message-error-text"),
    ] {
        let mut state = shale_ui::ShaleUiState::default();
        let tree =
            ConversationTree::from_messages(conversation.clone(), vec![question.clone(), reply])
                .expect("conversation tree");
        state.active_tree = Some(tree);
        state.expanded_tool_outputs.insert(call_id);
        let (handle, _, _) = mount_window(cx, state);
        activate_accessibility(cx, handle);
        cx.update_window(handle.into(), |_, window, cx| {
            assert_frame_is_exposed(scene, window, cx);
            let texts = static_text(&native_nodes(window), text_id);
            assert!(
                texts
                    .iter()
                    .any(|text| text.chars().count() > MAX_NAME_CHARS),
                "{scene}: the text itself is exposed: {texts:?}"
            );
        })
        .unwrap();
    }

    let mut state = demo_showcase_state();
    let session = state.arena_session.as_mut().expect("arena session");
    session.columns[0].content = long_text.clone();
    session.columns[0].status = MessageStatus::Error(long_text.clone());
    state.pending_url_fetches = vec![format!(
        "https://example.test/a/long/path/to/a/page?key={address_token}"
    )];
    let (handle, view, _) = mount_window(cx, state);
    activate_accessibility(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.state
                .push_notification(NotificationLevel::Error, "Stream error", long_text.clone());
            let message_id = v
                .state
                .active_tree
                .as_ref()
                .and_then(|tree| tree.conversation().active_leaf)
                .expect("the demo conversation has messages");
            v.open_artifact_from_code_block(
                message_id,
                Some("rust:main.rs".into()),
                long_text.clone(),
                window,
                cx,
            );
        });
        assert_frame_is_exposed("toast, artifact and address", window, cx);
        let nodes = native_nodes(window);
        assert!(static_text(&nodes, "shale-toast-message").contains(&long_text));
        assert_eq!(
            static_text(&nodes, "artifact-line-code-1"),
            [long_text.as_str()]
        );
        assert_eq!(static_text(&nodes, "composer-pending-url").len(), 1);
        assert!(
            !nodes.iter().any(|node| node.name.contains(address_token)),
            "an address is exposed only as far as it is shown"
        );

        view.update(cx, |v, cx| v.set_mode(AppMode::Arena, window, cx));
        assert_frame_is_exposed("failed arena column", window, cx);
        assert_eq!(
            window.find("arena-col-partial-0").label(),
            Some("Column 1 partial reply")
        );
        assert_eq!(
            static_text(&native_nodes(window), "arena-col-error-msg-0"),
            [long_text.as_str()]
        );
    })
    .unwrap();
}

/// The questions and notices around the composer hold long texts. A screen reader reads the
/// name of a group again whenever the focus enters it, so the text is an element of its own.
#[gpui_kit::test]
fn notices_have_a_short_name_and_expose_their_text(cx: &mut TestAppContext) {
    let long_text = "unbounded text ".repeat(20).trim().to_owned();
    let mut state = shale_ui::ShaleUiState::default();
    state.knowledge_embeddings.enabled = true;
    state.knowledge_embeddings.endpoint_url = "https://embed.example.com/v1".into();
    state.knowledge_embeddings.model = "nomic-embed-text".into();
    state.pending_folder_proposals = vec![shale_core::KnowledgeFolderProposal {
        path: "projects/handbook".into(),
        name: "engineering-handbook-and-decisions".into(),
        file_count: 1_240,
        file_limit_reached: true,
    }];
    state.failed_sends = vec![shale_ui::PendingSend {
        request_id: 1,
        content: long_text,
        attachments: Vec::new(),
        provider_id: None,
        provider: ProviderKind::OpenAi,
        model_id: "gpt-3.5-turbo".into(),
        params: shale_core::ModelParams::default(),
        use_knowledge: false,
        knowledge_overrides: Default::default(),
    }];
    state.composer_attachments = vec![shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        name: "screenshot.png".into(),
        mime_type: "image/png".into(),
        kind: shale_core::AttachmentKind::Image,
        size_bytes: 8,
        path: None,
        data_base64: Some("iVBORw0KGgo=".into()),
        blob_sha256: None,
    }];
    let (handle, view, _) = mount_window(cx, state);
    activate_accessibility(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, _| {
            let state = v.state_mut();
            state.select_model(ProviderKind::OpenAi, "gpt-3.5-turbo");
            state.pending_text_only_images_confirm = true;
        });
        assert_frame_is_exposed("notices", window, cx);
        let nodes = native_nodes(window);
        for (group, name, text_id, part) in [
            (
                "composer-folder-proposal",
                "Add knowledge folder",
                "composer-folder-proposal-question",
                "Only the first 1,240 files",
            ),
            (
                "failed-send-0",
                "Message not sent",
                "failed-send-text-0",
                "unbounded text",
            ),
            (
                "composer-provider-setup",
                "Provider setup",
                "composer-provider-setup-text",
                "API key",
            ),
            (
                "composer-text-only-images-banner",
                "Images not supported",
                "composer-text-only-images-question",
                "does not accept images",
            ),
        ] {
            assert_eq!(window.find(group).label(), Some(name));
            let texts = static_text(&nodes, text_id);
            assert!(
                texts.len() == 1 && texts[0].contains(part),
                "{text_id}: {texts:?}"
            );
        }
    })
    .unwrap();
}

/// `selected` of a kit button only changes its colors.
#[gpui_kit::test]
fn choices_made_of_kit_buttons_tell_which_one_is_chosen(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    state.web_search.backend = shale_core::WebSearchBackend::Tavily;
    let (handle, view, _) = mount_window(cx, state);
    activate_accessibility(cx, handle);
    let chosen = |window: &gpui_kit::Window, part: &str| -> Vec<String> {
        let json = window
            .debug_a11y_tree_json()
            .expect("accessibility is active");
        let tree: serde_json::Value = serde_json::from_str(&json).expect("valid tree JSON");
        let nodes = tree["nodes"].as_object().expect("tree has nodes");
        let radios: Vec<_> = nodes
            .values()
            .filter(|node| {
                node["aria"]["role"] == "RadioButton"
                    && node["element_id"]
                        .as_str()
                        .is_some_and(|id| id.contains(part))
            })
            .collect();
        assert!(radios.len() > 1, "{part}: {radios:?}");
        radios
            .iter()
            .filter(|node| node["aria"]["toggled"] == "True")
            .filter_map(|node| Some(node["aria"]["label"].as_str()?.to_owned()))
            .collect()
    };
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(chosen(window, "settings-web-search-backend"), ["Tavily"]);
        view.update(cx, |v, _| v.state_mut().settings_tab = SettingsTab::General);
        window.render_frame(cx);
        assert_eq!(chosen(window, "language-"), ["English"]);

        view.update(cx, |v, cx| v.set_mode(AppMode::Chat, window, cx));
        window.render_frame(cx);
        window.hover("sidebar-folder-0", cx);
        window.click("sidebar-folder-settings-0", cx);
        assert_frame_is_exposed("folder dialog", window, cx);
        assert_eq!(chosen(window, "folder-editor-preset"), ["None"]);
        window.click("folder-editor-preset-1", cx);
        window.render_frame(cx);
        let picked = chosen(window, "folder-editor-preset");
        assert!(picked.len() == 1 && picked[0] != "None", "{picked:?}");
    })
    .unwrap();
}

#[gpui_kit::test]
fn tool_calls_expose_their_server_and_approval_state(cx: &mut TestAppContext) {
    for (approval, expected) in [
        (ToolApprovalState::Pending, "Pending approval"),
        (ToolApprovalState::Approved, "Approved"),
        (
            ToolApprovalState::Denied {
                reason: "no".into(),
            },
            "Denied",
        ),
        (
            ToolApprovalState::Cancelled {
                reason: "stopped".into(),
            },
            "Cancelled",
        ),
    ] {
        let mut state = pending_approval_named("files-server", "read_file", json!({}));
        let tree = state.active_tree.as_mut().expect("conversation");
        let message_id = tree
            .all_messages()
            .next()
            .expect("message with a tool call")
            .id;
        tree.get_mut(message_id).expect("message").tool_calls[0].approval = approval;

        let (handle, _, _) = mount_window(cx, state);
        activate_accessibility(cx, handle);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let nodes = native_nodes(window);
            assert_eq!(static_text(&nodes, "mcp-server-name"), ["files-server"]);
            assert_eq!(static_text(&nodes, "mcp-approval-state"), [expected]);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn arena_result_columns_are_named_after_their_model(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());
    activate_accessibility(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.set_mode(AppMode::Arena, window, cx));
        window.render_frame(cx);
        let models: Vec<String> = view
            .read(cx)
            .state()
            .arena_session
            .as_ref()
            .expect("the demo has arena results")
            .columns
            .iter()
            .map(|column| column.model_id.to_string())
            .collect();
        assert!(!models.is_empty());
        for (ix, model) in models.iter().enumerate() {
            let button = window.find(format!("arena-col-model-{ix}"));
            assert_eq!(button.role(), Some(AccessRole::Button));
            assert_eq!(
                button.label(),
                Some(format!("Choose model for column {}: {model}", ix + 1).as_str())
            );
        }

        // No column's model can be changed while any reply is streaming.
        for (status, disabled) in [
            (MessageStatus::Complete, false),
            (MessageStatus::Streaming, true),
        ] {
            view.update(cx, |v, _| {
                let session = v.state.arena_session.as_mut().expect("arena session");
                for column in &mut session.columns {
                    column.status = MessageStatus::Complete;
                }
                session.columns[0].status = status;
            });
            window.render_frame(cx);
            for ix in 0..models.len() {
                let button = window.find(format!("arena-col-model-{ix}"));
                assert_eq!(button.disabled() == Some(true), disabled, "column {ix}");
            }
        }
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
        // A mark for a running reply can follow the title.
        assert!(
            row.label()
                .is_some_and(|label| label.starts_with(title.as_str()))
        );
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
        let response_wait = window.find("general-response-wait-5");
        assert_eq!(response_wait.role(), Some(AccessRole::RadioButton));
        let is_current = view.read(cx).state().response_header_timeout_secs == 5 * 60;
        assert_eq!(response_wait.checked(), Some(is_current));
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_highlighted_sidebar_row_is_reported_while_the_list_has_focus(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());
    activate_accessibility(cx, handle);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Clicking a row highlights it and moves focus to the composer. F6 brings it to the list.
        window.click("sidebar-thread-0", cx);
        for _ in 0..4 {
            window.press("f6", cx);
            window.render_frame(cx);
            let json = window.debug_a11y_tree_json().expect("accessibility tree");
            let tree: serde_json::Value = serde_json::from_str(&json).expect("valid tree JSON");
            if tree["active_descendant_focus"].is_string() {
                break;
            }
        }
        window.render_frame(cx);
        assert!(matches!(
            view.read(cx).state().sidebar_focus,
            Some(shale_ui::SidebarFocusTarget::Conversation(_))
        ));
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
            "Reindex notes".to_owned(),
            "Stop indexing notes".to_owned(),
            "Enable knowledge folder notes".to_owned(),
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
                .any(|node| node.role == "Group" && node.name == "Stream error"),
            "the toast is named after its title"
        );
        assert!(
            static_text(&nodes, "shale-toast-message").contains(&"HTTP 503".to_owned()),
            "the toast text itself is exposed"
        );
    })
    .unwrap();
}

/// Finds `.danger()` buttons and `.icon(IconName::Delete)` buttons in `source` that lack a
/// non-empty visible label or tooltip (or, for trash-icon buttons, lack a tooltip or accessible
/// name).
///
/// Relies on rustfmt layout (which CI enforces): calls of one builder chain share indentation.
fn unlabelled_danger_or_delete_controls(source: &str) -> Vec<String> {
    let lines: Vec<&str> = source.lines().collect();
    let indentation = |line: &str| line.len() - line.trim_start().len();
    let mut problems = Vec::new();
    let mut checked_heads = std::collections::HashSet::new();

    for (ix, line) in lines.iter().enumerate() {
        let call = line.trim_start();
        if call.starts_with("//") {
            continue;
        }
        let is_danger = call.contains(".danger()");
        let is_delete_icon = call.contains(".icon(IconName::Delete)");
        if !is_danger && !is_delete_icon {
            continue;
        }
        let is_continuation = call.starts_with(['.', ')', '}', ']', '#']);
        let chain_indentation = indentation(line);
        let starts_chain = |candidate: &str| {
            let text = candidate.trim_start();
            !text.is_empty()
                && (indentation(candidate) < chain_indentation
                    || (indentation(candidate) == chain_indentation
                        && !text.starts_with(['.', ')', '}', ']', '/', '#'])))
        };
        let head_ix = if is_continuation {
            let Some(found) = (0..ix).rev().find(|&cand| starts_chain(lines[cand])) else {
                continue;
            };
            found
        } else {
            ix
        };
        if !checked_heads.insert((head_ix, is_danger, is_delete_icon)) {
            continue;
        }
        let head = lines[head_ix].trim();
        // `PopupMenuItem::new(..)` always carries its visible label as its constructor argument.
        if head.starts_with("PopupMenuItem::new(") {
            continue;
        }

        let head_indent = indentation(lines[head_ix]);
        let starts_sibling = |candidate: &str| {
            let text = candidate.trim_start();
            !text.is_empty()
                && (indentation(candidate) < head_indent
                    || (indentation(candidate) == head_indent
                        && !text.starts_with(['.', ')', '}', ']', '/', '#'])))
        };
        let mut chain_text: Vec<&str> = vec![head];
        let tail_start = head_ix + 1;
        if tail_start < lines.len() {
            chain_text.extend(
                lines[tail_start..]
                    .iter()
                    .take_while(|candidate| !starts_sibling(candidate))
                    .filter(|candidate| {
                        let indent = indentation(candidate);
                        indent == chain_indentation || indent == head_indent + 4
                    })
                    .map(|candidate| candidate.trim_start())
                    .filter(|text| !text.starts_with("//")),
            );
        }
        let has_non_empty = |name: &str| {
            let empty = format!("{name}\"\")");
            chain_text.iter().any(|c| {
                c.match_indices(name)
                    .any(|(pos, _)| !c[pos..].starts_with(&empty))
            })
        };
        let has_label = has_non_empty(".label(");
        let has_tooltip = has_non_empty(".tooltip(");
        let has_a11y_label =
            has_non_empty(".accessibility_label(") || has_non_empty(".aria_label(");

        if is_danger && !has_label && !has_tooltip {
            problems.push(format!(
                "line {}: `{head}` has `.danger()` with no `.label(..)` or `.tooltip(..)`",
                head_ix + 1
            ));
        }
        if is_delete_icon && !has_tooltip {
            problems.push(format!(
                "line {}: `{head}` has `.icon(IconName::Delete)` with no `.tooltip(..)`",
                head_ix + 1
            ));
        }
        if is_delete_icon && !has_label && !has_a11y_label {
            problems.push(format!(
                "line {}: `{head}` has `.icon(IconName::Delete)` with no accessible name",
                head_ix + 1
            ));
        }
    }
    problems
}

#[test]
#[expect(clippy::disallowed_methods, reason = "a test may read the sources")]
fn danger_and_delete_buttons_have_labels_and_tooltips() {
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
                unlabelled_danger_or_delete_controls(&source)
                    .into_iter()
                    .map(|problem| format!("{file} {problem}")),
            );
        }
    }
    assert!(scanned > 10, "expected to scan every view, got {scanned}");
    assert!(
        problems.is_empty(),
        "every `.danger()` or trash-icon button must have a label/tooltip and accessible name:\n{}",
        problems.join("\n")
    );
}

#[test]
fn the_danger_scan_reports_missing_labels_and_tooltips() {
    let sample = r#"
        Button::new("bare-danger")
            .danger()
            .icon(IconName::Delete)
            .on_click(|_, _, _| {});
        Button::new("no-tooltip")
            .danger()
            .icon(IconName::Delete)
            .accessibility_label("Delete thing")
            .on_click(|_, _, _| {});
        Button::new("good")
            .danger()
            .icon(IconName::Delete)
            .accessibility_label("Delete thing")
            .tooltip("Delete thing")
            .on_click(|_, _, _| {});
        Button::new("inline-bare").danger().icon(IconName::Delete);
        Button::new("inline-good").danger().label("Delete");
        Button::new("cond-bare")
            .when(true, |b| b.danger())
            .on_click(|_, _, _| {});
        Button::new("cfg-good")
            .label("Delete")
            #[cfg(test)]
            .danger();
        Button::new("empty-label")
            .danger()
            .label("")
            .tooltip("");
        PopupMenuItem::new("Delete message…")
            .icon(IconName::Delete)
            .danger();
    "#;
    let problems = unlabelled_danger_or_delete_controls(sample);
    assert_eq!(problems.len(), 10, "{problems:#?}");
    assert!(problems[0].contains("bare-danger") && problems[0].contains(".danger()"));
    assert!(problems[1].contains("bare-danger") && problems[1].contains(".tooltip("));
    assert!(problems[2].contains("bare-danger") && problems[2].contains("accessible name"));
    assert!(problems[3].contains("no-tooltip") && problems[3].contains(".danger()"));
    assert!(problems[4].contains("no-tooltip") && problems[4].contains(".tooltip("));
    assert!(problems[5].contains("inline-bare") && problems[5].contains(".danger()"));
    assert!(problems[6].contains("inline-bare") && problems[6].contains(".tooltip("));
    assert!(problems[7].contains("inline-bare") && problems[7].contains("accessible name"));
    assert!(problems[8].contains("cond-bare") && problems[8].contains(".danger()"));
    assert!(problems[9].contains("empty-label") && problems[9].contains(".danger()"));
}

#[gpui_kit::test]
fn delete_buttons_name_their_object_in_labels_and_tooltips(cx: &mut TestAppContext) {
    let assert_node = |window: &gpui_kit::Window, id: &str, label: &str, desc: &str| {
        let nodes = native_nodes(window);
        let expected_id = format!("Name({id:?})");
        let node = nodes
            .iter()
            .find(|n| n.element_id == expected_id)
            .unwrap_or_else(|| panic!("expected node {expected_id:?} in {nodes:#?}"));
        assert_eq!(node.label, label, "unexpected label for {id}");
        assert_eq!(node.description, desc, "unexpected description for {id}");
    };
    let assert_tooltip_text = |window: &gpui_kit::Window, expected: &str| {
        assert!(
            window.try_find("text-tooltip").is_some(),
            "expected tooltip {expected:?} to be rendered"
        );
        let scope = gpui_kit::ElementId::from("text-tooltip");
        let rendered: String = test_support::texts(window)
            .into_iter()
            .filter(|t| t.visible() && t.path().contains(&scope))
            .map(|t| t.text().to_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            rendered.trim(),
            expected,
            "unexpected rendered tooltip text"
        );
    };

    // 1. Sidebar, composer attachment, and inspector (idle + active indexing).
    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = true;
    let folder_id = state.folders[0].id;
    let folder_name = state.folders[0].name.clone();
    let knowledge_id = state.knowledge_folders[0].id.clone();
    let knowledge_name = state.knowledge_folders[0].name.clone();
    let att_name = state.composer_attachments[0].name.clone();
    let open_id = state.active_conversation_id().expect("open chat");
    let open_title = state
        .active_tree
        .as_ref()
        .expect("open tree")
        .conversation()
        .title
        .clone();
    if let Some(conv) = state.conversations.iter_mut().find(|c| c.id == open_id) {
        conv.folder_id = Some(folder_id);
    }
    state.bump_sidebar_generation();

    let (handle, view, _) = mount_window_with_size(cx, state, size(px(1440.), px(1200.)));
    activate_accessibility(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_node(
            window,
            "inspector-knowledge-reindex-0",
            &format!("Reindex {knowledge_name}"),
            &format!("Reindex {knowledge_name}"),
        );
        assert_node(
            window,
            "inspector-knowledge-remove-0",
            &format!("Stop indexing {knowledge_name}"),
            &format!("Stop indexing {knowledge_name} (files on disk are kept)"),
        );
        assert_node(
            window,
            "sidebar-folder-delete-0",
            &format!("Delete folder {folder_name}"),
            "",
        );
        assert_node(window, "remove-att-0", &format!("Remove {att_name}"), "");

        // Hovering custom icon buttons shows their tooltip element.
        window.hover("remove-att-0", cx);
    })
    .unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_tooltip_text(window, &format!("Remove {att_name}"));

        window.hover("sidebar-folder-0", cx);
        window.render_frame(cx);
        window.hover("sidebar-folder-delete-0", cx);
    })
    .unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_tooltip_text(window, &format!("Delete folder {folder_name}"));

        // Open thread action tray in sidebar.
        let row = view
            .read(cx)
            .state()
            .visible_sidebar_conversation_ids()
            .iter()
            .position(|id| *id == open_id)
            .expect("open thread row");
        window.hover(
            gpui_kit::SharedString::from(format!("sidebar-thread-{row}")),
            cx,
        );
        window.click(
            gpui_kit::SharedString::from(format!("sidebar-thread-menu-{row}")),
            cx,
        );
        window.render_frame(cx);
        assert_node(
            window,
            "thread-action-delete",
            &format!("Delete chat {open_title}"),
            &format!("Delete chat {open_title} and its branches"),
        );
        assert_node(
            window,
            "thread-action-unfile",
            &format!("Remove from folder {folder_name}"),
            &format!("Remove from folder {folder_name}"),
        );

        // Active indexing shows cancel button named after the folder.
        view.update(cx, |v, _| {
            v.state.knowledge_index_progress.insert(
                knowledge_id.clone(),
                shale_ui::KnowledgeIndexProgress { done: 1, total: 3 },
            );
        });
        window.render_frame(cx);
        assert_node(
            window,
            "inspector-knowledge-cancel-0",
            &format!("Cancel indexing {knowledge_name}"),
            &format!("Cancel indexing {knowledge_name}"),
        );
    })
    .unwrap();

    // 2. Settings tabs (MCP, Presets, Prompts, Data, Providers, Web Search) and Local Models.
    let mut settings_state = demo_showcase_state();
    let mut groq = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    groq.display_name = "Groq".into();
    groq.base_url = "https://api.groq.com/openai/v1".into();
    settings_state.configured_provider_ids.push(groq.id);
    settings_state.providers.insert(0, groq);
    let ollama = shale_core::ProviderConfig::for_kind(ProviderKind::Ollama);
    let ollama_id = ollama.id;
    settings_state.providers.insert(1, ollama);
    settings_state.web_search.backend = shale_core::WebSearchBackend::Brave;
    settings_state
        .web_search_keys
        .push(shale_core::WebSearchBackend::Brave);
    let mcp_name = settings_state.mcp_servers[0].0.name.clone();
    let mcp_id = settings_state.mcp_servers[0].0.id.clone();
    settings_state.expanded_mcp_permissions.insert(mcp_id);
    let preset_name = settings_state.presets[0].name.clone();
    let prompt_cmd = settings_state.prompt_library.all()[0].command.clone();
    let data_folder = settings_state.knowledge_folders[0].name.clone();
    settings_state.mode = AppMode::Settings;
    settings_state.settings_tab = SettingsTab::Mcp;

    let (settings_handle, settings_view, _) =
        mount_window_with_size(cx, settings_state, size(px(1440.), px(1400.)));
    activate_accessibility(cx, settings_handle);
    cx.update_window(settings_handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_node(
            window,
            "settings-mcp-delete-0",
            &format!("Delete MCP server {mcp_name}"),
            &format!("Delete MCP server {mcp_name}"),
        );
        assert_node(
            window,
            "settings-mcp-revoke-all-0",
            &format!("Revoke all grants of {mcp_name}"),
            &format!("Revoke all grants of {mcp_name}"),
        );
        assert_node(
            window,
            "settings-web-search-clear-key-btn",
            "Remove API key for Brave",
            "Remove API key for Brave",
        );
        window.click("settings-mcp-secret-add-btn", cx);
        window.render_frame(cx);
        assert_node(
            window,
            "settings-mcp-secret-remove-0",
            "Remove secret",
            "Remove secret",
        );
        let secret_key_input = settings_view
            .read(cx)
            .mcp_secret_key_input(0)
            .expect("secret key input")
            .clone();
        secret_key_input.update(cx, |input, cx| input.set_value("API_TOKEN", window, cx));
        window.render_frame(cx);
        assert_node(
            window,
            "settings-mcp-secret-remove-0",
            "Remove secret API_TOKEN",
            "Remove secret API_TOKEN",
        );

        window.click("settings-nav-Presets", cx);
        window.render_frame(cx);
        assert_node(
            window,
            "settings-delete-preset-0",
            &format!("Delete preset {preset_name}"),
            &format!("Delete preset {preset_name}"),
        );

        window.click("settings-nav-Prompts", cx);
        window.render_frame(cx);
        assert_node(
            window,
            "settings-delete-prompt-0",
            &format!("Delete prompt {prompt_cmd}"),
            &format!("Delete prompt {prompt_cmd}"),
        );

        window.click("settings-nav-Data", cx);
        window.render_frame(cx);
        assert_node(
            window,
            "settings-knowledge-remove-0",
            &format!("Stop indexing {data_folder}"),
            &format!("Stop indexing {data_folder} (files on disk are kept)"),
        );

        window.click("settings-nav-Providers", cx);
        window.render_frame(cx);
        assert_node(
            window,
            "provider-delete-key-Groq-0",
            "Remove API key for Groq",
            "Remove API key for Groq",
        );
        assert_node(
            window,
            "provider-delete-config-Groq-0",
            "Delete provider Groq",
            "Delete provider Groq",
        );

        window.click("local-models-toggle-Ollama", cx);
        settings_view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalModelsListed {
                    provider_id: ollama_id,
                    models: vec![shale_core::InstalledLocalModel {
                        name: "qwen3:8b".into(),
                        size_bytes: Some(5_200_000_000),
                        in_use: Some(false),
                        hosted: false,
                    }],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_node(
            window,
            "local-models-delete-Ollama-0",
            "Delete model qwen3:8b",
            "Delete model qwen3:8b",
        );
    })
    .unwrap();

    // 3. Arena history delete and confirm buttons.
    let mut arena_state = demo_showcase_state();
    arena_state.mode = AppMode::Arena;
    let mut session = shale_core::ArenaSession::new(
        "Compare async runtimes",
        vec![
            shale_core::ArenaColumn::new(
                ProviderKind::OpenAi,
                "gpt-4.1",
                shale_core::ModelParams::default(),
            ),
            shale_core::ArenaColumn::new(
                ProviderKind::Google,
                "gemini-2.5-pro",
                shale_core::ModelParams::default(),
            ),
        ],
    )
    .expect("valid arena session");
    session.winner = Some(0);
    let arena_window_id = arena_state.window_id;
    let (arena_handle, arena_view, _) = mount_window(cx, arena_state);
    activate_accessibility(cx, arena_handle);
    cx.update_window(arena_handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("arena-history-toggle", cx);
        arena_view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaSessionsListed {
                    window_id: arena_window_id,
                    sessions: vec![shale_core::ArenaSessionSummary::new(&session, false)],
                    has_more: false,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_node(
            window,
            "arena-history-delete-0",
            "Delete Arena run: Compare async runtimes",
            "Delete Arena run: Compare async runtimes",
        );
        window.click("arena-history-delete-0", cx);
        window.render_frame(cx);
        assert_node(
            window,
            "arena-history-confirm-delete-0",
            "Delete Arena run: Compare async runtimes",
            "Delete Arena run: Compare async runtimes",
        );
    })
    .unwrap();
}
