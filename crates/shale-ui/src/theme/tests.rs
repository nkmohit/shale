use std::borrow::Cow;
use std::io::{Error as IoError, ErrorKind};
use std::sync::Arc;

use gpui_kit::component::{ActiveTheme as _, Theme};
use gpui_kit::{
    Bounds, DevicePixels, Font, FontMetrics, FontRun, GlyphId, LineLayout, NoopTextSystem, Pixels,
    PlatformTextSystem, RenderGlyphParams, Result as GpuiResult, Size, TestAppContext,
    TestDispatcher, TextRenderingMode, size,
};
use gpui_kit::{FontId, TextSystem, font, hsla, px, rgb};
use shale_core::{RgbaColor, import_zed_theme_json};

use super::apply::{apply_shale_dark, apply_shale_theme};
use super::builtin_all_themes;
use super::fonts::{
    LINUX_MONO_FALLBACKS, LINUX_SANS_FALLBACKS, MACOS_MONO_FALLBACKS, MACOS_SANS_FALLBACKS,
    SYSTEM_UI_FONT_FAMILY, WINDOWS_MONO_FALLBACKS, resolve_font_family_with,
    resolve_installed_font_family,
};
use super::palette::{
    DerivedTextColors, DerivedTextInputs, ShalePalette, core_rgba_to_hsla, derive_wcag_aa_tertiary,
    hsla_contrast_ratio_over, hsla_to_core_rgba,
};

