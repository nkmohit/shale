//! Settings tab for MCP servers.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::TestTextExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, ExternalAppKind, McpAuthStatus, McpServerStatus, McpTransport};

use crate::state::DeleteTarget;
use crate::theme::{ShalePalette, count_label, tabular_mono_features, text_tooltip};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::model_markdown::open_fixed_page;
use crate::views::{MIN_POINTER_TARGET, McpFormTransport, ShaleRootView};

use super::{
    secret_storage_text, secret_visibility_toggle, settings_field_hint, settings_labeled_field,
    settings_page_heading,
};

impl ShaleRootView {
    pub(super) fn render_settings_mcp(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let is_editing = self.editing_mcp_server_id.is_some();
        let editing_id = self.editing_mcp_server_id.clone();
        let transport_mode = self.mcp_form_transport;
        let content_w = self.settings_content_width(window);
        let effective_w = content_w / self.state.ui_font_scale.max(1.0);
        let stacked_fields = effective_w < 380.0;

        // 1. Server List OR Helpful Empty State
        let servers_section = if self.state.mcp_servers.is_empty() {
            v_flex()
                .id("settings-mcp-empty-state")
                .test_support()
                .a11y_static_text("No MCP servers configured")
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
                                        .child("Model Context Protocol (MCP) lets models call programs on this computer or remote URLs. Each call asks for your approval unless you chose Always allow for that tool."),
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
                                .label("MCP documentation")
                                .on_click(cx.listener(|_, _, _, cx| {
                                    open_fixed_page("https://modelcontextprotocol.io/docs", cx);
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

            let server_names = self.state.distinct_mcp_server_names();
            for (idx, ((cfg, status), name)) in
                self.state.mcp_servers.iter().zip(server_names).enumerate()
            {
                let list_failure = self.state.mcp_list_failure(&cfg.id);
                let dot_color = match status {
                    McpServerStatus::Connected { .. } if list_failure.is_some() => p.warning,
                    McpServerStatus::Connected { .. } => p.success,
                    McpServerStatus::Connecting => p.warning,
                    McpServerStatus::Error(_) => p.danger,
                    McpServerStatus::Disconnected => p.tertiary,
                };
                let (transport_tag, transport_tooltip, endpoint, secret_badge) =
                    match &cfg.transport {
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
                            ("local", "Runs a local command over stdio", ep, badge)
                        }
                        McpTransport::Http { url, headers } => {
                            let badge = if headers.is_empty() {
                                None
                            } else {
                                Some(format!("{} hdr", headers.len()))
                            };
                            (
                                "remote",
                                "Connects to a remote HTTP/HTTPS URL",
                                shale_core::mcp::redact_url(url),
                                badge,
                            )
                        }
                    };
                let status_label = match status {
                    McpServerStatus::Connected { tool_count } if list_failure.is_some() => {
                        format!(
                            "{} · list error",
                            count_label(*tool_count as u64, "tool", "tools")
                        )
                    }
                    McpServerStatus::Connected { tool_count } => {
                        count_label(*tool_count as u64, "tool", "tools")
                    }
                    McpServerStatus::Connecting => "connecting".into(),
                    McpServerStatus::Error(_) => "error".into(),
                    McpServerStatus::Disconnected => "disconnected".into(),
                };
                let auth_status = self
                    .state
                    .mcp_auth
                    .iter()
                    .find(|auth| auth.server_id == cfg.id)
                    .and_then(|auth| auth.status.clone());
                let status_label = match (&auth_status, status) {
                    (Some(McpAuthStatus::SignInRequired), McpServerStatus::Error(_)) => {
                        "sign-in required".to_owned()
                    }
                    _ => status_label,
                };
                let sign_in_notice = match (&auth_status, &cfg.transport) {
                    (
                        Some(McpAuthStatus::SigningIn {
                            authorization_host: Some(host),
                        }),
                        McpTransport::Http { url, .. },
                    ) => Some(format!(
                        "Your browser opens {host}. Signing in there gives the MCP server at {} access. Continue only if you trust that server with this account.",
                        shale_core::mcp::redact_url(url)
                    )),
                    _ => None,
                };
                let auth_controls =
                    auth_status.map(|auth| self.render_mcp_auth_controls(idx, cfg, auth, cx));
                let server_id = cfg.id.clone();
                let server_id_edit = cfg.id.clone();
                let server_id_del = cfg.id.clone();
                let server_name_del = cfg.name.clone();
                let enabled = cfg.enabled;
                let timeout_badge = cfg.tool_timeout_secs.map(|s| format!("{s}s"));
                let row_is_editing = editing_id.as_deref() == Some(cfg.id.as_str());
                let permissions_open = self.state.expanded_mcp_permissions.contains(&cfg.id);
                let server_id_permissions = cfg.id.clone();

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
                                        .child(name.clone())
                                        .test_text(name.clone()),
                                )
                                .child(
                                    div()
                                        .id(("settings-mcp-transport-tag", idx))
                                        .tooltip(text_tooltip(transport_tooltip))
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
                                        .child(status_label),
                                )
                                .children(auth_controls)
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-mcp-permissions-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(if permissions_open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .label("Permissions")
                                    .accessibility_label(format!(
                                        "Tool permissions for {}",
                                        cfg.name
                                    ))
                                    .aria_expanded(permissions_open)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let expanded = &mut this.state.expanded_mcp_permissions;
                                        if !expanded.remove(&server_id_permissions) {
                                            expanded.insert(server_id_permissions.clone());
                                        }
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Switch::new(("settings-mcp-switch", idx))
                                        .small()
                                        .checked(enabled)
                                        .accessibility_label(format!("Enable MCP server {name}"))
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
                                    .accessibility_label(format!("Edit MCP server {name}"))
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
                                    .accessibility_label(format!("Delete MCP server {name}"))
                                    .tooltip(format!("Delete MCP server {name}"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.request_delete(
                                            DeleteTarget::McpServer {
                                                server_id: server_id_del.clone(),
                                            },
                                            server_name_del.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                                ),
                        ),
                );
                // Both hosts in full, so that the user notices a server that asks
                // for a sign-in to someone else's service.
                if let Some(notice) = sign_in_notice {
                    list = list.child(
                        div()
                            .id(("settings-mcp-sign-in-notice", idx))
                            .test_support()
                            .w_full()
                            .pl(px(31.))
                            .pr(px(14.))
                            .pb(px(10.))
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child(notice),
                    );
                }
                // On its own line, because the reason and the advice are too
                // long to share a row with the controls.
                if let McpServerStatus::Error(reason) = status {
                    list = list.child(
                        div()
                            .id(("settings-mcp-error", idx))
                            .test_support()
                            .w_full()
                            .pl(px(31.)) // Lines up with the server's name.
                            .pr(px(14.))
                            .pb(px(10.))
                            .when(row_is_editing, |this| this.bg(p.elevated))
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child(reason.clone()),
                    );
                }
                if let Some(reason) = list_failure {
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("settings-mcp-list-error-{idx}")))
                            .test_support()
                            .a11y_static_text(reason.clone())
                            .px(px(31.))
                            .pb(px(10.))
                            .text_size(px(11.5))
                            .text_color(p.warning)
                            .child(reason),
                    );
                }
                if permissions_open {
                    list =
                        list.child(self.render_mcp_tool_permissions(idx, &cfg.id, &cfg.name, cx));
                }
            }

            list.into_any_element()
        };

