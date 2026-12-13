//! Modal overlays: Command Palette (`Cmd/Ctrl-K`) and Global FTS5 Search (`Cmd/Ctrl-Shift-F`).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, box_shadow, h_flex, v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div, prelude::*, px, rgba,
};
use shale_core::{AppCommand, Role};

use crate::state::{AppMode, SettingsTab, relative_time_short};
use crate::theme::{ShalePalette, kbd_chip, platform_shortcut};
use crate::views::ShaleRootView;

#[derive(Clone)]
struct PaletteEntry {
    group: &'static str,
    icon: IconName,
    label: String,
    subtitle: Option<String>,
    shortcut: Option<&'static str>,
    action: PaletteAction,
}

#[derive(Clone)]
enum PaletteAction {
    NewChat,
    OpenArena,
    OpenQuickAsk,
    OpenGlobalSearch,
    OpenSettings(SettingsTab),
    ToggleSidebar,
    ToggleInspector,
    SetThemeDark(bool),
    SelectConversation(shale_core::ConversationId),
    SelectModel(shale_core::ProviderKind, String),
    SelectPreset(shale_core::PresetId),
}

impl ShaleRootView {
    pub(crate) fn render_command_palette(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let backdrop: gpui_kit::Hsla = if p.is_dark {
            rgba(0x00_00_00_8C).into()
        } else {
            rgba(0x0F_10_13_40).into()
        };
        let query = self.palette_input.read(cx).value().trim().to_lowercase();
        let selected_idx = self.state.command_palette_selected;

        let mut entries = vec![
            PaletteEntry {
                group: "SUGGESTED",
                icon: IconName::Plus,
                label: "New chat".into(),
                subtitle: Some("Start a fresh branched conversation".into()),
                shortcut: Some(platform_shortcut("⌘N", "Ctrl+N")),
                action: PaletteAction::NewChat,
            },
            PaletteEntry {
                group: "SUGGESTED",
                icon: IconName::LayoutDashboard,
                label: "Open 4-Model Arena".into(),
                subtitle: Some("Compare Claude, GPT, Gemini, and Ollama side-by-side".into()),
                shortcut: Some(platform_shortcut("⌘⇧A", "Ctrl+Shift+A")),
                action: PaletteAction::OpenArena,
            },
            PaletteEntry {
                group: "SUGGESTED",
                icon: IconName::Search,
                label: "Search all conversations (FTS5)".into(),
                subtitle: Some("Instant full-text search across SQLite".into()),
                shortcut: Some(platform_shortcut("⌘⇧F", "Ctrl+Shift+F")),
                action: PaletteAction::OpenGlobalSearch,
            },
            PaletteEntry {
                group: "ACTIONS",
                icon: IconName::SquareTerminal,
                label: "Open Quick Ask".into(),
                subtitle: Some("Spotlight floating prompt".into()),
                shortcut: Some(platform_shortcut("⌘⇧Space", "Ctrl+Shift+Space")),
                action: PaletteAction::OpenQuickAsk,
            },
            PaletteEntry {
                group: "ACTIONS",
                icon: IconName::PanelLeft,
                label: "Toggle Sidebar".into(),
                subtitle: None,
                shortcut: Some(platform_shortcut("⌘B", "Ctrl+B")),
                action: PaletteAction::ToggleSidebar,
            },
            PaletteEntry {
                group: "ACTIONS",
                icon: IconName::PanelRight,
                label: "Toggle Inspector".into(),
                subtitle: None,
                shortcut: Some(platform_shortcut("⌘I", "Ctrl+I")),
                action: PaletteAction::ToggleInspector,
            },
            PaletteEntry {
                group: "ACTIONS",
                icon: IconName::Settings,
                label: "Usage & Cost Analytics".into(),
                subtitle: Some("Per-model token breakdown & spend".into()),
                shortcut: Some(platform_shortcut("⌘,", "Ctrl+,")),
                action: PaletteAction::OpenSettings(SettingsTab::UsageCost),
            },
        ];

        for conv in self.state.conversations.iter().take(3) {
            entries.push(PaletteEntry {
                group: "CONVERSATIONS",
                icon: IconName::FileText,
                label: conv.title.clone(),
                subtitle: Some(relative_time_short(conv.updated_at)),
                shortcut: None,
                action: PaletteAction::SelectConversation(conv.id),
            });
        }

        for model in self.state.models.iter().take(3) {
            entries.push(PaletteEntry {
                group: "MODELS",
                icon: IconName::Bot,
                label: format!("Model: {}", model.display_name),
                subtitle: Some(model.provider_kind.display_name().into()),
                shortcut: None,
                action: PaletteAction::SelectModel(model.provider_kind, model.id.clone()),
            });
        }

        for preset in self.state.presets.iter().take(3) {
            entries.push(PaletteEntry {
                group: "PRESETS",
                icon: IconName::Cpu,
                label: format!("Preset: {}", preset.name),
                subtitle: Some(preset.description.clone()),
                shortcut: None,
                action: PaletteAction::SelectPreset(preset.id),
            });
        }

        entries.push(PaletteEntry {
            group: "THEMES",
            icon: IconName::Moon,
            label: "Theme: Shale Dark".into(),
            subtitle: Some("Cool stone + Shale Indigo".into()),
            shortcut: None,
            action: PaletteAction::SetThemeDark(true),
        });
        entries.push(PaletteEntry {
            group: "THEMES",
            icon: IconName::Sun,
            label: "Theme: Shale Light".into(),
            subtitle: Some("Warm paper stone".into()),
            shortcut: None,
            action: PaletteAction::SetThemeDark(false),
        });

        let filtered: Vec<PaletteEntry> = entries
            .into_iter()
            .filter(|e| {
                query.is_empty()
                    || e.label.to_lowercase().contains(&query)
                    || e.group.to_lowercase().contains(&query)
                    || e.subtitle
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&query))
            })
            .take(10)
            .collect();

        let mut list = v_flex().w_full().py(px(6.));
        let mut last_group: Option<&'static str> = None;

        for (idx, entry) in filtered.into_iter().enumerate() {
            if last_group != Some(entry.group) {
                last_group = Some(entry.group);
                list = list.child(
                    div()
                        .px(px(14.))
                        .pt(if idx == 0 { px(4.) } else { px(10.) })
                        .pb(px(4.))
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.tertiary)
                        .child(entry.group),
                );
            }
            let is_selected = idx == selected_idx;
            let action = entry.action.clone();
            list = list.child(
                div()
                    .id(("palette-row", idx))
                    .relative()
                    .cursor_pointer()
                    .h(px(36.))
                    .mx(px(6.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .when(is_selected, |this| this.bg(p.elevated))
                    .hover(|s| s.bg(p.sidebar_hover))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.run_palette_action(action.clone(), window, cx);
                    }))
                    .when(is_selected, |this| {
                        this.child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px(8.))
                                .w(px(2.))
                                .h(px(20.))
                                .rounded_full()
                                .bg(p.primary),
                        )
                    })
                    .child(
                        h_flex()
                            .gap(px(9.))
                            .items_center()
                            .min_w_0()
                            .flex_1()
                            .child(Icon::new(entry.icon).small().text_color(if is_selected {
                                p.primary
                            } else {
                                p.muted_foreground
                            }))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(if is_selected {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(p.foreground)
                                    .truncate()
                                    .child(entry.label),
                            )
                            .when_some(entry.subtitle, |this, sub| {
                                this.child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(p.tertiary)
                                        .truncate()
                                        .child(sub),
                                )
                            }),
                    )
                    .when_some(entry.shortcut, |this, sc| this.child(kbd_chip(sc, cx))),
            );
        }

        div()
            .id("shale-command-palette")
            .test_support()
            .aria_label("Command palette")
            .absolute()
            .inset_0()
            .bg(backdrop)
            .flex()
            .justify_center()
            .items_start()
            .pt(px(100.))
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.state.command_palette_open = false;
                    cx.notify();
                }),
            )
            .child(
                v_flex()
                    .id("palette-modal-card")
                    .w(px(620.))
                    .rounded(px(12.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shadow(vec![box_shadow(
                        0.,
                        24.,
                        64.,
                        0.,
                        rgba(0x00_00_00_78).into(),
                    )])
                    .overflow_hidden()
                    .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex()
                            .h(px(48.))
                            .px(px(14.))
                            .gap(px(10.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .child(
                                Icon::new(IconName::Search)
                                    .small()
                                    .text_color(p.muted_foreground),
                            )
                            .child(
                                div().flex_1().child(
                                    Input::new(&self.palette_input)
                                        .id("palette-search-input")
                                        .appearance(false)
                                        .aria_label("Type a command or search"),
                                ),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(
                        div().max_h(px(390.)).w_full().overflow_hidden().child(
                            v_flex()
                                .id("palette-results-scroll")
                                .max_h(px(390.))
                                .overflow_y_scrollbar()
                                .child(list),
                        ),
                    )
                    .child(
                        h_flex()
                            .h(px(32.))
                            .px(px(14.))
                            .bg(p.surface)
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(kbd_chip("↑↓", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(p.tertiary)
                                            .child("navigate"),
                                    )
                                    .child(kbd_chip("↵", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(p.tertiary)
                                            .child("run"),
                                    )
                                    .child(kbd_chip("Esc", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(p.tertiary)
                                            .child("close"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(p.tertiary)
                                    .child("Shale Command Palette"),
                            ),
                    ),
            )
    }

    pub(crate) fn render_global_search(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let backdrop: gpui_kit::Hsla = if p.is_dark {
            rgba(0x00_00_00_8C).into()
        } else {
            rgba(0x0F_10_13_40).into()
        };
        let role_filter = self.state.global_search_role_filter;
        let elapsed_ms = self.state.search_elapsed_ms;
        let hits: Vec<_> = self
            .state
            .search_hits
            .iter()
            .filter(|h| role_filter.is_none_or(|r| h.role == r))
            .cloned()
            .collect();

        let filter_pill = |label: &'static str, target: Option<Role>, cx: &mut Context<Self>| {
            let active = role_filter == target;
            div()
                .id(gpui_kit::SharedString::from(format!(
                    "search-filter-{label}"
                )))
                .cursor_pointer()
                .h(px(22.))
                .px(px(8.))
                .rounded_full()
                .border_1()
                .when(active, |this| {
                    this.bg(p.primary.opacity(0.14))
                        .border_color(p.primary.opacity(0.45))
                        .text_color(p.primary)
                })
                .when(!active, |this| {
                    this.bg(p.elevated)
                        .border_color(p.border_subtle)
                        .text_color(p.muted_foreground)
                })
                .flex()
                .items_center()
                .text_size(px(11.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.state.global_search_role_filter = target;
                    cx.notify();
                }))
                .child(label)
        };

        let mut results = v_flex().w_full().p(px(8.)).gap(px(6.));
        if hits.is_empty() {
            results = results.child(
                div()
                    .py(px(32.))
                    .w_full()
                    .text_center()
                    .text_size(px(13.))
                    .text_color(p.muted_foreground)
                    .child("No matching messages found."),
            );
        } else {
            for (idx, hit) in hits.iter().enumerate() {
                let conv_id = hit.conversation_id;
                let msg_id = hit.message_id;
                let rel = relative_time_short(hit.created_at);
                let role_label = match hit.role {
                    Role::User => "User",
                    Role::Assistant => "Assistant",
                    Role::System => "System",
                    Role::Tool => "Tool",
                };
                results = results.child(
                    v_flex()
                        .id(("search-hit", idx))
                        .cursor_pointer()
                        .p(px(10.))
                        .gap(px(4.))
                        .rounded(px(8.))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border_subtle)
                        .hover(|s| s.bg(p.sidebar_hover).border_color(p.border))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.global_search_open = false;
                            this.state.mode = AppMode::Chat;
                            this.state.highlighted_message_id = Some(msg_id);
                            this.emit_command(AppCommand::SelectConversation {
                                conversation_id: conv_id,
                            });
                            if let Some(tree) = &this.state.active_tree
                                && tree.conversation().id == conv_id
                                && let Some(row_ix) = tree
                                    .current_active_path()
                                    .iter()
                                    .position(|m| m.id == msg_id)
                            {
                                this.scroller.update(cx, |s, cx| {
                                    s.scroll_to_item(row_ix, cx);
                                });
                            }
                            cx.notify();
                        }))
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .child(
                                    h_flex()
                                        .gap(px(6.))
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.foreground)
                                                .child(hit.conversation_title.clone()),
                                        )
                                        .child(
                                            Tag::custom(p.elevated, p.muted_foreground, p.border)
                                                .outline()
                                                .small()
                                                .child(role_label),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .font_family(mono.clone())
                                        .text_color(p.tertiary)
                                        .child(rel),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .line_height(px(18.))
                                .text_color(p.muted_foreground)
                                .child(hit.snippet.clone()),
                        ),
                );
            }
        }

        div()
            .id("shale-global-search")
            .test_support()
            .aria_label("Global search")
            .absolute()
            .inset_0()
            .bg(backdrop)
            .flex()
            .justify_center()
            .items_start()
            .pt(px(90.))
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.state.global_search_open = false;
                    cx.notify();
                }),
            )
            .child(
                v_flex()
                    .id("global-search-card")
                    .w(px(740.))
                    .rounded(px(12.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shadow(vec![box_shadow(
                        0.,
                        24.,
                        64.,
                        0.,
                        rgba(0x00_00_00_78).into(),
                    )])
                    .overflow_hidden()
                    .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex()
                            .h(px(48.))
                            .px(px(14.))
                            .gap(px(10.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .child(Icon::new(IconName::Search).small().text_color(p.primary))
                            .child(
                                div().flex_1().child(
                                    Input::new(&self.global_search_input)
                                        .id("global-search-input")
                                        .appearance(false)
                                        .aria_label("Search messages across SQLite FTS5"),
                                ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_family(mono)
                                    .text_color(p.tertiary)
                                    .child(format!("{} hits · {elapsed_ms}ms", hits.len())),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(
                        h_flex()
                            .px(px(14.))
                            .py(px(8.))
                            .gap(px(6.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .child(filter_pill("All", None, cx))
                            .child(filter_pill("User", Some(Role::User), cx))
                            .child(filter_pill("Assistant", Some(Role::Assistant), cx)),
                    )
                    .child(
                        div().max_h(px(400.)).w_full().overflow_hidden().child(
                            v_flex()
                                .id("global-search-scroll")
                                .max_h(px(400.))
                                .overflow_y_scrollbar()
                                .child(results),
                        ),
                    ),
            )
    }

    fn run_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.command_palette_open = false;
        match action {
            PaletteAction::NewChat => self.create_new_chat(window, cx),
            PaletteAction::OpenArena => self.set_mode(AppMode::Arena, window, cx),
            PaletteAction::OpenQuickAsk => self.set_mode(AppMode::QuickAsk, window, cx),
            PaletteAction::OpenGlobalSearch => self.open_global_search(window, cx),
            PaletteAction::OpenSettings(tab) => {
                self.state.settings_tab = tab;
                self.set_mode(AppMode::Settings, window, cx);
            }
            PaletteAction::ToggleSidebar => {
                self.state.sidebar_collapsed = !self.state.sidebar_collapsed;
            }
            PaletteAction::ToggleInspector => {
                self.state.inspector_collapsed = !self.state.inspector_collapsed;
            }
            PaletteAction::SetThemeDark(dark) => self.set_theme_dark(dark, cx),
            PaletteAction::SelectConversation(conversation_id) => {
                self.state.mode = AppMode::Chat;
                self.emit_command(AppCommand::SelectConversation { conversation_id });
            }
            PaletteAction::SelectModel(provider, model_id) => {
                self.state.select_model(provider, model_id);
            }
            PaletteAction::SelectPreset(preset_id) => {
                if let Some(preset) = self
                    .state
                    .presets
                    .iter()
                    .find(|p| p.id == preset_id)
                    .cloned()
                {
                    self.state.apply_preset(&preset);
                    self.emit_command(AppCommand::SelectPreset { preset_id });
                }
            }
        }
        cx.notify();
    }
}
