//! Line ranges and the widest line of an artifact, kept between frames.

use std::ops::Range;
use std::sync::Arc;

use gpui_kit::{Font, FontId, Hsla, Pixels, SharedString, TextRun, Window, px};

use crate::theme::ShalePalette;

use super::code_view::{ARTIFACT_CODE_FONT_SIZE_PX, MAX_VISIBLE_ARTIFACT_LINES};
use super::highlight::{CachedHighlightedLine, HighlightPaletteKey, cached_highlight_code_line};

/// Highlighting of the widest line, kept apart from the shared line cache because that one
/// skips very long and very dense lines.
#[derive(Debug)]
pub(super) struct HighlightedWidestLine {
    pub(super) palette: HighlightPaletteKey,
    pub(super) lang: SharedString,
    pub(super) line: CachedHighlightedLine,
}

/// Cached line byte-ranges and measured widest line index for the active
/// Artifact Pane code revision, avoiding redundant line scanning and text
/// shaping across scroll, hover, and selection frames (and updating in
/// O(delta) during live streaming appends).
#[derive(Debug, Default)]
pub(crate) struct ArtifactCodeLayoutCache {
    pub(super) content: Arc<String>,
    pub(super) mono_font_family: SharedString,
    pub(super) font_id: Option<FontId>,
    pub(super) scale_factor_bits: u32,
    pub(super) line_ranges: Arc<Vec<Range<usize>>>,
    pub(super) total_lines: usize,
    pub(super) widest_idx: usize,
    pub(super) widest_width_px: Pixels,
    pub(super) widest_line: Option<HighlightedWidestLine>,
    /// Whether the lines wrap, in which case no line width is measured.
    pub(super) wrap: bool,
    /// Set when the lines changed since the wrapped text list last took them over.
    pub(super) text_list_stale: bool,
}

impl ArtifactCodeLayoutCache {
    /// Returns whether the lines changed since the last call.
    pub(super) fn take_text_list_stale(&mut self) -> bool {
        std::mem::take(&mut self.text_list_stale)
    }

    /// Returns the highlighted widest line, computed again only when the lines, the language
    /// or the palette change.
    pub(super) fn highlighted_widest_line(
        &mut self,
        lang: &SharedString,
        p: ShalePalette,
    ) -> CachedHighlightedLine {
        let palette = HighlightPaletteKey::from_palette(p);
        if let Some(cached) = &self.widest_line
            && cached.palette == palette
            && cached.lang == *lang
        {
            return cached.line.clone();
        }
        let text = self
            .line_ranges
            .get(self.widest_idx)
            .and_then(|range| self.content.get(range.clone()))
            .unwrap_or("");
        let line = cached_highlight_code_line(text, lang.as_ref(), p);
        self.widest_line = Some(HighlightedWidestLine {
            palette,
            lang: lang.clone(),
            line: line.clone(),
        });
        line
    }

