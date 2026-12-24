//! Contrast repair for themes that Shale did not design, such as imported Zed themes.
//!
//! A theme is never refused. Colors that cannot be read are moved toward the theme's own text
//! color (and text toward black or white) only as far as needed, so that hues survive.

use crate::theme::{
    RgbaColor, ShaleThemeTokens, SyntaxColors, ThemeAppearance, contrasting_accent_foreground,
};

/// WCAG 2.1 AA minimum for normal text.
const MIN_TEXT_CONTRAST: f64 = 4.5;

/// Lowest contrast accepted for syntax colors. Themes often dim comments and punctuation on
/// purpose, so values between this and [`MIN_TEXT_CONTRAST`] are kept and only reported.
const MIN_SYNTAX_CONTRAST: f64 = 3.0;

/// Contrast that black or white must reach on a panel whose lightness had to be corrected.
/// It is above [`MIN_TEXT_CONTRAST`] so that muted and colored text can still differ from it.
const CORRECTED_PANEL_HEADROOM: f64 = 7.0;

const BLACK: RgbaColor = RgbaColor::rgb(0x00, 0x00, 0x00);
const WHITE: RgbaColor = RgbaColor::rgb(0xFF, 0xFF, 0xFF);

/// Colors of a theme that were changed, or are still weak, after a contrast check.
/// The entries are user-facing color names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThemeContrastReport {
    /// Colors changed because they could not be read.
    pub corrected: Vec<&'static str>,
    /// Syntax colors kept as they are, although they are below 4.5:1.
    pub weak_syntax: Vec<&'static str>,
}

impl ThemeContrastReport {
    /// Describes the report in one sentence or two, or returns `None` if there is nothing to say.
    #[must_use]
    pub fn summary(&self) -> Option<String> {
        let mut sentences = Vec::new();
        if !self.corrected.is_empty() {
            sentences.push(format!(
                "Adjusted for readability: {}.",
                abbreviated_list(&self.corrected)
            ));
        }
        if !self.weak_syntax.is_empty() {
            sentences.push(format!(
                "Low contrast in code, left as is: {}.",
                abbreviated_list(&self.weak_syntax)
            ));
        }
        (!sentences.is_empty()).then(|| sentences.join(" "))
    }
}

/// Joins `names`, naming only the first few so that the result fits in a notification.
fn abbreviated_list(names: &[&str]) -> String {
    const MAX_NAMED: usize = 5;
    if names.len() <= MAX_NAMED {
        return names.join(", ");
    }
    let hidden = names.len() - MAX_NAMED;
    format!("{} and {hidden} more", names[..MAX_NAMED].join(", "))
}

impl ShaleThemeTokens {
    /// Returns the theme with every color that Shale uses for text made readable.
    ///
    /// Themes that already pass, which includes all built-in ones, are returned unchanged.
    #[must_use]
    pub fn with_readable_colors(&self) -> Self {
        let mut tokens = self.clone();
        let mut report = ThemeContrastReport::default();
        tokens.correct_text_colors(&mut report);
        tokens.correct_accent_colors(&mut report);
        tokens
    }

    /// Makes an imported theme readable before it is saved, and reports what changes.
    ///
    /// The saved accent stays the one the theme's author chose. Shale corrects it whenever the
    /// theme is applied ([`Self::with_readable_colors`]), so it is reported here as well.
    pub(crate) fn correct_imported_colors(&mut self) -> ThemeContrastReport {
        let mut report = ThemeContrastReport::default();
        self.correct_text_colors(&mut report);
        self.clone().correct_accent_colors(&mut report);
        report
    }

