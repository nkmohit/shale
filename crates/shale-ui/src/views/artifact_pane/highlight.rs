//! Syntax colors of code lines and their cache.

use std::borrow::Borrow;
use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::{HighlightStyle, Hsla, SharedString, StyledText};

use crate::theme::ShalePalette;
use crate::views::rich_blocks::BoundedGenCache;

/// Entries per generation in the syntax-highlight cache (total max entries = `2 * 2,048 = 4,096`,
/// large enough to keep a full `MAX_VISIBLE_ARTIFACT_LINES` view hot in the active generation).
const HIGHLIGHT_CACHE_GEN_CAP: usize = 2_048;

/// Maximum retained byte weight per generation in the syntax-highlight cache
/// (total max retained weight across both generations = `2 * 2 MiB = 4 MiB`),
/// accounting for cached line text, language tag, and computed
/// `(Range<usize>, HighlightStyle)` span buffers.
const HIGHLIGHT_CACHE_GEN_WEIGHT_BYTES: usize = 2 * 1024 * 1024;

/// Maximum single-line byte length eligible for syntax-highlight memoization.
pub(super) const MAX_CACHED_CODE_LINE_BYTES: usize = 4 * 1024;

/// Maximum computed highlight spans per line eligible for memoization.
/// Especially dense lines (e.g. thousands of single-token numbers within 4 KiB) are
/// rendered directly so they cannot bloat resident memory or thrash normal cached lines.
pub(super) const MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct HslaBits([u32; 4]);

impl HslaBits {
    fn from_hsla(c: Hsla) -> Self {
        let norm = |v: f32| {
            if v == 0.0 {
                0.0_f32.to_bits()
            } else {
                v.to_bits()
            }
        };
        Self([norm(c.h), norm(c.s), norm(c.l), norm(c.a)])
    }
}

/// Palette key capturing every color and theme mode that affects syntax highlighting.
/// Changing any of these colors (e.g. light/dark or community theme switch) invalidates
/// cached highlight spans cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct HighlightPaletteKey {
    pub(super) is_dark: bool,
    pub(super) primary: HslaBits,
    pub(super) tertiary: HslaBits,
    pub(super) success: HslaBits,
    pub(super) warning: HslaBits,
    pub(super) danger: HslaBits,
    syntax_type: HslaBits,
}

impl HighlightPaletteKey {
    pub(super) fn from_palette(p: ShalePalette) -> Self {
        Self {
            is_dark: p.is_dark,
            primary: HslaBits::from_hsla(p.primary),
            tertiary: HslaBits::from_hsla(p.tertiary),
            success: HslaBits::from_hsla(p.success),
            warning: HslaBits::from_hsla(p.warning),
            danger: HslaBits::from_hsla(p.danger),
            syntax_type: HslaBits::from_hsla(p.syntax_type_or_accent()),
        }
    }
}

trait HighlightKey {
    fn as_pair(&self) -> (&str, &str);
}

#[derive(Debug, Clone)]
struct OwnedHighlightKey {
    pub(super) lang: Box<str>,
    pub(super) line: SharedString,
}

struct BorrowedHighlightKey<'a> {
    pub(super) lang: &'a str,
    pub(super) line: &'a str,
}

impl HighlightKey for OwnedHighlightKey {
    fn as_pair(&self) -> (&str, &str) {
        (&self.lang, self.line.as_ref())
    }
}

impl HighlightKey for BorrowedHighlightKey<'_> {
    fn as_pair(&self) -> (&str, &str) {
        (self.lang, self.line)
    }
}

impl<'a> Borrow<dyn HighlightKey + 'a> for OwnedHighlightKey {
    fn borrow(&self) -> &(dyn HighlightKey + 'a) {
        self
    }
}

impl PartialEq for dyn HighlightKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.as_pair() == other.as_pair()
    }
}

impl Eq for dyn HighlightKey + '_ {}

