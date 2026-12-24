//! Folder settings dialog, and the line that shows what a chat has from its folder.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, SharedString, Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, FolderId, PresetId};

use crate::folder_setup::FolderEditor;
use crate::theme::{ShalePalette, popover_shadow, text_tooltip};
use crate::views::{ShaleRootView, keyed_focus_handle};

impl ShaleRootView {
    /// Returns the instructions [`TextareaState`] of the folder settings dialog.
    #[must_use]
    pub fn folder_instructions_input(&self) -> &Entity<TextareaState> {
        &self.folder_instructions_input
    }

    /// Saves a preset pick on the open chat if it replaces the one from its folder.
    pub(crate) fn save_preset_pick_on_folder_chat(&mut self, preset_id: PresetId) {
        if let Some(conversation_id) = self.state.pick_preset_over_folder(preset_id) {
            self.emit_command(AppCommand::SetConversationPreset {
                conversation_id,
                preset_id: Some(preset_id),
            });
        }
    }

    pub(crate) fn open_folder_editor(
        &mut self,
        folder_id: FolderId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(folder) = self.state.folders.iter().find(|f| f.id == folder_id) else {
            return;
        };
        let presets = &self.state.presets;
        self.state.folder_ui.editor = Some(FolderEditor {
            folder_id,
            default_preset_id: folder
                .default_preset_id
                .filter(|id| presets.iter().any(|preset| preset.id == *id)),
        });
        let instructions = folder.instructions.clone().unwrap_or_default();
        self.folder_instructions_input.update(cx, |input, cx| {
            input.set_value(instructions, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn close_folder_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.folder_ui.editor = None;
        self.sidebar_list_focus.focus(window, cx);
        cx.notify();
    }

    fn save_folder_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.state.folder_ui.editor else {
            return;
        };
        let text = self.folder_instructions_input.read(cx).value();
        let instructions = Some(text.trim().to_owned()).filter(|text| !text.is_empty());
        let folders = &mut self.state.folders;
        if let Some(folder) = folders.iter_mut().find(|f| f.id == editor.folder_id) {
            folder.instructions.clone_from(&instructions);
            folder.default_preset_id = editor.default_preset_id;
        }
        self.emit_command(AppCommand::SaveFolderSetup {
            folder_id: editor.folder_id,
            instructions,
            default_preset_id: editor.default_preset_id,
        });
        self.close_folder_editor(window, cx);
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

    /// One line naming what the open chat has from its folder, with a button if the user
    /// can change that. `None` for chats that have nothing to do with a folder setup.
    pub(crate) fn render_folder_setup_line(
        &self,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (text, action) = self.state.folder_setup_line()?;
        let p = ShalePalette::from_app(cx);
        let line = h_flex()
            .id(id)
            .test_support()
            .aria_label(text.clone())
            .w_full()
            .min_w_0()
            .px(px(10.))
            .py(px(3.))
            .gap(px(6.))
            .items_center()
            .text_size(px(11.))
            .text_color(p.muted_foreground)
            .tooltip(text_tooltip(text.clone()))
            .child(Icon::new(IconName::Folder).xsmall().flex_shrink_0())
            .child(div().min_w_0().flex_1().truncate().child(text))
            .when_some(action, |line, label| {
                line.child(
                    Button::new(SharedString::from(format!("{id}-action")))
                        .ghost()
                        .xsmall()
                        .label(label)
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_folder_setup(cx))),
                )
            });
        Some(line.into_any_element())
    }

    /// The same line for the Inspector, followed by the text of the instructions.
    pub(crate) fn render_folder_setup_details(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let line = self.render_folder_setup_line("inspector-folder-setup", cx)?;
        let p = ShalePalette::from_app(cx);
        let instructions = self.state.next_turn_instructions().folder_instructions;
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
                        .aria_label("Folder instructions used by this chat")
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

        let mut presets = h_flex().gap(px(4.)).flex_wrap();
        let choices = std::iter::once((None, "None".to_owned())).chain(
            self.state
                .presets
                .iter()
                .map(|preset| (Some(preset.id), preset.name.clone())),
        );
        for (idx, (preset_id, label)) in choices.enumerate() {
            let button = Button::new(SharedString::from(format!("folder-editor-preset-{idx}")))
                .xsmall()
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
                        Textarea::new(&self.folder_instructions_input)
                            .aria_label("Folder instructions"),
                    )
                    .child(heading("Default preset"))
                    .child(presets)
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child(
                                "Applies to chats started in this folder or moved into it. Chats \
                                 that are already here keep what they have until you choose \
                                 \"Use current\" in them. The text is sent to the provider of each \
                                 chat.",
                            ),
                    )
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
                                    .label("Save")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_folder_editor(window, cx);
                                    })),
                            ),
                    ),
            )
    }
}

/// The "new chat" and "settings" buttons of a sidebar folder row, shown on hover.
pub(crate) fn render_folder_row_buttons(
    view: &Entity<ShaleRootView>,
    f_idx: usize,
    folder_id: FolderId,
    group: &SharedString,
    window: &mut Window,
    cx: &mut App,
) -> [AnyElement; 2] {
    let p = ShalePalette::from_app(cx);
    let mut button =
        |action: &str,
         label: String,
         icon: IconName,
         on_click: Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>| {
            let id = SharedString::from(format!("sidebar-folder-{action}-{f_idx}"));
            // Keyed by folder, so focus does not jump to another folder when the order changes.
            let focus_id = SharedString::from(format!("focus-sidebar-folder-{action}-{folder_id}"));
            let focus = keyed_focus_handle(focus_id, window, cx);
            div()
                .id(id)
                .test_support()
                .aria_label(label.clone())
                .tooltip(text_tooltip(label))
                .track_focus(&focus)
                .tab_index(0)
                .tab_stop(true)
                .cursor_pointer()
                .w(px(16.))
                .h(px(16.))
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
    [
        button(
            "new-chat",
            format!("New chat in folder {f_idx}"),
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
            format!("Settings of folder {f_idx}"),
            IconName::Settings2,
            Box::new(move |_, window, cx| {
                cx.stop_propagation();
                view_edit.update(cx, |this, cx| {
                    this.open_folder_editor(folder_id, window, cx);
                });
            }),
        ),
    ]
}