    /// Flattens translucent surfaces and text, then corrects surfaces, text, muted text, status
    /// colors and syntax colors.
    fn correct_text_colors(&mut self, report: &mut ThemeContrastReport) {
        // Nothing opaque lies behind the window background, so a translucent one is flattened
        // over the default background of its appearance.
        self.background = self.background.composite_over(match self.appearance {
            ThemeAppearance::Light => WHITE,
            ThemeAppearance::Dark => ShaleThemeTokens::shale_dark().background,
        });
        let background = self.background;
        // One of the two always reaches 4.5:1.
        let ink = if background.contrast_ratio(BLACK) >= background.contrast_ratio(WHITE) {
            BLACK
        } else {
            WHITE
        };

        // The same text is painted on all three surfaces, so none may need the opposite ink.
        for (name, surface) in [
            ("panel background", &mut self.surface),
            ("raised background", &mut self.elevated_surface),
        ] {
            *surface = surface.composite_over(background);
            if ink.contrast_ratio(*surface) < MIN_TEXT_CONTRAST {
                let headroom = CORRECTED_PANEL_HEADROOM.min(ink.contrast_ratio(background));
                *surface = mix_until(*surface, background, |candidate| {
                    ink.contrast_ratio(candidate) >= headroom
                });
                report.corrected.push(name);
            }
        }

        let surfaces = [background, self.surface, self.elevated_surface];
        self.text = self.text.composite_over(background);
        if correct_color(&mut self.text, ink, &surfaces, MIN_TEXT_CONTRAST) {
            report.corrected.push("text");
        }

        let text = self.text;
        for (name, color) in [
            ("muted text", &mut self.text_muted),
            ("success", &mut self.success),
            ("warning", &mut self.warning),
            ("error", &mut self.error),
        ] {
            *color = color.composite_over(self.surface);
            if correct_color(color, text, &surfaces, MIN_TEXT_CONTRAST) {
                report.corrected.push(name);
            }
        }

        // Code is painted on `background`, on `surface`, and in tool approvals on a mix of both.
        let code_surfaces = [background, self.surface];
        for (name, color) in named_syntax_colors(&mut self.syntax) {
            *color = color.composite_over(self.surface);
            if correct_color(color, text, &code_surfaces, MIN_SYNTAX_CONTRAST) {
                report.corrected.push(name);
            } else if lowest_contrast(*color, &code_surfaces) < MIN_TEXT_CONTRAST {
                report.weak_syntax.push(name);
            }
        }
    }

    /// Corrects the accent, which Shale uses for links and small labels as well as for fills.
    /// Expects [`Self::correct_text_colors`] to have run.
    fn correct_accent_colors(&mut self, report: &mut ThemeContrastReport) {
        let surfaces = [self.background, self.surface, self.elevated_surface];
        self.text_accent = self.text_accent.composite_over(self.background);
        let link_corrected = correct_color(
            &mut self.text_accent,
            self.text,
            &surfaces,
            MIN_TEXT_CONTRAST,
        );
        self.accent = self.accent.composite_over(self.background);
        let accent_corrected =
            correct_color(&mut self.accent, self.text, &surfaces, MIN_TEXT_CONTRAST);
        if accent_corrected {
            self.accent_foreground = contrasting_accent_foreground(self.accent, self.background);
        }
        if link_corrected || accent_corrected {
            report.corrected.push("accent");
        }
    }
}

fn named_syntax_colors(syntax: &mut SyntaxColors) -> [(&'static str, &mut RgbaColor); 10] {
    [
        ("keywords", &mut syntax.keyword),
        ("strings", &mut syntax.string),
        ("comments", &mut syntax.comment),
        ("functions", &mut syntax.function),
        ("types", &mut syntax.type_name),
        ("numbers", &mut syntax.number),
        ("operators", &mut syntax.operator),
        ("constants", &mut syntax.constant),
        ("variables", &mut syntax.variable),
        ("punctuation", &mut syntax.punctuation),
    ]
}

fn lowest_contrast(color: RgbaColor, surfaces: &[RgbaColor]) -> f64 {
    surfaces
        .iter()
        .map(|surface| color.contrast_ratio(*surface))
        .fold(f64::INFINITY, f64::min)
}

/// Mixes `color` toward `target` until it reaches `minimum` on every surface. Returns whether
/// it had to change. `target` must reach `minimum` itself.
fn correct_color(
    color: &mut RgbaColor,
    target: RgbaColor,
    surfaces: &[RgbaColor],
    minimum: f64,
) -> bool {
    let passes = |candidate: RgbaColor| lowest_contrast(candidate, surfaces) >= minimum;
    if passes(*color) {
        return false;
    }
    *color = mix_until(*color, target, passes);
    true
}

/// Mixes `from` toward `to` in 8-bit steps and returns the first color that `passes`, or `to`.
fn mix_until(from: RgbaColor, to: RgbaColor, passes: impl Fn(RgbaColor) -> bool) -> RgbaColor {
    (1..u8::MAX)
        .map(|alpha| RgbaColor { a: alpha, ..to }.composite_over(from))
        .find(|candidate| passes(*candidate))
        .unwrap_or(to)
}
