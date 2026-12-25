//! Dictation and read-aloud controls: the composer microphone button, the message
//! "Read aloud" action, and the Voice card in Settings → General.
//!
//! Nothing here touches audio or the network. Views send [`AppCommand`]s and
//! follow the session states the engine reports back.

use crate::views::a11y::AccessRole;
use gpui_kit::TestSupportExt as _;
use gpui_kit::base::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Role, SharedString, StatefulInteractiveElement as _, Styled as _, Toggled,
    Window, div, prelude::*, px,
};
use shale_core::{
    AppCommand, AudioCapability, ConversationId, DEFAULT_SPEECH_MODEL, DEFAULT_SPEECH_VOICE,
    DEFAULT_TRANSCRIPTION_MODEL, MessageId, NotificationLevel, SpeechEngine, VoiceConfig,
    VoiceSessionId, dictation_insertion,
};

use crate::state::{AppMode, DictationPhase, DictationSession, ReadAloudSession, SettingsTab};
use crate::theme::{ShaleFocusRingExt as _, ShalePalette, UiFontScale, text_tooltip};
use crate::views::{ShaleRootView, keyed_focus_handle};

/// Microphone glyph. The default icon bundle does not include one.
const MICROPHONE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="3" width="6" height="11" rx="3"/><path d="M6 11a6 6 0 0 0 12 0"/><path d="M12 17v4"/><path d="M9 21h6"/></svg>"#;

/// Text fields of the Voice settings card.
pub(crate) struct VoiceInputs {
    transcription_endpoint: Entity<InputState>,
    transcription_model: Entity<InputState>,
    transcription_language: Entity<InputState>,
    speech_endpoint: Entity<InputState>,
    speech_model: Entity<InputState>,
    speech_voice: Entity<InputState>,
}

impl VoiceInputs {
    pub(crate) fn new(
        config: &VoiceConfig,
        window: &mut Window,
        cx: &mut Context<ShaleRootView>,
    ) -> Self {
        let mut field = |placeholder: &'static str, value: &str| {
            let value = value.to_owned();
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
            })
        };
        Self {
            transcription_endpoint: field(
                "https://api.openai.com/v1",
                &config.transcription_endpoint_url,
            ),
            transcription_model: field(DEFAULT_TRANSCRIPTION_MODEL, &config.transcription_model),
            transcription_language: field("Auto", &config.transcription_language),
            speech_endpoint: field("https://api.openai.com/v1", &config.speech_endpoint_url),
            speech_model: field(DEFAULT_SPEECH_MODEL, &config.speech_model),
            speech_voice: field(DEFAULT_SPEECH_VOICE, &config.speech_voice),
        }
    }

    /// Shows `config` in the fields, leaving fields that already match alone so
    /// the cursor does not jump.
    pub(crate) fn sync(
        &self,
        config: &VoiceConfig,
        window: &mut Window,
        cx: &mut Context<ShaleRootView>,
    ) {
        for (input, value) in [
            (
                &self.transcription_endpoint,
                &config.transcription_endpoint_url,
            ),
            (&self.transcription_model, &config.transcription_model),
            (&self.transcription_language, &config.transcription_language),
            (&self.speech_endpoint, &config.speech_endpoint_url),
            (&self.speech_model, &config.speech_model),
            (&self.speech_voice, &config.speech_voice),
        ] {
            if input.read(cx).value().as_ref() != value.as_str() {
                input.update(cx, |state, cx| state.set_value(value.clone(), window, cx));
            }
        }
    }

    fn endpoint(&self, capability: AudioCapability) -> &Entity<InputState> {
        match capability {
            AudioCapability::Transcription => &self.transcription_endpoint,
            AudioCapability::Speech => &self.speech_endpoint,
        }
    }

    fn model(&self, capability: AudioCapability) -> &Entity<InputState> {
        match capability {
            AudioCapability::Transcription => &self.transcription_model,
            AudioCapability::Speech => &self.speech_model,
        }
    }
}

