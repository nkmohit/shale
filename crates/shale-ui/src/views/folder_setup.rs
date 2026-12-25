//! Folder settings dialog, and the line that shows what a chat has from its folder.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Pixels, SharedString, Styled as _, Window, div, prelude::*,
    px,
};
use shale_core::{
    AppCommand, FolderId, FolderSaveOutcome, FolderSettings, NotificationLevel, PresetId,
};

use crate::folder_setup::{FolderEditor, FolderSetupAction};
use crate::theme::{ShalePalette, UiFontScale, popover_shadow, text_tooltip};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::composer::BANNER_TEXT_MIN_WIDTH;
use crate::views::{ShaleRootView, keyed_focus_handle};

type ButtonClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

impl ShaleRootView {
    /// Returns the instructions [`TextareaState`] of the folder settings dialog.
    #[must_use]
    #[expect(clippy::expect_used, reason = "the message says what creates it")]
    pub fn folder_instructions_input(&self) -> &Entity<TextareaState> {
        self.folder_instructions_input
            .as_ref()
            .expect("folder_instructions_input is initialized when the folder dialog is opened")
    }

    /// Saves a preset pick: on the open chat if it replaces the preset from its folder,
    /// otherwise as the workspace preset.
    pub(crate) fn save_preset_pick(&mut self, preset_id: PresetId) {
        self.bind_active_conversation();
        if self.state.chat_with_own_preset(preset_id).is_none() {
            self.persist_preferences();
            self.emit_command(AppCommand::SelectPreset { preset_id });
        }
    }

    /// Returns `true`, and says why, if the preset of the open chat was removed. The caller
    /// must then send nothing and keep what the user typed.
    pub(crate) fn refuse_missing_preset(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(reason) = self.state.missing_preset_reason() else {
            return false;
        };
        self.state.push_notification(
            NotificationLevel::Warning,
            "Choose a Preset",
            format!("{reason}, so nothing was sent. Choose a preset, or use the chat without one."),
        );
        cx.notify();
        true
    }