    /// Resolves `(content, line_ranges, total_lines, widest_idx)` for `content`
    /// under `mono_font_family` and `window`'s active text system. With `wrap`, `widest_idx`
    /// is only an estimate, because wrapped lines need no horizontal extent.
    pub(crate) fn resolve(
        &mut self,
        content: String,
        wrap: bool,
        mono_font_family: &SharedString,
        color: Hsla,
        window: &Window,
    ) -> (Arc<String>, Arc<Vec<Range<usize>>>, usize, usize) {
        let mut mono_font = window.text_style().font();
        mono_font.family = mono_font_family.clone();
        let font_id = window.text_system().resolve_font(&mono_font);
        let scale_factor_bits = window.scale_factor().to_bits();

        let env_matches = self.font_id == Some(font_id)
            && self.wrap == wrap
            && self.scale_factor_bits == scale_factor_bits
            && self.mono_font_family == *mono_font_family;

        // 1. Exact cache hit: O(1) Arc clones, zero scanning or text shaping.
        if env_matches && self.content.as_str() == content.as_str() {
            return (
                self.content.clone(),
                self.line_ranges.clone(),
                self.total_lines,
                self.widest_idx,
            );
        }

        self.widest_line = None;
        self.text_list_stale = true;

        // 2. Live streaming append fast path: preserve already-measured prefix lines.
        if env_matches
            && !wrap
            && !self.content.is_empty()
            && content.len() > self.content.len()
            && content.starts_with(self.content.as_str())
            && self.try_append_update(&content, &mono_font, font_id, color, window)
        {
            self.content = Arc::new(content);
            return (
                self.content.clone(),
                self.line_ranges.clone(),
                self.total_lines,
                self.widest_idx,
            );
        }

        // 3. Cold open, revision switch, or font/DPI change: full scan + exact width resolution.
        let (ranges, total, heuristic_widest_idx) =
            compute_code_line_ranges(content.as_str(), MAX_VISIBLE_ARTIFACT_LINES);
        let (widest_idx, widest_width_px) = if wrap {
            (heuristic_widest_idx, px(0.))
        } else {
            resolve_widest_code_line_index(
                content.as_str(),
                &ranges,
                heuristic_widest_idx,
                window,
                &mono_font,
                font_id,
                color,
            )
        };

        self.content = Arc::new(content);
        self.wrap = wrap;
        self.mono_font_family = mono_font_family.clone();
        self.font_id = Some(font_id);
        self.scale_factor_bits = scale_factor_bits;
        self.line_ranges = Arc::new(ranges);
        self.total_lines = total;
        self.widest_idx = widest_idx;
        self.widest_width_px = widest_width_px;

        (
            self.content.clone(),
            self.line_ranges.clone(),
            self.total_lines,
            self.widest_idx,
        )
    }

    /// Incrementally updates `line_ranges`, `total_lines`, `widest_idx`, and
    /// `widest_width_px` when `new_content` strictly extends `self.content`.
    /// Returns `false` if a full recompute is required.
    fn try_append_update(
        &mut self,
        new_content: &str,
        mono_font: &Font,
        font_id: FontId,
        color: Hsla,
        window: &Window,
    ) -> bool {
        let old_len = self.content.len();

        // All visible lines are already terminated by `\n`; only total line count can grow.
        if self.total_lines > MAX_VISIBLE_ARTIFACT_LINES {
            let added_newlines = new_content[old_len..]
                .bytes()
                .filter(|&b| b == b'\n')
                .count();
            self.total_lines = self.total_lines.saturating_add(added_newlines);
            return true;
        }

        let Some(last_range) = self.line_ranges.last() else {
            return false;
        };
        let old_last_idx = self.line_ranges.len() - 1;
        let old_last_start = last_range.start;
        let remaining_cap = MAX_VISIBLE_ARTIFACT_LINES.saturating_sub(old_last_idx);
        let (tail_ranges, tail_total, _) = scan_code_line_ranges(
            &new_content[old_last_start..],
            remaining_cap,
            old_last_start,
        );

        let (max_ascii_w, em_w) = code_font_upper_bound_metrics(window, font_id);
        if max_ascii_w <= px(0.) || em_w <= px(0.) {
            return false;
        }

        let mut updated_ranges = Vec::with_capacity(old_last_idx + tail_ranges.len());
        updated_ranges.extend_from_slice(&self.line_ranges[..old_last_idx]);
        updated_ranges.extend(tail_ranges);

        let mut best_idx = self.widest_idx;
        let mut best_w = self.widest_width_px;
        let mut scan_from = old_last_idx;

        if best_idx == old_last_idx {
            let line = new_content
                .get(updated_ranges[old_last_idx].clone())
                .unwrap_or("");
            let remeasured = measure_code_line_width_px(window, line, mono_font, color);
            if remeasured < best_w {
                // Rare case where appending shrunk the previously widest line (e.g. CRLF/ligature):
                // fall back to full scan so we never understate another line.
                return false;
            }
            best_w = remeasured;
            scan_from = old_last_idx + 1;
        }

        for (idx, range) in updated_ranges.iter().enumerate().skip(scan_from) {
            let line = new_content.get(range.clone()).unwrap_or("");
            if upper_bound_code_line_width_px(line, max_ascii_w, em_w) > best_w {
                let measured = measure_code_line_width_px(window, line, mono_font, color);
                if measured > best_w {
                    best_w = measured;
                    best_idx = idx;
                }
            }
        }

        self.line_ranges = Arc::new(updated_ranges);
        self.total_lines = old_last_idx + tail_total;
        self.widest_idx = best_idx;
        self.widest_width_px = best_w;
        true
    }
}

