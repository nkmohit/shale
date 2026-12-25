#![allow(dead_code)]

use std::fmt;

use gpui_kit::base::test_support::{TextSnapshot, texts};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{Bounds, Pixels, SharedString, Window};

/// Sub-pixel tolerance for layout bounds assertions across platforms and font engines.
pub const BOUNDS_EPSILON: f32 = 0.5;

/// Default maximum ratio of a short table cell's painted height to a single-line
/// baseline cell before it is flagged as multi-line wrapped.
pub const SINGLE_LINE_HEIGHT_RATIO: f32 = 1.6;

/// Titlebar controls expected to remain visible and non-overlapping in workspace views.
pub const TITLEBAR_CONTROL_IDS: &[&str] = &[
    "mode-chat",
    "mode-arena",
    "titlebar-quick-ask",
    "toggle-theme",
    "toggle-inspector",
    "titlebar-settings",
];

/// Short numeric and status cells from the turn-9999 metrics table in `benchmark_10k_state()`.
pub const BENCH10K_SHORT_TABLE_CELLS: &[&str] = &[
    "Value", "Budget", "Status", "2.1 ms", "8.3 ms", "Pass", "39 MB", "50 MB", "#9999", "10,000",
    "Active",
];

fn try_find_id(window: &Window, id: &str) -> Option<gpui_kit::test::ElementSnapshot> {
    window.try_find(SharedString::from(id.to_owned()))
}

/// Plain floating-point rectangle derived from GPUI [`Bounds<Pixels>`].
#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    #[must_use]
    pub fn from_bounds(bounds: Bounds<Pixels>) -> Self {
        let left = f32::from(bounds.left());
        let top = f32::from(bounds.top());
        let right = f32::from(bounds.right());
        let bottom = f32::from(bounds.bottom());
        let width = f32::from(bounds.size.width);
        let height = f32::from(bounds.size.height);
        Self {
            left,
            top,
            right,
            bottom,
            width,
            height,
        }
    }

    #[must_use]
    pub fn from_ltrb(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
            width: right - left,
            height: bottom - top,
        }
    }

    #[must_use]
    pub fn shares_vertical_band(&self, other: &Self, eps: f32) -> bool {
        self.top < other.bottom - eps && other.top < self.bottom - eps
    }

    #[must_use]
    pub fn is_contained_in(&self, container: &Self, eps: f32) -> bool {
        self.left >= container.left - eps
            && self.top >= container.top - eps
            && self.right <= container.right + eps
            && self.bottom <= container.bottom + eps
    }

    #[must_use]
    pub fn collides_horizontally_on_same_row(&self, right_neighbor: &Self, eps: f32) -> bool {
        self.shares_vertical_band(right_neighbor, eps) && self.right > right_neighbor.left + eps
    }
}

/// Describes a single layout clipping, overflow, overlap, or wrapping violation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutViolation {
    pub surface: String,
    pub element_id: String,
    pub detail: String,
}

impl fmt::Display for LayoutViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}] `{}`: {}",
            self.surface, self.element_id, self.detail
        )
    }
}

/// Panics with a formatted report if any layout violations were collected.
pub fn assert_no_violations(violations: &[LayoutViolation]) {
    if !violations.is_empty() {
        let report = violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n  - ");
        panic!(
            "found {} layout/overflow violation(s):\n  - {report}",
            violations.len()
        );
    }
}

/// Returns the active composer submit/stop button ID currently present in `window`.
#[must_use]
pub fn active_composer_submit_id(window: &Window) -> &'static str {
    if window.try_find("composer-stop-btn").is_some() {
        "composer-stop-btn"
    } else {
        "composer-send-btn"
    }
}

/// Checks that every listed element exists, is visible, has positive dimensions,
/// and stays completely inside the `[0..vw] x [0..vh]` window viewport.
#[must_use]
pub fn check_within_viewport(
    window: &Window,
    surface: &str,
    ids: &[&str],
    vw: f32,
    vh: f32,
) -> Vec<LayoutViolation> {
    let viewport = Rect::from_ltrb(0.0, 0.0, vw, vh);
    let mut violations = Vec::new();
    for &id in ids {
        let Some(el) = try_find_id(window, id) else {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: id.to_owned(),
                detail: "missing from observed element tree".to_owned(),
            });
            continue;
        };
        let rect = Rect::from_bounds(el.bounds());
        if !el.visible() {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: id.to_owned(),
                detail: format!(
                    "not visible (bounds=({:.1}, {:.1})..({:.1}, {:.1}) in {vw:.0}x{vh:.0})",
                    rect.left, rect.top, rect.right, rect.bottom
                ),
            });
        }
        if rect.width <= 0.0 || rect.height <= 0.0 {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: id.to_owned(),
                detail: format!("non-positive size {:.1}x{:.1}", rect.width, rect.height),
            });
        }
        if !rect.is_contained_in(&viewport, BOUNDS_EPSILON) {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: id.to_owned(),
                detail: format!(
                    "overflows viewport {vw:.0}x{vh:.0}: bounds=({:.1}, {:.1})..({:.1}, {:.1})",
                    rect.left, rect.top, rect.right, rect.bottom
                ),
            });
        }
    }
    violations
}