    pub(crate) fn open_folder_editor(
        &mut self,
        folder_id: FolderId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.capture_dialog_overlay_origin(window, cx);
        let Some(folder) = self.state.folders.iter().find(|f| f.id == folder_id) else {
            return;
        };
        self.state.folder_ui.editor = Some(FolderEditor {
            folder_id,
            default_preset_id: folder.default_preset_id,
            loaded: FolderSettings::of(folder),
            saving: None,
            changed_elsewhere: false,
            confirms_discard: false,
        });
        let instructions = folder.instructions.clone().unwrap_or_default();
        let input = self.ensure_folder_instructions_input(window, cx);
        input.update(cx, |input, cx| {
            input.set_value(instructions, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn close_folder_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.folder_ui.editor = None;
        self.restore_dialog_overlay_origin(window, cx);
        cx.notify();
    }

    /// Whether the folder dialog takes Escape. The global shortcut can open Quick Ask above it.
    pub(crate) fn is_folder_editor_on_top(&self) -> bool {
        self.state.folder_ui.editor.is_some() && !self.state.quick_ask_open
    }

    /// The settings as they are in the open dialog.
    fn edited_folder_settings(&self, cx: &App) -> Option<FolderSettings> {
        let editor = self.state.folder_ui.editor.as_ref()?;
        let text = self.folder_instructions_input.as_ref()?.read(cx).value();
        Some(FolderSettings::new(Some(&text), editor.default_preset_id))
    }

    /// Handles Escape: closes the dialog if nothing would be lost, and asks otherwise. A
    /// second Escape returns to the dialog.
    pub(crate) fn dismiss_folder_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let edited = self.edited_folder_settings(cx);
        let Some(editor) = &self.state.folder_ui.editor else {
            return;
        };
        let ask = !editor.confirms_discard;
        if edited.as_ref() == Some(&editor.loaded) {
            self.close_folder_editor(window, cx);
        } else {
            self.set_discard_question(ask, window, cx);
        }
    }

    fn set_discard_question(&mut self, ask: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = &mut self.state.folder_ui.editor {
            editor.confirms_discard = ask;
        }
        if !ask {
            self.ensure_folder_instructions_input(window, cx)
                .update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
    }

    /// Asks the engine to save the dialog, which stays open until the engine has done so.
    fn save_folder_editor(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = self.edited_folder_settings(cx) else {
            return;
        };
        let window_id = self.state.window_id;
        let folder_ui = &mut self.state.folder_ui;
        let Some(editor) = folder_ui.editor.as_mut().filter(|e| e.saving.is_none()) else {
            return;
        };
        folder_ui.last_save_request += 1;
        let request_id = folder_ui.last_save_request;
        editor.saving = Some((request_id, settings.clone()));
        editor.confirms_discard = false;
        let command = AppCommand::SaveFolderSetup {
            window_id,
            request_id,
            folder_id: editor.folder_id,
            loaded: editor.loaded.clone(),
            settings,
        };
        self.emit_command(command);
        cx.notify();
    }

    /// Closes the dialog if its save succeeded. Otherwise the text stays in the dialog.
    pub(crate) fn finish_folder_save(
        &mut self,
        request_id: u64,
        outcome: FolderSaveOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let edited = self.edited_folder_settings(cx);
        let Some(editor) = &mut self.state.folder_ui.editor else {
            return;
        };
        // The dialog may have been closed and opened again since.
        let Some((_, saved)) = editor.saving.take_if(|(id, _)| *id == request_id) else {
            return;
        };
        match outcome {
            FolderSaveOutcome::Saved => {
                let is_current = edited.as_ref() == Some(&saved);
                editor.loaded = saved;
                editor.changed_elsewhere = false;
                // What was typed during the save is not saved yet.
                if is_current {
                    self.close_folder_editor(window, cx);
                }
            }
            FolderSaveOutcome::ChangedMeanwhile { current } => {
                editor.loaded = current;
                editor.changed_elsewhere = true;
            }
            // The engine has sent a notification with the reason.
            FolderSaveOutcome::Failed => {}
        }
        cx.notify();
    }

    /// Replaces the edits by the settings that another window has saved.
    fn load_other_folder_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.state.folder_ui.editor else {
            return;
        };
        editor.default_preset_id = editor.loaded.default_preset_id;
        editor.changed_elsewhere = false;
        editor.confirms_discard = false;
        let instructions = editor.loaded.instructions.clone().unwrap_or_default();
        let input = self.ensure_folder_instructions_input(window, cx);
        input.update(cx, |input, cx| {
            input.set_value(instructions, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Takes over the current setup of the folder the open chat is in. If that folder is
    /// gone, the chat stops using what it kept from it.
    fn refresh_folder_setup(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.state.active_tree.as_ref().map(|t| t.conversation()) else {
            return;
        };
        let folder_id = chat
            .folder_id
            .filter(|id| self.state.folders.iter().any(|folder| folder.id == *id));
        self.emit_command(AppCommand::MoveConversationToFolder {
            conversation_id: chat.id,
            folder_id,
        });
        cx.notify();
    }

    fn run_folder_setup_action(
        &mut self,
        action: FolderSetupAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat_id = self.state.active_tree.as_ref().map(|t| t.conversation().id);
        match action {
            FolderSetupAction::UseCurrent
            | FolderSetupAction::UseFolder
            | FolderSetupAction::Drop => self.refresh_folder_setup(cx),
            FolderSetupAction::AcceptImported(shown) => {
                if let Some(conversation_id) = chat_id {
                    self.emit_command(AppCommand::AcceptImportedFolderSetup {
                        conversation_id,
                        shown,
                    });
                }
            }
            FolderSetupAction::ChoosePreset => {
                let choosing = &mut self.state.folder_ui.choosing_preset;
                *choosing = if *choosing == chat_id { None } else { chat_id };
            }
            FolderSetupAction::UseWithoutPreset => {
                self.state.use_chat_without_preset();
                self.sync_model_param_widgets(window, cx);
                self.bind_active_conversation();
            }
        }
        cx.notify();
    }

    /// The presets to choose from, while the user replaces a removed one.
    fn render_preset_choices(&self, id: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let mut row = h_flex().px(px(10.)).pb(px(4.)).gap(px(4.)).flex_wrap();
        for (idx, preset) in self.state.presets.iter().enumerate() {
            let preset = preset.clone();
            row = row.child(
                Button::new(SharedString::from(format!("{id}-preset-{idx}")))
                    .outline()
                    .xsmall()
                    .label(preset.name.clone())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_preset_and_sync(&preset, window, cx);
                        cx.notify();
                    })),
            );
        }
        row.into_any_element()
    }

    /// One line naming what the open chat has from its folder, with buttons if the user
    /// can change that. `None` for chats that have nothing to do with a folder setup.
    pub(crate) fn render_folder_setup_line(
        &self,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let setup = self.state.folder_setup_line()?;
        let text = setup.text;
        let p = ShalePalette::from_app(cx);
        let ui = UiFontScale::from_app(cx);
        let mut line = h_flex()
            .id(id)
            .test_support()
            .role(AccessRole::Group)
            .aria_label("Folder settings of this chat")
            .w_full()
            .min_w_0()
            .px(px(10.))
            .py(px(3.))
            .gap(px(6.))
            .items_center()
            .flex_shrink_0()
            .flex_wrap()
            .text_size(ui.px(11.))
            .text_color(if setup.blocks_sending {
                p.foreground
            } else {
                p.muted_foreground
            })
            .tooltip(text_tooltip(text.clone()))
            .child(Icon::new(IconName::Folder).xsmall().flex_shrink_0())
            .child(
                div()
                    .id(SharedString::from(format!("{id}-text")))
                    .test_support()
                    .a11y_static_text(text.clone())
                    .min_w(ui.px(BANNER_TEXT_MIN_WIDTH))
                    .flex_1()
                    .when(!setup.shows_full_text, |text| text.truncate())
                    .child(text),
            );
        for (idx, (action, label)) in setup.actions.into_iter().enumerate() {
            let button_id = match idx {
                0 => format!("{id}-action"),
                _ => format!("{id}-action-{idx}"),
            };
            let mut button = Button::new(SharedString::from(button_id))
                .xsmall()
                .label(label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.run_folder_setup_action(action, window, cx);
                }));
            button = if setup.blocks_sending {
                button.outline()
            } else {
                button.ghost()
            };
            if matches!(
                action,
                FolderSetupAction::UseCurrent | FolderSetupAction::UseFolder
            ) {
                button = button.tooltip(
                    "Uses the folder's current instructions and preset from the next reply on. \
                     This also replaces a preset you picked in this chat.",
                );
            } else if matches!(action, FolderSetupAction::AcceptImported(_)) {
                button = button.tooltip(
                    "Uses what this line names from the next reply on. The Inspector shows the \
                     text of the instructions.",
                );
            }
            line = line.child(button);
        }
        let chat = self.state.active_tree.as_ref()?.conversation().id;
        let is_choosing =
            setup.blocks_sending && self.state.folder_ui.choosing_preset == Some(chat);
        Some(
            v_flex()
                .w_full()
                .child(line)
                .when(is_choosing, |lines| {
                    lines.child(self.render_preset_choices(id, cx))
                })
                .into_any_element(),
        )
    }

    /// The same line for the Inspector, followed by the text of the instructions.
    pub(crate) fn render_folder_setup_details(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let line = self.render_folder_setup_line("inspector-folder-setup", cx)?;
        let p = ShalePalette::from_app(cx);
        // Also shown while an imported copy is not in use, so that it can be judged first.
        let context = self.state.active_tree.as_ref()?.conversation();
        let context = context.folder_context.as_ref();
        let is_used = context.is_some_and(|context| !context.imported);
        let instructions = context.and_then(|context| context.instructions.as_deref());
        let details = v_flex()
            .w_full()
            .rounded(px(6.))
            .bg(p.muted)
            .border_1()
            .border_color(p.border_subtle)
            .overflow_hidden()
            .child(line)
            .when_some(instructions.map(str::to_owned), |details, text| {
                details.child(
                    div()
                        .id("inspector-folder-instructions")
                        .test_support()
                        .role(AccessRole::Group)
                        .aria_label(if is_used {
                            "Folder instructions used by this chat"
                        } else {
                            "Imported folder instructions, not used by this chat"
                        })
                        .max_h(px(120.))
                        .overflow_y_scroll()
                        .px(px(10.))
                        .pb(px(6.))
                        .text_size(px(11.))
                        .text_color(p.foreground)
                        .child(text),
                )
            });
        Some(details.into_any_element())
    }

    pub(crate) fn render_folder_editor(
        &self,
        editor: FolderEditor,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let folder = self
            .state
            .folders
            .iter()
            .find(|folder| folder.id == editor.folder_id);
        let name = folder.map_or_else(String::new, |folder| folder.name.clone());
        let heading = |text: &'static str| {
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.foreground)
                .child(text)
        };

