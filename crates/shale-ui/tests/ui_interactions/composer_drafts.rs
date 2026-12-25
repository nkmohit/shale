//! Unsent composer text: which chat it belongs to, when it is stored, and how it comes back.

use std::collections::HashMap;
use std::time::Duration;

use shale_core::{Attachment, AttachmentId, AttachmentKind, ConversationId, UnsentDraft};

use super::helpers::*;
use super::*;

type Commands = Arc<Mutex<Vec<AppCommand>>>;

/// The part of the engine that keeps drafts, reduced to one window.
#[derive(Default)]
struct DraftStore(HashMap<Option<ConversationId>, UnsentDraft>);

impl DraftStore {
    /// Handles the commands sent so far, answers requests, and returns the other commands.
    fn serve(
        &mut self,
        view: &Entity<ShaleRootView>,
        commands: &Commands,
        window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::App,
    ) -> Vec<AppCommand> {
        let pending: Vec<AppCommand> = commands.lock().unwrap().drain(..).collect();
        let mut others = Vec::new();
        for command in pending {
            match command {
                AppCommand::SaveComposerDraft {
                    conversation_id,
                    text,
                    attachments,
                    ..
                } => {
                    let draft = self.0.entry(conversation_id).or_default();
                    draft.text = text;
                    if let Some(attachments) = attachments {
                        draft.attachments = attachments;
                    }
                }
                AppCommand::LoadComposerDraft {
                    window_id,
                    conversation_id,
                    request_seq,
                    ..
                } => {
                    let draft = self.0.get(&conversation_id).cloned().unwrap_or_default();
                    let answer = CoreEvent::ComposerDraftLoaded {
                        window_id,
                        request_seq,
                        draft,
                    };
                    view.update(cx, |v, cx| v.apply_core_event(answer, window, cx));
                }
                other => others.push(other),
            }
        }
        others
    }
}

fn chat(prompt: &str) -> ConversationTree {
    let conv = Conversation::new(prompt);
    let message = Message::user(conv.id, None, prompt);
    let mut tree = ConversationTree::new(conv);
    tree.insert_message(message).expect("insert prompt");
    tree
}

fn state_with_chat(tree: &ConversationTree) -> shale_ui::ShaleUiState {
    let mut state = shale_ui::ShaleUiState::default();
    state.apply_core_event(loaded(tree));
    state
}

fn loaded(tree: &ConversationTree) -> CoreEvent {
    CoreEvent::ConversationLoaded {
        tree: Box::new(tree.clone()),
    }
}

/// The answer to `CreateConversation` or `StartConversation`.
fn created(tree: &ConversationTree, request_id: u64) -> CoreEvent {
    CoreEvent::ConversationCreated {
        request_id: Some(request_id),
        tree: Box::new(tree.clone()),
    }
}

fn composer_text(view: &Entity<ShaleRootView>, cx: &gpui_kit::App) -> String {
    view.read(cx).composer_input().read(cx).value().to_string()
}

fn composer_is_focused(
    view: &Entity<ShaleRootView>,
    window: &gpui_kit::Window,
    cx: &gpui_kit::App,
) -> bool {
    let composer = view.read(cx).composer_input().read(cx);
    composer.focus_handle(cx).is_focused(window)
}

