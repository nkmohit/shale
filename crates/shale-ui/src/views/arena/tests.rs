use std::cell::RefCell;
use std::sync::Arc;

use shale_core::diff::{DiffLine, build_side_by_side, compute_line_diff};

use super::diff::{ArenaDiffCache, cached_arena_diff, count_aligned_rows};
use super::layout::{
    ARENA_BASE_MIN_COLUMN_WIDTH, ARENA_BASE_SCROLLING_COLUMN_WIDTH, arena_column_scroll_target_x,
    compute_arena_layout,
};

#[test]
fn count_aligned_rows_matches_build_side_by_side_across_diff_shapes() {
    let cases = [
        ("", ""),
        ("same\nlines\n", "same\nlines\n"),
        ("", "a\nb\nc"),
        ("x\ny\n", ""),
        ("a\nb\nc\nd\n", "a\nB1\nB2\nB3\nc\nd\n"),
        ("a\nold1\nold2\nold3\nz\n", "a\nnew1\nz\n"),
        ("one\ntwo\nthree\nfour\n", "two\nTWO\nfour\nfive\n"),
    ];

    for (baseline, candidate) in cases {
        let diff = compute_line_diff(baseline, candidate);
        assert_eq!(
            count_aligned_rows(&diff.lines),
            build_side_by_side(&diff.lines).len(),
            "aligned row count mismatch for ({baseline:?}, {candidate:?})"
        );
    }

    // Explicitly verify non-canonical Added-before-Removed sequences match too.
    let synthetic = vec![
        DiffLine::Added {
            new_line: 1,
            content: "add".into(),
        },
        DiffLine::Removed {
            old_line: 1,
            content: "rem".into(),
        },
        DiffLine::Added {
            new_line: 2,
            content: "add2".into(),
        },
        DiffLine::Equal {
            old_line: 2,
            new_line: 3,
            content: "eq".into(),
        },
    ];
    assert_eq!(
        count_aligned_rows(&synthetic),
        build_side_by_side(&synthetic).len()
    );
}

#[test]
fn arena_diff_cache_reuses_arc_diff_without_recomputing() {
    let cache = RefCell::new(ArenaDiffCache::default());
    let baseline = "fn main() {\n    println!(\"hello\");\n}\n";
    let candidate = "fn main() {\n    println!(\"hello world\");\n    println!(\"!\");\n}\n";

    let first = cached_arena_diff(&cache, baseline, candidate);
    let second = cached_arena_diff(&cache, baseline, candidate);

    assert!(Arc::ptr_eq(&first.diff, &second.diff));
    assert_eq!(first.aligned_row_count, second.aligned_row_count);
    assert_eq!(
        first.aligned_row_count,
        build_side_by_side(&first.diff.lines).len()
    );
    assert_eq!(cache.borrow().computations(), 1);
    assert_eq!(cache.borrow().len(), 1);
}

#[test]
fn arena_diff_cache_invalidates_when_baseline_or_candidate_changes() {
    let cache = RefCell::new(ArenaDiffCache::default());
    let first = cached_arena_diff(&cache, "alpha\nbeta\n", "alpha\ngamma\n");
    let changed_candidate = cached_arena_diff(&cache, "alpha\nbeta\n", "alpha\ngamma\ndelta\n");
    let changed_baseline = cached_arena_diff(&cache, "alpha\nBETA\n", "alpha\ngamma\ndelta\n");

    assert!(!Arc::ptr_eq(&first.diff, &changed_candidate.diff));
    assert!(!Arc::ptr_eq(
        &changed_candidate.diff,
        &changed_baseline.diff
    ));
    assert_eq!(cache.borrow().computations(), 3);
    assert_eq!(cache.borrow().len(), 3);

    // Switching back to an earlier pair hits the cache with zero recomputation.
    let hit_again = cached_arena_diff(&cache, "alpha\nbeta\n", "alpha\ngamma\n");
    assert!(Arc::ptr_eq(&first.diff, &hit_again.diff));
    assert_eq!(cache.borrow().computations(), 3);
}