        let mut presets = h_flex()
            .id("folder-editor-presets")
            .role(AccessRole::RadioGroup)
            .aria_label("Default preset")
            .gap(px(4.))
            .flex_wrap();
        let is_known = |id: &PresetId| self.state.presets.iter().any(|preset| preset.id == *id);
        // Without this entry the dialog would claim that the folder has no preset.
        let deleted = editor.default_preset_id.filter(|id| !is_known(id));
        let choices = std::iter::once((None, "None".to_owned()))
            .chain(
                self.state
                    .presets
                    .iter()
                    .map(|preset| (Some(preset.id), preset.name.clone())),
            )
            .chain(deleted.map(|id| (Some(id), "Deleted preset".to_owned())));
        for (idx, (preset_id, label)) in choices.enumerate() {
            let button = Button::new(SharedString::from(format!("folder-editor-preset-{idx}")))
                .xsmall()
                .role(AccessRole::RadioButton)
                .toggled(editor.default_preset_id == preset_id)
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(editor) = &mut this.state.folder_ui.editor {
                        editor.default_preset_id = preset_id;
                    }
                    cx.notify();
                }));
            presets = presets.child(if editor.default_preset_id == preset_id {
                button.primary()
            } else {
                button.outline()
            });
        }

        div()
            .id("shale-folder-editor")
            .test_support()
            .role(AccessRole::Dialog)
            .aria_label(format!("Settings of folder {name}"))
            .absolute()
            .inset_0()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(88.))
            // Clicks must not reach the workspace. They do not close the dialog either,
            // because that would discard typed text.
            .occlude()
            .child(
                v_flex()
                    .id("folder-editor-card")
                    .w_full()
                    .max_w(px(560.))
                    .mx(px(16.))
                    .p(px(16.))
                    .gap(px(10.))
                    .rounded(px(12.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shadow(popover_shadow(p))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .truncate()
                            .child(format!("Folder {name}")),
                    )
                    .child(heading("Instructions"))
                    .child(
                        Textarea::new(self.folder_instructions_input())
                            .aria_label("Folder instructions"),
                    )
                    .child(heading("Default preset"))
                    .child(presets)
                    .child(heading("Parent folder"))
                    .child({
                        let current_folder_id = editor.folder_id;
                        let current_parent = self
                            .state
                            .folders
                            .iter()
                            .find(|f| f.id == current_folder_id)
                            .and_then(|f| f.parent_id);
                        let mut parent_row = h_flex().gap(px(6.)).flex_wrap().items_center().child(
                            Button::new("folder-editor-parent-none")
                                .outline()
                                .xsmall()
                                .when(current_parent.is_none(), |b| b.primary())
                                .label("Top level")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(f) = this
                                        .state
                                        .folders
                                        .iter_mut()
                                        .find(|f| f.id == current_folder_id)
                                    {
                                        f.parent_id = None;
                                    }
                                    this.state.bump_sidebar_generation();
                                    this.emit_command(AppCommand::MoveFolder {
                                        folder_id: current_folder_id,
                                        parent_id: None,
                                    });
                                    cx.notify();
                                })),
                        );
                        for (idx, candidate) in self.state.folders.iter().enumerate() {
                            if candidate.id == current_folder_id
                                || (current_parent != Some(candidate.id)
                                    && !self
                                        .state
                                        .can_nest_folder(current_folder_id, Some(candidate.id)))
                            {
                                continue;
                            }
                            let cid = candidate.id;
                            let is_selected = current_parent == Some(cid);
                            parent_row =
                                parent_row.child(
                                    Button::new(SharedString::from(format!(
                                        "folder-editor-parent-{idx}"
                                    )))
                                    .outline()
                                    .xsmall()
                                    .when(is_selected, |b| b.primary())
                                    .icon(IconName::Folder)
                                    .label(candidate.name.clone())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !this.state.can_nest_folder(current_folder_id, Some(cid))
                                        {
                                            return;
                                        }
                                        if let Some(f) = this
                                            .state
                                            .folders
                                            .iter_mut()
                                            .find(|f| f.id == current_folder_id)
                                        {
                                            f.parent_id = Some(cid);
                                        }
                                        this.state.collapsed_folders.remove(&cid);
                                        this.state.bump_sidebar_generation();
                                        this.emit_command(AppCommand::MoveFolder {
                                            folder_id: current_folder_id,
                                            parent_id: Some(cid),
                                        });
                                        cx.notify();
                                    })),
                                );
                        }
                        parent_row
                    })
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child(
                                "Applies to chats started in this folder or moved into it. Chats \
                                 that are already here keep what they have until you choose \
                                 \"Use current\" in them. That covers the text and which preset is \
                                 used: if you edit the preset itself, all chats that use it \
                                 change. The text is sent to the provider of each chat.",
                            ),
                    )
                    .when(editor.confirms_discard, |card| {
                        card.child(
                            h_flex()
                                .id("folder-editor-discard-question")
                                .test_support()
                                .role(AccessRole::Group)
                                .aria_label("Discard your changes?")
                                .gap(px(6.))
                                .items_center()
                                .text_size(px(12.))
                                .text_color(p.foreground)
                                .child(div().flex_1().child("Discard your changes?"))
                                .child(
                                    Button::new("folder-editor-keep-editing")
                                        .outline()
                                        .small()
                                        .label("Keep editing")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.set_discard_question(false, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("folder-editor-discard")
                                        .danger()
                                        .small()
                                        .label("Discard")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_folder_editor(window, cx);
                                        })),
                                ),
                        )
                    })
                    .when(editor.changed_elsewhere, |card| {
                        let text = "Not saved: another window changed this folder while you were \
                                    editing. \"Replace\" overwrites its version with yours. \
                                    \"Load other version\" discards your changes.";
                        card.child(
                            h_flex()
                                .id("folder-editor-changed-elsewhere")
                                .test_support()
                                .role(AccessRole::Group)
                                .aria_label("Folder changed elsewhere")
                                .gap(px(6.))
                                .items_center()
                                .text_size(px(12.))
                                .text_color(p.foreground)
                                .child(
                                    div()
                                        .id("folder-editor-changed-elsewhere-text")
                                        .test_support()
                                        .a11y_static_text(text)
                                        .flex_1()
                                        .min_w_0()
                                        .child(text),
                                )
                                .child(
                                    Button::new("folder-editor-load-other")
                                        .outline()
                                        .small()
                                        .label("Load other version")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.load_other_folder_settings(window, cx);
                                        })),
                                ),
                        )
                    })
                    .child(
                        h_flex()
                            .justify_end()
                            .gap(px(6.))
                            .child(
                                Button::new("folder-editor-cancel")
                                    .ghost()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_folder_editor(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("folder-editor-save")
                                    .primary()
                                    .small()
                                    .label(if editor.changed_elsewhere {
                                        "Replace"
                                    } else {
                                        "Save"
                                    })
                                    .disabled(editor.saving.is_some())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_folder_editor(cx);
                                    })),
                            ),
                    )
                    .focus_trap("folder-editor-card", &self.dialog_overlay_focus),
            )
    }
}