/// Returns `true` for Unicode scalar values that render as double-width (2-column)
/// glyphs in monospace/terminal fonts (CJK, Hangul, Kana, Fullwidth Forms, Emoji).
fn is_wide_unicode_char(cp: u32) -> bool {
    matches!(
        cp,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F000..=0x1FAFF
            | 0x20000..=0x3FFFD
    )
}

/// Returns the approximate monospace column width (`0`, `1`, `2`, or `4` for `\t`)
/// of a Unicode scalar value.
fn char_display_width(ch: char) -> usize {
    if ch.is_ascii() {
        return match ch {
            '\t' => 4,
            c if c.is_ascii_control() => 0,
            _ => 1,
        };
    }
    let cp = ch as u32;
    if matches!(
        cp,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xFEFF
            | 0xE0100..=0xE01EF
    ) {
        return 0;
    }
    if is_wide_unicode_char(cp) { 2 } else { 1 }
}

/// Estimates a code line's monospace display-column width.
///
/// Uses an O(1)-per-byte ASCII fast path when there are no control characters or
/// tabs, and classifies multi-byte UTF-8 characters into 0-, 1-, or 2-column
/// widths so multi-byte 1-column characters (e.g. `é`) never outrank wider ASCII
/// lines while double-width CJK/emoji characters count as 2 columns.
pub(super) fn estimate_code_line_display_columns(line: &str) -> usize {
    if line.is_ascii() && !line.as_bytes().iter().any(|&b| b < 0x20 || b == 0x7F) {
        return line.len();
    }
    line.chars().map(char_display_width).sum()
}

/// Computes conservative per-character reference metrics `(max_ascii_w, em_w)` for
/// branch-and-bound width pruning in the active monospace font.
fn code_font_upper_bound_metrics(window: &Window, font_id: FontId) -> (Pixels, Pixels) {
    let ts = window.text_system();
    let font_size = px(ARTIFACT_CODE_FONT_SIZE_PX);
    let em_w = ts.em_layout_width(font_id, font_size);
    let w_w = ts.layout_width(font_id, font_size, 'W');
    let m_w = ts.layout_width(font_id, font_size, 'M');
    let x_w = ts.layout_width(font_id, font_size, 'x');
    let max_ascii_w = if w_w == x_w && m_w == x_w && em_w == x_w {
        // True monospace font: every printable ASCII glyph has exact width `x_w`.
        x_w
    } else {
        // Proportional fallback: add safety headroom above widest ASCII glyphs.
        let at_w = ts.layout_width(font_id, font_size, '@');
        w_w.max(m_w).max(x_w).max(at_w).max(em_w) * 1.15
    };
    (max_ascii_w, em_w.max(max_ascii_w))
}

/// Returns a conservative upper bound (in pixels) on the shaped width of `line`
/// so branch-and-bound width resolution can skip provably narrower lines without
/// ever understating a line whose actual rendered width might exceed `best_width`.
pub(super) fn upper_bound_code_line_width_px(
    line: &str,
    max_ascii_w: Pixels,
    em_w: Pixels,
) -> Pixels {
    if line.is_ascii() && !line.as_bytes().contains(&b'\t') {
        return max_ascii_w * (line.len() as f32);
    }
    let ascii_w: f32 = max_ascii_w.into();
    let em: f32 = em_w.into();
    let mut upper = 0.0f32;
    for ch in line.chars() {
        upper += if ch == '\t' {
            em * 8.0
        } else if ch.is_ascii() {
            ascii_w
        } else if is_wide_unicode_char(ch as u32) {
            em * 3.0
        } else if (ch as u32) <= 0x024F {
            // Latin-1 Supplement / Latin Extended (e.g. `é`, `ü`, `ß`): 1-cell
            // glyphs with 1.5x headroom for fallback font variance.
            em * 1.5
        } else {
            // Other scripts, symbols, combining marks (in case of missing-glyph
            // boxes), or rare ligatures: conservative 4x headroom so they are
            // measured directly whenever they could contend for widest line.
            em * 4.0
        };
    }
    px(upper)
}