#[test]
fn arena_diff_cache_evicts_lru_entries_past_capacity() {
    let cache = RefCell::new(ArenaDiffCache::default());
    let pinned = cached_arena_diff(&cache, "base-0", "cand-0");

    for i in 1..ArenaDiffCache::CAP {
        let _ = cached_arena_diff(&cache, &format!("base-{i}"), &format!("cand-{i}"));
    }
    assert_eq!(cache.borrow().len(), ArenaDiffCache::CAP);

    // Touch the first pair so it becomes most-recently-used before inserting one more.
    let touched = cached_arena_diff(&cache, "base-0", "cand-0");
    assert!(Arc::ptr_eq(&pinned.diff, &touched.diff));
    assert_eq!(cache.borrow().computations(), ArenaDiffCache::CAP as u64);

    // Inserting one more pair evicts ("base-1", "cand-1"), keeping ("base-0", "cand-0").
    let _ = cached_arena_diff(&cache, "base-extra", "cand-extra");
    assert_eq!(cache.borrow().len(), ArenaDiffCache::CAP);

    let still_cached = cached_arena_diff(&cache, "base-0", "cand-0");
    assert!(Arc::ptr_eq(&pinned.diff, &still_cached.diff));
    assert_eq!(
        cache.borrow().computations(),
        (ArenaDiffCache::CAP + 1) as u64
    );

    // Evicted entry recomputes on next lookup.
    let recomputed = cached_arena_diff(&cache, "base-1", "cand-1");
    assert_eq!(recomputed.diff.stats.added, 1);
    assert_eq!(
        cache.borrow().computations(),
        (ArenaDiffCache::CAP + 2) as u64
    );
}

#[test]
fn compute_arena_layout_keeps_four_columns_readable_at_narrow_widths_and_zoom() {
    // The main (1440px) and default secondary (1360px) windows fit all 4 columns at 100%
    // with the sidebar open, without horizontal scroll.
    for vw in [1440.0, 1360.0] {
        let wide = compute_arena_layout(vw, false, 4, 1.0);
        assert!(!wide.horizontal_scroll, "4 columns must fit at {vw}px");
        assert!(wide.col_width >= ARENA_BASE_MIN_COLUMN_WIDTH);
    }

    // 900px and 1024px with sidebar open activate horizontal scroll and preserve min width.
    for vw in [900.0, 1024.0] {
        let at_100 = compute_arena_layout(vw, false, 4, 1.0);
        assert!(
            at_100.horizontal_scroll,
            "4 columns at {vw}px should scroll horizontally"
        );
        assert_eq!(at_100.col_width, ARENA_BASE_SCROLLING_COLUMN_WIDTH);

        let at_140 = compute_arena_layout(vw, false, 4, 1.40);
        assert!(at_140.horizontal_scroll);
        assert!(
            at_140.col_width > at_100.col_width,
            "140% zoom must widen minimum column width ({} vs {})",
            at_140.col_width,
            at_100.col_width
        );
        assert!(at_140.col_width <= at_140.available_width);
    }

    // 2 columns at 900px fit side-by-side at 100% without horizontal scroll.
    let two_cols = compute_arena_layout(900.0, false, 2, 1.0);
    assert!(!two_cols.horizontal_scroll);
    assert!(two_cols.col_width >= ARENA_BASE_MIN_COLUMN_WIDTH);
}

#[test]
fn arena_column_scroll_target_x_brings_every_column_into_viewport_and_clamps() {
    let layout = compute_arena_layout(900.0, false, 4, 1.0);
    let max_scroll = layout.col_width * 4.0 - layout.available_width;
    for idx in 0..4 {
        let target_x =
            arena_column_scroll_target_x(idx, layout.col_width, layout.available_width, 4, 0.0);
        assert!(target_x >= 0.0 && target_x <= max_scroll + 0.01);
        let col_left = idx as f32 * layout.col_width - target_x;
        let col_right = col_left + layout.col_width;
        assert!(
            col_left >= -0.5 && col_right <= layout.available_width + 0.5,
            "column {idx} should sit inside viewport: [{col_left}, {col_right}] vs [0, {}]",
            layout.available_width
        );
    }
}
