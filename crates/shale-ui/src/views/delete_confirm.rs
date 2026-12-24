//! Confirmation dialog shown before any destructive delete.
//!
//! Deletes are irreversible, so a delete button only records a [`PendingDelete`]. UI state
//! changes and the matching [`AppCommand`] are deferred to
//! [`ShaleRootView::confirm_pending_delete`].

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    ClickEvent, Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Styled as _, Window, div, prelude::*, px,
};
use shale_core::AppCommand;

use crate::local_models::delete_question;
use crate::state::{DeleteTarget, PendingDelete};
use crate::theme::{ShalePalette, popover_shadow};
use crate::views::ShaleRootView;

/// Returns the dialog title, consequence text, and confirm button label for `pending`.
fn delete_copy(pending: &PendingDelete) -> (&'static str, String, &'static str) {
    match &pending.target {
        DeleteTarget::LocalModel {
            model, base_url, ..
        } => ("Delete model?", delete_question(model, base_url), "Delete"),
    }
}

impl ShaleRootView {
    /// Opens the confirmation dialog for `target`, focusing Cancel so that a stray `Enter` never
    /// deletes anything.
    pub(crate) fn request_delete(
        &mut self,
        target: DeleteTarget,
        name: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.pending_delete = Some(PendingDelete {
            target,
            name: name.into(),
        });
        self.delete_confirm_previous_focus = window.focused(cx);
        self.delete_confirm_cancel_focus.focus(window, cx);
        cx.notify();
    }

    /// Closes the confirmation dialog without deleting anything and restores focus.
    pub(crate) fn cancel_pending_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.pending_delete = None;
        match self.delete_confirm_previous_focus.take() {
            Some(previous) => previous.focus(window, cx),
            None => self.focus_handle.focus(window, cx),
        }
        cx.notify();
    }

    /// Applies the pending delete to UI state and emits its [`AppCommand`].
    pub(crate) fn confirm_pending_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.state.pending_delete.take() else {
            return;
        };
        // The control that opened the dialog disappears together with the deleted item.
        self.delete_confirm_previous_focus = None;
        self.focus_handle.focus(window, cx);

        match pending.target {
            DeleteTarget::LocalModel {
                provider_id,
                base_url,
                model,
            } => {
                self.emit_command(AppCommand::DeleteLocalModel {
                    provider_id,
                    base_url,
                    model: model.name,
                });
            }
        }
        cx.notify();
    }

    pub(crate) fn render_delete_confirm(
        &self,
        pending: &PendingDelete,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let (title, message, confirm_label) = delete_copy(pending);

        let card = v_flex()
            .id("delete-confirm-card")
            .w_full()
            .max_w(px(420.))
            .mx(px(16.))
            .p(px(18.))
            .gap(px(12.))
            .rounded(px(12.))
            .bg(p.popover)
            .border_1()
            .border_color(p.border)
            .shadow(popover_shadow(p))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .small()
                            .text_color(p.danger),
                    )
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(title),
                    ),
            )
            .child(
                div()
                    .id("delete-confirm-message")
                    .test_support()
                    .aria_label(message.clone())
                    .text_size(px(12.5))
                    .text_color(p.muted_foreground)
                    .child(message.clone()),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .justify_end()
                    .child(
                        Button::new("delete-confirm-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .track_focus(&self.delete_confirm_cancel_focus)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_pending_delete(window, cx);
                            })),
                    )
                    .child(
                        Button::new("delete-confirm-accept")
                            .danger()
                            .small()
                            .label(confirm_label)
                            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                                // The first click of a double-click can open this dialog with
                                // this button under the pointer. Platforms count clicks by
                                // position and time, not by element, so the second one arrives
                                // here with a count of 2. Keyboard clicks always count as 1.
                                if event.click_count() > 1 {
                                    return;
                                }
                                this.confirm_pending_delete(window, cx);
                            })),
                    ),
            )
            // Keep Tab / Shift-Tab inside the dialog.
            .focus_trap("delete-confirm-focus-trap", &self.delete_confirm_focus);

        div()
            .id("shale-delete-confirm")
            .test_support()
            .aria_label(format!("{title} {message}"))
            .absolute()
            .inset_0()
            .occlude()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(140.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.cancel_pending_delete(window, cx);
                }),
            )
            .child(card)
    }
}
