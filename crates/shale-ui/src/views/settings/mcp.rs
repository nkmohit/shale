//! Settings → MCP Servers tab (stdio/HTTP server management, tool permissions, and external import).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, div, prelude::*, px,
};
use shale_core::{AppCommand, McpServerStatus, McpTransport};

use crate::theme::{ShalePalette, tabular_mono_features};
use crate::views::{McpExternalImportSource, McpFormTransport, ShaleRootView};

use super::settings_page_heading;

impl ShaleRootView {
    pub(super) fn render_settings_mcp(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let is_editing = self.editing_mcp_server_id.is_some();
        let editing_id = self.editing_mcp_server_id.clone();
        let transport_mode = self.mcp_form_transport;

        // 1. Server List OR Helpful Empty State
        let servers_section = if self.state.mcp_servers.is_empty() {
            v_flex()
                .id("settings-mcp-empty-state")
                .test_support()
                .aria_label("No MCP servers configured")
                .w_full()
                .p(px(20.))
                .gap(px(12.))
                .rounded(px(8.))
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .child(
                    h_flex()
                        .gap(px(10.))
                        .items_center()
                        .child(
                            div()
                                .w(px(32.))
                                .h(px(32.))
                                .rounded(px(8.))
                                .bg(p.elevated)
                                .border_1()
                                .border_color(p.border)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(IconName::SquareTerminal)
                                        .size(px(16.))
                                        .text_color(p.primary),
                                ),
                        )
                        .child(
                            v_flex()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.foreground)
                                        .child("No MCP servers configured yet"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.muted_foreground)
                                        .child("Model Context Protocol (MCP) lets models call local stdio tools or remote HTTP APIs with your explicit approval before every call."),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(10.))
                        .items_center()
                        .flex_wrap()
                        .child(
                            Button::new("settings-mcp-docs-link")
                                .outline()
                                .small()
                                .icon(IconName::ExternalLink)
                                .label("MCP Documentation")
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.open_url("https://modelcontextprotocol.io/docs");
                                })),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_family(mono.clone())
                                .text_color(p.tertiary)
                                .child("modelcontextprotocol.io/docs"),
                        ),
                )
                .into_any_element()
        } else {
            let mut list = v_flex()
                .id("settings-mcp-server-list")
                .test_support()
                .w_full()
                .rounded(px(8.))
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .overflow_hidden();

            for (idx, (cfg, status)) in self.state.mcp_servers.iter().enumerate() {
                let dot_color = match status {
                    McpServerStatus::Connected { .. } => p.success,
                    McpServerStatus::Connecting => p.warning,
                    McpServerStatus::Error(_) => p.danger,
                    McpServerStatus::Disconnected => p.tertiary,
                };
                let (transport_tag, endpoint, secret_badge) = match &cfg.transport {
                    McpTransport::Stdio { command, args, env } => {
                        let ep = if args.is_empty() {
                            command.clone()
                        } else {
                            format!("{command} {}", args.join(" "))
                        };
                        let badge = if env.is_empty() {
                            None
                        } else {
                            Some(format!("{} env", env.len()))
                        };
                        ("stdio", ep, badge)
                    }
                    McpTransport::Http { url, headers } => {
                        let badge = if headers.is_empty() {
                            None
                        } else {
                            Some(format!("{} hdr", headers.len()))
                        };
                        ("http", shale_core::mcp::redact_url(url), badge)
                    }
                };
                let tool_count = match status {
                    McpServerStatus::Connected { tool_count } => format!("{tool_count} tools"),
                    McpServerStatus::Connecting => "connecting".into(),
                    McpServerStatus::Error(err) => err.clone(),
                    McpServerStatus::Disconnected => "disconnected".into(),
                };
                let server_id = cfg.id.clone();
                let server_id_edit = cfg.id.clone();
                let server_id_del = cfg.id.clone();
                let enabled = cfg.enabled;
                let timeout_badge = cfg.tool_timeout_secs.map(|s| format!("{s}s"));
                let row_is_editing = editing_id.as_deref() == Some(cfg.id.as_str());

                list = list.child(
                    h_flex()
                        .h(px(48.))
                        .px(px(14.))
                        .when(idx > 0, |this| {
                            this.border_t_1().border_color(p.border_subtle)
                        })
                        .when(row_is_editing, |this| this.bg(p.elevated))
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            h_flex()
                                .gap(px(10.))
                                .items_center()
                                .min_w_0()
                                .flex_1()
                                .child(div().w(px(7.)).h(px(7.)).rounded_full().bg(dot_color))
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.foreground)
                                        .whitespace_nowrap()
                                        .child(cfg.name.clone()),
                                )
                                .child(
                                    Tag::custom(p.elevated, p.muted_foreground, p.border)
                                        .outline()
                                        .small()
                                        .child(
                                            div()
                                                .font_family(mono.clone())
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .whitespace_nowrap()
                                                .child(transport_tag),
                                        ),
                                )
                                .when_some(secret_badge, |this, badge| {
                                    this.child(
                                        Tag::custom(p.elevated, p.primary, p.border)
                                            .outline()
                                            .small()
                                            .child(
                                                div()
                                                    .font_family(mono.clone())
                                                    .text_size(px(10.5))
                                                    .whitespace_nowrap()
                                                    .child(badge),
                                            ),
                                    )
                                })
                                .when_some(timeout_badge, |this, badge| {
                                    this.child(
                                        Tag::custom(p.elevated, p.muted_foreground, p.border)
                                            .outline()
                                            .small()
                                            .child(
                                                div()
                                                    .font_family(mono.clone())
                                                    .text_size(px(10.5))
                                                    .whitespace_nowrap()
                                                    .child(badge),
                                            ),
                                    )
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(11.5))
                                        .font_family(mono.clone())
                                        .text_color(p.muted_foreground)
                                        .child(endpoint),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap(px(8.))
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .font_family(mono.clone())
                                        .font_features(tabular_mono_features())
                                        .text_color(p.tertiary)
                                        .whitespace_nowrap()
                                        .child(tool_count),
                                )
                                .child(
                                    Switch::new(("settings-mcp-switch", idx))
                                        .small()
                                        .checked(enabled)
                                        .on_change(cx.listener(move |this, checked, _, cx| {
                                            if let Some((srv, _)) = this
                                                .state
                                                .mcp_servers
                                                .iter_mut()
                                                .find(|(c, _)| c.id == server_id)
                                            {
                                                srv.enabled = *checked;
                                            }
                                            this.emit_command(AppCommand::SetMcpServerEnabled {
                                                server_id: server_id.clone(),
                                                enabled: *checked,
                                            });
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-mcp-edit-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Settings2)
                                    .accessibility_label(format!("Edit MCP server {}", cfg.name))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.begin_edit_mcp_server(&server_id_edit, window, cx);
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-mcp-delete-{idx}"
                                    )))
                                    .ghost()
                                    .danger()
                                    .xsmall()
                                    .icon(IconName::Delete)
                                    .accessibility_label(format!("Delete MCP server {}", cfg.name))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.delete_mcp_server(&server_id_del, window, cx);
                                    })),
                                ),
                        ),
                );
            }

            list.into_any_element()
        };

        // 2. Full Add / Edit MCP Server Form
        let form_title = if is_editing {
            "Edit MCP Server"
        } else {
            "Add MCP Server"
        };
        let secrets_label = match transport_mode {
            McpFormTransport::Stdio => "Environment Variables (Masked Secrets)",
            McpFormTransport::Http => "HTTP Headers (Masked Secrets)",
        };
        let add_secret_label = match transport_mode {
            McpFormTransport::Stdio => "Add variable",
            McpFormTransport::Http => "Add header",
        };
        let secrets_help = if is_editing {
            "Values are masked and never written to SQLite. Leave a value blank to keep its existing secret; remove a row to delete it."
        } else {
            "Values are masked and stored in the OS keychain (or session memory if keychain is unavailable); never written to SQLite."
        };

        let mut secret_rows_col = v_flex()
            .id("settings-mcp-secrets-list")
            .test_support()
            .w_full()
            .gap(px(6.));
        for (idx, row) in self.mcp_secret_rows.iter().enumerate() {
            let key_aria = match transport_mode {
                McpFormTransport::Stdio => format!("MCP environment variable key {idx}"),
                McpFormTransport::Http => format!("MCP HTTP header name {idx}"),
            };
            let val_aria = match transport_mode {
                McpFormTransport::Stdio => format!("MCP environment variable secret value {idx}"),
                McpFormTransport::Http => format!("MCP HTTP header secret value {idx}"),
            };
            secret_rows_col = secret_rows_col.child(
                h_flex()
                    .w_full()
                    .gap(px(6.))
                    .items_center()
                    .child(
                        div().w(px(180.)).child(
                            Input::new(&row.key_input)
                                .id(SharedString::from(format!("settings-mcp-secret-key-{idx}")))
                                .small()
                                .aria_label(key_aria),
                        ),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&row.value_input)
                                .id(SharedString::from(format!("settings-mcp-secret-val-{idx}")))
                                .small()
                                .mask_toggle()
                                .aria_label(val_aria),
                        ),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "settings-mcp-secret-remove-{idx}"
                        )))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .tooltip("Remove secret")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.remove_mcp_secret_row(idx, cx);
                        })),
                    ),
            );
        }

        let stdio_btn = {
            let b = Button::new("settings-mcp-transport-stdio")
                .xsmall()
                .icon(IconName::SquareTerminal)
                .label("Stdio");
            if transport_mode == McpFormTransport::Stdio {
                b.primary()
            } else {
                b.outline()
            }
            .on_click(cx.listener(|this, _, _, cx| {
                this.set_mcp_form_transport(McpFormTransport::Stdio, cx);
            }))
        };

        let http_btn = {
            let b = Button::new("settings-mcp-transport-http")
                .xsmall()
                .icon(IconName::Globe)
                .label("HTTP");
            if transport_mode == McpFormTransport::Http {
                b.primary()
            } else {
                b.outline()
            }
            .on_click(cx.listener(|this, _, _, cx| {
                this.set_mcp_form_transport(McpFormTransport::Http, cx);
            }))
        };

        let add_card = v_flex()
            .id("settings-mcp-form-card")
            .test_support()
            .aria_label(form_title)
            .w_full()
            .p(px(14.))
            .gap(px(10.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(if is_editing { p.primary } else { p.border })
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.foreground)
                                    .child(form_title),
                            )
                            .when_some(editing_id, |this, id| {
                                this.child(
                                    Tag::custom(p.elevated, p.primary, p.border)
                                        .outline()
                                        .small()
                                        .child(
                                            div()
                                                .font_family(mono.clone())
                                                .text_size(px(10.5))
                                                .child(id),
                                        ),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(stdio_btn)
                            .child(http_btn),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div().w(px(180.)).child(
                            Input::new(&self.new_mcp_name_input)
                                .id("settings-mcp-name-input")
                                .small()
                                .aria_label("MCP server name"),
                        ),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.new_mcp_cmd_input)
                                .id("settings-mcp-cmd-input")
                                .small()
                                .aria_label(match transport_mode {
                                    McpFormTransport::Stdio => "MCP stdio command",
                                    McpFormTransport::Http => "MCP HTTP endpoint URL",
                                }),
                        ),
                    ),
            )
            .when(transport_mode == McpFormTransport::Stdio, |this| {
                this.child(
                    Input::new(&self.new_mcp_args_input)
                        .id("settings-mcp-args-input")
                        .small()
                        .aria_label("MCP stdio arguments"),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .w(px(180.))
                            .child(
                                Input::new(&self.new_mcp_timeout_input)
                                    .id("settings-mcp-timeout-input")
                                    .small()
                                    .aria_label("MCP tool timeout in seconds"),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(p.tertiary)
                            .child("Optional per-server tool timeout in seconds (1–600; blank uses 60s default)."),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.muted_foreground)
                                    .child(secrets_label),
                            )
                            .child(
                                Button::new("settings-mcp-secret-add-btn")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .label(add_secret_label)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_mcp_secret_row(window, cx);
                                    })),
                            ),
                    )
                    .child(secret_rows_col)
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(p.tertiary)
                            .child(secrets_help),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .when(is_editing, |this| {
                        this.child(
                            Button::new("settings-mcp-cancel-edit-btn")
                                .outline()
                                .small()
                                .icon(IconName::Close)
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cancel_edit_mcp_server(window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("settings-add-mcp-btn")
                            .primary()
                            .small()
                            .icon(if is_editing {
                                IconName::Check
                            } else {
                                IconName::Plus
                            })
                            .label(if is_editing {
                                "Save Changes"
                            } else {
                                "Add Server"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_add_mcp_server(window, cx);
                            })),
                    ),
            );

        // 3. Direct Import from Claude Desktop / Cursor / VS Code / Zed
        let last_ext = self.state.last_external_config_import.clone();
        let import_card = v_flex()
            .id("settings-mcp-import-card")
            .test_support()
            .aria_label("Import MCP servers from external tools")
            .w_full()
            .p(px(14.))
            .gap(px(10.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                v_flex()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child("Import from Claude Desktop, Cursor, VS Code, or Zed"),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child("Import existing MCP server definitions in one click. Extracted API keys and env secrets are isolated in the OS keychain."),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        Button::new("settings-mcp-import-claude-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("Claude Desktop")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_mcp_from_external_source(
                                    McpExternalImportSource::ClaudeDesktop,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("settings-mcp-import-cursor-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("Cursor")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_mcp_from_external_source(
                                    McpExternalImportSource::Cursor,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("settings-mcp-import-vscode-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("VS Code")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_mcp_from_external_source(
                                    McpExternalImportSource::VsCode,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("settings-mcp-import-zed-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("Zed")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_mcp_from_external_source(
                                    McpExternalImportSource::Zed,
                                    cx,
                                );
                            })),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.external_config_path_input)
                                .id("settings-mcp-import-path-input")
                                .small()
                                .aria_label("Custom external MCP config file path"),
                        ),
                    )
                    .child(
                        Button::new("settings-mcp-import-custom-btn")
                            .outline()
                            .small()
                            .icon(IconName::Settings2)
                            .label("Import file")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_import_external_config(window, cx);
                            })),
                    ),
            )
            .when_some(last_ext, |this, (app, mcp_n, prov_n)| {
                let mcp_word = if mcp_n == 1 {
                    "MCP server"
                } else {
                    "MCP servers"
                };
                let prov_word = if prov_n == 1 { "provider" } else { "providers" };
                this.child(
                    div()
                        .id("settings-mcp-import-summary")
                        .test_support()
                        .aria_label(format!("Imported from {app}"))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(p.success.opacity(0.12))
                        .border_1()
                        .border_color(p.success.opacity(0.35))
                        .text_size(px(11.5))
                        .font_family(mono.clone())
                        .text_color(p.success)
                        .child(format!(
                            "{app}: imported {mcp_n} {mcp_word} & {prov_n} {prov_word}"
                        )),
                )
            });

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "MCP Servers",
                "Connect local stdio or remote HTTP tool servers. Every tool call asks your permission before running.",
                p,
            ))
            .child(servers_section)
            .child(add_card)
            .child(import_card)
    }
}
