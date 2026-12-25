//! The difference between two answers and its cache.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, div, prelude::*, px,
};
use shale_core::diff::{DiffLine, LineDiff, compute_line_diff};

use crate::theme::{ShalePalette, count_label, tabular_mono_features};
use crate::views::a11y::AccessRole;

/// Cached Myers diff result and its precomputed side-by-side aligned row count.
#[derive(Debug, Clone)]
pub(crate) struct CachedArenaDiff {
    pub(crate) diff: Arc<LineDiff>,
    pub(crate) aligned_row_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArenaDiffKey {
    baseline_len: usize,
    baseline_hash: u64,
    candidate_len: usize,
    candidate_hash: u64,
}

impl ArenaDiffKey {
    #[must_use]
    fn new(baseline: &str, candidate: &str) -> Self {
        Self {
            baseline_len: baseline.len(),
            baseline_hash: hash_diff_text(baseline),
            candidate_len: candidate.len(),
            candidate_hash: hash_diff_text(candidate),
        }
    }
}

#[must_use]
fn hash_diff_text(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.as_bytes().hash(&mut hasher);
    hasher.finish()
}

/// Computes the exact side-by-side aligned row count in a single zero-allocation pass,
/// matching `shale_core::diff::build_side_by_side(lines).len()` without allocating row structs.
#[must_use]
pub(crate) fn count_aligned_rows(lines: &[DiffLine]) -> usize {
    let mut rows = 0usize;
    let mut removed_run = 0usize;
    let mut added_run = 0usize;

    for line in lines {
        match line {
            DiffLine::Equal { .. } => {
                rows += removed_run.max(added_run);
                removed_run = 0;
                added_run = 0;
                rows += 1;
            }
            DiffLine::Removed { .. } => {
                if added_run > 0 {
                    rows += removed_run.max(added_run);
                    removed_run = 0;
                    added_run = 0;
                }
                removed_run += 1;
            }
            DiffLine::Added { .. } => {
                added_run += 1;
            }
        }
    }

    rows + removed_run.max(added_run)
}

#[derive(Debug)]
struct ArenaDiffCacheEntry {
    key: ArenaDiffKey,
    baseline: Arc<str>,
    candidate: Arc<str>,
    result: CachedArenaDiff,
}

/// Bounded UI-thread cache of Arena Myers diffs keyed by `(baseline, candidate)` content.
///
/// Entries verify `(len, hash)` plus exact `Arc<str>` equality for collision safety and
/// retain the precomputed `aligned_row_count` alongside `Arc<LineDiff>` so repeated paint
/// frames over unchanged Arena columns never recompute `compute_line_diff`.
#[derive(Debug, Default)]
pub(crate) struct ArenaDiffCache {
    entries: Vec<ArenaDiffCacheEntry>,
    computations: u64,
}

impl ArenaDiffCache {
    pub(crate) const CAP: usize = 16;

