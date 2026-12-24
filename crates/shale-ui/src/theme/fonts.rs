//! Font families and the fonts that stand in for missing ones.

use std::sync::{Arc, LazyLock};

use gpui_kit::{App, FontFeatures, FontId, SharedString, TextSystem, font};

static TABULAR_MONO_FEATURES: LazyLock<FontFeatures> =
    LazyLock::new(|| FontFeatures(Arc::new(vec![("tnum".into(), 1), ("zero".into(), 1)])));

/// Returns OpenType `tnum` + `zero` features for aligned tabular numerals with slashed zeros.
#[must_use]
pub fn tabular_mono_features() -> FontFeatures {
    TABULAR_MONO_FEATURES.clone()
}

/// Virtual GPUI family mapped to the native OS UI font (`.AppleSystemUIFont` on macOS,
/// `Segoe UI` on Windows, system sans fallback on Linux).
pub const SYSTEM_UI_FONT_FAMILY: &str = ".SystemUIFont";

/// Sentinel family name that is never installed on any host OS, used to discover
/// which [`FontId`] GPUI's fallback stack resolves missing font requests to.
const MISSING_FONT_PROBE: &str = "__shale_missing_font_probe__";

/// Prioritized monospace fallback families for macOS.
pub(super) const MACOS_MONO_FALLBACKS: &[&str] = &[
    "JetBrains Mono",
    "SF Mono",
    "Menlo",
    "Monaco",
    "Courier New",
    "Cascadia Mono",
    "Consolas",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Ubuntu Mono",
];

/// Prioritized monospace fallback families for Windows.
pub(super) const WINDOWS_MONO_FALLBACKS: &[&str] = &[
    "JetBrains Mono",
    "Cascadia Mono",
    "Cascadia Code",
    "Consolas",
    "Courier New",
    "SF Mono",
    "Menlo",
    "Monaco",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Ubuntu Mono",
];

/// Prioritized monospace fallback families for Linux and other Unix platforms.
pub(super) const LINUX_MONO_FALLBACKS: &[&str] = &[
    "JetBrains Mono",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Ubuntu Mono",
    "FreeMono",
    "Courier 10 Pitch",
    "Courier New",
    "SF Mono",
    "Menlo",
    "Monaco",
    "Cascadia Mono",
    "Consolas",
];

/// Prioritized prose/UI fallback families for macOS.
///
/// `.SystemUIFont` resolves via GPUI to `.AppleSystemUIFont` (San Francisco),
/// keeping prose on the native macOS UI font instead of falling back to Helvetica.
pub(super) const MACOS_SANS_FALLBACKS: &[&str] = &[
    "Inter",
    SYSTEM_UI_FONT_FAMILY,
    "SF Pro Text",
    "SF Pro",
    "Helvetica Neue",
    "Helvetica",
    "Arial",
];

/// Prioritized prose/UI fallback families for Windows.
const WINDOWS_SANS_FALLBACKS: &[&str] = &["Inter", SYSTEM_UI_FONT_FAMILY, "Segoe UI", "Arial"];

/// Prioritized prose/UI fallback families for Linux and other Unix platforms.
pub(super) const LINUX_SANS_FALLBACKS: &[&str] = &[
    "Inter",
    "Adwaita Sans",
    "Ubuntu",
    "Cantarell",
    "Noto Sans",
    "Liberation Sans",
    "DejaVu Sans",
    SYSTEM_UI_FONT_FAMILY,
];

#[must_use]
const fn platform_mono_fallbacks() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        MACOS_MONO_FALLBACKS
    } else if cfg!(target_os = "windows") {
        WINDOWS_MONO_FALLBACKS
    } else {
        LINUX_MONO_FALLBACKS
    }
}

#[must_use]
const fn platform_sans_fallbacks() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        MACOS_SANS_FALLBACKS
    } else if cfg!(target_os = "windows") {
        WINDOWS_SANS_FALLBACKS
    } else {
        LINUX_SANS_FALLBACKS
    }
}

#[must_use]
const fn default_platform_mono_font() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else if cfg!(target_os = "windows") {
        "Consolas"
    } else {
        "DejaVu Sans Mono"
    }
}