impl Hash for dyn HighlightKey + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (lang, line) = self.as_pair();
        lang.hash(state);
        line.hash(state);
    }
}

impl PartialEq for OwnedHighlightKey {
    fn eq(&self, other: &Self) -> bool {
        self.as_pair() == other.as_pair()
    }
}

impl Eq for OwnedHighlightKey {}

impl Hash for OwnedHighlightKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (lang, line) = self.as_pair();
        lang.hash(state);
        line.hash(state);
    }
}

#[derive(Debug, Clone)]
pub(super) struct CachedHighlightedLine {
    pub(super) text: SharedString,
    pub(super) highlights: Arc<[(Range<usize>, HighlightStyle)]>,
}

/// Estimated retained byte weight of a single cached highlight entry, accounting for
/// key/value metadata, source line and language bytes, and the computed
/// `(Range<usize>, HighlightStyle)` span slice.
fn highlight_entry_weight_bytes(line_len: usize, lang_len: usize, span_count: usize) -> usize {
    std::mem::size_of::<OwnedHighlightKey>()
        .saturating_add(std::mem::size_of::<CachedHighlightedLine>())
        .saturating_add(line_len)
        .saturating_add(lang_len)
        .saturating_add(
            span_count.saturating_mul(std::mem::size_of::<(Range<usize>, HighlightStyle)>()),
        )
}

/// Strictly bounded syntax-highlight cache invalidated automatically on palette changes.
///
/// Bounded by both entry count (`<= 2 * HIGHLIGHT_CACHE_GEN_CAP`) and retained byte
/// weight (`<= 2 * HIGHLIGHT_CACHE_GEN_WEIGHT_BYTES`) across both generations, while
/// skipping especially dense span results (`> MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE`).
#[derive(Debug)]
pub(super) struct HighlightLineCache {
    active_palette: Option<HighlightPaletteKey>,
    inner: BoundedGenCache<OwnedHighlightKey, CachedHighlightedLine>,
}

impl Default for HighlightLineCache {
    fn default() -> Self {
        Self {
            active_palette: None,
            inner: BoundedGenCache::with_weight_cap(
                HIGHLIGHT_CACHE_GEN_CAP,
                HIGHLIGHT_CACHE_GEN_WEIGHT_BYTES,
            ),
        }
    }
}

impl HighlightLineCache {
    #[cfg(test)]
    pub(super) fn with_gen_cap(gen_cap: usize) -> Self {
        Self::with_limits(gen_cap, HIGHLIGHT_CACHE_GEN_WEIGHT_BYTES)
    }

    #[cfg(test)]
    fn with_limits(gen_cap: usize, gen_weight_cap: usize) -> Self {
        Self {
            active_palette: None,
            inner: BoundedGenCache::with_weight_cap(gen_cap, gen_weight_cap),
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.inner.len()
    }

    #[cfg(test)]
    pub(super) const fn max_entries(&self) -> usize {
        self.inner.max_entries()
    }

    #[cfg(test)]
    pub(super) const fn retained_weight_bytes(&self) -> usize {
        self.inner.retained_weight()
    }

    #[cfg(test)]
    pub(super) const fn max_weight_bytes(&self) -> usize {
        self.inner.max_weight()
    }

    pub(super) fn get_or_highlight_with(
        &mut self,
        line: &str,
        lang: &str,
        p: ShalePalette,
        compute: impl FnOnce(&str, &str, ShalePalette) -> Vec<(Range<usize>, HighlightStyle)>,
    ) -> CachedHighlightedLine {
        let palette_key = HighlightPaletteKey::from_palette(p);
        if self.active_palette != Some(palette_key) {
            self.inner.clear();
            self.active_palette = Some(palette_key);
        }

        if line.len() > MAX_CACHED_CODE_LINE_BYTES {
            return CachedHighlightedLine {
                text: SharedString::from(line.to_owned()),
                highlights: Arc::from(compute(line, lang, p)),
            };
        }

        let lookup = BorrowedHighlightKey { lang, line };
        if let Some(hit) = self.inner.get_cloned(&lookup as &dyn HighlightKey) {
            return hit;
        }

        let computed = compute(line, lang, p);
        let span_count = computed.len();
        let entry = CachedHighlightedLine {
            text: SharedString::from(line.to_owned()),
            highlights: Arc::from(computed),
        };
        if span_count > MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE {
            return entry;
        }
        let weight = highlight_entry_weight_bytes(line.len(), lang.len(), span_count);
        if weight > self.inner.gen_weight_cap() {
            return entry;
        }
        let key = OwnedHighlightKey {
            lang: lang.into(),
            line: entry.text.clone(),
        };
        self.inner.insert_weighted(key, entry.clone(), weight);
        entry
    }
}

thread_local! {
    static HIGHLIGHT_LINE_CACHE: RefCell<HighlightLineCache> =
        RefCell::new(HighlightLineCache::default());
}

/// Drops all memoized artifact syntax-highlight lines (called on conversation switch).
pub(crate) fn clear_highlight_cache() {
    HIGHLIGHT_LINE_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.inner.clear();
        }
    });
}

