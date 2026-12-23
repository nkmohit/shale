//! Shared accessibility semantics for custom (`div`-based) elements.
//!
//! GPUI adds an element to the native accessibility tree only when it has both an `.id(..)`
//! and a role. `aria_label` on an element without a role is silently dropped, so every
//! interactive custom element must declare one. `tests/ui_interactions/accessible_roles.rs`
//! enforces this.

use gpui_kit::{SharedString, StatefulInteractiveElement};

/// Accessibility role, renamed because `shale_core::Role` is the author of a message.
pub(crate) use gpui_kit::Role as AccessRole;
pub(crate) use gpui_kit::{Orientation, Toggled};

/// Role and state combinations shared by Shale's custom controls.
pub(crate) trait AccessibleElementExt: StatefulInteractiveElement + Sized {
    /// Exposes non-interactive text that is painted from a plain string, which GPUI does not
    /// add to the accessibility tree by itself.
    ///
    /// AccessKit reads the content of a [`AccessRole::Label`] from its value on Windows and
    /// Linux, and also exposes the label as the element title on macOS, so both are set.
    fn a11y_static_text(self, text: impl Into<SharedString>) -> Self {
        let text = text.into();
        self.role(AccessRole::Label)
            .aria_label(text.clone())
            .aria_value(text)
    }

    /// A button that stays pressed while `on` is true.
    fn a11y_toggle_button(self, on: bool) -> Self {
        self.role(AccessRole::Button).aria_toggled(toggled(on))
    }

    /// One choice of a segmented control. Its parent must be an [`AccessRole::RadioGroup`].
    fn a11y_radio(self, checked: bool) -> Self {
        self.role(AccessRole::RadioButton)
            .aria_toggled(toggled(checked))
    }
}

impl<E: StatefulInteractiveElement> AccessibleElementExt for E {}

fn toggled(on: bool) -> Toggled {
    if on { Toggled::True } else { Toggled::False }
}