fn sent_messages(commands: &[AppCommand]) -> Vec<&str> {
    commands
        .iter()
        .filter_map(|command| match command {
            AppCommand::SendMessage { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect()
}

#[gpui_kit::test]
fn each_chat_keeps_its_own_draft(cx: &mut TestAppContext) {
    let (a, b) = (chat("chat a"), chat("chat b"));
    let (handle, view, commands) = mount_window(cx, state_with_chat(&a));
    let mut store = DraftStore::default();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.input("for a", cx);
        view.update(cx, |v, cx| v.apply_core_event(loaded(&b), window, cx));
        store.serve(&view, &commands, window, cx);
        assert_eq!(composer_text(&view, cx), "", "a's draft followed into b");

        // Undo must not carry it over either.
        window.render_frame(cx);
        window.press(&mod_shortcut("z"), cx);
        assert_eq!(composer_text(&view, cx), "");

        window.input("for b", cx);
        view.update(cx, |v, cx| v.apply_core_event(loaded(&a), window, cx));
        store.serve(&view, &commands, window, cx);
        assert_eq!(composer_text(&view, cx), "for a");

        view.update(cx, |v, cx| v.apply_core_event(loaded(&b), window, cx));
        store.serve(&view, &commands, window, cx);
        assert_eq!(composer_text(&view, cx), "for b");
    })
    .unwrap();
}

#[gpui_kit::test]
fn text_typed_before_the_stored_draft_arrives_is_kept(cx: &mut TestAppContext) {
    let (a, b) = (chat("chat a"), chat("chat b"));
    let (handle, view, commands) = mount_window(cx, state_with_chat(&a));
    let mut store = DraftStore::default();
    store.0.insert(
        Some(b.conversation().id),
        UnsentDraft {
            text: "stored".into(),
            attachments: Vec::new(),
        },
    );

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.apply_core_event(loaded(&b), window, cx));
        window.render_frame(cx);
        window.input("typed", cx);
        store.serve(&view, &commands, window, cx);
        assert_eq!(composer_text(&view, cx), "stored\n\ntyped");
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_draft_is_stored_once_after_a_pause_in_typing(cx: &mut TestAppContext) {
    let a = chat("chat a");
    let (handle, _view, commands) = mount_window(cx, state_with_chat(&a));
    let saves = || {
        let commands = commands.lock().unwrap();
        let texts = commands.iter().filter_map(|command| match command {
            AppCommand::SaveComposerDraft { text, .. } => Some(text.clone()),
            _ => None,
        });
        texts.collect::<Vec<_>>()
    };

    for piece in ["on", "e "] {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.input(piece, cx);
        })
        .unwrap();
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        assert!(saves().is_empty(), "stored while still typing");
    }
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    assert_eq!(saves(), ["one "]);

    cx.executor().advance_clock(Duration::from_secs(5));
    cx.run_until_parked();
    assert_eq!(saves().len(), 1, "an unchanged draft is stored again");
}

#[gpui_kit::test]
fn quitting_reports_the_draft_without_waiting_for_a_pause(cx: &mut TestAppContext) {
    let a = chat("chat a");
    let (handle, _view, commands) = mount_window(cx, state_with_chat(&a));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.input("unfinished", cx);
    })
    .unwrap();
    cx.update(shale_ui::flush_composer_drafts);
    let commands = commands.lock().unwrap();
    assert!(commands.iter().any(|command| matches!(
        command,
        AppCommand::SaveComposerDraft { text, closing: true, .. } if text == "unfinished"
    )));
}

#[gpui_kit::test]
fn quitting_reports_a_system_prompt_that_was_just_typed(cx: &mut TestAppContext) {
    let a = chat("chat a");
    let mut state = state_with_chat(&a);
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = true;
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("inspector-system-prompt-toggle", cx);
        window.render_frame(cx);
        let input = view.read(cx).inspector_system_prompt_input().clone();
        input.update(cx, |s, cx| s.replace_all("Answer in French.", window, cx));
    })
    .unwrap();
    commands.lock().unwrap().clear();
    cx.update(shale_ui::flush_composer_drafts);
    assert!(commands.lock().unwrap().iter().any(|command| matches!(
        command,
        AppCommand::SetConversationSelection { params, .. }
            if params.system_prompt.as_deref() == Some("Answer in French.")
    )));
}

#[gpui_kit::test]
fn undo_brings_a_sent_message_back(cx: &mut TestAppContext) {
    let a = chat("chat a");
    let (handle, view, commands) = mount_window(cx, state_with_chat(&a));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.input("a long prompt", cx);
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        assert_eq!(sent_messages(&commands.lock().unwrap()), ["a long prompt"]);
        assert_eq!(composer_text(&view, cx), "");
        window.render_frame(cx);
        window.press(&mod_shortcut("z"), cx);
        assert_eq!(composer_text(&view, cx), "a long prompt");
    })
    .unwrap();
}

