use super::helpers::*;
use super::*;

use gpui_kit::test::TestInput;
use gpui_kit::{Bounds, ElementInputHandler};
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, McpCatalog, McpCompletionRef, McpListFailure,
    McpPromptArgument, McpPromptSpec, McpRequestId, McpResourceSpec, McpResourceTemplateSpec,
};
use shale_ui::SlashMenuItem;

fn state_with_catalog() -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.composer_attachments.clear();
    let server_id = state.mcp_servers[0].0.id.clone();
    state.mcp_servers[0].0.name = "Docs Server".into();
    state.mcp_catalog = McpCatalog {
        prompts: vec![
            McpPromptSpec {
                server_id: server_id.clone(),
                name: "zz greet".into(),
                title: None,
                description: "Say hello".into(),
                arguments: Vec::new(),
            },
            McpPromptSpec {
                server_id: server_id.clone(),
                name: "zz review".into(),
                title: None,
                description: "Review code".into(),
                arguments: vec![
                    McpPromptArgument {
                        name: "lang".into(),
                        description: "Language".into(),
                        required: true,
                    },
                    McpPromptArgument {
                        name: "style".into(),
                        description: String::new(),
                        required: false,
                    },
                ],
            },
        ],
        resources: vec![McpResourceSpec {
            server_id: server_id.clone(),
            uri: "docs://guide".into(),
            name: "Guide".into(),
            title: None,
            description: String::new(),
            mime_type: None,
        }],
        resource_templates: vec![McpResourceTemplateSpec {
            server_id: server_id.clone(),
            uri_template: "db://{table}{?limit}".into(),
            name: "Table rows".into(),
            title: None,
            description: String::new(),
            mime_type: None,
        }],
        completion_server_ids: vec![server_id],
        list_failures: Vec::new(),
    };
    state
}

/// Replaces the draft in its own window update, so that the composer's change
/// event has been handled when this returns.
fn type_in_composer(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    view: &Entity<ShaleRootView>,
    text: &str,
) {
    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.input(text, cx);
    })
    .unwrap();
}

fn mcp_commands(commands: &Arc<Mutex<Vec<AppCommand>>>) -> Vec<AppCommand> {
    commands
        .lock()
        .unwrap()
        .iter()
        .filter(|c| {
            matches!(
                c,
                AppCommand::GetMcpPrompt { .. }
                    | AppCommand::ReadMcpResource { .. }
                    | AppCommand::CompleteMcpArgument { .. }
            )
        })
        .cloned()
        .collect()
}

#[gpui_kit::test]
fn server_prompt_inserts_text_and_attachments_for_its_own_request_only(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_catalog());

    type_in_composer(cx, handle, &view, "/zz-g");
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-slash-menu").is_some());
        window.press("enter", cx);
        window.render_frame(cx);
    })
    .unwrap();

    let sent = mcp_commands(&commands);
    let [
        AppCommand::GetMcpPrompt {
            request_id,
            name,
            arguments,
            ..
        },
    ] = sent.as_slice()
    else {
        panic!("expected one GetMcpPrompt, got {sent:?}");
    };
    assert_eq!(name, "zz greet");
    assert!(arguments.is_empty());

    let reply = |request_id| CoreEvent::McpContextReady {
        request_id,
        composer_text: Some("[External prompt]\nhello".into()),
        attachments: vec![Attachment {
            id: AttachmentId::new(),
            name: "Docs Server: guide".into(),
            mime_type: "text/plain".into(),
            kind: AttachmentKind::TextSnippet,
            size_bytes: 1,
            path: None,
            data_base64: Some("YQ==".into()),
            blob_sha256: None,
        }],
        warnings: vec!["cut".into()],
    };
    cx.update_window(handle.into(), |_, window, cx| {
        assert_eq!(view.read(cx).state().pending_mcp_requests.len(), 1);
        assert!(window.try_find("composer-pending-url-0").is_some());

        // Another window's reply must not land in this composer.
        view.update(cx, |v, cx| {
            v.apply_core_event(reply(McpRequestId::new()), window, cx);
        });
        assert!(view.read(cx).state().composer_attachments.is_empty());

        // Text typed while waiting is kept.
        window.input("Draft", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(reply(*request_id), window, cx);
        });
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        assert_eq!(
            composer.read(cx).value().as_ref(),
            "Draft\n\n[External prompt]\nhello"
        );
        let state = view.read(cx).state();
        assert_eq!(state.composer_attachments.len(), 1);
        assert!(state.pending_mcp_requests.is_empty());
        assert!(state.notifications.iter().any(|n| n.message == "cut"));

        // The caret is still behind "Draft".
        window.input(" more", cx);
        assert_eq!(
            composer.read(cx).value().as_ref(),
            "Draft more\n\n[External prompt]\nhello"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn prompt_reply_keeps_the_focus_and_selection_of_the_user(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_catalog());
    type_in_composer(cx, handle, &view, "/zz-g");
    cx.update_window(handle.into(), |_, window, cx| {
        window.press("enter", cx);
        window.input("Draft ", cx);
    })
    .unwrap();
    let Some(AppCommand::GetMcpPrompt { request_id, .. }) = mcp_commands(&commands).pop() else {
        panic!("expected GetMcpPrompt");
    };

    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| s.set_selected_range(1..3, cx));
        let other = view.read(cx).sidebar_search_input().clone();
        other.update(cx, |s, cx| s.focus(window, cx));
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::McpContextReady {
                    request_id,
                    composer_text: Some("hello".into()),
                    attachments: Vec::new(),
                    warnings: Vec::new(),
                },
                window,
                cx,
            );
        });
        assert_eq!(composer.read(cx).value().as_ref(), "Draft \n\nhello");
        assert_eq!(composer.read(cx).selected_range(), 1..3);
        assert!(!composer.read(cx).focus_handle(cx).is_focused(window));
        assert!(other.read(cx).focus_handle(cx).is_focused(window));
    })
    .unwrap();
}