fn among<'a>(installed: &'a [&'a str]) -> impl FnMut(&str) -> bool + 'a {
    move |candidate| installed.contains(&candidate)
}

#[test]
fn mono_fallback_prefers_requested_jetbrains_mono_when_installed() {
    for (fallbacks, last_resort) in [
        (MACOS_MONO_FALLBACKS, "Menlo"),
        (WINDOWS_MONO_FALLBACKS, "Consolas"),
        (LINUX_MONO_FALLBACKS, "DejaVu Sans Mono"),
    ] {
        let installed = [
            "Helvetica",
            "JetBrains Mono",
            "Menlo",
            "Consolas",
            "DejaVu Sans Mono",
        ];
        let resolved =
            resolve_font_family_with("JetBrains Mono", fallbacks, among(&installed), last_resort);
        assert_eq!(resolved.as_ref(), "JetBrains Mono");
    }
}

#[test]
fn mono_fallback_macos_resolves_fixed_width_when_jetbrains_mono_absent() {
    let with_sf_mono = ["Helvetica", "SF Mono", "Menlo", "Monaco", "Courier New"];
    assert_eq!(
        resolve_font_family_with(
            "JetBrains Mono",
            MACOS_MONO_FALLBACKS,
            among(&with_sf_mono),
            "Menlo",
        )
        .as_ref(),
        "SF Mono"
    );

    let stock_macos = [
        "Helvetica",
        "Helvetica Neue",
        "Menlo",
        "Monaco",
        "Courier New",
    ];
    assert_eq!(
        resolve_font_family_with(
            "JetBrains Mono",
            MACOS_MONO_FALLBACKS,
            among(&stock_macos),
            "Menlo",
        )
        .as_ref(),
        "Menlo"
    );

    let without_menlo = ["Helvetica", "Monaco", "Courier New"];
    assert_eq!(
        resolve_font_family_with(
            "JetBrains Mono",
            MACOS_MONO_FALLBACKS,
            among(&without_menlo),
            "Menlo",
        )
        .as_ref(),
        "Monaco"
    );

    let courier_only = ["Helvetica", "Courier New"];
    assert_eq!(
        resolve_font_family_with(
            "JetBrains Mono",
            MACOS_MONO_FALLBACKS,
            among(&courier_only),
            "Menlo",
        )
        .as_ref(),
        "Courier New"
    );
}

#[test]
fn mono_fallback_windows_and_linux_orders() {
    let win_modern = ["Segoe UI", "Cascadia Mono", "Consolas", "Courier New"];
    assert_eq!(
        resolve_font_family_with(
            "JetBrains Mono",
            WINDOWS_MONO_FALLBACKS,
            among(&win_modern),
            "Consolas",
        )
        .as_ref(),
        "Cascadia Mono"
    );

    let win_legacy = ["Segoe UI", "Consolas", "Courier New"];
    assert_eq!(
        resolve_font_family_with(
            "JetBrains Mono",
            WINDOWS_MONO_FALLBACKS,
            among(&win_legacy),
            "Consolas",
        )
        .as_ref(),
        "Consolas"
    );

    let linux_dejavu = ["DejaVu Sans", "DejaVu Sans Mono", "Liberation Mono"];
    assert_eq!(
        resolve_font_family_with(
            "JetBrains Mono",
            LINUX_MONO_FALLBACKS,
            among(&linux_dejavu),
            "DejaVu Sans Mono",
        )
        .as_ref(),
        "DejaVu Sans Mono"
    );

    let linux_liberation = ["Ubuntu", "Liberation Mono", "Ubuntu Mono"];
    assert_eq!(
        resolve_font_family_with(
            "JetBrains Mono",
            LINUX_MONO_FALLBACKS,
            among(&linux_liberation),
            "DejaVu Sans Mono",
        )
        .as_ref(),
        "Liberation Mono"
    );
}

#[test]
fn mono_fallback_honors_custom_installed_font_and_blank_requests() {
    let installed = ["Helvetica", "Fira Code", "Menlo"];
    assert_eq!(
        resolve_font_family_with(
            "Fira Code",
            MACOS_MONO_FALLBACKS,
            among(&installed),
            "Menlo"
        )
        .as_ref(),
        "Fira Code"
    );
    assert_eq!(
        resolve_font_family_with("   ", MACOS_MONO_FALLBACKS, among(&installed), "Menlo").as_ref(),
        "Menlo"
    );
}

#[test]
fn sans_fallback_keeps_inter_or_falls_back_to_native_ui_font() {
    let mac_without_inter = ["Helvetica", SYSTEM_UI_FONT_FAMILY, "Menlo"];
    assert_eq!(
        resolve_font_family_with(
            "Inter",
            MACOS_SANS_FALLBACKS,
            among(&mac_without_inter),
            SYSTEM_UI_FONT_FAMILY,
        )
        .as_ref(),
        SYSTEM_UI_FONT_FAMILY
    );

    let mac_with_inter = ["Helvetica", "Inter", SYSTEM_UI_FONT_FAMILY, "Menlo"];
    assert_eq!(
        resolve_font_family_with(
            "Inter",
            MACOS_SANS_FALLBACKS,
            among(&mac_with_inter),
            SYSTEM_UI_FONT_FAMILY,
        )
        .as_ref(),
        "Inter"
    );

    let linux_without_inter = ["DejaVu Sans", "Liberation Sans", "DejaVu Sans Mono"];
    assert_eq!(
        resolve_font_family_with(
            "Inter",
            LINUX_SANS_FALLBACKS,
            among(&linux_without_inter),
            SYSTEM_UI_FONT_FAMILY,
        )
        .as_ref(),
        "Liberation Sans"
    );
}

/// Synthetic [`PlatformTextSystem`] simulating a host OS with an explicit list
/// of installed font families, fixed-width metrics for monospace families, and
/// proportional metrics for prose families.
struct MockFontTextSystem {
    families: Vec<(&'static str, bool)>,
}

impl MockFontTextSystem {
    fn new(families: Vec<(&'static str, bool)>) -> Self {
        Self { families }
    }

    fn is_mono(&self, font_id: FontId) -> bool {
        self.families
            .get(font_id.0.saturating_sub(1))
            .is_some_and(|(_, mono)| *mono)
    }
}

impl PlatformTextSystem for MockFontTextSystem {
    fn add_fonts(&self, _fonts: Vec<Cow<'static, [u8]>>) -> GpuiResult<()> {
        Ok(())
    }

    fn all_font_names(&self) -> Vec<String> {
        self.families
            .iter()
            .filter(|(name, _)| !name.starts_with('.'))
            .map(|(name, _)| (*name).to_owned())
            .collect()
    }

    fn font_id(&self, descriptor: &Font) -> GpuiResult<FontId> {
        self.families
            .iter()
            .position(|(name, _)| *name == descriptor.family.as_ref())
            .map(|idx| FontId(idx + 1))
            .ok_or_else(|| {
                IoError::new(
                    ErrorKind::NotFound,
                    format!("font not installed: {}", descriptor.family),
                )
                .into()
            })
    }

    fn font_metrics(&self, font_id: FontId) -> FontMetrics {
        NoopTextSystem.font_metrics(font_id)
    }

    fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> GpuiResult<Bounds<f32>> {
        NoopTextSystem.typographic_bounds(font_id, glyph_id)
    }

    fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> GpuiResult<Size<f32>> {
        if self.is_mono(font_id) {
            Ok(size(602.0, 0.0))
        } else {
            let width = match char::from_u32(glyph_id.0) {
                Some('i') => 222.0,
                Some('W') => 944.0,
                Some('0') => 556.0,
                Some(' ') => 278.0,
                _ => 520.0,
            };
            Ok(size(width, 0.0))
        }
    }

    fn glyph_for_char(&self, _font_id: FontId, ch: char) -> Option<GlyphId> {
        Some(GlyphId(ch as u32))
    }

    fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> GpuiResult<Bounds<DevicePixels>> {
        NoopTextSystem.glyph_raster_bounds(params)
    }

    fn rasterize_glyph(
        &self,
        params: &RenderGlyphParams,
        raster_bounds: Bounds<DevicePixels>,
    ) -> GpuiResult<(Size<DevicePixels>, Vec<u8>)> {
        NoopTextSystem.rasterize_glyph(params, raster_bounds)
    }

    fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
        NoopTextSystem.layout_line(text, font_size, runs)
    }

    fn recommended_rendering_mode(&self, font_id: FontId, font_size: Pixels) -> TextRenderingMode {
        NoopTextSystem.recommended_rendering_mode(font_id, font_size)
    }
}

fn assert_fixed_width_advances(text_system: &TextSystem, family: &str) {
    let font_id = text_system.resolve_font(&font(family.to_owned()));
    let font_size = px(14.0);
    let advances: Vec<f32> = ['i', 'W', '0', ' ']
        .into_iter()
        .map(|ch| {
            f32::from(
                text_system
                    .advance(font_id, font_size, ch)
                    .expect("glyph advance")
                    .width,
            )
        })
        .collect();
    let baseline = advances[0];
    assert!(baseline > 0.0, "expected positive advance for {family}");
    for (ch, adv) in ['i', 'W', '0', ' '].into_iter().zip(advances) {
        assert!(
            (adv - baseline).abs() < 0.05,
            "expected fixed-width advance for {family:?} char {ch:?}: got {adv}px vs 'i'={baseline}px"
        );
    }
}

fn assert_proportional_advances(text_system: &TextSystem, family: &str) {
    let font_id = text_system.resolve_font(&font(family.to_owned()));
    let font_size = px(14.0);
    let i_adv = f32::from(
        text_system
            .advance(font_id, font_size, 'i')
            .expect("i advance")
            .width,
    );
    let w_adv = f32::from(
        text_system
            .advance(font_id, font_size, 'W')
            .expect("W advance")
            .width,
    );
    assert!(
        i_adv < w_adv,
        "expected proportional prose font {family:?} to have 'i' ({i_adv}px) < 'W' ({w_adv}px)"
    );
}

#[test]
fn gpui_theme_falls_back_to_installed_monospace_and_separate_prose_when_preferred_absent() {
    let mock = Arc::new(MockFontTextSystem::new(vec![
        ("Helvetica", false),
        (SYSTEM_UI_FONT_FAMILY, false),
        ("Menlo", true),
        ("Monaco", true),
    ]));
    let cx = TestAppContext::build_with_text_system(TestDispatcher::new(0), None, mock);
    cx.update(|cx| {
        gpui_kit::init(cx);
        apply_shale_dark(cx);

        assert_eq!(cx.theme().mono_font_family.as_ref(), "Menlo");
        assert_eq!(
            gpui_kit::base::Theme::global(cx)
                .tokens
                .typography
                .mono
                .as_ref(),
            "Menlo"
        );
        assert_ne!(cx.theme().mono_font_family.as_ref(), "Helvetica");
        assert_eq!(cx.theme().font_family.as_ref(), SYSTEM_UI_FONT_FAMILY);
        assert_eq!(
            gpui_kit::base::Theme::global(cx)
                .tokens
                .typography
                .sans
                .as_ref(),
            SYSTEM_UI_FONT_FAMILY
        );

        assert_fixed_width_advances(cx.text_system(), cx.theme().mono_font_family.as_ref());
        assert_proportional_advances(cx.text_system(), cx.theme().font_family.as_ref());
    });
}

#[test]
fn gpui_theme_preserves_jetbrains_mono_and_inter_when_installed() {
    let mock = Arc::new(MockFontTextSystem::new(vec![
        ("Helvetica", false),
        (SYSTEM_UI_FONT_FAMILY, false),
        ("Inter", false),
        ("JetBrains Mono", true),
        ("Menlo", true),
    ]));
    let cx = TestAppContext::build_with_text_system(TestDispatcher::new(0), None, mock);
    cx.update(|cx| {
        gpui_kit::init(cx);
        apply_shale_dark(cx);

        assert_eq!(cx.theme().mono_font_family.as_ref(), "JetBrains Mono");
        assert_eq!(
            gpui_kit::base::Theme::global(cx)
                .tokens
                .typography
                .mono
                .as_ref(),
            "JetBrains Mono"
        );
        assert_eq!(cx.theme().font_family.as_ref(), "Inter");
        assert_eq!(
            gpui_kit::base::Theme::global(cx)
                .tokens
                .typography
                .sans
                .as_ref(),
            "Inter"
        );

        assert_fixed_width_advances(cx.text_system(), cx.theme().mono_font_family.as_ref());
        assert_proportional_advances(cx.text_system(), cx.theme().font_family.as_ref());
    });
}

#[test]
fn gpui_theme_handles_fallback_stack_prose_collision_on_minimal_linux_font_set() {
    let mock = Arc::new(MockFontTextSystem::new(vec![
        ("DejaVu Sans", false),
        ("DejaVu Sans Mono", true),
    ]));
    let cx = TestAppContext::build_with_text_system(TestDispatcher::new(0), None, mock);
    cx.update(|cx| {
        gpui_kit::init(cx);
        apply_shale_dark(cx);

        assert_eq!(cx.theme().mono_font_family.as_ref(), "DejaVu Sans Mono");
        assert_eq!(
            gpui_kit::base::Theme::global(cx)
                .tokens
                .typography
                .mono
                .as_ref(),
            "DejaVu Sans Mono"
        );
        assert_fixed_width_advances(cx.text_system(), cx.theme().mono_font_family.as_ref());

        // The theme uses the host's prose list, and only the Linux one names DejaVu Sans,
        // so pass that list in explicitly to cover the collision on every OS.
        let prose = resolve_installed_font_family(
            cx.text_system(),
            "Inter",
            LINUX_SANS_FALLBACKS,
            true,
            SYSTEM_UI_FONT_FAMILY,
        );
        assert_eq!(prose.as_ref(), "DejaVu Sans");
        assert_proportional_advances(cx.text_system(), prose.as_ref());
        if cfg!(target_os = "linux") {
            assert_eq!(cx.theme().font_family, prose);
        }
    });
}

#[cfg(target_os = "linux")]
struct FilteringTextSystem {
    inner: Arc<dyn PlatformTextSystem>,
    blocked: &'static [&'static str],
}

#[cfg(target_os = "linux")]
impl PlatformTextSystem for FilteringTextSystem {
    fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> GpuiResult<()> {
        self.inner.add_fonts(fonts)
    }

    fn all_font_names(&self) -> Vec<String> {
        self.inner
            .all_font_names()
            .into_iter()
            .filter(|name| !self.blocked.contains(&name.as_str()))
            .collect()
    }

    fn font_id(&self, descriptor: &Font) -> GpuiResult<FontId> {
        if self.blocked.contains(&descriptor.family.as_ref()) {
            return Err(IoError::new(
                ErrorKind::NotFound,
                format!("blocked font: {}", descriptor.family),
            )
            .into());
        }
        self.inner.font_id(descriptor)
    }

    fn font_metrics(&self, font_id: FontId) -> FontMetrics {
        self.inner.font_metrics(font_id)
    }

    fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> GpuiResult<Bounds<f32>> {
        self.inner.typographic_bounds(font_id, glyph_id)
    }

    fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> GpuiResult<Size<f32>> {
        self.inner.advance(font_id, glyph_id)
    }

    fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
        self.inner.glyph_for_char(font_id, ch)
    }

    fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> GpuiResult<Bounds<DevicePixels>> {
        self.inner.glyph_raster_bounds(params)
    }

    fn rasterize_glyph(
        &self,
        params: &RenderGlyphParams,
        raster_bounds: Bounds<DevicePixels>,
    ) -> GpuiResult<(Size<DevicePixels>, Vec<u8>)> {
        self.inner.rasterize_glyph(params, raster_bounds)
    }

    fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
        self.inner.layout_line(text, font_size, runs)
    }

    fn recommended_rendering_mode(&self, font_id: FontId, font_size: Pixels) -> TextRenderingMode {
        self.inner.recommended_rendering_mode(font_id, font_size)
    }
}

