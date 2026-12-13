//! Modal overlays: Command Palette (`Cmd/Ctrl-K`) and Global FTS5 Search (`Cmd/Ctrl-Shift-F`).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, box_shadow, h_flex, v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px, rgba,
};
use shale_core::{AppCommand, Role, SearchHit};

use crate::state::{AppMode, SettingsTab, relative_time_short, search_hit_has_code};
use crate::theme::{ShalePalette, kbd_chip, platform_shortcut};
use crate::views::ShaleRootView;

#[derive(Clone)]
pub(crate) struct PaletteEntry {
    pub(crate) group: &'static str,
    pub(crate) icon: IconName,
    pub(crate) label: String,
    pub(crate) subtitle: Option<String>,
    pub(crate) shortcut: Option<&'static str>,
    pub(crate) action: PaletteAction,
}

#[derive(Clone)]
pub(crate) enum PaletteAction {
    NewChat,
    OpenArena,
    OpenQuickAsk,
    OpenGlobalSearch,
    OpenSettings(SettingsTab),
    ToggleSidebar,
    SetThemeDark(bool),
    SelectConversation(shale_core::ConversationId),
    SelectModel(shale_core::ProviderKind, String),
    SelectPreset(shale_core::PresetId),
}

impl ShaleRootView {
    pub(crate) fn filtered_palette_entries(&self, cx: &Context<Self>) -> Vec<PaletteEntry> {
        let query = self.palette_input.read(cx).value().trim().to_lowercase();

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
                icon: IconName::Settings,
                label: "Usage & Cost Analytics".into(),
                subtitle: Some("Per-model token breakdown & spend".into()),
                shortcut: Some(platform_shortcut("⌘,", "Ctrl+,")),
                action: PaletteAction::OpenSettings(SettingsTab::UsageCost),
            },
        ];

        for conv in self.state.conversations.iter().take(4) {
            entries.push(PaletteEntry {
                group: "CONVERSATIONS",
                icon: IconName::FileText,
                label: conv.title.clone(),
                subtitle: Some(relative_time_short(conv.updated_at)),
                shortcut: None,
                action: PaletteAction::SelectConversation(conv.id),
            });
        }

        for model in self.state.models.iter().take(4) {
            entries.push(PaletteEntry {
                group: "MODELS",
                icon: IconName::Bot,
                label: format!("Model: {}", model.display_name),
                subtitle: Some(model.provider_kind.display_name().into()),
                shortcut: None,
                action: PaletteAction::SelectModel(model.provider_kind, model.id.clone()),
            });
        }

        for preset in self.state.presets.iter().take(4) {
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

        entries
            .into_iter()
            .filter(|e| {
                query.is_empty()
                    || e.label.to_lowercase().contains(&query)
                    || e.group.to_lowercase().contains(&query)
                    || e.subtitle
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&query))
            })
            .take(9)
            .collect()
    }

    pub(crate) fn move_palette_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.filtered_palette_entries(cx).len();
        if len == 0 {
            self.state.command_palette_selected = 0;
            return;
        }
        let cur = self.state.command_palette_selected.min(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.state.command_palette_selected = next;
        cx.notify();
    }

    pub(crate) fn execute_selected_palette_entry(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = self.filtered_palette_entries(cx);
        if entries.is_empty() {
            return;
        }
        let idx = self.state.command_palette_selected.min(entries.len() - 1);
        if let Some(entry) = entries.get(idx) {
            self.run_palette_action(entry.action.clone(), window, cx);
        }
    }

    pub(crate) fn move_global_search_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.state.filtered_search_hits().len();
        if len == 0 {
            self.state.global_search_selected = 0;
            return;
        }
        let cur = self.state.global_search_selected.min(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.state.global_search_selected = next;
        cx.notify();
    }

    pub(crate) fn open_selected_global_search_hit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let hits = self.state.filtered_search_hits();
        if hits.is_empty() {
            return;
        }
        let idx = self.state.global_search_selected.min(hits.len() - 1);
        if let Some(hit) = hits.get(idx).cloned() {
            self.jump_to_search_hit(&hit, window, cx);
        }
    }

    pub(crate) fn jump_to_search_hit(
        &mut self,
        hit: &SearchHit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let conv_id = hit.conversation_id;
        let msg_id = hit.message_id;
        self.state.global_search_open = false;
        self.state.mode = AppMode::Chat;
        self.state.highlighted_message_id = Some(msg_id);
        self.state.pending_scroll_message_id = Some(msg_id);
        self.emit_command(AppCommand::SelectConversation {
            conversation_id: conv_id,
        });
        if let Some(tree) = &self.state.active_tree
            && tree.conversation().id == conv_id
            && let Some(row_ix) = tree
                .current_active_path()
                .iter()
                .position(|m| m.id == msg_id)
        {
            self.state.pending_scroll_message_id = None;
            self.scroller.update(cx, |s, cx| {
                s.scroll_to_item(row_ix, cx);
            });
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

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
        let filtered = self.filtered_palette_entries(cx);
        let selected_idx = if filtered.is_empty() {
            0
        } else {
            self.state.command_palette_selected.min(filtered.len() - 1)
        };

        let mut list = v_flex().w_full().py(px(6.));
        let mut last_group: Option<&'static str> = None;

        if filtered.is_empty() {
            list = list.child(
                div()
                    .py(px(28.))
                    .w_full()
                    .text_center()
                    .text_size(px(13.))
                    .text_color(p.muted_foreground)
                    .child("No matching commands."),
            );
        } else {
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
                let row_label = entry.label.clone();
                list = list.child(
                    div()
                        .id(SharedString::from(format!("palette-row-{idx}")))
                        .test_support()
                        .aria_label(row_label)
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
                                    .w(px(3.))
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
                cx.listener(|this, _, window, cx| {
                    this.state.command_palette_open = false;
                    this.focus_handle.focus(window, cx);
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
                        div().max_h(px(430.)).w_full().overflow_hidden().child(
                            v_flex()
                                .id("palette-results-scroll")
                                .max_h(px(430.))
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
        let has_code_only = self.state.global_search_has_code_only;
        let elapsed_ms = self.state.search_elapsed_ms;
        let search_query = self.state.search_query.clone();
        let hits = self.state.filtered_search_hits();
        let selected_hit = if hits.is_empty() {
            0
        } else {
            self.state.global_search_selected.min(hits.len() - 1)
        };

        let all_active = role_filter.is_none() && !has_code_only;
        let all_pill = div()
            .id("search-filter-all")
            .test_support()
            .aria_label("Filter All")
            .cursor_pointer()
            .h(px(24.))
            .px(px(9.))
            .rounded_full()
            .border_1()
            .when(all_active, |this| {
                this.bg(p.primary.opacity(0.14))
                    .border_color(p.primary.opacity(0.45))
                    .text_color(p.primary)
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!all_active, |this| {
                this.bg(p.elevated)
                    .border_color(p.border_subtle)
                    .text_color(p.muted_foreground)
                    .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
            })
            .flex()
            .items_center()
            .text_size(px(11.5))
            .on_click(cx.listener(|this, _, _, cx| {
                this.state.global_search_role_filter = None;
                this.state.global_search_has_code_only = false;
                this.state.global_search_selected = 0;
                cx.notify();
            }))
            .child("All");

        let role_pill =
            |id: &'static str, label: &'static str, target: Role, cx: &mut Context<Self>| {
                let active = role_filter == Some(target);
                div()
                    .id(id)
                    .test_support()
                    .aria_label(format!("Filter {label}"))
                    .cursor_pointer()
                    .h(px(24.))
                    .px(px(9.))
                    .rounded_full()
                    .border_1()
                    .when(active, |this| {
                        this.bg(p.primary.opacity(0.14))
                            .border_color(p.primary.opacity(0.45))
                            .text_color(p.primary)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!active, |this| {
                        this.bg(p.elevated)
                            .border_color(p.border_subtle)
                            .text_color(p.muted_foreground)
                            .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
                    })
                    .flex()
                    .items_center()
                    .text_size(px(11.5))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.global_search_role_filter =
                            if this.state.global_search_role_filter == Some(target) {
                                None
                            } else {
                                Some(target)
                            };
                        this.state.global_search_selected = 0;
                        cx.notify();
                    }))
                    .child(label)
            };

        let code_pill = h_flex()
            .id("search-filter-has-code")
            .test_support()
            .aria_label("Filter Has Code")
            .cursor_pointer()
            .h(px(24.))
            .px(px(9.))
            .gap(px(5.))
            .rounded_full()
            .border_1()
            .when(has_code_only, |this| {
                this.bg(p.primary.opacity(0.14))
                    .border_color(p.primary.opacity(0.45))
                    .text_color(p.primary)
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!has_code_only, |this| {
                this.bg(p.elevated)
                    .border_color(p.border_subtle)
                    .text_color(p.muted_foreground)
                    .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
            })
            .items_center()
            .text_size(px(11.5))
            .on_click(cx.listener(|this, _, _, cx| {
                this.state.global_search_has_code_only = !this.state.global_search_has_code_only;
                this.state.global_search_selected = 0;
                cx.notify();
            }))
            .child(
                Icon::new(IconName::SquareTerminal)
                    .xsmall()
                    .text_color(if has_code_only {
                        p.primary
                    } else {
                        p.muted_foreground
                    }),
            )
            .child("Has Code");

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
                let is_selected = idx == selected_hit;
                let hit_clone = hit.clone();
                let rel = relative_time_short(hit.created_at);
                let has_code = search_hit_has_code(hit, self.state.active_tree.as_ref());
                let role_label = match hit.role {
                    Role::User => "User",
                    Role::Assistant => "Assistant",
                    Role::System => "System",
                    Role::Tool => "Tool",
                };
                results = results.child(
                    v_flex()
                        .id(SharedString::from(format!("search-hit-{idx}")))
                        .test_support()
                        .aria_label(hit.conversation_title.clone())
                        .relative()
                        .cursor_pointer()
                        .pl(px(12.))
                        .pr(px(10.))
                        .py(px(10.))
                        .gap(px(5.))
                        .rounded(px(8.))
                        .bg(if is_selected { p.elevated } else { p.surface })
                        .border_1()
                        .border_color(if is_selected {
                            p.primary.opacity(0.45)
                        } else {
                            p.border_subtle
                        })
                        .hover(|s| s.bg(p.sidebar_hover).border_color(p.border))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.jump_to_search_hit(&hit_clone, window, cx);
                        }))
                        .when(is_selected, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .left(px(3.))
                                    .top(px(8.))
                                    .bottom(px(8.))
                                    .w(px(3.))
                                    .rounded_full()
                                    .bg(p.primary),
                            )
                        })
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
                                        )
                                        .when(has_code, |this| {
                                            this.child(
                                                Tag::custom(
                                                    p.primary.opacity(0.12),
                                                    p.primary,
                                                    p.primary.opacity(0.32),
                                                )
                                                .outline()
                                                .small()
                                                .child("Code"),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .font_family(mono.clone())
                                        .text_color(p.tertiary)
                                        .child(rel),
                                ),
                        )
                        .child(render_highlighted_snippet(&hit.snippet, &search_query, p)),
                );
            }
        }

        let hits_count_label = format!("{} hits · {elapsed_ms}ms", hits.len());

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
                cx.listener(|this, _, window, cx| {
                    this.state.global_search_open = false;
                    this.focus_handle.focus(window, cx);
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
                                    .id("global-search-count")
                                    .test_support()
                                    .aria_label(hits_count_label.clone())
                                    .text_size(px(11.))
                                    .font_family(mono)
                                    .text_color(p.tertiary)
                                    .child(hits_count_label),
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
                            .child(all_pill)
                            .child(role_pill("search-filter-user", "User", Role::User, cx))
                            .child(role_pill(
                                "search-filter-assistant",
                                "Assistant",
                                Role::Assistant,
                                cx,
                            ))
                            .child(code_pill),
                    )
                    .child(
                        div().max_h(px(400.)).w_full().overflow_hidden().child(
                            v_flex()
                                .id("global-search-scroll")
                                .max_h(px(400.))
                                .overflow_y_scrollbar()
                                .child(results),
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
                                            .child("jump to message"),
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
                                    .child("SQLite FTS5 Search"),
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
        if !self.state.global_search_open && self.state.mode != AppMode::QuickAsk {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }
}

/// Renders a search hit snippet with case-insensitive inline highlights for the active query.
fn render_highlighted_snippet(snippet: &str, query: &str, p: ShalePalette) -> impl IntoElement {
    let cleaned = snippet.replace('\n', " ");
    let needle = query.trim();
    if needle.is_empty() {
        return div()
            .text_size(px(12.))
            .line_height(px(18.))
            .text_color(p.muted_foreground)
            .child(cleaned);
    }

    let lower_text = cleaned.to_lowercase();
    let lower_needle = needle.to_lowercase();
    if lower_needle.is_empty() || !lower_text.contains(&lower_needle) {
        return div()
            .text_size(px(12.))
            .line_height(px(18.))
            .text_color(p.muted_foreground)
            .child(cleaned);
    }

    // Only slice along valid UTF-8 boundaries when lengths align cleanly (ASCII/same-byte-length case fold).
    if lower_text.len() != cleaned.len() {
        return div()
            .text_size(px(12.))
            .line_height(px(18.))
            .text_color(p.muted_foreground)
            .child(cleaned);
    }

    let mut row = h_flex()
        .flex_wrap()
        .items_center()
        .text_size(px(12.))
        .line_height(px(18.))
        .text_color(p.muted_foreground);

    let mut cursor = 0usize;
    let needle_len = lower_needle.len();
    while let Some(rel_pos) = lower_text.get(cursor..).and_then(|s| s.find(&lower_needle)) {
        let start = cursor + rel_pos;
        let end = start + needle_len;
        let Some(matched) = cleaned.get(start..end) else {
            break;
        };
        if start > cursor
            && let Some(before) = cleaned.get(cursor..start)
        {
            row = row.child(div().child(before.to_owned()));
        }
        row = row.child(
            div()
                .px(px(3.))
                .rounded(px(3.))
                .bg(p.primary.opacity(0.22))
                .text_color(p.foreground)
                .font_weight(FontWeight::SEMIBOLD)
                .child(matched.to_owned()),
        );
        cursor = end;
    }
    if let Some(tail) = cleaned.get(cursor..)
        && !tail.is_empty()
    {
        row = row.child(div().child(tail.to_owned()));
    }
    row
}