#[gpui_kit::test]
fn undo_reverts_a_slash_command_that_emptied_the_composer(cx: &mut TestAppContext) {
    let a = chat("chat a");
    let (handle, view, _) = mount_window(cx, state_with_chat(&a));
    // Input events arrive after the update that caused them, so each step needs its own.
    for step in ["type", "enter", "undo"] {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            match step {
                "type" => window.input("/theme", cx),
                "enter" => window.press("enter", cx),
                _ => {
                    assert_eq!(composer_text(&view, cx), "");
                    window.press(&mod_shortcut("z"), cx);
                    assert_eq!(composer_text(&view, cx), "/theme");
                }
            }
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn a_rejected_message_returns_to_the_composer_once(cx: &mut TestAppContext) {
    let a = chat("chat a");
    let conversation_id = a.conversation().id;
    // What the user did between sending and the failure, and what the composer must then hold.
    for (undo, typed, expected) in [
        (false, "", "important"),
        (false, "newer", "important\n\nnewer"),
        (true, "", "important"),
    ] {
        let (handle, view, commands) = mount_window(cx, state_with_chat(&a));
        let mut store = DraftStore::default();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.input("important", cx);
            window.render_frame(cx);
            window.click("composer-send-btn", cx);
            assert_eq!(composer_text(&view, cx), "");
            window.render_frame(cx);
            if undo {
                window.press(&mod_shortcut("z"), cx);
            }
            if !typed.is_empty() {
                window.input(typed, cx);
            }
            store.serve(&view, &commands, window, cx);
            // The engine puts the message back into the draft before it reports the failure.
            store.0.insert(
                Some(conversation_id),
                UnsentDraft {
                    text: "important".into(),
                    attachments: Vec::new(),
                },
            );
            view.update(cx, |v, cx| {
                v.apply_core_event(CoreEvent::SendRejected { conversation_id }, window, cx);
            });
            store.serve(&view, &commands, window, cx);
            assert_eq!(composer_text(&view, cx), expected);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn a_first_message_returns_when_its_chat_cannot_be_created(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, shale_ui::ShaleUiState::default());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.input("first message", cx);
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        assert_eq!(composer_text(&view, cx), "");
        let request_id = commands.lock().unwrap().iter().find_map(|c| match c {
            AppCommand::StartConversation { request_id, .. } => *request_id,
            _ => None,
        });
        assert!(request_id.is_some());
        let error = "database or disk is full".to_owned();
        view.update(cx, |v, cx| {
            let failed = CoreEvent::ConversationCreateFailed { request_id, error };
            v.apply_core_event(failed, window, cx);
        });
        assert_eq!(composer_text(&view, cx), "first message");
        assert!(view.read(cx).state().pending_sends.is_empty());
        assert!(sent_messages(&commands.lock().unwrap()).is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn text_written_without_a_chat_moves_into_the_new_one_only(cx: &mut TestAppContext) {
    let (new, existing) = (chat("new"), chat("existing"));
    for picked_by_user in [false, true] {
        let (handle, view, _) = mount_window(cx, shale_ui::ShaleUiState::default());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.input("for a new chat", cx);
            let tree = if picked_by_user { &existing } else { &new };
            view.update(cx, |v, cx| {
                let state = v.state_mut();
                state.pending_create_request_id = (!picked_by_user).then_some(7);
                state.pending_conversation_id = picked_by_user.then(|| tree.conversation().id);
                let event = if picked_by_user {
                    loaded(tree)
                } else {
                    created(tree, 7)
                };
                v.apply_core_event(event, window, cx);
            });
            let expected = if picked_by_user { "" } else { "for a new chat" };
            assert_eq!(composer_text(&view, cx), expected);
        })
        .unwrap();
    }
}

/// Cmd/Ctrl+Enter reaches the window twice, as the `SendPrompt` action and as the input's Enter
/// event. The first one submits the edit and restores the draft, which the second one then sent.
#[gpui_kit::test]
fn mod_enter_submits_an_edit_without_sending_the_draft(cx: &mut TestAppContext) {
    let a = chat("chat a");
    let (handle, view, commands) = mount_window(cx, state_with_chat(&a));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.input("not ready to send", cx);
        window.render_frame(cx);
        window.press(&mod_shortcut("e"), cx);
        window.render_frame(cx);
        assert_eq!(composer_text(&view, cx), "chat a");
        window.press(&mod_shortcut("enter"), cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update(|cx| assert_eq!(composer_text(&view, cx), "not ready to send"));
    let commands = commands.lock().unwrap();
    let edits = commands
        .iter()
        .filter(|command| matches!(command, AppCommand::EditAndBranch { .. }));
    assert_eq!(edits.count(), 1);
    assert!(sent_messages(&commands).is_empty(), "the draft was sent");
}

#[gpui_kit::test]
fn mod_enter_sends_a_message_once_in_both_send_modes(cx: &mut TestAppContext) {
    for mode in [
        shale_ui::SendMode::EnterSends,
        shale_ui::SendMode::ModEnterSends,
    ] {
        let mut state = state_with_chat(&chat("chat a"));
        state.send_mode = mode;
        let (handle, _view, commands) = mount_window(cx, state);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.input("hello", cx);
            window.render_frame(cx);
            window.press(&mod_shortcut("enter"), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(sent_messages(&commands.lock().unwrap()), ["hello"]);
    }
}

#[gpui_kit::test]
fn a_rejected_edit_opens_again_and_leaves_the_draft_alone(cx: &mut TestAppContext) {
    let a = chat("chat a");
    let conversation_id = a.conversation().id;
    let (handle, view, commands) = mount_window(cx, state_with_chat(&a));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.input("my draft", cx);
        window.render_frame(cx);
        window.press(&mod_shortcut("e"), cx);
        window.render_frame(cx);
        window.input(" improved", cx);
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        assert_eq!(composer_text(&view, cx), "my draft");

        let rejected = commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|command| match command {
                AppCommand::EditAndBranch {
                    target_message_id,
                    new_content,
                    ..
                } => Some(CoreEvent::EditRejected {
                    conversation_id,
                    target_message_id: *target_message_id,
                    content: new_content.clone(),
                    attachments: Vec::new(),
                }),
                _ => None,
            });
        let rejected = rejected.expect("the edit was sent");
        view.update(cx, |v, cx| {
            v.apply_core_event(rejected, window, cx);
            // The engine's copy of the chat does not have the branch.
            v.apply_core_event(loaded(&a), window, cx);
        });
        assert!(view.read(cx).state().editing_message_id.is_some());
        assert_eq!(composer_text(&view, cx), "chat a improved");
        window.render_frame(cx);
        window.press("escape", cx);
        assert_eq!(composer_text(&view, cx), "my draft");
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_composer_has_focus_at_launch_and_after_a_mouse_send(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, state_with_chat(&chat("chat a")));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(composer_is_focused(&view, window, cx), "at launch");

        window.input("sent with the mouse", cx);
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        assert!(composer_is_focused(&view, window, cx), "after a send");
    })
    .unwrap();
}

/// Sends a press or repeat of Enter without a release, or the release alone.
fn enter_key(down: bool, handle: WindowHandle<Root>, cx: &mut TestAppContext) {
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let keystroke = gpui_kit::Keystroke::parse("enter").unwrap();
        let event = if down {
            gpui_kit::PlatformInput::KeyDown(gpui_kit::KeyDownEvent {
                keystroke,
                // X11 never marks repeats.
                is_held: false,
                prefer_character_input: false,
            })
        } else {
            gpui_kit::PlatformInput::KeyUp(gpui_kit::KeyUpEvent { keystroke })
        };
        window.dispatch_event(event, cx);
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_held_enter_that_opens_a_chat_does_not_touch_its_draft(cx: &mut TestAppContext) {
    for (from_palette, mode) in [
        (false, shale_ui::SendMode::EnterSends),
        (true, shale_ui::SendMode::EnterSends),
        // Here a repeat would add line breaks.
        (false, shale_ui::SendMode::ModEnterSends),
    ] {
        let mut state = demo_showcase_state();
        state.send_mode = mode;
        // Every window of the app has this set. It then ignores chats that it did not ask for.
        state.multi_window_scoped = true;
        let (handle, view, commands) = mount_window(cx, state);
        let mut store = DraftStore::default();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            if from_palette {
                window.press(&mod_shortcut("k"), cx);
                let state = view.read(cx).state();
                let shown = state.active_conversation_id();
                let other = state.conversations.iter().find(|c| Some(c.id) != shown);
                let title = other.unwrap().title.clone();
                let palette = view.read(cx).palette_input().clone();
                palette.update(cx, |input, cx| input.set_value(title, window, cx));
            } else {
                window.press("f6", cx);
                window.press("down", cx);
            }
            store.serve(&view, &commands, window, cx);
        })
        .unwrap();

        enter_key(true, handle, cx);
        // The chat is still loading when the first repeat arrives.
        enter_key(true, handle, cx);
        cx.update_window(handle.into(), |_, window, cx| {
            assert!(composer_is_focused(&view, window, cx));
            let others = store.serve(&view, &commands, window, cx);
            assert!(sent_messages(&others).is_empty());
            let opened = others.iter().find_map(|command| match command {
                AppCommand::SelectConversation { conversation_id } => Some(*conversation_id),
                _ => None,
            });
            let mut conversation = Conversation::new("opened");
            conversation.id = opened.expect("Enter opened a chat");
            let draft = UnsentDraft {
                text: "not finished".into(),
                attachments: Vec::new(),
            };
            store.0.insert(opened, draft);
            let tree = ConversationTree::new(conversation);
            view.update(cx, |v, cx| v.apply_core_event(loaded(&tree), window, cx));
            store.serve(&view, &commands, window, cx);
        })
        .unwrap();
        enter_key(true, handle, cx);
        enter_key(true, handle, cx);
        cx.update(|cx| assert_eq!(composer_text(&view, cx), "not finished"));
        assert!(sent_messages(&commands.lock().unwrap()).is_empty());

        // After the release, Enter works again.
        enter_key(false, handle, cx);
        enter_key(true, handle, cx);
        enter_key(false, handle, cx);
        if mode == shale_ui::SendMode::EnterSends {
            assert_eq!(sent_messages(&commands.lock().unwrap()), ["not finished"]);
        } else {
            cx.update(|cx| assert!(composer_text(&view, cx).contains('\n')));
        }
    }
}

/// On macOS the release of Enter is not reported while `⌘` is down, but repeats are marked.
#[gpui_kit::test]
fn the_platform_repeat_mark_replaces_a_lost_release_of_enter(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static IS_REPEAT: AtomicBool = AtomicBool::new(false);
    cx.update(|cx| {
        shale_ui::set_key_repeat_probe(cx, || Some(IS_REPEAT.load(Ordering::Relaxed)));
    });
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("f6", cx);
        window.press("down", cx);
    })
    .unwrap();
    enter_key(true, handle, cx);
    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| input.set_value("typed", window, cx));
    })
    .unwrap();
    IS_REPEAT.store(true, Ordering::Relaxed);
    enter_key(true, handle, cx);
    assert!(sent_messages(&commands.lock().unwrap()).is_empty());
    IS_REPEAT.store(false, Ordering::Relaxed);
    enter_key(true, handle, cx);
    let commands = commands.lock().unwrap();
    let sent = sent_messages(&commands);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("typed"));
    cx.update(|cx| assert_eq!(composer_text(&view, cx), ""));
}