/// Checks that every listed element (e.g. a vertically scrollable settings body)
/// is visible, has positive dimensions, and stays within the horizontal `[0..vw]` span.
#[must_use]
pub fn check_horizontal_within_viewport(
    window: &Window,
    surface: &str,
    ids: &[&str],
    vw: f32,
) -> Vec<LayoutViolation> {
    let mut violations = Vec::new();
    for &id in ids {
        let Some(el) = try_find_id(window, id) else {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: id.to_owned(),
                detail: "missing from observed element tree".to_owned(),
            });
            continue;
        };
        let rect = Rect::from_bounds(el.bounds());
        if !el.visible() {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: id.to_owned(),
                detail: format!(
                    "not visible (bounds=({:.1}, {:.1})..({:.1}, {:.1}))",
                    rect.left, rect.top, rect.right, rect.bottom
                ),
            });
        }
        if rect.left < -BOUNDS_EPSILON || rect.right > vw + BOUNDS_EPSILON {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: id.to_owned(),
                detail: format!(
                    "overflows viewport width {vw:.0}: x=({:.1}..{:.1})",
                    rect.left, rect.right
                ),
            });
        }
    }
    violations
}

/// Checks that every listed child stays strictly within the given container's bounds.
#[must_use]
pub fn check_within_container(
    window: &Window,
    surface: &str,
    container_id: &str,
    child_ids: &[&str],
) -> Vec<LayoutViolation> {
    let mut violations = Vec::new();
    let Some(container_el) = try_find_id(window, container_id) else {
        violations.push(LayoutViolation {
            surface: surface.to_owned(),
            element_id: container_id.to_owned(),
            detail: "container missing from observed element tree".to_owned(),
        });
        return violations;
    };
    let container = Rect::from_bounds(container_el.bounds());
    for &id in child_ids {
        let Some(child_el) = try_find_id(window, id) else {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: id.to_owned(),
                detail: format!("missing child inside `{container_id}`"),
            });
            continue;
        };
        let child = Rect::from_bounds(child_el.bounds());
        if !child.is_contained_in(&container, BOUNDS_EPSILON) {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: id.to_owned(),
                detail: format!(
                    "extends beyond `{container_id}` ({:.1}, {:.1})..({:.1}, {:.1}): child=({:.1}, {:.1})..({:.1}, {:.1})",
                    container.left,
                    container.top,
                    container.right,
                    container.bottom,
                    child.left,
                    child.top,
                    child.right,
                    child.bottom,
                ),
            });
        }
    }
    violations
}

/// Checks that controls laid out left-to-right on the same row do not overlap horizontally.
/// Controls that wrap cleanly onto a second row (disjoint vertical bands) pass.
#[must_use]
pub fn check_horizontal_order_no_overlap(
    window: &Window,
    surface: &str,
    ordered_ids: &[&str],
) -> Vec<LayoutViolation> {
    let mut violations = Vec::new();
    let rects: Vec<(&str, Rect)> = ordered_ids
        .iter()
        .filter_map(|&id| try_find_id(window, id).map(|el| (id, Rect::from_bounds(el.bounds()))))
        .collect();

    for pair in rects.windows(2) {
        let (left_id, left_rect) = pair[0];
        let (right_id, right_rect) = pair[1];
        if left_rect.collides_horizontally_on_same_row(&right_rect, BOUNDS_EPSILON) {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: format!("{left_id} <-> {right_id}"),
                detail: format!(
                    "horizontal overlap on same row: `{left_id}` right={:.1} > `{right_id}` left={:.1}",
                    left_rect.right, right_rect.left
                ),
            });
        }
    }
    violations
}