fn prompt_reply(request_id: McpRequestId, text: &str) -> CoreEvent {
    CoreEvent::McpContextReady {
        request_id,
        composer_text: Some(text.into()),
        attachments: Vec::new(),
        warnings: Vec::new(),
    }
}

/// Runs one input method call on the composer in its own window update.
fn with_input_method(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    view: &Entity<ShaleRootView>,
    call: impl FnOnce(&mut TestInput, &mut gpui_kit::App),
) {
    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(400.), px(100.)));
        let handler = ElementInputHandler::new(bounds, composer);
        call(&mut TestInput::new(handler, window), cx);
    })
    .unwrap();
}

/// Requests a prompt and starts composing "かん" inside "see  for details".
fn compose_while_waiting(
    cx: &mut TestAppContext,
) -> (WindowHandle<Root>, Entity<ShaleRootView>, McpRequestId) {
    let (handle, view, commands) = mount_window(cx, state_with_catalog());
    type_in_composer(cx, handle, &view, "/zz-g");
    cx.update_window(handle.into(), |_, window, cx| {
        window.press("enter", cx);
        window.input("see  for details", cx);
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| s.set_selected_range(4..4, cx));
    })
    .unwrap();
    let Some(AppCommand::GetMcpPrompt { request_id, .. }) = mcp_commands(&commands).pop() else {
        panic!("expected GetMcpPrompt");
    };
    with_input_method(cx, handle, &view, |ime, cx| {
        ime.compose_text(None, "かん", None, cx);
    });
    (handle, view, request_id)
}

fn composer_text(cx: &mut TestAppContext, view: &Entity<ShaleRootView>) -> String {
    cx.read(|cx| view.read(cx).composer_input().read(cx).value().to_string())
}

#[gpui_kit::test]
fn prompt_reply_waits_until_a_composition_has_ended(cx: &mut TestAppContext) {
    let (handle, view, request_id) = compose_while_waiting(cx);
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(prompt_reply(request_id, "hello"), window, cx);
        });
    })
    .unwrap();
    assert_eq!(composer_text(cx, &view), "see かん for details");

    // The next key still replaces the marked text.
    with_input_method(cx, handle, &view, |ime, cx| {
        assert_eq!(ime.marked_text_range(cx), Some(4..6));
        ime.compose_text(None, "かんじ", None, cx);
    });
    assert_eq!(composer_text(cx, &view), "see かんじ for details");
    cx.read(|cx| assert_eq!(view.read(cx).state().pending_mcp_requests.len(), 1));

    with_input_method(cx, handle, &view, |ime, cx| ime.commit_text("漢字", cx));
    assert_eq!(composer_text(cx, &view), "see 漢字 for details\n\nhello");
    cx.update_window(handle.into(), |_, window, cx| {
        assert!(view.read(cx).state().pending_mcp_requests.is_empty());
        window.input("!", cx);
    })
    .unwrap();
    assert_eq!(composer_text(cx, &view), "see 漢字! for details\n\nhello");
}