#[cfg(target_os = "linux")]
#[test]
fn real_platform_text_system_has_equal_mono_advances_with_and_without_preferred_fonts() {
    let real_ts = gpui_kit::platform::current_platform(true).text_system();

    // 1. Unfiltered host fonts (with preferred fonts if installed on the host).
    let cx_present =
        TestAppContext::build_with_text_system(TestDispatcher::new(0), None, Arc::clone(&real_ts));
    cx_present.update(|cx| {
        gpui_kit::init(cx);
        apply_shale_dark(cx);
        assert_fixed_width_advances(cx.text_system(), cx.theme().mono_font_family.as_ref());
        assert_proportional_advances(cx.text_system(), cx.theme().font_family.as_ref());
        assert_ne!(cx.theme().mono_font_family, cx.theme().font_family);
    });

    // 2. Host text system with JetBrains Mono and Inter explicitly hidden.
    let filtered_ts = Arc::new(FilteringTextSystem {
        inner: real_ts,
        blocked: &["JetBrains Mono", "Inter"],
    });
    let cx_absent =
        TestAppContext::build_with_text_system(TestDispatcher::new(0), None, filtered_ts);
    cx_absent.update(|cx| {
        gpui_kit::init(cx);
        apply_shale_dark(cx);
        assert_ne!(cx.theme().mono_font_family.as_ref(), "JetBrains Mono");
        assert_ne!(cx.theme().font_family.as_ref(), "Inter");
        assert_ne!(cx.theme().mono_font_family, cx.theme().font_family);
        assert_eq!(
            gpui_kit::base::Theme::global(cx).tokens.typography.mono,
            cx.theme().mono_font_family
        );
        assert_fixed_width_advances(cx.text_system(), cx.theme().mono_font_family.as_ref());
        assert_proportional_advances(cx.text_system(), cx.theme().font_family.as_ref());
    });
}

