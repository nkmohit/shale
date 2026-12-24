//! Focus rings and shadows.

use gpui_kit::component::box_shadow;
use gpui_kit::{App, BoxShadow, Styled as _, rgba};

use super::palette::ShalePalette;

/// Global focus-ring accessibility preferences synced with the active theme and user settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShaleFocusRingConfig {
    pub high_contrast_theme: bool,
    pub always_visible_focus_rings: bool,
}

impl gpui_kit::Global for ShaleFocusRingConfig {}

/// Updates the global `always_visible_focus_rings` preference read by [`ShalePalette::from_app`].
pub fn set_always_visible_focus_rings_global(enabled: bool, cx: &mut App) {
    let mut cfg = cx
        .try_global::<ShaleFocusRingConfig>()
        .copied()
        .unwrap_or_default();
    cfg.always_visible_focus_rings = enabled;
    cx.set_global(cfg);
}

/// Updates the global high-contrast theme flag read by [`ShalePalette::from_app`].
pub fn set_high_contrast_theme_global(enabled: bool, cx: &mut App) {
    let mut cfg = cx
        .try_global::<ShaleFocusRingConfig>()
        .copied()
        .unwrap_or_default();
    cfg.high_contrast_theme = enabled;
    cx.set_global(cfg);
}

/// Returns a zero-layout-shift 2px focus ring shadow tinted with the active accent,
/// automatically using high-visibility contrast when High-Contrast theme or
/// Always-Visible Focus Rings is enabled on `p`.
///
/// Only for elements with an opaque background, see [`focus_ring_shadow_for`].
#[must_use]
pub fn focus_ring_shadow(p: ShalePalette) -> Vec<BoxShadow> {
    focus_ring_shadow_for(p, p.high_visibility_focus_ring)
}

/// Returns a zero-layout-shift 2px accent focus ring followed by a faint 2px outer glow.
///
/// The ring must reach 3:1 against the surface around it (WCAG 2.2 SC 1.4.11) because some
/// controls show no other focus indicator, so only the decorative glow uses a low alpha.
/// The ring is fully opaque when `high_visibility` is enabled (high-contrast themes or
/// Always-Visible Focus Rings).
///
/// Only use this on elements with an opaque background. GPUI paints a drop shadow as a filled
/// rectangle behind the element, not as an outline, so without an opaque background the accent
/// shows through behind the content. Other elements need [`focus_ring_inset_shadow`].
#[must_use]
pub fn focus_ring_shadow_for(p: ShalePalette, high_visibility: bool) -> Vec<BoxShadow> {
    let ring_alpha = if high_visibility { 1.0 } else { 0.90 };
    vec![
        box_shadow(0., 0., 0., 2., p.primary.opacity(ring_alpha)),
        box_shadow(0., 0., 0., 4., p.primary.opacity(0.35)),
    ]
}

/// Returns a zero-layout-shift solid 2px accent ring drawn just inside the element's edge.
///
/// GPUI leaves the middle of an inset shadow clear, so this ring never tints the content and is
/// safe on elements with no background or a translucent one. It covers a 1px border.
#[must_use]
pub fn focus_ring_inset_shadow(p: ShalePalette) -> Vec<BoxShadow> {
    vec![box_shadow(0., 0., 0., 2., p.primary).inset()]
}

/// Extension trait applying consistent `:focus-visible` and Always-Visible focus rings
/// across interactive Shale controls.
pub trait ShaleFocusRingExt: Sized {
    /// Applies an accent border and a 2px inset focus ring on `:focus-visible`, and also on
    /// `.focus(...)` (including pointer focus) when `p.always_visible_focus_rings` is enabled.
    /// Works with any background, including none.
    fn shale_focus_ring(self, p: ShalePalette) -> Self;

    /// Applies a 2px focus ring shadow (without overriding border color) on `:focus-visible`,
    /// and also on `.focus(...)` when `p.always_visible_focus_rings` is enabled.
    /// The element must have an opaque background, see [`focus_ring_shadow_for`].
    fn shale_focus_ring_shadow_only(self, p: ShalePalette) -> Self;
}

impl<E> ShaleFocusRingExt for E
where
    E: gpui_kit::StatefulInteractiveElement,
{
    fn shale_focus_ring(self, p: ShalePalette) -> Self {
        let el = self
            .focus_visible(move |s| s.border_color(p.primary).shadow(focus_ring_inset_shadow(p)));
        if p.always_visible_focus_rings {
            el.focus(move |s| s.border_color(p.primary).shadow(focus_ring_inset_shadow(p)))
        } else {
            el
        }
    }

    fn shale_focus_ring_shadow_only(self, p: ShalePalette) -> Self {
        let el = self.focus_visible(move |s| s.shadow(focus_ring_shadow(p)));
        if p.always_visible_focus_rings {
            el.focus(move |s| s.shadow(focus_ring_shadow_for(p, true)))
        } else {
            el
        }
    }
}

/// Returns Indigo-tinted layered shadows for floating modals, popovers, and Quick Ask.
#[must_use]
pub fn popover_shadow(p: ShalePalette) -> Vec<BoxShadow> {
    if p.is_dark {
        vec![
            box_shadow(0., 2., 8., 0., rgba(0x09_0A_14_55).into()),
            box_shadow(0., 20., 56., -8., rgba(0x16_1B_38_88).into()),
            box_shadow(0., 0., 0., 1., rgba(0x7C_8C_FF_22).into()),
        ]
    } else {
        vec![
            box_shadow(0., 2., 6., 0., rgba(0x28_2F_66_10).into()),
            box_shadow(0., 18., 48., -8., rgba(0x28_2F_66_1C).into()),
        ]
    }
}