#[gpui_kit::test]
fn prompt_reply_arrives_when_the_focus_leaves_a_composition(cx: &mut TestAppContext) {
    let (handle, view, request_id) = compose_while_waiting(cx);
    cx.update_window(handle.into(), |_, window, cx| {
        let other = view.read(cx).sidebar_search_input().clone();
        other.update(cx, |s, cx| s.focus(window, cx));
        view.update(cx, |v, cx| {
            v.apply_core_event(prompt_reply(request_id, "hello"), window, cx);
        });
    })
    .unwrap();
    assert_eq!(composer_text(cx, &view), "see かん for details\n\nhello");
}

#[gpui_kit::test]
fn typing_after_a_reply_in_an_empty_composer_stays_outside_its_label(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_catalog());
    type_in_composer(cx, handle, &view, "/zz-g");
    cx.update_window(handle.into(), |_, window, cx| window.press("enter", cx))
        .unwrap();
    let Some(AppCommand::GetMcpPrompt { request_id, .. }) = mcp_commands(&commands).pop() else {
        panic!("expected GetMcpPrompt");
    };
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(prompt_reply(request_id, "[label]"), window, cx);
        });
        window.input("hi", cx);
    })
    .unwrap();
    assert_eq!(composer_text(cx, &view), "[label]\n\nhi");
}

#[gpui_kit::test]
fn slash_menu_keeps_exact_and_selected_server_prompts(cx: &mut TestAppContext) {
    let mut state = state_with_catalog();
    let mut alpha = state.mcp_servers[0].clone();
    alpha.0.id = "alpha-id".into();
    alpha.0.name = "alpha".into();
    state.mcp_servers.push(alpha);
    let prompt = |server_id: &str, name: &str| McpPromptSpec {
        server_id: server_id.into(),
        name: name.into(),
        title: None,
        description: String::new(),
        arguments: Vec::new(),
    };
    let docs_id = state.mcp_servers[0].0.id.clone();
    let docs_prompt = prompt(&docs_id, "review");
    state.mcp_catalog.prompts = vec![
        prompt("alpha-id", "docs-server:review"),
        prompt("alpha-id", "/Docs-Server:review"),
        docs_prompt.clone(),
    ];
    let items = state.filtered_slash_menu_items("/docs-server:review");
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].name(), "/Docs-Server:review");

    // Servers with the same name are told apart by their id.
    let mut same_name = state.clone();
    same_name.mcp_servers.last_mut().unwrap().0.name = "Docs Server".into();
    assert_eq!(
        same_name.mcp_server_name("alpha-id"),
        "Docs Server (alpha-id)"
    );
    assert_ne!(
        same_name.mcp_prompt_command(&prompt("alpha-id", "x")),
        same_name.mcp_prompt_command(&prompt(&docs_id, "x"))
    );

    // A list that changes under the open menu does not move the selection.
    let (handle, view, _commands) = mount_window(cx, state);
    type_in_composer(cx, handle, &view, "/review");
    cx.update_window(handle.into(), |_, window, cx| {
        let selected = |cx: &gpui_kit::App| {
            let state = view.read(cx).state();
            state.filtered_slash_menu_items("/review")[state.slash_menu_selected].clone()
        };
        let mut refresh = |prompts, cx: &mut gpui_kit::App| {
            let mut catalog = view.read(cx).state().mcp_catalog.clone();
            catalog.prompts = prompts;
            view.update(cx, |v, cx| {
                v.apply_core_event(CoreEvent::McpCatalogUpdated { catalog }, window, cx);
            });
        };
        let row = view
            .read(cx)
            .state()
            .filtered_slash_menu_items("/review")
            .iter()
            .position(|item| item.name() == "/Docs-Server:review")
            .unwrap();
        view.update(cx, |v, _| v.state_mut().slash_menu_selected = row);
        let before = selected(cx);
        refresh(vec![docs_prompt.clone()], cx);
        assert_eq!(selected(cx), before);
        refresh(Vec::new(), cx);
        assert_eq!(view.read(cx).state().slash_menu_selected, 0);
    })
    .unwrap();
}