#[test]
fn builtin_all_themes_meet_wcag_aa_across_core_surfaces() {
    const WCAG_AA: f64 = 4.5;

    let themes = builtin_all_themes();
    assert_eq!(themes.len(), 8);

    for theme in &themes {
        let surfaces = [
            ("background", theme.background),
            ("surface", theme.surface),
            ("elevated_surface", theme.elevated_surface),
        ];
        let foregrounds = [
            ("text", theme.text),
            ("text_muted", theme.text_muted),
            ("text_accent", theme.text_accent),
            ("accent", theme.accent),
            ("success", theme.success),
            ("warning", theme.warning),
            ("error", theme.error),
            ("syntax.keyword", theme.syntax.keyword),
            ("syntax.string", theme.syntax.string),
            ("syntax.comment", theme.syntax.comment),
            ("syntax.function", theme.syntax.function),
            ("syntax.type_name", theme.syntax.type_name),
            ("syntax.number", theme.syntax.number),
            ("syntax.operator", theme.syntax.operator),
            ("syntax.constant", theme.syntax.constant),
            ("syntax.variable", theme.syntax.variable),
            ("syntax.punctuation", theme.syntax.punctuation),
        ];

        for (fg_name, fg) in foregrounds {
            for (bg_name, bg) in surfaces {
                let ratio = fg.contrast_ratio_over(bg);
                assert!(
                    ratio >= WCAG_AA,
                    "{}: {fg_name} ({fg}) on {bg_name} ({bg}) = {ratio:.2}:1 < {WCAG_AA:.1}:1",
                    theme.name
                );
            }
        }
    }
}

