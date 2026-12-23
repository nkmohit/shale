use super::helpers::*;
use super::*;

use shale_core::{
    Attachment, AttachmentId, AttachmentKind, McpCatalog, McpCompletionRef, McpPromptArgument,
    McpPromptSpec, McpRequestId, McpResourceSpec, McpResourceTemplateSpec,
};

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
        assert!(window.try_find("shale-prompt-var-bar").is_some());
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