        // 2. Full Add / Edit MCP Server Form
        let form_title = if is_editing {
            "Edit MCP server"
        } else {
            "Add MCP server"
        };
        let secrets_label = match transport_mode {
            McpFormTransport::Stdio => "Environment variables (masked secrets)",
            McpFormTransport::Http => "HTTP headers (masked secrets)",
        };
        let add_secret_label = match transport_mode {
            McpFormTransport::Stdio => "Add variable",
            McpFormTransport::Http => "Add header",
        };
        let secrets_help = self.state.mcp_secrets_help(self.mcp_secrets_form(cx));

        let mut secret_rows_col = v_flex()
            .id("settings-mcp-secrets-list")
            .test_support()
            .w_full()
            .min_w_0()
            .gap(px(6.));
        for (idx, row) in self.mcp_secret_rows.iter().enumerate() {
            let (key_label, key_aria, val_label, val_aria) = match transport_mode {
                McpFormTransport::Stdio => (
                    "Variable name",
                    format!("MCP environment variable name {idx}"),
                    "Secret value",
                    format!("MCP environment variable secret value {idx}"),
                ),
                McpFormTransport::Http => (
                    "Header name",
                    format!("MCP HTTP header name {idx}"),
                    "Secret value",
                    format!("MCP HTTP header secret value {idx}"),
                ),
            };
            let key_input = Input::new(&row.key_input)
                .id(SharedString::from(format!("settings-mcp-secret-key-{idx}")))
                .small()
                .aria_label(key_aria);
            let val_input = Input::new(&row.value_input)
                .id(SharedString::from(format!("settings-mcp-secret-val-{idx}")))
                .small()
                .min_h(MIN_POINTER_TARGET)
                .suffix(secret_visibility_toggle(&row.value_input, cx))
                .aria_label(val_aria);
            let show_row_labels = stacked_fields || idx == 0;
            let key_field = if show_row_labels {
                settings_labeled_field(
                    SharedString::from(format!("settings-mcp-secret-key-label-{idx}")),
                    key_label,
                    p,
                    key_input,
                )
            } else {
                div().min_w_0().child(key_input)
            };
            let val_field = if show_row_labels {
                settings_labeled_field(
                    SharedString::from(format!("settings-mcp-secret-val-label-{idx}")),
                    val_label,
                    p,
                    val_input,
                )
            } else {
                div().min_w_0().child(val_input)
            };
            let secret_key = row.key_input.read(cx).value().trim().to_owned();
            let remove_secret_label = if secret_key.is_empty() {
                "Remove secret".to_owned()
            } else {
                format!("Remove secret {secret_key}")
            };
            let remove_btn = Button::new(SharedString::from(format!(
                "settings-mcp-secret-remove-{idx}"
            )))
            .ghost()
            .xsmall()
            .icon(IconName::Close)
            .accessibility_label(remove_secret_label.clone())
            .tooltip(remove_secret_label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.remove_mcp_secret_row(idx, cx);
            }));
            secret_rows_col = secret_rows_col.child(if stacked_fields {
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(6.))
                    .child(key_field.w_full())
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap(px(6.))
                            .items_end()
                            .child(val_field.flex_1())
                            .child(remove_btn),
                    )
                    .into_any_element()
            } else {
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(6.))
                    .items_end()
                    .child(key_field.w(px(180.)))
                    .child(val_field.flex_1())
                    .child(remove_btn)
                    .into_any_element()
            });
        }

        let stdio_btn = {
            let b = Button::new("settings-mcp-transport-stdio")
                .xsmall()
                .icon(IconName::SquareTerminal)
                .label("Local command")
                .tooltip("Runs a local command over stdio");
            if transport_mode == McpFormTransport::Stdio {
                b.primary()
            } else {
                b.outline()
            }
            .role(AccessRole::RadioButton)
            .toggled(transport_mode == McpFormTransport::Stdio)
            .on_click(cx.listener(|this, _, window, cx| {
                this.set_mcp_form_transport(McpFormTransport::Stdio, window, cx);
            }))
        };

        let http_btn = {
            let b = Button::new("settings-mcp-transport-http")
                .xsmall()
                .icon(IconName::Globe)
                .label("Remote URL")
                .tooltip("Connects to a remote HTTP/HTTPS URL");
            if transport_mode == McpFormTransport::Http {
                b.primary()
            } else {
                b.outline()
            }
            .role(AccessRole::RadioButton)
            .toggled(transport_mode == McpFormTransport::Http)
            .on_click(cx.listener(|this, _, window, cx| {
                this.set_mcp_form_transport(McpFormTransport::Http, window, cx);
            }))
        };

        let name_field = settings_labeled_field(
            "settings-mcp-name-label",
            "Name",
            p,
            Input::new(self.new_mcp_name_input())
                .id("settings-mcp-name-input")
                .small()
                .aria_label("MCP server name"),
        );
        let (cmd_label, cmd_aria) = match transport_mode {
            McpFormTransport::Stdio => ("Command", "MCP local command"),
            McpFormTransport::Http => ("Remote URL", "MCP remote URL"),
        };
        let cmd_field = settings_labeled_field(
            "settings-mcp-cmd-label",
            cmd_label,
            p,
            Input::new(self.new_mcp_cmd_input())
                .id("settings-mcp-cmd-input")
                .small()
                .aria_label(cmd_aria),
        );
        let target_fields = if stacked_fields {
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(name_field.w_full())
                .child(cmd_field.w_full())
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .items_start()
                .child(name_field.w(px(180.)))
                .child(cmd_field.flex_1())
                .into_any_element()
        };

        let client_id_field = settings_labeled_field(
            "settings-mcp-client-id-label",
            "OAuth client ID",
            p,
            Input::new(self.new_mcp_client_id_input())
                .id("settings-mcp-client-id-input")
                .small()
                .aria_label("OAuth client ID"),
        );
        let timeout_field = settings_labeled_field(
            "settings-mcp-timeout-label",
            "Timeout (seconds)",
            p,
            Input::new(self.new_mcp_timeout_input())
                .id("settings-mcp-timeout-input")
                .small()
                .aria_label("MCP tool timeout (seconds)"),
        );

        let add_card = v_flex()
            .id("settings-mcp-form-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label(form_title)
            .w_full()
            .min_w_0()
            .p(px(14.))
            .gap(px(10.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(if is_editing { p.primary } else { p.border })
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap(px(8.))
                            .items_center()
                            .flex_wrap()
                            .child(
                                div()
                                    .min_w_0()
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
                            .id("settings-mcp-transport")
                            .role(AccessRole::RadioGroup)
                            .aria_label("MCP transport")
                            .gap(px(6.))
                            .items_center()
                            .flex_shrink_0()
                            .child(stdio_btn)
                            .child(http_btn),
                    ),
            )
            .child(target_fields)
            .when(transport_mode == McpFormTransport::Stdio, |this| {
                this.child(
                    settings_labeled_field(
                        "settings-mcp-args-label",
                        "Arguments",
                        p,
                        Input::new(self.new_mcp_args_input())
                            .id("settings-mcp-args-input")
                            .small()
                            .aria_label("MCP command arguments"),
                    )
                    .w_full(),
                )
            })
            .when(transport_mode == McpFormTransport::Http, |this| {
                let hint = settings_field_hint(
                    "settings-mcp-client-id-hint",
                    "Optional. Only for servers whose sign-in needs a client ID you registered yourself.",
                    p,
                );
                this.child(if stacked_fields {
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap(px(4.))
                        .child(client_id_field.w_full())
                        .child(hint)
                        .into_any_element()
                } else {
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_end()
                        .gap(px(8.))
                        .child(client_id_field.w(px(180.)))
                        .child(div().flex_1().min_w_0().pb(px(4.)).child(hint))
                        .into_any_element()
                })
            })
            .child({
                let hint = settings_field_hint(
                    "settings-mcp-timeout-hint",
                    "Optional per-server tool timeout in seconds (1–600; blank uses 60s default).",
                    p,
                );
                if stacked_fields {
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap(px(4.))
                        .child(timeout_field.w_full())
                        .child(hint)
                        .into_any_element()
                } else {
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_end()
                        .gap(px(8.))
                        .child(timeout_field.w(px(180.)))
                        .child(div().flex_1().min_w_0().pb(px(4.)).child(hint))
                        .into_any_element()
                }
            })
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .flex_wrap()
                            .child(
                                div()
                                    .min_w_0()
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
                    .child(secret_storage_text(
                        "settings-mcp-secrets-help",
                        secrets_help,
                        px(11.),
                        p.tertiary,
                        self.state.secret_store_volatile,
                        p,
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_end()
                    .gap(px(8.))
                    .flex_wrap()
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
                                "Save changes"
                            } else {
                                "Add server"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_add_mcp_server(window, cx);
                            })),
                    ),
            );

        // 3. Direct Import from Claude Desktop / Cursor / VS Code / Zed
        let last_ext = self.state.last_external_config_import.clone();
        let mcp_import_desc = self.state.mcp_import_description();
        let import_card = v_flex()
            .id("settings-mcp-import-card")
            .role(AccessRole::Group)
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
                    .child(secret_storage_text(
                        "settings-mcp-import-desc",
                        mcp_import_desc,
                        px(12.),
                        p.muted_foreground,
                        self.state.secret_store_volatile,
                        p,
                    )),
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
                                this.import_mcp_from_external_app(
                                    ExternalAppKind::ClaudeDesktop,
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
                                this.import_mcp_from_external_app(ExternalAppKind::Cursor, cx);
                            })),
                    )
                    .child(
                        Button::new("settings-mcp-import-vscode-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("VS Code")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_mcp_from_external_app(ExternalAppKind::VsCode, cx);
                            })),
                    )
                    .child(
                        Button::new("settings-mcp-import-zed-btn")
                            .outline()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("Zed")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_mcp_from_external_app(ExternalAppKind::Zed, cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(8.))
                    .items_end()
                    .flex_wrap()
                    .child(
                        settings_labeled_field(
                            "settings-mcp-import-path-label",
                            "Config file path",
                            p,
                            Input::new(self.external_config_path_input())
                                .id("settings-mcp-import-path-input")
                                .small()
                                .aria_label("Custom external MCP config file path"),
                        )
                        .flex_1()
                        .min_w(px(160.)),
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
                this.child(
                    div()
                        .id("settings-mcp-import-summary")
                        .test_support()
                        .a11y_static_text(format!("Imported from {app}"))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(p.success.opacity(0.12))
                        .border_1()
                        .border_color(p.success.opacity(0.35))
                        .text_size(px(11.5))
                        .font_family(mono.clone())
                        .text_color(p.success_on_tint)
                        .child(format!(
                            "{app}: imported {} & {}",
                            count_label(mcp_n as u64, "MCP server", "MCP servers"),
                            count_label(prov_n as u64, "provider", "providers"),
                        )),
                )
            });

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "MCP servers",
                "Give models tools by connecting MCP servers, either programs on this computer or remote URLs. Each call asks for your approval unless you chose Always allow for that tool.",
                p,
            ))
            .child(self.render_web_search_settings_card(cx))
            .child(servers_section)
            .child(add_card)
            .child(import_card)
    }
}