pub(super) fn cached_highlight_code_line(
    line: &str,
    lang: &str,
    p: ShalePalette,
) -> CachedHighlightedLine {
    HIGHLIGHT_LINE_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.get_or_highlight_with(line, lang, p, compute_code_line_highlights)
        } else {
            CachedHighlightedLine {
                text: SharedString::from(line.to_owned()),
                highlights: Arc::from(compute_code_line_highlights(line, lang, p)),
            }
        }
    })
}

/// Highlight colors for selected code lines, readable on the selection over the pane's surface.
#[derive(Debug, Clone, Copy)]
pub(super) struct SelectedLineColors {
    /// Every color [`compute_code_line_highlights`] uses, with its replacement.
    replacements: [(Hsla, Hsla); 5],
}

impl SelectedLineColors {
    pub(super) fn derive(p: ShalePalette) -> Self {
        let painted = p.surface.blend(p.selection);
        Self {
            replacements: [p.tertiary, p.primary, p.success, p.warning, p.danger]
                .map(|color| (color, p.text_on(color, painted))),
        }
    }

    pub(super) fn on_selection(self, color: Hsla) -> Hsla {
        self.replacements
            .iter()
            .find(|(original, _)| *original == color)
            .map_or(color, |(_, replacement)| *replacement)
    }
}

impl CachedHighlightedLine {
    pub(super) fn to_styled_text(&self, selected: Option<SelectedLineColors>) -> StyledText {
        if self.text.is_empty() {
            return StyledText::new(" ");
        }
        let highlights = self.highlights.iter().cloned().map(|(range, mut style)| {
            if let Some(selected) = selected {
                style.color = style.color.map(|color| selected.on_selection(color));
            }
            (range, style)
        });
        StyledText::new(self.text.clone()).with_highlights(highlights)
    }
}

/// Pure-Rust per-line syntax highlighter mapped to Shale's active theme palette.
///
/// Handles comments, quoted strings, numbers, keywords, types/macros, and diff
/// markers without panicking on arbitrary UTF-8 or streaming partial lines.
///
/// `selected` recolors the cached result instead of highlighting with a second palette, because
/// the cache is cleared whenever the palette changes.
pub(super) fn highlight_code_line(
    line: &str,
    lang: &str,
    p: ShalePalette,
    selected: Option<SelectedLineColors>,
) -> StyledText {
    if line.is_empty() {
        return StyledText::new(" ");
    }
    cached_highlight_code_line(line, lang, p).to_styled_text(selected)
}