#[test]
fn derive_wcag_aa_tertiary_preserves_contrast_even_for_tight_custom_palettes() {
    let bg = core_rgba_to_hsla(RgbaColor::rgb(0x1E, 0x1E, 0x2E));
    let surface = core_rgba_to_hsla(RgbaColor::rgb(0x18, 0x18, 0x25));
    let elevated = core_rgba_to_hsla(RgbaColor::rgb(0x31, 0x32, 0x44));
    let fg = core_rgba_to_hsla(RgbaColor::rgb(0xCD, 0xD6, 0xF4));
    // Deliberately under-contrasted muted color (~3.0:1 on elevated) as from a Zed theme.
    let weak_muted = core_rgba_to_hsla(RgbaColor::rgb(0x75, 0x7A, 0x90));

    let surfaces = [bg, surface, elevated];
    let tertiary = derive_wcag_aa_tertiary(bg, weak_muted, fg, &surfaces, true);
    for surface in surfaces {
        let ratio = hsla_contrast_ratio_over(tertiary, surface);
        assert!(
            ratio >= 4.5,
            "derived tertiary must meet WCAG AA on every surface, got {ratio:.2}:1"
        );
    }
}

#[test]
fn built_in_themes_need_no_contrast_correction() {
    for theme in builtin_all_themes() {
        assert_eq!(theme.with_readable_colors(), theme);
    }
}

