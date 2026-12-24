//! Unsent composer text: which chat it belongs to, when it is stored, and how it comes back.

use std::collections::HashMap;
use std::time::Duration;

use shale_core::{ConversationId, UnsentDraft};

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
        let error = "database or disk is full".to_owned();
        view.update(cx, |v, cx| {
            v.apply_core_event(CoreEvent::ConversationCreateFailed { error }, window, cx);
        });
        assert_eq!(composer_text(&view, cx), "first message");
        assert!(view.read(cx).state().pending_send.is_none());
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
                state.awaiting_new_conversation = !picked_by_user;
                state.pending_conversation_id = picked_by_user.then(|| tree.conversation().id);
                v.apply_core_event(loaded(tree), window, cx);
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