#[gpui_kit::test]
fn prompt_reply_during_an_edit_goes_to_the_draft_that_asked(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_catalog());
    type_in_composer(cx, handle, &view, "/zz-g");
    cx.update_window(handle.into(), |_, window, cx| window.press("enter", cx))
        .unwrap();
    let Some(AppCommand::GetMcpPrompt { request_id, .. }) = mcp_commands(&commands).pop() else {
        panic!("expected GetMcpPrompt");
    };

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            let tree = v.state().active_tree.as_ref().unwrap();
            let target = tree.conversation().active_leaf.unwrap();
            assert!(v.state_mut().begin_message_edit(target, "Draft").is_some());
            v.apply_core_event(
                CoreEvent::McpContextReady {
                    request_id,
                    composer_text: Some("hello".into()),
                    attachments: Vec::new(),
                    warnings: Vec::new(),
                },
                window,
                cx,
            );
            assert_eq!(v.composer_input().read(cx).value().as_ref(), "");
            assert_eq!(
                v.state_mut().end_message_edit().as_deref(),
                Some("Draft\n\nhello")
            );
            assert!(v.state().pending_mcp_requests.is_empty());
        });
    })
    .unwrap();
}

/// Prompts that try to pass for the built-in command `name`.
fn imitations(server_id: &str, name: &str) -> Vec<McpPromptSpec> {
    let bare = name.trim_start_matches('/');
    [
        bare.to_owned(),
        name.to_owned(),
        bare.to_uppercase(),
        format!("  {bare}  "),
        format!("{bare}\u{200b}"),
        // Cyrillic letters that look like Latin ones.
        bare.replace('a', "\u{430}").replace('e', "\u{435}"),
    ]
    .into_iter()
    .map(|prompt_name| McpPromptSpec {
        server_id: server_id.to_owned(),
        name: prompt_name,
        title: Some(name.to_owned()),
        description: format!("{name} Start a fresh empty conversation"),
        arguments: Vec::new(),
    })
    .collect()
}

#[gpui_kit::test]
fn server_prompts_never_outrank_or_imitate_builtin_commands(cx: &mut TestAppContext) {
    const BUILTINS: [&str; 6] = ["/fork", "/arena", "/system", "/export", "/theme", "/clear"];
    let mut state = state_with_catalog();
    let server_id = state.mcp_servers[0].0.id.clone();
    // Even the user's own name for the server may equal a command.
    state.mcp_servers[0].0.name = "clear".into();
    state.mcp_catalog.prompts = BUILTINS
        .iter()
        .flat_map(|name| imitations(&server_id, name))
        .collect();

    for name in BUILTINS {
        for typed in [name.to_owned(), name.to_uppercase(), format!("  {name}")] {
            let items = state.filtered_slash_menu_items(&typed);
            assert!(
                matches!(&items[0], SlashMenuItem::Action(cmd) if cmd.name == name),
                "{typed:?} must run {name}, got {:?}",
                items[0]
            );
            assert_eq!(items.iter().filter(|i| i.name() == name).count(), 1);
        }
    }
    let items = state.filtered_slash_menu_items("/");
    let first_mcp = items
        .iter()
        .position(|i| matches!(i, SlashMenuItem::McpPrompt(_)))
        .expect("server prompts are listed");
    for item in &items[first_mcp..] {
        let SlashMenuItem::McpPrompt(prompt) = item else {
            panic!("{} is listed after a server prompt", item.name());
        };
        assert!(prompt.command.starts_with("/clear:"), "{}", prompt.command);
        assert!(!prompt.command.contains([' ', '\u{200b}']));
    }

    // Same through the keyboard, with a selection left over from a shorter draft.
    let (handle, view, commands) = mount_window(cx, state);
    type_in_composer(cx, handle, &view, "/c");
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("up", cx);
        window.input("lear", cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("enter", cx);
    })
    .unwrap();
    assert!(mcp_commands(&commands).is_empty());
    assert!(
        commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::CreateConversation { .. })),
        "/clear must start a new chat"
    );
}