pub(super) fn resolve_font_family_with(
    requested: &str,
    fallbacks: &[&str],
    mut is_installed: impl FnMut(&str) -> bool,
    last_resort: &str,
) -> SharedString {
    let trimmed = requested.trim();
    if !trimmed.is_empty() && is_installed(trimmed) {
        return SharedString::from(trimmed.to_owned());
    }
    for &candidate in fallbacks {
        if candidate == trimmed {
            continue;
        }
        if is_installed(candidate) {
            return SharedString::from(candidate);
        }
    }
    SharedString::from(last_resort.to_owned())
}

fn missing_font_resolution(text_system: &TextSystem) -> (FontId, Option<SharedString>) {
    let missing_id = text_system.resolve_font(&font(MISSING_FONT_PROBE));
    let missing_family = text_system
        .get_font_for_id(missing_id)
        .map(|resolved| resolved.family);
    (missing_id, missing_family)
}

fn is_font_installed_in_text_system(
    text_system: &TextSystem,
    family: &str,
    missing_id: FontId,
    missing_family: Option<&str>,
    allow_fallback_family_match: bool,
) -> bool {
    let resolved_id = text_system.resolve_font(&font(family.to_owned()));
    if resolved_id != missing_id {
        return true;
    }
    allow_fallback_family_match
        && missing_family
            .is_some_and(|fallback| fallback != MISSING_FONT_PROBE && fallback == family)
}

/// Resolves `requested` or the first installed family of `fallbacks` in `text_system`.
///
/// The fallback list is a parameter so that each platform's order can be tested on any host.
pub(super) fn resolve_installed_font_family(
    text_system: &TextSystem,
    requested: &str,
    fallbacks: &[&str],
    allow_fallback_family_match: bool,
    last_resort: &str,
) -> SharedString {
    let (missing_id, missing_family) = missing_font_resolution(text_system);
    resolve_font_family_with(
        requested,
        fallbacks,
        |candidate| {
            is_font_installed_in_text_system(
                text_system,
                candidate,
                missing_id,
                missing_family.as_deref(),
                allow_fallback_family_match,
            )
        },
        last_resort,
    )
}

/// Resolves the preferred monospace font family against GPUI's active [`TextSystem`].
///
/// When `requested` (e.g. `"JetBrains Mono"`) is not installed on the host OS, GPUI's
/// default fallback stack would otherwise resolve it to a proportional font such as
/// `Helvetica` on macOS, breaking column alignment in code blocks, diffs, and telemetry.
/// This probes `requested` followed by a prioritized platform monospace fallback list
/// and returns the first installed fixed-width family.
#[must_use]
pub fn resolve_mono_font_family(requested: &str, cx: &App) -> SharedString {
    let text_system = cx.text_system();
    if cfg!(target_family = "wasm") && text_system.all_font_names().is_empty() {
        return SharedString::from(default_platform_mono_font());
    }
    let resolved = resolve_installed_font_family(
        text_system,
        requested,
        platform_mono_fallbacks(),
        false,
        default_platform_mono_font(),
    );
    if resolved.as_ref() != requested.trim() {
        tracing::debug!(
            requested = %requested,
            resolved = %resolved,
            "requested monospace font unavailable; using fixed-width fallback"
        );
    }
    resolved
}

/// Resolves the preferred prose/UI font family against GPUI's active [`TextSystem`].
///
/// When `requested` (e.g. `"Inter"`) is not installed on the host OS, this falls back
/// to the platform's native UI/prose font (`.SystemUIFont` / San Francisco on macOS,
/// Segoe UI on Windows, desktop sans on Linux) rather than leaving GPUI to fall through
/// to Helvetica.
#[must_use]
pub fn resolve_sans_font_family(requested: &str, cx: &App) -> SharedString {
    let text_system = cx.text_system();
    if cfg!(target_family = "wasm") && text_system.all_font_names().is_empty() {
        return SharedString::from(SYSTEM_UI_FONT_FAMILY);
    }
    let resolved = resolve_installed_font_family(
        text_system,
        requested,
        platform_sans_fallbacks(),
        true,
        SYSTEM_UI_FONT_FAMILY,
    );
    if resolved.as_ref() != requested.trim() {
        tracing::debug!(
            requested = %requested,
            resolved = %resolved,
            "requested prose font unavailable; using native UI fallback"
        );
    }
    resolved
}