#[gpui_kit::test]
fn palette_syntax_fields_equal_the_theme_tokens(cx: &mut gpui_kit::TestAppContext) {
    let zed_json = r##"{"name": "Family", "themes": [{
            "name": "Imported",
            "style": {
                "background": "#101418",
                "text": "#e6e8ea",
                "syntax": {
                    "function": { "color": "#66ccff" },
                    "string": { "color": "#99dd77" },
                    "number": { "color": "#ffaa55" },
                    "punctuation": { "color": "#aab0b8" }
                }
            }
        }]}"##;
    let imported = import_zed_theme_json(zed_json).expect("valid Zed theme");
    assert_eq!(
        imported[0].syntax.function,
        RgbaColor::rgb(0x66, 0xCC, 0xFF)
    );

    cx.update(|cx| {
        gpui_kit::component::init(cx);
        for theme in builtin_all_themes().into_iter().chain(imported) {
            apply_shale_theme(&theme, cx);
            let p = ShalePalette::from_app(cx);
            for (field, actual, token) in [
                ("syntax_key", p.syntax_key, theme.syntax.function),
                ("syntax_string", p.syntax_string, theme.syntax.string),
                ("syntax_number", p.syntax_number, theme.syntax.number),
                ("syntax_punct", p.syntax_punct, theme.syntax.punctuation),
            ] {
                assert_eq!(hsla_to_core_rgba(actual), token, "{}: {field}", theme.name);
            }
        }
    });
}