/// Checks that no control in `left_ids` collides with any control in `right_ids`
/// when they occupy the same vertical band (catches `overflow_hidden` toolbar clipping
/// while allowing clean multi-row wrapping).
#[must_use]
pub fn check_clusters_no_overlap(
    window: &Window,
    surface: &str,
    left_ids: &[&str],
    right_ids: &[&str],
) -> Vec<LayoutViolation> {
    let mut violations = Vec::new();
    let left_rects: Vec<(&str, Rect)> = left_ids
        .iter()
        .filter_map(|&id| try_find_id(window, id).map(|el| (id, Rect::from_bounds(el.bounds()))))
        .collect();
    let right_rects: Vec<(&str, Rect)> = right_ids
        .iter()
        .filter_map(|&id| try_find_id(window, id).map(|el| (id, Rect::from_bounds(el.bounds()))))
        .collect();

    for (l_id, l_rect) in &left_rects {
        for (r_id, r_rect) in &right_rects {
            if l_rect.collides_horizontally_on_same_row(r_rect, BOUNDS_EPSILON) {
                violations.push(LayoutViolation {
                    surface: surface.to_owned(),
                    element_id: format!("{l_id} <-> {r_id}"),
                    detail: format!(
                        "left toolbar control collides with right cluster: `{l_id}` right={:.1} > `{r_id}` left={:.1}",
                        l_rect.right, r_rect.left
                    ),
                });
            }
        }
    }
    violations
}

/// Checks that an observed element keeps at least `min_w x min_h` px so labels/buttons
/// are not crushed into unreadable fragments.
#[must_use]
pub fn check_min_size(
    window: &Window,
    surface: &str,
    id: &str,
    min_w: f32,
    min_h: f32,
) -> Vec<LayoutViolation> {
    let mut violations = Vec::new();
    let Some(el) = try_find_id(window, id) else {
        violations.push(LayoutViolation {
            surface: surface.to_owned(),
            element_id: id.to_owned(),
            detail: "missing from observed element tree".to_owned(),
        });
        return violations;
    };
    let rect = Rect::from_bounds(el.bounds());
    if rect.width + BOUNDS_EPSILON < min_w || rect.height + BOUNDS_EPSILON < min_h {
        violations.push(LayoutViolation {
            surface: surface.to_owned(),
            element_id: id.to_owned(),
            detail: format!(
                "size {:.1}x{:.1} is smaller than minimum readable {min_w:.1}x{min_h:.1}",
                rect.width, rect.height
            ),
        });
    }
    violations
}

/// Checks that every listed element exposes a non-empty accessible name.
#[must_use]
pub fn check_accessible_names(
    window: &Window,
    surface: &str,
    ids: &[&str],
) -> Vec<LayoutViolation> {
    let mut violations = Vec::new();
    for &id in ids {
        let Some(el) = try_find_id(window, id) else {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: id.to_owned(),
                detail: "missing from observed element tree".to_owned(),
            });
            continue;
        };
        let label = el.label().map(str::trim).unwrap_or("");
        if label.is_empty() {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: id.to_owned(),
                detail: "missing accessible label".to_owned(),
            });
        }
    }
    violations
}

/// Checks whether a painted text height exceeds `max_height_ratio * baseline_h`.
#[must_use]
pub fn is_wrapped_height(cell_height: f32, baseline_height: f32, max_height_ratio: f32) -> bool {
    baseline_height > 0.0 && (cell_height / baseline_height) > max_height_ratio
}

/// Finds visible painted text snapshots matching `short_cells` from `TextView::markdown`
/// and checks that every short cell stays on a single line (no mid-word / mid-digit split)
/// by comparing each cell's painted height against a single-line baseline cell.
#[must_use]
pub fn check_short_table_cells_intact(
    window: &Window,
    surface: &str,
    baseline_cell_text: &str,
    short_cells: &[&str],
    max_height_ratio: f32,
) -> Vec<LayoutViolation> {
    let painted: Vec<TextSnapshot> = texts(window);
    let mut violations = Vec::new();

    let find_best = |needle: &str| -> Option<&TextSnapshot> {
        painted
            .iter()
            .filter(|t| t.text().trim() == needle && t.visible())
            .max_by(|a, b| {
                f32::from(a.bounds().top())
                    .partial_cmp(&f32::from(b.bounds().top()))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    };

    let Some(baseline) = find_best(baseline_cell_text) else {
        violations.push(LayoutViolation {
            surface: surface.to_owned(),
            element_id: format!("table-cell:{baseline_cell_text}"),
            detail: format!(
                "baseline table cell `{baseline_cell_text}` not visible in painted text"
            ),
        });
        return violations;
    };
    let baseline_h = f32::from(baseline.bounds().size.height);
    if baseline_h <= 0.0 {
        violations.push(LayoutViolation {
            surface: surface.to_owned(),
            element_id: format!("table-cell:{baseline_cell_text}"),
            detail: format!("baseline table cell has non-positive height {baseline_h:.1}"),
        });
        return violations;
    }

    for &cell in short_cells {
        let Some(snap) = find_best(cell) else {
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: format!("table-cell:{cell}"),
                detail: format!("short table cell `{cell}` not visible in painted text"),
            });
            continue;
        };
        let rect = Rect::from_bounds(snap.bounds());
        if is_wrapped_height(rect.height, baseline_h, max_height_ratio) {
            let ratio = rect.height / baseline_h;
            violations.push(LayoutViolation {
                surface: surface.to_owned(),
                element_id: format!("table-cell:{cell}"),
                detail: format!(
                    "short cell `{cell}` wrapped across multiple lines: height={:.1}px vs baseline `{baseline_cell_text}`={:.1}px (ratio={ratio:.2} > {max_height_ratio:.2}, width={:.1}px)",
                    rect.height, baseline_h, rect.width
                ),
            });
        }
    }

    violations
}