pub(super) fn compute_code_line_highlights(
    line: &str,
    lang: &str,
    p: ShalePalette,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let style_color = |color: Hsla| HighlightStyle {
        color: Some(color),
        ..Default::default()
    };

    if matches!(lang, "diff" | "patch" | "udiff") {
        if line.starts_with('+') && !line.starts_with("+++") {
            highlights.push((0..line.len(), style_color(p.success)));
        } else if line.starts_with('-') && !line.starts_with("---") {
            highlights.push((0..line.len(), style_color(p.danger)));
        } else if line.starts_with("@@") {
            highlights.push((0..line.len(), style_color(p.primary)));
        }
        return highlights;
    }

    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // Line comments (`//` or `#` for python/shell/yaml/toml)
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            highlights.push((i..len, style_color(p.tertiary)));
            break;
        }
        if bytes[i] == b'#'
            && matches!(
                lang,
                "py" | "python" | "sh" | "bash" | "zsh" | "yaml" | "yml" | "toml" | "rb" | "ruby"
            )
        {
            highlights.push((i..len, style_color(p.tertiary)));
            break;
        }

        // Rust lifetimes (`'a`, `'static`, `'_`) vs char literals (`'x'`, `'\n'`, `'\''`)
        if bytes[i] == b'\'' && matches!(lang, "rs" | "rust") {
            let start = i;
            if i + 2 < len && bytes[i + 1] == b'\\' {
                let mut j = i + 3;
                let mut closed = false;
                while j < len {
                    if bytes[j] == b'\'' {
                        j += 1;
                        closed = true;
                        break;
                    }
                    j += 1;
                }
                if closed {
                    highlights.push((start..j, style_color(p.success)));
                    i = j;
                    continue;
                }
            } else if let Some(ch) = line.get(i + 1..).and_then(|s| s.chars().next()) {
                let after_ch = i + 1 + ch.len_utf8();
                if after_ch < len && bytes[after_ch] == b'\'' {
                    let end = after_ch + 1;
                    highlights.push((start..end, style_color(p.success)));
                    i = end;
                    continue;
                }
            }
            if i + 1 < len && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_') {
                let mut j = i + 2;
                while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                highlights.push((start..j, style_color(p.syntax_type_or_accent())));
                i = j;
                continue;
            }
            i += 1;
            continue;
        }

        // Quoted strings (`"..."` or `'...'`)
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            highlights.push((start..i, style_color(p.success)));
            continue;
        }

        // Numeric literals
        if bytes[i].is_ascii_digit()
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')
        {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_')
            {
                i += 1;
            }
            highlights.push((start..i, style_color(p.warning)));
            continue;
        }

        // Identifiers / keywords / types
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if let Some(word) = line.get(start..i) {
                if is_syntax_keyword(word) {
                    highlights.push((start..i, style_color(p.primary)));
                } else if word.as_bytes().first().is_some_and(u8::is_ascii_uppercase) {
                    highlights.push((start..i, style_color(p.syntax_type_or_accent())));
                }
            }
            continue;
        }

        // Advance cleanly by one UTF-8 character.
        let ch_len = line
            .get(i..)
            .and_then(|s| s.chars().next())
            .map_or(1, char::len_utf8);
        i = i.saturating_add(ch_len);
    }

    highlights
}

impl ShalePalette {
    /// Returns a distinct type/constant highlight color derived from the active palette.
    #[must_use]
    fn syntax_type_or_accent(self) -> Hsla {
        self.warning
    }
}

fn is_syntax_keyword(word: &str) -> bool {
    matches!(
        word,
        "fn" | "let"
            | "mut"
            | "pub"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "use"
            | "mod"
            | "match"
            | "if"
            | "else"
            | "for"
            | "while"
            | "loop"
            | "return"
            | "async"
            | "await"
            | "where"
            | "type"
            | "const"
            | "static"
            | "true"
            | "false"
            | "self"
            | "Self"
            | "def"
            | "class"
            | "import"
            | "from"
            | "function"
            | "export"
            | "interface"
            | "var"
            | "package"
            | "func"
            | "SELECT"
            | "FROM"
            | "WHERE"
    )
}