impl ShaleRootView {
    /// Starts dictation, finishes the one that is recording, or drops the one
    /// that has not opened the microphone yet or is being transcribed.
    pub(crate) fn toggle_dictation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let local_network_only = self.state.local_network_only();
        if let Some(session) = &self.state.dictation {
            let session_id = session.session_id;
            match session.phase {
                DictationPhase::Recording | DictationPhase::Interrupted => {
                    self.emit_command(AppCommand::StopDictation {
                        session_id,
                        local_network_only,
                    });
                }
                DictationPhase::Starting | DictationPhase::Transcribing => {
                    self.emit_command(AppCommand::CancelDictation { session_id });
                }
            }
            return;
        }
        if self.state.mode != AppMode::Chat || self.state.quick_ask_open {
            // The transcript goes into the chat composer, so it must be in view.
            self.state.push_notification(
                NotificationLevel::Info,
                "Dictation",
                "Open a chat to dictate into its composer.",
            );
            cx.notify();
            return;
        }
        if !self.state.voice.can_transcribe() {
            self.state.push_notification(
                NotificationLevel::Info,
                "Set up dictation",
                "Choose where recordings are transcribed in the Voice section.",
            );
            self.state.settings_tab = SettingsTab::General;
            self.set_mode(AppMode::Settings, window, cx);
            return;
        }
        let session_id = VoiceSessionId::new();
        self.state.dictation = Some(DictationSession {
            session_id,
            phase: DictationPhase::Starting,
            discarded: false,
        });
        self.emit_command(AppCommand::StartDictation {
            session_id,
            local_network_only,
        });
        cx.notify();
    }

    /// Discards the running dictation. Returns `false` when there is none.
    pub(crate) fn cancel_dictation(&mut self) -> bool {
        let Some(session) = &mut self.state.dictation else {
            return false;
        };
        session.discarded = true;
        let session = *session;
        self.emit_command(AppCommand::CancelDictation {
            session_id: session.session_id,
        });
        true
    }

    /// Discards the running dictation when this window moves on to a chat other
    /// than the open one. `next` is `None` for a chat that does not exist yet.
    pub(crate) fn discard_dictation_when_leaving_chat(&mut self, next: Option<ConversationId>) {
        if next.is_none() || next != self.state.active_conversation_id() {
            self.cancel_dictation();
        }
    }

    /// Titlebar sign that the microphone is on. The composer button is hidden in
    /// Arena and Settings, and nobody should be recorded without seeing it.
    pub(crate) fn render_microphone_indicator(
        &self,
        icon_only: bool,
        cx: &mut Context<Self>,
    ) -> Option<Button> {
        let (text, label, tooltip) = match self.state.dictation?.phase {
            DictationPhase::Starting => (
                "Opening microphone",
                "Opening microphone. Cancel dictation",
                "Opening microphone. Click to cancel",
            ),
            DictationPhase::Recording => (
                "Recording",
                "Microphone is on. Stop dictation and transcribe",
                "The microphone is on. Click to transcribe, Esc to discard",
            ),
            DictationPhase::Interrupted => (
                "Recording stopped",
                "Recording stopped. Transcribe what was recorded",
                "The recording is kept. Click to transcribe it, Esc to discard",
            ),
            DictationPhase::Transcribing => return None,
        };
        Some(
            Button::new("titlebar-microphone")
                .danger()
                .xsmall()
                .icon(Icon::default().data(MICROPHONE_SVG))
                .when(!icon_only, |button| button.label(text))
                .accessibility_label(label)
                .tooltip(tooltip)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_dictation(window, cx);
                })),
        )
    }

    /// Inserts a transcript at the composer cursor. Sending stays with the user.
    pub(crate) fn insert_dictation(
        &mut self,
        transcript: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_input.update(cx, |input, cx| {
            let value = input.value();
            let before_cursor = value.get(..input.cursor()).unwrap_or(&value);
            let text = dictation_insertion(before_cursor, transcript);
            input.insert(text, window, cx);
        });
    }

    /// Reads a message aloud, or stops when it is the one being read.
    pub(crate) fn toggle_read_aloud(&mut self, message_id: MessageId, cx: &mut Context<Self>) {
        if let Some(reading) = &self.state.read_aloud
            && reading.message_id == message_id
        {
            self.emit_command(AppCommand::StopReadAloud {
                session_id: reading.session_id,
            });
            return;
        }
        let Some(content) = self
            .state
            .active_tree
            .as_ref()
            .and_then(|tree| tree.get(message_id))
            .map(|message| message.content.clone())
        else {
            return;
        };
        let session_id = VoiceSessionId::new();
        self.state.read_aloud = Some(ReadAloudSession {
            session_id,
            message_id,
        });
        self.emit_command(AppCommand::ReadAloud {
            session_id,
            message_id,
            content,
            local_network_only: self.state.local_network_only(),
        });
        cx.notify();
    }

    /// Reads the latest response aloud, or stops whatever is being read.
    pub(crate) fn toggle_read_last_response(&mut self, cx: &mut Context<Self>) {
        let message_id = match &self.state.read_aloud {
            Some(reading) => Some(reading.message_id),
            None => self.state.last_readable_response(),
        };
        match message_id {
            Some(message_id) => self.toggle_read_aloud(message_id, cx),
            None => {
                self.state.push_notification(
                    NotificationLevel::Info,
                    "Read aloud",
                    "There is no finished response to read yet.",
                );
                cx.notify();
            }
        }
    }

    /// Composer microphone button. It is a toggle for assistive technology, and
    /// its name says what pressing it does next.
    pub(crate) fn render_dictation_button(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let phase = self.state.dictation.as_ref().map(|session| session.phase);
        let shortcut = crate::actions::live_shortcut_label(cx, &crate::actions::ToggleDictation);
        let suffix = shortcut
            .as_deref()
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        let (label, tooltip) = match phase {
            None => ("Dictate message", format!("Dictate message{suffix}")),
            Some(DictationPhase::Starting) => (
                "Cancel dictation, opening microphone",
                "Opening microphone…".into(),
            ),
            Some(DictationPhase::Recording) => (
                "Stop dictation, recording",
                format!("Recording. Click to transcribe{suffix}, Esc to discard"),
            ),
            Some(DictationPhase::Interrupted) => (
                "Transcribe kept recording",
                format!("The recording is kept. Click to transcribe it{suffix}, Esc to discard"),
            ),
            Some(DictationPhase::Transcribing) => (
                "Cancel dictation, transcribing",
                "Transcribing… Click to cancel".into(),
            ),
        };
        let recording = phase == Some(DictationPhase::Recording);
        let color = match phase {
            None => p.muted_foreground,
            Some(DictationPhase::Recording) => p.danger,
            Some(_) => p.primary,
        };
        let icon = match phase {
            None | Some(DictationPhase::Starting | DictationPhase::Interrupted) => {
                Icon::default().data(MICROPHONE_SVG)
            }
            Some(DictationPhase::Recording) => Icon::new(IconName::Square),
            Some(DictationPhase::Transcribing) => Icon::new(IconName::LoaderCircle),
        };

        div()
            .id("composer-dictate-btn")
            .test_support()
            .role(Role::Button)
            .aria_label(label)
            .aria_toggled(if recording {
                Toggled::True
            } else {
                Toggled::False
            })
            .tooltip(text_tooltip(tooltip))
            .track_focus(&keyed_focus_handle("focus-composer-dictate", window, cx))
            .tab_index(0)
            .cursor_pointer()
            .tab_stop(true)
            .size(UiFontScale::from_app(cx).px(24.))
            .rounded_md()
            .border_1()
            .border_color(if phase.is_some() {
                color.opacity(0.5)
            } else {
                p.border_subtle
            })
            .when(phase.is_some(), |this| this.bg(color.opacity(0.12)))
            .hover(|s| s.bg(p.sidebar_hover))
            .active(|s| s.bg(p.elevated))
            .shale_focus_ring(p)
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .on_click(cx.listener(|this, _, window, cx| {
                this.toggle_dictation(window, cx);
            }))
            .child(icon.xsmall().text_color(color))
    }

    /// The fields of the Voice card, which are created with the General page.
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    fn voice_inputs(&self) -> &VoiceInputs {
        self.voice_inputs
            .as_ref()
            .expect("voice inputs are initialized when Settings → General is opened")
    }

    /// Copies the Voice fields into state and persists them.
    fn save_voice_settings(&mut self, cx: &mut Context<Self>) {
        let read = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let mut voice = VoiceConfig {
            transcription_endpoint_url: read(&self.voice_inputs().transcription_endpoint),
            transcription_model: read(&self.voice_inputs().transcription_model),
            transcription_language: read(&self.voice_inputs().transcription_language),
            speech_engine: self.state.voice.speech_engine,
            speech_endpoint_url: read(&self.voice_inputs().speech_endpoint),
            speech_model: read(&self.voice_inputs().speech_model),
            speech_voice: read(&self.voice_inputs().speech_voice),
        };
        voice.sanitize();
        self.state.voice = voice.clone();
        self.emit_command(AppCommand::SaveVoiceSettings { voice });
        cx.notify();
    }

    fn list_audio_models(&mut self, capability: AudioCapability, cx: &mut Context<Self>) {
        let endpoint_url = self
            .voice_inputs()
            .endpoint(capability)
            .read(cx)
            .value()
            .trim()
            .to_owned();
        self.emit_command(AppCommand::ListAudioModels {
            endpoint_url,
            capability,
        });
    }

    /// Voice section of Settings → General.
    pub(crate) fn render_voice_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let endpoint_speech = self.state.voice.speech_engine == SpeechEngine::Endpoint;
        let description = |text: &'static str| {
            div()
                .text_size(px(11.5))
                .text_color(p.muted_foreground)
                .child(text)
        };
        let heading = |text: &'static str| {
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.foreground)
                .child(text)
        };

        v_flex()
            .id("settings-voice-card")
            .test_support()
            .role(AccessRole::Group)
            .aria_label("Voice")
            .p(px(14.))
            .gap(px(10.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.foreground)
                    .child("Voice"),
            )
            .child(heading("Dictation"))
            .child(description(
                "Recordings are sent to this OpenAI-compatible endpoint (OpenAI, Groq, whisper.cpp) and then discarded. The API key comes from the provider with the same base URL.",
            ))
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.voice_inputs().transcription_endpoint)
                                .id("settings-voice-stt-endpoint")
                                .small()
                                .aria_label("Transcription endpoint URL"),
                        ),
                    )
                    .child(
                        div().w(px(180.)).child(
                            Input::new(&self.voice_inputs().transcription_model)
                                .id("settings-voice-stt-model")
                                .small()
                                .aria_label("Transcription model"),
                        ),
                    )
                    .child(
                        div().w(px(64.)).child(
                            Input::new(&self.voice_inputs().transcription_language)
                                .id("settings-voice-stt-language")
                                .small()
                                .aria_label("Dictation language code, empty to detect"),
                        ),
                    ),
            )
            .child(self.render_audio_model_picker(AudioCapability::Transcription, cx))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        v_flex()
                            .min_w_0()
                            .gap(px(2.))
                            .child(heading("Read aloud"))
                            .child(description(
                                "System voices work offline. A speech endpoint receives the text of each message you play.",
                            )),
                    )
                    .child(
                        Switch::new("settings-voice-tts-endpoint-toggle")
                            .small()
                            .checked(endpoint_speech)
                            .label("Use speech endpoint")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.state.voice.speech_engine = if *checked {
                                    SpeechEngine::Endpoint
                                } else {
                                    SpeechEngine::System
                                };
                                this.save_voice_settings(cx);
                            })),
                    ),
            )
            .when(endpoint_speech, |this| {
                this.child(
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(&self.voice_inputs().speech_endpoint)
                                    .id("settings-voice-tts-endpoint")
                                    .small()
                                    .aria_label("Speech endpoint URL"),
                            ),
                        )
                        .child(
                            div().w(px(180.)).child(
                                Input::new(&self.voice_inputs().speech_model)
                                    .id("settings-voice-tts-model")
                                    .small()
                                    .aria_label("Speech model"),
                            ),
                        )
                        .child(
                            div().w(px(90.)).child(
                                Input::new(&self.voice_inputs().speech_voice)
                                    .id("settings-voice-tts-voice")
                                    .small()
                                    .aria_label("Speech voice name"),
                            ),
                        ),
                )
                .child(self.render_audio_model_picker(AudioCapability::Speech, cx))
            })
            .child(
                h_flex().justify_end().child(
                    Button::new("settings-voice-save-btn")
                        .primary()
                        .small()
                        .label("Save voice settings")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.save_voice_settings(cx);
                            this.state.push_notification(
                                NotificationLevel::Success,
                                "Voice settings saved",
                                if this.state.voice.can_transcribe() {
                                    "Dictation is ready in the composer."
                                } else {
                                    "Dictation stays off until it has an endpoint."
                                },
                            );
                        })),
                ),
            )
    }

    /// "Find models" button followed by the audio models the endpoint listed.
    /// Choosing one fills the model field; nothing is saved until Save.
    fn render_audio_model_picker(
        &self,
        capability: AudioCapability,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (prefix, find_label) = match capability {
            AudioCapability::Transcription => ("stt", "Find transcription models"),
            AudioCapability::Speech => ("tts", "Find speech models"),
        };
        let has_endpoint = !self
            .voice_inputs()
            .endpoint(capability)
            .read(cx)
            .value()
            .trim()
            .is_empty();
        let models = self
            .state
            .audio_models
            .get(&capability)
            .cloned()
            .unwrap_or_default();

        h_flex()
            .gap(px(6.))
            .flex_wrap()
            .items_center()
            .child(
                Button::new(SharedString::from(format!("settings-voice-{prefix}-find")))
                    .outline()
                    .xsmall()
                    .label(find_label)
                    .disabled(!has_endpoint)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.list_audio_models(capability, cx);
                    })),
            )
            .children(models.into_iter().enumerate().map(|(ix, model)| {
                Button::new(SharedString::from(format!(
                    "settings-voice-{prefix}-model-{ix}"
                )))
                .ghost()
                .xsmall()
                .label(model.clone())
                .on_click(cx.listener(move |this, _, window, cx| {
                    let input = this.voice_inputs().model(capability).clone();
                    input.update(cx, |state, cx| state.set_value(model.clone(), window, cx));
                    cx.notify();
                }))
            }))
    }
}