/// Audits the standard titlebar controls for viewport containment and non-overlapping order.
#[must_use]
pub fn audit_titlebar(window: &Window, surface: &str, vw: f32, vh: f32) -> Vec<LayoutViolation> {
    let mut violations = Vec::new();
    violations.extend(check_within_viewport(
        window,
        surface,
        TITLEBAR_CONTROL_IDS,
        vw,
        vh,
    ));
    violations.extend(check_horizontal_order_no_overlap(
        window,
        surface,
        TITLEBAR_CONTROL_IDS,
    ));
    violations
}

/// Audits all visible composer controls (including MCP and optional RAG/compact chips) for
/// viewport containment, container containment inside `shale-composer-card`, accessible labels,
/// and non-overlapping left/right toolbar clusters.
#[must_use]
pub fn audit_composer_toolbar_strict(
    window: &Window,
    surface: &str,
    vw: f32,
    vh: f32,
    expect_rag: bool,
    expect_compact_chip: bool,
) -> Vec<LayoutViolation> {
    let submit_id = active_composer_submit_id(window);
    let mut left = vec![
        "composer-attach-btn",
        "composer-dictate-btn",
        "composer-web-toggle",
        "composer-model-picker",
        "composer-preset-pill",
        "composer-mcp-toggle",
    ];
    if expect_rag {
        left.push("composer-knowledge-toggle");
    }
    let mut right = Vec::new();
    if expect_compact_chip {
        right.push("composer-compact-branch-chip");
    }
    right.push("composer-context-gauge");
    right.push(submit_id);

    let mut all = vec!["shale-composer-card"];
    all.extend_from_slice(&left);
    all.extend_from_slice(&right);

    let mut children = Vec::with_capacity(left.len() + right.len());
    children.extend_from_slice(&left);
    children.extend_from_slice(&right);

    let mut violations = Vec::new();
    violations.extend(check_within_viewport(window, surface, &all, vw, vh));
    violations.extend(check_within_container(
        window,
        surface,
        "shale-composer-card",
        &children,
    ));
    violations.extend(check_horizontal_order_no_overlap(window, surface, &left));
    violations.extend(check_horizontal_order_no_overlap(window, surface, &right));
    violations.extend(check_clusters_no_overlap(window, surface, &left, &right));
    violations.extend(check_accessible_names(window, surface, &children));
    violations
}

/// Audits the Quick Ask card and its footer actions inside the viewport.
///
/// "Open in Arena" belongs to the overlay only: the standalone window never draws Arena, so
/// offering it there would discard the answer.
#[must_use]
pub fn audit_quick_ask_footer(
    window: &Window,
    surface: &str,
    vw: f32,
    vh: f32,
) -> Vec<LayoutViolation> {
    let standalone = window.try_find("shale-standalone-quick-ask").is_some();
    let mut actions = vec!["quick-ask-promote"];
    let mut violations = Vec::new();
    if !standalone {
        actions.push("quick-ask-arena");
    } else if window.try_find("quick-ask-arena").is_some() {
        violations.push(LayoutViolation {
            surface: surface.to_owned(),
            element_id: "quick-ask-arena".to_owned(),
            detail: "offered in the standalone window, which cannot show Arena".to_owned(),
        });
    }

    let mut children = vec!["quick-ask-input", "quick-ask-model-chip"];
    children.extend_from_slice(&actions);
    let mut ids = vec!["shale-quick-ask-card"];
    ids.extend_from_slice(&children);

    violations.extend(check_within_viewport(window, surface, &ids, vw, vh));
    violations.extend(check_within_container(
        window,
        surface,
        "shale-quick-ask-card",
        &children,
    ));
    violations.extend(check_within_container(
        window,
        surface,
        "quick-ask-footer",
        &actions,
    ));
    violations.extend(check_horizontal_order_no_overlap(window, surface, &actions));
    let mut named = vec!["shale-quick-ask-card", "quick-ask-model-chip"];
    named.extend_from_slice(&actions);
    violations.extend(check_accessible_names(window, surface, &named));
    violations
}