/// Measures the exact single-line rendered pixel width of `text` using GPUI's
/// active text system at `ARTIFACT_CODE_FONT_SIZE_PX`.
fn measure_code_line_width_px(
    window: &Window,
    text: &str,
    mono_font: &Font,
    color: Hsla,
) -> Pixels {
    let measured = if text.is_empty() { " " } else { text };
    let run = TextRun {
        len: measured.len(),
        font: mono_font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .layout_line(measured, px(ARTIFACT_CODE_FONT_SIZE_PX), &[run], None)
        .width
}

/// Resolves the exact widest rendered line index across `line_ranges` using
/// GPUI's text system with conservative branch-and-bound pruning.
///
/// Seeds `best_width` with `heuristic_widest_idx` (chosen by display columns)
/// and measures every other line whose conservative upper bound could exceed
/// `best_width`, guaranteeing `uniform_list` never understates horizontal scroll
/// extent for mixed UTF-8, CJK, emoji, combining marks, tabs, or fallback fonts.
fn resolve_widest_code_line_index(
    content: &str,
    line_ranges: &[Range<usize>],
    heuristic_widest_idx: usize,
    window: &Window,
    mono_font: &Font,
    font_id: FontId,
    color: Hsla,
) -> (usize, Pixels) {
    if line_ranges.is_empty() {
        return (0, px(0.));
    }
    let seed_idx = heuristic_widest_idx.min(line_ranges.len() - 1);
    let (max_ascii_w, em_w) = code_font_upper_bound_metrics(window, font_id);
    if max_ascii_w <= px(0.) || em_w <= px(0.) {
        return (seed_idx, px(0.));
    }

    let seed_line = content.get(line_ranges[seed_idx].clone()).unwrap_or("");
    let mut best_idx = seed_idx;
    let mut best_width = measure_code_line_width_px(window, seed_line, mono_font, color);

    for (idx, range) in line_ranges.iter().enumerate() {
        if idx == seed_idx {
            continue;
        }
        let line = content.get(range.clone()).unwrap_or("");
        if upper_bound_code_line_width_px(line, max_ascii_w, em_w) > best_width {
            let measured = measure_code_line_width_px(window, line, mono_font, color);
            if measured > best_width {
                best_width = measured;
                best_idx = idx;
            }
        }
    }

    (best_idx, best_width)
}

/// Scans `slice` into byte ranges (shifted by `base_offset`) for at most
/// `max_lines` lines (stripping trailing `\r`), returning
/// `(line_ranges, total_lines, heuristic_widest_idx)`.
fn scan_code_line_ranges(
    slice: &str,
    max_lines: usize,
    base_offset: usize,
) -> (Vec<Range<usize>>, usize, usize) {
    if slice.is_empty() {
        return (Vec::new(), 0, 0);
    }
    let bytes = slice.as_bytes();
    let mut ranges = Vec::with_capacity(max_lines.min(256));
    let mut total = 0usize;
    let mut widest_idx = 0usize;
    let mut widest_cols = 0usize;
    let mut start = 0usize;

    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if total < max_lines {
                let end = if idx > start && bytes[idx - 1] == b'\r' {
                    idx - 1
                } else {
                    idx
                };
                let cols = estimate_code_line_display_columns(&slice[start..end]);
                if cols > widest_cols {
                    widest_cols = cols;
                    widest_idx = total;
                }
                ranges.push((base_offset + start)..(base_offset + end));
            }
            total += 1;
            start = idx + 1;
        }
    }

    if total < max_lines {
        let mut end = bytes.len();
        if end > start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        let cols = estimate_code_line_display_columns(&slice[start..end]);
        if cols > widest_cols {
            widest_idx = total;
        }
        ranges.push((base_offset + start)..(base_offset + end));
    }
    total += 1;

    (ranges, total, widest_idx)
}

/// Scans `content` into byte ranges for at most `max_lines` lines (stripping
/// trailing `\r`), returning `(line_ranges, total_lines, widest_line_idx)` where
/// `widest_line_idx` is ranked by display column width (not UTF-8 byte length).
pub(super) fn compute_code_line_ranges(
    content: &str,
    max_lines: usize,
) -> (Vec<Range<usize>>, usize, usize) {
    scan_code_line_ranges(content, max_lines, 0)
}