#[gpui_kit::test]
fn text_sent_after_a_late_answer_is_no_longer_a_draft(cx: &mut TestAppContext) {
    let (a, b) = (chat("chat a"), chat("chat b"));
    let (handle, view, commands) = mount_window(cx, state_with_chat(&a));
    let mut store = DraftStore::default();
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.apply_core_event(loaded(&b), window, cx));
        window.render_frame(cx);
        window.input("x", cx);
    })
    .unwrap();
    // The pause in typing is over before the database answers.
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        let request = commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|command| match command {
                AppCommand::LoadComposerDraft {
                    window_id,
                    request_seq,
                    ..
                } => Some((*window_id, *request_seq)),
                _ => None,
            });
        let (window_id, request_seq) = request.expect("the draft was requested");
        // Leaves only the save in the store. The answer below is the late one.
        commands
            .lock()
            .unwrap()
            .retain(|command| !matches!(command, AppCommand::LoadComposerDraft { .. }));
        store.serve(&view, &commands, window, cx);
        let slot = Some(b.conversation().id);
        assert_eq!(store.0[&slot].text, "x");
        let answer = CoreEvent::ComposerDraftLoaded {
            window_id,
            request_seq,
            draft: UnsentDraft::default(),
        };
        view.update(cx, |v, cx| v.apply_core_event(answer, window, cx));
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        let others = store.serve(&view, &commands, window, cx);
        assert_eq!(sent_messages(&others), ["x"]);
        assert_eq!(store.0[&slot].text, "", "the sent text is still a draft");
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_file_read_after_the_chat_changed_goes_to_the_chat_it_was_chosen_for(cx: &mut TestAppContext) {
    let (a, b) = (chat("chat a"), chat("chat b"));
    let file = Attachment {
        id: AttachmentId::new(),
        name: "notes.txt".into(),
        mime_type: "text/plain".into(),
        kind: AttachmentKind::File,
        size_bytes: 1,
        path: None,
        data_base64: Some("YQ==".into()),
        blob_sha256: None,
    };
    // Chosen in chat a, or without a chat before chat a was created for the text.
    for starts_without_chat in [false, true] {
        let state = if starts_without_chat {
            shale_ui::ShaleUiState::default()
        } else {
            state_with_chat(&a)
        };
        let (handle, view, commands) = mount_window(cx, state);
        let (_, other_view, _) = mount_window(cx, state_with_chat(&a));
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            view.update(cx, |v, cx| {
                v.handle_dropped_paths(vec!["notes.txt".into()], cx);
                if starts_without_chat {
                    v.state_mut().pending_create_request_id = Some(7);
                    v.apply_core_event(created(&a, 7), window, cx);
                }
            });
            let target = commands
                .lock()
                .unwrap()
                .iter()
                .find_map(|command| match command {
                    AppCommand::AttachFiles { target, .. } => Some(*target),
                    _ => None,
                });
            let ready = CoreEvent::ContextAttachmentReady {
                window_id: view.read(cx).state().window_id,
                target: target.or_else(|| panic!("the file is read")),
                attachment: file.clone(),
                source_url: None,
            };
            // Another window on the same chat did not ask for the file.
            other_view.update(cx, |v, cx| v.apply_core_event(ready.clone(), window, cx));
            assert!(other_view.read(cx).state().composer_attachments.is_empty());

            // Still in chat a: into the composer.
            view.update(cx, |v, cx| v.apply_core_event(ready.clone(), window, cx));
            assert_eq!(
                view.read(cx).state().composer_attachments,
                std::slice::from_ref(&file)
            );

            view.update(cx, |v, cx| {
                v.apply_core_event(loaded(&b), window, cx);
                v.apply_core_event(ready, window, cx);
            });
            assert!(view.read(cx).state().composer_attachments.is_empty());
            let expected = Some(a.conversation().id);
            assert!(commands.lock().unwrap().iter().any(|command| matches!(
                command,
                AppCommand::AddDraftAttachment { conversation_id, attachment }
                    if *conversation_id == expected && attachment.id == file.id
            )));
        })
        .unwrap();
    }
}
