//! Sign-in and tool permissions of one MCP server.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    ClipboardItem, Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, div, prelude::*, px,
};
use shale_core::mcp::scoped_tool_key;
use shale_core::{AppCommand, McpAuthStatus, McpServerConfig};

use crate::state::McpToolPermission;
use crate::theme::{ShalePalette, UiFontScale};
use crate::views::a11y::AccessibleElementExt as _;
use crate::views::thread::{render_syntax_json_box, render_tool_hints};
use crate::views::{ShaleRootView, approval_args};

impl ShaleRootView {
    /// OAuth account label and sign-in buttons for one MCP server row.
    pub(super) fn render_mcp_auth_controls(
        &self,
        idx: usize,
        cfg: &McpServerConfig,
        status: McpAuthStatus,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = ShalePalette::from_app(cx);
        let (account, can_sign_in, sign_out_label) = match status {
            McpAuthStatus::SignInRequired => (None, true, None),
            McpAuthStatus::SigningIn { .. } => (None, false, Some("Cancel sign-in")),
            McpAuthStatus::SignedIn {
                account,
                issuer,
                needs_reauthorization,
            } => {
                let label = match account {
                    Some(account) => format!("Signed in as {account}"),
                    None => {
                        let host = issuer.split_once("://").map_or(issuer.as_str(), |(_, h)| h);
                        format!("Signed in via {}", host.split('/').next().unwrap_or(host))
                    }
                };
                (Some(label), needs_reauthorization, Some("Sign out"))
            }
        };
        let (sign_in_id, sign_out_id) = (cfg.id.clone(), cfg.id.clone());
        h_flex()
            .gap(px(6.))
            .items_center()
            .when_some(account, |this, account| {
                this.child(
                    div()
                        .id(SharedString::from(format!("settings-mcp-account-{idx}")))
                        .test_support()
                        .max_w(px(220.))
                        .truncate()
                        .text_size(px(11.5))
                        .text_color(p.muted_foreground)
                        .child(account),
                )
            })
            .when(can_sign_in && cfg.enabled, |this| {
                this.child(
                    Button::new(SharedString::from(format!("settings-mcp-sign-in-{idx}")))
                        .outline()
                        .xsmall()
                        .label("Sign in")
                        .accessibility_label(format!("Sign in to MCP server {}", cfg.name))
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.emit_command(AppCommand::SignInMcpServer {
                                server_id: sign_in_id.clone(),
                            });
                        })),
                )
            })
            .when_some(sign_out_label, |this, label| {
                this.child(
                    Button::new(SharedString::from(format!("settings-mcp-sign-out-{idx}")))
                        .ghost()
                        .xsmall()
                        .label(label)
                        .accessibility_label(format!("{label}: MCP server {}", cfg.name))
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.emit_command(AppCommand::SignOutMcpServer {
                                server_id: sign_out_id.clone(),
                            });
                        })),
                )
            })
    }

    /// Lists one MCP server's tools with an "Ask / Always allow" choice each.
    pub(super) fn render_mcp_tool_permissions(
        &self,
        server_ix: usize,
        server_id: &str,
        server_name: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = ShalePalette::from_app(cx);
        let tools = self.state.mcp_tool_permissions(server_id);
        let has_grants = tools
            .iter()
            .any(|tool| tool.always_allowed || tool.is_revocation_unsaved);
        let revoke_all_id = server_id.to_owned();

        let mut rows = v_flex()
            .id(("settings-mcp-tool-list", server_ix))
            .w_full()
            .max_h(px(360.))
            .overflow_y_scroll()
            .gap(px(8.));
        if tools.is_empty() {
            rows = rows.child(
                div()
                    .text_size(px(12.))
                    .text_color(p.muted_foreground)
                    .child("No tools to show. Tools appear here while the server is connected."),
            );
        }
        for tool in tools {
            rows = rows.child(self.render_mcp_tool_permission(server_id, tool, cx));
        }

        v_flex()
            .id(("settings-mcp-tool-permissions", server_ix))
            .test_support()
            .w_full()
            .px(px(14.))
            .py(px(10.))
            .gap(px(8.))
            .border_t_1()
            .border_color(p.border_subtle)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child("Tools set to Always allow run without asking you first."),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "settings-mcp-revoke-all-{server_ix}"
                        )))
                        .ghost()
                        .danger()
                        .xsmall()
                        .label("Revoke all grants")
                        .accessibility_label(format!("Revoke all grants of {server_name}"))
                        .tooltip(format!("Revoke all grants of {server_name}"))
                        .disabled(!has_grants)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.revoke_server_always_allow(&revoke_all_id, cx);
                        })),
                    ),
            )
            .child(rows)
    }

    /// One tool of [`Self::render_mcp_tool_permissions`].
    ///
    /// There is no approval card for a grant that is given here, so the row shows
    /// what the user decides on: name, title, hints and, unfolded, the definition.
    /// "Always allow" sends the definition this row was drawn with. The engine
    /// refuses the grant if the tool has changed since.
    fn render_mcp_tool_permission(
        &self,
        server_id: &str,
        tool: McpToolPermission,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let label = approval_args::visible_label(&tool.name);
        let scoped_key = scoped_tool_key(server_id, &tool.name);
        // GPUI keeps the focus and a pressed mouse button by id. An id made from the position
        // would hand them to another tool when the server changes its list.
        let id = |part: &str| SharedString::from(format!("settings-mcp-tool-{part}-{scoped_key}"));
        let definition_open =
            self.state.expanded_mcp_definition.as_deref() == Some(scoped_key.as_str());
        let McpToolPermission {
            name,
            title,
            hints,
            definition,
            always_allowed,
            is_revocation_unsaved,
        } = tool;

        let status = if is_revocation_unsaved && !always_allowed {
            Some((
                "Not saved: may be always allowed again after a restart",
                p.warning,
            ))
        } else if definition.is_none() {
            Some(("not available now", p.tertiary))
        } else {
            None
        };
        let definition_box = definition
            .as_ref()
            .filter(|_| definition_open)
            .map(|value| {
                let preview = approval_args::preview_tool_arguments(value, true);
                let aria = SharedString::from(preview.visible_text);
                render_syntax_json_box(
                    &preview.lines,
                    id("definition").into(),
                    aria,
                    p,
                    UiFontScale::from_app(cx),
                    mono.clone(),
                )
            });

        // The box shortens a very long definition, so the whole text can be copied.
        let copy_definition = definition
            .as_ref()
            .filter(|value| definition_open && !approval_args::arguments_too_deep(value))
            .and_then(|value| serde_json::to_string_pretty(value).ok())
            .map(|text| {
                Button::new(id("copy-definition"))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Copy)
                    .label("Copy")
                    .accessibility_label(format!("Copy the definition of {label}"))
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    })
            });

        let toggled_key = scoped_key.clone();
        let (ask_server, ask_tool) = (server_id.to_owned(), name.clone());
        let ask = Button::new(id("ask"))
            .xsmall()
            .outline()
            .label("Ask")
            .selected(!always_allowed)
            .toggled(!always_allowed)
            .accessibility_label(format!("Ask: {label}"))
            .on_click(cx.listener(move |this, _, _, cx| {
                // Also tries again to save a revocation that is only in effect
                // until the next start.
                if always_allowed || is_revocation_unsaved {
                    this.revoke_tool_always_allow(&ask_server, &ask_tool, cx);
                }
            }));
        let has_definition = definition.is_some();
        let (allow_server, allow_tool) = (server_id.to_owned(), name);
        let allow = Button::new(id("allow"))
            .xsmall()
            .outline()
            .label("Always allow")
            .selected(always_allowed)
            .toggled(always_allowed)
            .accessibility_label(format!("Always allow: {label}"))
            // The engine can only grant a tool that the server offers right now.
            .disabled(!has_definition && !always_allowed)
            .on_click(cx.listener(move |this, _, _, cx| {
                if !always_allowed && let Some(shown) = definition.clone() {
                    this.grant_tool_always_allow(&allow_server, &allow_tool, shown, cx);
                }
            }));

        v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(4.))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.))
                            .font_family(mono)
                            .text_color(p.foreground)
                            .child(label.clone()),
                    )
                    .children(status.map(|(text, color)| {
                        div()
                            .id(id("status"))
                            .test_support()
                            .a11y_static_text(text)
                            .text_size(px(11.))
                            .text_color(color)
                            .child(text)
                    }))
                    .child(
                        h_flex()
                            .gap(px(4.))
                            .flex_shrink_0()
                            .children(copy_definition)
                            .when(has_definition, |row| {
                                row.child(
                                    Button::new(id("details"))
                                        .ghost()
                                        .xsmall()
                                        .label("Definition")
                                        .accessibility_label(format!("Definition of {label}"))
                                        .aria_expanded(definition_open)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.expanded_mcp_definition =
                                                (!definition_open).then(|| toggled_key.clone());
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(ask)
                            .child(allow),
                    ),
            )
            .when(title.is_some() || !hints.is_empty(), |row| {
                row.child(render_tool_hints(
                    id("hints").into(),
                    title.as_deref().map(approval_args::visible_label),
                    &hints,
                    p,
                    UiFontScale::from_app(cx),
                ))
            })
            .children(definition_box)
    }
}