#[gpui_kit::test]
fn derived_text_colors_are_stored_once_per_theme(cx: &mut gpui_kit::TestAppContext) {
    cx.update(|cx| {
        gpui_kit::component::init(cx);

        for theme in builtin_all_themes() {
            apply_shale_theme(&theme, cx);
            let inputs = DerivedTextInputs::from_theme(cx.theme());
            let mut stored = *cx.global::<DerivedTextColors>();
            assert_eq!(stored.inputs, inputs, "{}: stale colors", theme.name);

            // A marker color shows that `from_app` reads the stored value, not a new search.
            let marker = hsla(0.5, 1.0, 0.5, 1.0);
            stored.tertiary = marker;
            stored.warning_on_tint = marker;
            stored.primary_on_tint = marker;
            stored.success_on_tint = marker;
            stored.danger_on_tint = marker;
            cx.set_global(stored);
            let p = ShalePalette::from_app(cx);
            assert_eq!(p.tertiary, marker, "{}: tertiary", theme.name);
            assert_eq!(p.warning_on_tint, marker, "{}: warning", theme.name);
            assert_eq!(p.primary_on_tint, marker, "{}: primary", theme.name);
            assert_eq!(p.success_on_tint, marker, "{}: success", theme.name);
            assert_eq!(p.danger_on_tint, marker, "{}: danger", theme.name);
        }

        // A theme changed behind Shale's back must not get the stored colors.
        Theme::update(cx, |theme| theme.colors.background = rgb(0x20_20_20).into());
        let expected = DerivedTextColors::derive(DerivedTextInputs::from_theme(cx.theme()));
        let p = ShalePalette::from_app(cx);
        assert_eq!(p.tertiary, expected.tertiary);
        assert_eq!(p.warning_on_tint, expected.warning_on_tint);
    });
}

#[test]
fn count_label_pluralizes_and_formats_thousands() {
    use super::format::count_label;

    for (count, expected) in [
        (0, "0 files"),
        (1, "1 file"),
        (2, "2 files"),
        (42, "42 files"),
        (1_000, "1,000 files"),
        (12_480, "12,480 files"),
    ] {
        assert_eq!(count_label(count, "file", "files"), expected);
    }

    assert_eq!(count_label(0, "match", "matches"), "0 matches");
    assert_eq!(count_label(1, "match", "matches"), "1 match");
    assert_eq!(count_label(2, "match", "matches"), "2 matches");
    assert_eq!(count_label(1_000, "match", "matches"), "1,000 matches");

    assert_eq!(count_label(1, "branch", "branches"), "1 branch");
    assert_eq!(count_label(2, "branch", "branches"), "2 branches");
    assert_eq!(count_label(1, "MCP server", "MCP servers"), "1 MCP server");
    assert_eq!(
        count_label(1_000, "MCP server", "MCP servers"),
        "1,000 MCP servers"
    );
    assert_eq!(
        count_label(1, "reasoning match", "reasoning matches"),
        "1 reasoning match"
    );
    assert_eq!(
        count_label(42, "reasoning match", "reasoning matches"),
        "42 reasoning matches"
    );
}