    /// Returns a cached [`CachedArenaDiff`] or computes and inserts it on a miss.
    #[must_use]
    pub(crate) fn get_or_compute(&mut self, baseline: &str, candidate: &str) -> CachedArenaDiff {
        let key = ArenaDiffKey::new(baseline, candidate);
        if let Some(pos) = self.entries.iter().rposition(|entry| {
            entry.key == key
                && entry.baseline.as_ref() == baseline
                && entry.candidate.as_ref() == candidate
        }) {
            let last = self.entries.len() - 1;
            if pos != last {
                let entry = self.entries.remove(pos);
                self.entries.push(entry);
            }
            return self.entries[last].result.clone();
        }

        let diff = Arc::new(compute_line_diff(baseline, candidate));
        let aligned_row_count = count_aligned_rows(&diff.lines);
        let result = CachedArenaDiff {
            diff,
            aligned_row_count,
        };
        self.computations = self.computations.saturating_add(1);

        if self.entries.len() >= Self::CAP {
            self.entries.remove(0);
        }
        self.entries.push(ArenaDiffCacheEntry {
            key,
            baseline: Arc::from(baseline),
            candidate: Arc::from(candidate),
            result: result.clone(),
        });
        result
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn computations(&self) -> u64 {
        self.computations
    }
}

/// Returns a memoized [`CachedArenaDiff`] backed by `cache`.
#[must_use]
pub(crate) fn cached_arena_diff(
    cache: &RefCell<ArenaDiffCache>,
    baseline: &str,
    candidate: &str,
) -> CachedArenaDiff {
    if let Ok(mut cache) = cache.try_borrow_mut() {
        return cache.get_or_compute(baseline, candidate);
    }
    let diff = Arc::new(compute_line_diff(baseline, candidate));
    let aligned_row_count = count_aligned_rows(&diff.lines);
    CachedArenaDiff {
        diff,
        aligned_row_count,
    }
}

/// Renders a crisp Myers line diff comparing an Arena column against the winner baseline.
pub(super) fn render_arena_myers_diff(
    cache: &RefCell<ArenaDiffCache>,
    col_idx: usize,
    baseline: &str,
    baseline_label: &str,
    candidate: &str,
    p: ShalePalette,
    mono: SharedString,
) -> impl IntoElement {
    let cached = cached_arena_diff(cache, baseline, candidate);
    let diff = &cached.diff;
    let aligned_row_count = cached.aligned_row_count;
    let added = diff.stats.added;
    let removed = diff.stats.removed;
    let unchanged = diff.stats.equal;

    // Arena columns sit on `p.background`, so tinted rows composite over it.
    let added_colors = p.diff_row_colors(p.success, p.background);
    let removed_colors = p.diff_row_colors(p.danger, p.background);

    let mut rows = v_flex()
        .w_full()
        .min_w_0()
        .rounded(px(6.))
        .border_1()
        .border_color(p.border)
        .overflow_hidden();

    for (line_idx, line) in diff.lines.iter().take(240).enumerate() {
        let (gutter, line_no, text, tinted, accent, text_color) = match line {
            DiffLine::Added { new_line, content } => (
                "+",
                format!("{new_line:>3}"),
                content.as_str(),
                Some(added_colors),
                Some(p.success),
                p.foreground,
            ),
            DiffLine::Removed { old_line, content } => (
                "-",
                format!("{old_line:>3}"),
                content.as_str(),
                Some(removed_colors),
                Some(p.danger),
                removed_colors.muted_text,
            ),
            DiffLine::Equal {
                new_line, content, ..
            } => (
                " ",
                format!("{new_line:>3}"),
                content.as_str(),
                None,
                None,
                p.muted_foreground,
            ),
        };

        rows =
            rows.child(
                h_flex()
                    .id(SharedString::from(format!(
                        "arena-diff-line-{col_idx}-{line_idx}"
                    )))
                    .w_full()
                    .px(px(6.))
                    .py(px(2.))
                    .gap(px(6.))
                    .bg(tinted.map_or(p.background, |c| c.tint))
                    .when_some(accent, |this, color| this.border_l_2().border_color(color))
                    .items_start()
                    .font_family(mono.clone())
                    .font_features(tabular_mono_features())
                    .text_size(px(11.5))
                    .line_height(px(17.))
                    .child(
                        div()
                            .w(px(22.))
                            .text_right()
                            .text_color(tinted.map_or(p.tertiary, |c| c.muted_text))
                            .flex_shrink_0()
                            .child(line_no),
                    )
                    .child(
                        div()
                            .w(px(10.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(tinted.map_or(p.tertiary, |c| c.accent_text))
                            .flex_shrink_0()
                            .child(gutter),
                    )
                    .child(div().flex_1().min_w_0().text_color(text_color).child(
                        if text.is_empty() {
                            " ".to_owned()
                        } else {
                            text.to_owned()
                        },
                    )),
            );
    }

    v_flex()
        .id(SharedString::from(format!("arena-diff-view-{col_idx}")))
        .role(AccessRole::Group)
        .test_support()
        .aria_label(format!(
            "Myers diff vs {baseline_label}: +{added} -{removed} ({})",
            count_label(aligned_row_count as u64, "aligned row", "aligned rows"),
        ))
        .w_full()
        .min_w_0()
        .gap(px(8.))
        .child(
            h_flex()
                .px(px(8.))
                .py(px(5.))
                .rounded(px(6.))
                .bg(p.surface)
                .border_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    h_flex()
                        .gap(px(6.))
                        .items_center()
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(div().text_color(p.success).child(format!("+{added}")))
                        .child(div().text_color(p.danger).child(format!("-{removed}")))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.tertiary)
                                .child(format!("={unchanged}")),
                        ),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_family(mono)
                        .text_color(p.tertiary)
                        .truncate()
                        .child(format!("vs {baseline_label}")),
                ),
        )
        .child(rows)
}