/// Smallest readable width of an Arena column and of the model name in its header. Both are in
/// rems because the text they hold grows with the zoom.
const ARENA_COLUMN_MIN_REMS: f32 = 16.0;
const ARENA_MODEL_LABEL_MIN_REMS: f32 = 7.0;

const ARENA_BADGE_KINDS: &[&str] = &["fastest", "cheapest", "tps", "winner"];

/// Audits Arena column `idx`, which must already be scrolled into view: the whole column shows,
/// its model name is readable, and no badge or action is cut.
#[must_use]
pub fn audit_arena_column(
    window: &Window,
    surface: &str,
    idx: usize,
    vw: f32,
    vh: f32,
) -> Vec<LayoutViolation> {
    let column = format!("arena-col-{idx}");
    let model = format!("arena-col-model-{idx}");
    let label = format!("arena-col-model-label-{idx}");
    let copy = format!("arena-copy-col-{idx}");
    let remove = format!("arena-remove-col-{idx}");
    let winner = format!("arena-pick-winner-{idx}");
    let proceed = format!("arena-continue-chat-{idx}");
    let strip = format!("arena-col-badges-{idx}");
    let body = format!("arena-col-body-{idx}");
    let parts = [
        model.as_str(),
        label.as_str(),
        copy.as_str(),
        body.as_str(),
        winner.as_str(),
        proceed.as_str(),
    ];

    let mut violations =
        check_within_container(window, surface, "arena-columns-viewport", &[&column]);
    violations.extend(check_within_container(window, surface, &column, &parts));
    violations.extend(check_within_viewport(window, surface, &parts, vw, vh));
    violations.extend(check_horizontal_order_no_overlap(
        window,
        surface,
        &[&model, &copy, &remove],
    ));
    violations.extend(check_horizontal_order_no_overlap(
        window,
        surface,
        &[&winner, &proceed],
    ));
    violations.extend(check_accessible_names(
        window,
        surface,
        &[&model, &copy, &winner, &proceed],
    ));
    let rem = f32::from(window.rem_size());
    violations.extend(check_min_size(
        window,
        surface,
        &body,
        ARENA_COLUMN_MIN_REMS * rem,
        1.0,
    ));
    violations.extend(check_min_size(
        window,
        surface,
        &label,
        ARENA_MODEL_LABEL_MIN_REMS * rem,
        1.0,
    ));

    for kind in ARENA_BADGE_KINDS {
        let badge = format!("arena-badge-{kind}-{idx}");
        if try_find_id(window, &badge).is_some() {
            violations.extend(check_within_container(window, surface, &strip, &[&badge]));
            violations.extend(check_within_container(window, surface, &column, &[&badge]));
        }
    }
    violations
}

/// Returns a realistic long Markdown response (prose + code block + table) used to
/// exercise Quick Ask footer visibility at compact and wide viewports.
#[must_use]
pub fn long_quick_ask_response() -> String {
    let mut out = String::from(
        "### SQLite WAL Checkpoint & Memory Trade-offs\n\n\
         Write-Ahead Logging appends committed pages sequentially to the `-wal` file so concurrent readers observe a consistent snapshot without blocking writers.\n\n\
         ```rust\n\
         pub fn configure_wal(conn: &rusqlite::Connection) -> rusqlite::Result<()> {\n\
             conn.pragma_update(None, \"journal_mode\", \"WAL\")?;\n\
             conn.pragma_update(None, \"synchronous\", \"NORMAL\")?;\n\
             conn.pragma_update(None, \"wal_autocheckpoint\", 1000)?;\n\
             conn.pragma_update(None, \"busy_timeout\", 5000)?;\n\
             Ok(())\n\
         }\n\
         ```\n\n\
         | Parameter | Default | Recommended | Impact |\n\
         | --- | --- | --- | --- |\n\
         | `journal_mode` | `DELETE` | `WAL` | Concurrent readers |\n\
         | `synchronous` | `FULL` | `NORMAL` | 3x faster commits |\n\
         | `cache_size` | `-2000` | `-16000` | 16 MiB page cache |\n\
         | `mmap_size` | `0` | `268435456` | Faster cold scans |\n\n",
    );
    for idx in 1..=8 {
        out.push_str(&format!(
            "{idx}. Ensure long-running read transactions close promptly so `PASSIVE` checkpoints can reclaim WAL frames before the log grows unbounded.\n"
        ));
    }
    out
}
