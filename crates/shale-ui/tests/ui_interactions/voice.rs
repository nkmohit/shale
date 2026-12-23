use gpui_kit::ElementInputHandler;
use gpui_kit::test::TestInput;
use shale_core::{AudioCapability, DictationStatus, ReadAloudStatus, SpeechEngine, VoiceSessionId};

use super::helpers::*;
use super::*;

/// Showcase chat with a transcription endpoint and an empty draft.
fn dictation_ready_state() -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.voice.transcription_endpoint_url = "http://127.0.0.1:8080/v1".into();
    state
}

fn started_dictation(captured: &Arc<Mutex<Vec<AppCommand>>>) -> VoiceSessionId {
    captured
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|cmd| match cmd {
            AppCommand::StartDictation { session_id, .. } => Some(*session_id),
            _ => None,
        })
        .expect("StartDictation emitted")
}

#[gpui_kit::test]
fn microphone_button_is_named_and_exposes_recording_state(cx: &mut TestAppContext) {
    let (handle, view, captured) = mount_window(cx, dictation_ready_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let button = window.find("composer-dictate-btn");
        assert_eq!(button.role(), Some(gpui_kit::Role::Button));
        assert_eq!(button.label(), Some("Dictate message"));
        assert_eq!(button.checked(), Some(false));

        window.click("composer-dictate-btn", cx);
        let session_id = started_dictation(&captured);
        window.render_frame(cx);
        // Not recording until the engine says that the microphone is open.
        assert_eq!(window.find("composer-dictate-btn").checked(), Some(false));

        let update = |status, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::DictationUpdated { session_id, status },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
        };
        update(DictationStatus::Recording, window, cx);
        let button = window.find("composer-dictate-btn");
        assert_eq!(button.checked(), Some(true));
        assert_eq!(button.label(), Some("Stop dictation, recording"));

        window.click("composer-dictate-btn", cx);
        assert!(captured.lock().unwrap().iter().any(
            |cmd| matches!(cmd, AppCommand::StopDictation { session_id: id, .. } if *id == session_id)
        ));

        update(DictationStatus::Transcribing, window, cx);
        let button = window.find("composer-dictate-btn");
        assert_eq!(button.checked(), Some(false));
        assert_eq!(button.label(), Some("Cancel dictation, transcribing"));

        update(
            DictationStatus::Failed {
                error: "No speech was recognized.".into(),
            },
            window,
            cx,
        );
        assert_eq!(
            window.find("composer-dictate-btn").label(),
            Some("Dictate message")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn transcript_joins_the_draft_and_is_never_sent(cx: &mut TestAppContext) {
    let (handle, view, captured) = mount_window(cx, dictation_ready_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| {
            input.focus(window, cx);
            input.set_value("", window, cx);
            input.insert("Please", window, cx);
        });
        window.press(&mod_shortcut("shift-l"), cx);
        let session_id = started_dictation(&captured);

        let complete = |session_id, text: &str| CoreEvent::DictationUpdated {
            session_id,
            status: DictationStatus::Completed { text: text.into() },
        };
        view.update(cx, |v, cx| {
            // Another window's session must not write into this draft.
            v.apply_core_event(complete(VoiceSessionId::new(), "elsewhere"), window, cx);
            v.apply_core_event(complete(session_id, "review this."), window, cx);
        });
        assert_eq!(composer.read(cx).value().as_ref(), "Please review this.");
        assert!(view.read(cx).state().dictation.is_none());
        assert!(
            !captured
                .lock()
                .unwrap()
                .iter()
                .any(|cmd| matches!(cmd, AppCommand::SendMessage { .. })),
            "a transcript must wait for the user to send it"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn escape_discards_a_recording(cx: &mut TestAppContext) {
    let (handle, view, captured) = mount_window(cx, dictation_ready_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-dictate-btn", cx);
        let session_id = started_dictation(&captured);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::DictationUpdated {
                    session_id,
                    status: DictationStatus::Recording,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.press("escape", cx);
        assert!(captured.lock().unwrap().iter().any(
            |cmd| matches!(cmd, AppCommand::CancelDictation { session_id: id } if *id == session_id)
        ));
    })
    .unwrap();
}

/// Clicks the microphone button and lets the engine report an open microphone.
fn record_in(
    handle: gpui_kit::WindowHandle<Root>,
    view: &Entity<ShaleRootView>,
    captured: &Arc<Mutex<Vec<AppCommand>>>,
    cx: &mut TestAppContext,
) -> VoiceSessionId {
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-dictate-btn", cx);
        let session_id = started_dictation(captured);
        view.update(cx, |v, cx| {
            let status = DictationStatus::Recording;
            v.apply_core_event(
                CoreEvent::DictationUpdated { session_id, status },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        session_id
    })
    .unwrap()
}

fn was_cancelled(captured: &Arc<Mutex<Vec<AppCommand>>>, session: VoiceSessionId) -> bool {
    captured.lock().unwrap().iter().any(
        |cmd| matches!(cmd, AppCommand::CancelDictation { session_id } if *session_id == session),
    )
}

#[gpui_kit::test]
fn closing_the_dictating_window_discards_the_recording_at_once(cx: &mut TestAppContext) {
    let (dictating, view, captured) = mount_window(cx, dictation_ready_state());
    let (other, _other_view, _) = mount_window(cx, dictation_ready_state());
    let session_id = record_in(dictating, &view, &captured, cx);

    cx.update_window(other.into(), |_, window, _| window.remove_window())
        .unwrap();
    assert!(
        !was_cancelled(&captured, session_id),
        "closing another window leaves the recording alone"
    );

    // `view` stays alive, like the clone that the event bridge holds.
    cx.update_window(dictating.into(), |_, window, _| window.remove_window())
        .unwrap();
    assert!(was_cancelled(&captured, session_id));
}

#[gpui_kit::test]
fn switching_chats_discards_the_recording_and_a_late_transcript(cx: &mut TestAppContext) {
    let (handle, view, captured) = mount_window(cx, dictation_ready_state());
    let session_id = record_in(handle, &view, &captured, cx);

    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| input.set_value("", window, cx));
        window.press(&mod_shortcut("n"), cx);
        assert!(was_cancelled(&captured, session_id));
        view.update(cx, |v, cx| {
            let status = DictationStatus::Completed {
                text: "for the old chat".into(),
            };
            v.apply_core_event(
                CoreEvent::DictationUpdated { session_id, status },
                window,
                cx,
            );
        });
        assert_eq!(composer.read(cx).value().as_ref(), "");
        assert!(view.read(cx).state().dictation.is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_chat_that_the_engine_opens_also_ends_the_recording(cx: &mut TestAppContext) {
    let (handle, view, captured) = mount_window(cx, dictation_ready_state());
    let session_id = record_in(handle, &view, &captured, cx);

    cx.update_window(handle.into(), |_, window, cx| {
        let current = view
            .read(cx)
            .state()
            .active_tree
            .clone()
            .expect("open chat");
        let mut load = |tree: ConversationTree| {
            view.update(cx, |v, cx| {
                let tree = Box::new(tree);
                v.apply_core_event(CoreEvent::ConversationLoaded { tree }, window, cx);
            });
        };
        load(current);
        assert!(
            !was_cancelled(&captured, session_id),
            "reloading the same chat is not a switch"
        );
        load(ConversationTree::new(Conversation::new("Another chat")));
        assert!(was_cancelled(&captured, session_id));
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_microphone_sign_stays_visible_in_every_mode(cx: &mut TestAppContext) {
    let (handle, view, captured) = mount_window(cx, dictation_ready_state());
    let session_id = record_in(handle, &view, &captured, cx);

    cx.update_window(handle.into(), |_, window, cx| {
        for mode in [AppMode::Chat, AppMode::Arena, AppMode::Settings] {
            view.update(cx, |v, cx| v.set_mode(mode, window, cx));
            window.render_frame(cx);
            assert_eq!(
                window.find("titlebar-microphone").label(),
                Some("Microphone is on. Stop dictation and transcribe")
            );
        }
        window.click("titlebar-microphone", cx);
        assert!(captured.lock().unwrap().iter().any(
            |cmd| matches!(cmd, AppCommand::StopDictation { session_id: id, .. } if *id == session_id)
        ));

        view.update(cx, |v, cx| {
            let status = DictationStatus::Transcribing;
            v.apply_core_event(
                CoreEvent::DictationUpdated { session_id, status },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("titlebar-microphone").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn an_interrupted_recording_tells_the_user_and_can_be_transcribed(cx: &mut TestAppContext) {
    let (handle, view, captured) = mount_window(cx, dictation_ready_state());
    let session_id = record_in(handle, &view, &captured, cx);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            let status = DictationStatus::Interrupted {
                reason: "The microphone was unplugged.".into(),
            };
            v.apply_core_event(
                CoreEvent::DictationUpdated { session_id, status },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|toast| toast.message.contains("The microphone was unplugged."))
        );
        assert!(!was_cancelled(&captured, session_id));
        let button = window.find("composer-dictate-btn");
        assert_eq!(button.label(), Some("Transcribe kept recording"));
        assert_eq!(button.checked(), Some(false));
        window.click("composer-dictate-btn", cx);
        assert!(captured.lock().unwrap().iter().any(
            |cmd| matches!(cmd, AppCommand::StopDictation { session_id: id, .. } if *id == session_id)
        ));
    })
    .unwrap();
}

#[gpui_kit::test]
fn voice_commands_say_whether_the_active_preset_is_local_only(cx: &mut TestAppContext) {
    let (handle, view, captured) = mount_window(cx, dictation_ready_state());
    let session_id = record_in(handle, &view, &captured, cx);

    cx.update_window(handle.into(), |_, window, cx| {
        assert!(captured.lock().unwrap().iter().any(|cmd| matches!(
            cmd,
            AppCommand::StartDictation {
                local_network_only: false,
                ..
            }
        )));
        // "Local Private", chosen while the microphone is on.
        window.press(&mod_shortcut("5"), cx);
        window.render_frame(cx);
        window.click("composer-dictate-btn", cx);
        assert!(captured.lock().unwrap().iter().any(|cmd| matches!(
            cmd,
            AppCommand::StopDictation {
                session_id: id,
                local_network_only: true,
            } if *id == session_id
        )));
        view.update(cx, |v, cx| {
            let status = DictationStatus::Cancelled;
            v.apply_core_event(
                CoreEvent::DictationUpdated { session_id, status },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.click("composer-dictate-btn", cx);
        assert!(captured.lock().unwrap().iter().any(|cmd| matches!(
            cmd,
            AppCommand::StartDictation {
                local_network_only: true,
                ..
            }
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn dictation_without_an_endpoint_opens_voice_settings_instead_of_recording(
    cx: &mut TestAppContext,
) {
    let (handle, view, captured) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-dictate-btn", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::General);
        assert!(window.try_find("settings-voice-card").is_some());
        assert!(
            !captured
                .lock()
                .unwrap()
                .iter()
                .any(|cmd| matches!(cmd, AppCommand::StartDictation { .. }))
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn voice_settings_fill_from_preferences_and_accept_a_listed_model(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::General;
    // Tall enough to show the whole Voice card below the other General settings.
    let (handle, view, captured) = mount_window_with_size(cx, state, size(px(1440.), px(2000.)));

    cx.update_window(handle.into(), |_, window, cx| {
        let mut preferences = view.read(cx).state().to_preferences();
        preferences.voice.transcription_endpoint_url = "https://api.example.com/v1".into();
        preferences.voice.speech_engine = SpeechEngine::Endpoint;
        view.update(cx, |v, cx| {
            v.apply_core_event(CoreEvent::PreferencesLoaded { preferences }, window, cx);
        });
        window.render_frame(cx);

        window.click("settings-voice-stt-find", cx);
        assert!(captured.lock().unwrap().iter().any(|cmd| matches!(
            cmd,
            AppCommand::ListAudioModels { endpoint_url, capability: AudioCapability::Transcription }
                if endpoint_url == "https://api.example.com/v1"
        )));

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::AudioModelsListed {
                    endpoint_url: "https://api.example.com/v1".into(),
                    capability: AudioCapability::Transcription,
                    models: vec!["whisper-large-v3".into()],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .models
                .iter()
                .all(|model| model.id != "whisper-large-v3"),
            "audio models must stay out of the chat model picker"
        );
        window.click("settings-voice-stt-model-0", cx);
        window.render_frame(cx);
        window.click("settings-voice-save-btn", cx);

        let guard = captured.lock().unwrap();
        let saved = guard
            .iter()
            .rev()
            .find_map(|cmd| match cmd {
                AppCommand::SavePreferences { preferences } => Some(&preferences.voice),
                _ => None,
            })
            .expect("voice settings saved");
        assert_eq!(saved.transcription_model, "whisper-large-v3");
        assert_eq!(
            saved.transcription_endpoint_url,
            "https://api.example.com/v1"
        );
        assert_eq!(saved.speech_engine, SpeechEngine::Endpoint);
    })
    .unwrap();
}

#[gpui_kit::test]
fn read_aloud_toggles_and_follows_engine_state(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let conv = Conversation::new("Read aloud");
    let mut tree = ConversationTree::new(conv.clone());
    let message = Message::assistant(
        conv.id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "A **short** answer.",
        MessageStatus::Complete,
    );
    let message_id = tree.insert_message(message).expect("insert message");
    state.active_tree = Some(tree);
    let (handle, view, captured) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click(("msg-read-aloud", 0usize), cx);
        let session_id = captured
            .lock()
            .unwrap()
            .iter()
            .find_map(|cmd| match cmd {
                AppCommand::ReadAloud {
                    session_id,
                    message_id: id,
                    content,
                    ..
                } if *id == message_id && content == "A **short** answer." => Some(*session_id),
                _ => None,
            })
            .expect("ReadAloud emitted");
        window.render_frame(cx);
        assert_eq!(
            window.find(("msg-read-aloud", 0usize)).label(),
            Some("Stop reading")
        );
        window.click(("msg-read-aloud", 0usize), cx);
        assert!(captured.lock().unwrap().iter().any(
            |cmd| matches!(cmd, AppCommand::StopReadAloud { session_id: id } if *id == session_id)
        ));

        let update = |session_id, status| CoreEvent::ReadAloudUpdated {
            session_id,
            message_id,
            status,
        };
        view.update(cx, |v, cx| {
            // The end of an unrelated session changes nothing.
            v.apply_core_event(
                update(VoiceSessionId::new(), ReadAloudStatus::Finished),
                window,
                cx,
            );
            assert!(v.state().read_aloud.is_some());
            v.apply_core_event(update(session_id, ReadAloudStatus::Finished), window, cx);
        });
        window.render_frame(cx);
        assert_eq!(
            window.find(("msg-read-aloud", 0usize)).label(),
            Some("Read aloud")
        );
    })
    .unwrap();
}

/// macOS system dictation (Fn Fn) types through the same text-input protocol as an
/// input method: provisional text is marked and revised, then committed.
#[gpui_kit::test]
fn composer_accepts_system_dictation_style_composition(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, dictation_ready_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| {
            input.focus(window, cx);
            input.set_value("", window, cx);
        });
        window.render_frame(cx);
        let bounds = window.find("composer-input-wrap").bounds();
        let mut input = TestInput::new(ElementInputHandler::new(bounds, composer.clone()), window);
        input.compose_text(None, "hello whirled", None, cx);
        input.compose_text(None, "hello world", None, cx);
        input.commit_text("Hello world.", cx);
        assert_eq!(composer.read(cx).value().as_ref(), "Hello world.");
    })
    .unwrap();
}