/// The "new chat" and "settings" buttons of a sidebar folder row, shown on hover.
pub(crate) fn render_folder_row_buttons(
    view: &Entity<ShaleRootView>,
    f_idx: usize,
    (folder_id, folder_name): (FolderId, &str),
    group: &SharedString,
    size: Pixels,
    window: &mut Window,
    cx: &mut App,
) -> ([AnyElement; 2], bool) {
    let p = ShalePalette::from_app(cx);
    let mut has_focus = false;
    let mut button = |action: &str, label: String, icon: IconName, on_click: ButtonClickHandler| {
        let id = SharedString::from(format!("sidebar-folder-{action}-{f_idx}"));
        // Keyed by folder, so focus does not jump to another folder when the order changes.
        let focus_id = SharedString::from(format!("focus-sidebar-folder-{action}-{folder_id}"));
        let focus = keyed_focus_handle(focus_id, window, cx);
        has_focus |= focus.is_focused(window);
        div()
            .id(id)
            .test_support()
            .role(AccessRole::Button)
            .aria_label(label.clone())
            .tooltip(text_tooltip(label))
            .track_focus(&focus)
            .tab_index(0)
            .tab_stop(true)
            .cursor_pointer()
            .w(size)
            .h(size)
            .rounded(px(4.))
            .flex()
            .items_center()
            .justify_center()
            .opacity(0.0)
            .group_hover(group.clone(), |s| s.opacity(1.0))
            .hover(|s| s.bg(p.elevated))
            .focus_visible(|s| s.opacity(1.0).border_1().border_color(p.primary))
            .on_click(on_click)
            .child(Icon::new(icon).xsmall().text_color(p.muted_foreground))
            .into_any_element()
    };
    let (view_new, view_edit) = (view.clone(), view.clone());
    let buttons = [
        button(
            "new-chat",
            format!("New chat in folder {folder_name}"),
            IconName::Plus,
            Box::new(move |_, window, cx| {
                cx.stop_propagation();
                view_new.update(cx, |this, cx| {
                    this.create_new_chat_in(Some(folder_id), window, cx);
                });
            }),
        ),
        button(
            "settings",
            format!("Settings of folder {folder_name}"),
            IconName::Settings2,
            Box::new(move |_, window, cx| {
                cx.stop_propagation();
                view_edit.update(cx, |this, cx| {
                    this.open_folder_editor(folder_id, window, cx);
                });
            }),
        ),
    ];
    (buttons, has_focus)
}