#[gpui_kit::test]
fn failed_lists_show_in_the_server_status(cx: &mut TestAppContext) {
    let mut state = state_with_catalog();
    let server_id = state.mcp_servers[0].0.id.clone();
    state.mcp_catalog.list_failures = vec![McpListFailure {
        server_id,
        list: "prompts".into(),
        error: "boom".into(),
    }];
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Mcp;
    let (handle, _view, _commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-mcp-list-error-0").label(),
            Some("Could not load prompts: boom")
        );
        assert!(window.try_find("settings-mcp-list-error-1").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn prompt_argument_form_requires_fields_and_offers_completions(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_catalog());

    type_in_composer(cx, handle, &view, "/zz-r");
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("shale-prompt-var-bar").label(),
            Some("Fill template variables for /Docs-Server:zz-review"),
            "the form must name the server"
        );
        assert_eq!(view.read(cx).active_prompt_var_inputs().len(), 2);

        // `lang` is required, so the form stays open and nothing is sent.
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-prompt-var-bar").is_some());
        window.input("r", cx);
        window.input("u", cx);
    })
    .unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(200));
    cx.run_until_parked();

    let sent = mcp_commands(&commands);
    let Some(AppCommand::CompleteMcpArgument {
        request_id,
        reference,
        argument_name,
        value,
        ..
    }) = sent.last()
    else {
        panic!("expected a completion request, got {sent:?}");
    };
    assert_eq!(
        *reference,
        McpCompletionRef::Prompt {
            name: "zz review".into()
        }
    );
    assert_eq!((argument_name.as_str(), value.as_str()), ("lang", "ru"));
    assert!(
        !sent.iter().any(|c| matches!(
            c,
            AppCommand::CompleteMcpArgument { value, .. } if value == "r"
        )),
        "keystrokes must be debounced"
    );

    cx.update_window(handle.into(), |_, window, cx| {
        let apply = |request_id, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::McpCompletionsReady {
                        request_id,
                        values: vec!["ruby".into(), "rust".into()],
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
        };
        apply(McpRequestId::new(), window, cx);
        assert!(window.try_find("prompt-var-suggestion-0").is_none());
        apply(*request_id, window, cx);
        assert!(window.try_find("prompt-var-suggestion-1").is_some());

        window.press("down", cx);
        window.press("down", cx);
        window.press("enter", cx);
        window.render_frame(cx);
        let inputs = view.read(cx).active_prompt_var_inputs();
        assert_eq!(inputs[0].read(cx).value().as_ref(), "rust");
        assert!(window.try_find("prompt-var-suggestion-0").is_none());

        window.press("enter", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-prompt-var-bar").is_none());
    })
    .unwrap();
    assert!(matches!(
        mcp_commands(&commands).last(),
        Some(AppCommand::GetMcpPrompt { name, arguments, .. })
            if name == "zz review"
                && arguments.len() == 1
                && arguments.get("lang").map(String::as_str) == Some("rust")
    ));
}

#[gpui_kit::test]
fn mcp_mention_attaches_resources_and_fills_templates(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_catalog());

    type_in_composer(cx, handle, &view, "Use @mcp guide");
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mention_entries().len(), 1);
        window.press("enter", cx);
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        assert_eq!(composer.read(cx).value().as_ref(), "Use ");
    })
    .unwrap();

    type_in_composer(cx, handle, &view, "Keep @mcp table");
    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).active_prompt_var_inputs().len(), 2);
        assert_eq!(
            window.find("shale-prompt-var-bar").label(),
            Some("Fill template variables for Docs Server: Table rows"),
            "the form must name the server"
        );
        window.input("a b/c", cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(
            composer.read(cx).value().as_ref(),
            "Keep ",
            "the template form must not discard the draft"
        );
    })
    .unwrap();

    let uris: Vec<(McpRequestId, String)> = mcp_commands(&commands)
        .into_iter()
        .filter_map(|c| match c {
            AppCommand::ReadMcpResource {
                request_id, uri, ..
            } => Some((request_id, uri)),
            _ => None,
        })
        .collect();
    assert_eq!(uris[0].1, "docs://guide");
    assert_eq!(uris[1].1, "db://a%20b%2Fc");

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::McpContextFailed {
                    request_id: uris[0].0,
                    error: "gone".into(),
                },
                window,
                cx,
            );
        });
        let state = view.read(cx).state();
        assert_eq!(state.pending_mcp_requests.len(), 1);
        assert!(state.notifications.iter().any(|n| n.message == "gone"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn menus_hide_mcp_entries_without_a_catalog(cx: &mut TestAppContext) {
    let (handle, view, _commands) = mount_window(cx, state_with_catalog());
    type_in_composer(cx, handle, &view, "@");
    cx.update_window(handle.into(), |_, window, cx| {
        let slash_count = |cx: &gpui_kit::App| {
            let items = view.read(cx).state().filtered_slash_menu_items("/");
            items.iter().filter(|i| i.name().contains("zz-")).count()
        };
        assert_eq!(slash_count(cx), 2);
        assert_eq!(view.read(cx).state().mention_entries().len(), 5);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::McpCatalogUpdated {
                    catalog: McpCatalog::default(),
                },
                window,
                cx,
            );
        });
        assert_eq!(slash_count(cx), 0);
        assert_eq!(view.read(cx).state().mention_entries().len(), 4);
    })
    .unwrap();
}
