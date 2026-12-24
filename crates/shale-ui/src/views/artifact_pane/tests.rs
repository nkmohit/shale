use std::sync::Arc;

use gpui_kit::{SharedString, px};
use shale_core::{
    ArtifactHistory, Conversation, ConversationId, ConversationTree, Message, MessageId,
    MessageStatus, ProviderKind, extract_tree_artifacts,
};

use crate::theme::ShalePalette;

use super::code_layout::{
    ArtifactCodeLayoutCache, compute_code_line_ranges, estimate_code_line_display_columns,
    upper_bound_code_line_width_px,
};
use super::code_view::{MAX_VISIBLE_ARTIFACT_LINES, source_lines_text, wraps_long_lines};
use super::highlight::{
    HighlightLineCache, MAX_CACHED_CODE_LINE_BYTES, MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE,
    SelectedLineColors, cached_highlight_code_line, compute_code_line_highlights,
};
use super::{OtherBranchKey, compute_artifact_pane_effective_width};

#[test]
fn other_branches_are_not_searched_again_with_every_update_of_a_stream() {
    for (info, searches_at_the_end) in [("rust:main.rs", false), ("rust", true)] {
        let key = |lines: usize, status: MessageStatus| {
            let mut conversation = Conversation::new("Stream");
            conversation.id = ConversationId::from_uuid(uuid::Uuid::nil());
            let conv_id = conversation.id;
            let mut tree = ConversationTree::new(conversation);
            let body = "let value = compute();\n".repeat(lines);
            let mut reply = Message::assistant(
                conv_id,
                None,
                ProviderKind::Anthropic,
                "claude-sonnet-4-6",
                format!("```{info}\n{body}"),
                status,
            );
            reply.id = MessageId::from_uuid(uuid::Uuid::nil());
            tree.insert_message(reply).expect("reply");
            let histories = extract_tree_artifacts(&tree);
            OtherBranchKey::new(&tree, histories.first().expect("artifact"), false)
        };
        let streaming = key(20, MessageStatus::Streaming);
        assert_eq!(streaming, key(40, MessageStatus::Streaming), "{info}");
        let ended = key(40, MessageStatus::Complete);
        assert_eq!(streaming != ended, searches_at_the_end, "{info}");
    }
}

#[test]
fn artifact_pane_width_reserves_chat_space_at_1280px_with_inspector() {
    // 1280 - 248 (sidebar) - 320 (inspector) - 360 (min chat) = 352px max safe width
    let w = compute_artifact_pane_effective_width(1280.0, false, true, 680.0);
    assert!(
        (w - 352.0).abs() < 0.01,
        "expected 352px at 1280px with inspector open, got {w}"
    );
    let remaining_chat = 1280.0 - 248.0 - 320.0 - w;
    assert!(
        remaining_chat >= 359.9,
        "chat column must retain at least 360px, got {remaining_chat}"
    );

    // With inspector collapsed at 1280px, up to 672px is available.
    let w_no_inspector = compute_artifact_pane_effective_width(1280.0, false, false, 680.0);
    assert!(
        (w_no_inspector - 672.0).abs() < 0.01,
        "expected 672px at 1280px with inspector collapsed, got {w_no_inspector}"
    );

    // At 1440px with inspector open: 1440 - 248 - 320 - 360 = 512px.
    let w_1440 = compute_artifact_pane_effective_width(1440.0, false, true, 680.0);
    assert!(
        (w_1440 - 512.0).abs() < 0.01,
        "expected 512px at 1440px with inspector open, got {w_1440}"
    );

    // At 1024px (inspector auto-hidden): 1024 - 248 - 360 = 416px.
    let w_1024 = compute_artifact_pane_effective_width(1024.0, false, false, 680.0);
    assert!(
        (w_1024 - 416.0).abs() < 0.01,
        "expected 416px at 1024px, got {w_1024}"
    );
}

fn test_palette() -> ShalePalette {
    let c = gpui_kit::hsla(0.0, 0.0, 0.5, 1.0);
    ShalePalette {
        is_dark: true,
        background: c,
        surface: c,
        sidebar_hover: c,
        elevated: c,
        popover: c,
        muted: c,
        border: c,
        border_subtle: c,
        input_border: c,
        foreground: c,
        muted_foreground: c,
        tertiary: gpui_kit::hsla(0.0, 0.0, 0.4, 1.0),
        primary: gpui_kit::hsla(0.6, 0.8, 0.6, 1.0),
        primary_hover: c,
        primary_foreground: c,
        ring: c,
        selection: c,
        success: gpui_kit::hsla(0.35, 0.7, 0.5, 1.0),
        warning: gpui_kit::hsla(0.12, 0.8, 0.55, 1.0),
        warning_on_tint: c,
        primary_on_tint: c,
        success_on_tint: c,
        danger_on_tint: c,
        danger: gpui_kit::hsla(0.0, 0.8, 0.55, 1.0),
        info: c,
        syntax_key: c,
        syntax_string: c,
        syntax_number: c,
        syntax_punct: c,
        high_visibility_focus_ring: false,
        always_visible_focus_rings: false,
    }
}

#[test]
fn highlight_code_line_handles_rust_lifetimes_and_char_literals() {
    let p = test_palette();
    let line = "fn parse<'a>(s: &'static str) -> char { 'x' }";
    let spans = compute_code_line_highlights(line, "rs", p);

    let lifetime_a_start = line.find("'a").unwrap();
    let lifetime_static_start = line.find("'static").unwrap();
    let char_lit_start = line.find("'x'").unwrap();

    // `'a` should NOT swallow the remainder of the line as a string literal.
    assert!(
        !spans
            .iter()
            .any(|(range, _)| range.start == lifetime_a_start && range.end > lifetime_a_start + 2),
        "lifetime 'a must not consume the rest of the line: {spans:?}"
    );
    assert!(
        spans
            .iter()
            .any(|(range, _)| *range == (lifetime_a_start..lifetime_a_start + 2)),
        "lifetime 'a should be highlighted as its own token: {spans:?}"
    );
    assert!(
        spans
            .iter()
            .any(|(range, _)| *range == (lifetime_static_start..lifetime_static_start + 7)),
        "lifetime 'static should be highlighted as its own token: {spans:?}"
    );
    assert!(
        spans.iter().any(
            |(range, style)| *range == (char_lit_start..char_lit_start + 3)
                && style.color == Some(p.success)
        ),
        "char literal 'x' should still highlight as a literal: {spans:?}"
    );

    // Escaped single-quote char literal `'\''` should also terminate cleanly.
    let esc_line = "let q = '\\''; let n = 42;";
    let esc_spans = compute_code_line_highlights(esc_line, "rust", p);
    let q_start = esc_line.find("'\\''").unwrap();
    assert!(
        esc_spans.iter().any(
            |(range, style)| *range == (q_start..q_start + 4) && style.color == Some(p.success)
        ),
        "escaped char literal should terminate at closing quote: {esc_spans:?}"
    );
    let num_start = esc_line.find("42").unwrap();
    assert!(
        esc_spans
            .iter()
            .any(|(range, style)| *range == (num_start..num_start + 2)
                && style.color == Some(p.warning)),
        "tokens after escaped char literal should still highlight: {esc_spans:?}"
    );
}

#[test]
fn selected_code_lines_stay_readable_in_every_theme() {
    // Same inputs as the palette: the selection is painted over the pane's surface.
    for theme in crate::theme::builtin_all_themes() {
        let mut p = test_palette();
        p.is_dark = theme.appearance == shale_core::ThemeAppearance::Dark;
        p.surface = crate::theme::core_rgba_to_hsla(theme.surface);
        p.selection = crate::theme::core_rgba_to_hsla(theme.selection);
        p.foreground = crate::theme::core_rgba_to_hsla(theme.text);
        p.tertiary = crate::theme::core_rgba_to_hsla(theme.syntax.comment);
        p.primary = crate::theme::core_rgba_to_hsla(theme.accent);
        p.success = crate::theme::core_rgba_to_hsla(theme.success);
        p.warning = crate::theme::core_rgba_to_hsla(theme.warning);
        p.danger = crate::theme::core_rgba_to_hsla(theme.error);

        let painted = p.surface.blend(p.selection);
        let colors = SelectedLineColors::derive(p);
        let code = "let n = \"text\" + 42 + 'x' + Type; // note";
        let mut spans = compute_code_line_highlights(code, "rs", p);
        for diff_line in ["+added", "-removed", "@@ -1 +1 @@"] {
            spans.extend(compute_code_line_highlights(diff_line, "diff", p));
        }
        assert!(spans.len() >= 9, "{}: {spans:?}", theme.name);
        for (range, style) in spans {
            let color = colors.on_selection(style.color.expect("span color"));
            let ratio = crate::theme::hsla_contrast_ratio_over(color, painted);
            assert!(ratio >= 4.5, "{}: {range:?} is {ratio:.2}:1", theme.name);
        }
    }
}

fn test_light_palette() -> ShalePalette {
    let mut p = test_palette();
    p.is_dark = false;
    p.primary = gpui_kit::hsla(0.65, 0.75, 0.42, 1.0);
    p.tertiary = gpui_kit::hsla(0.0, 0.0, 0.35, 1.0);
    p.success = gpui_kit::hsla(0.38, 0.65, 0.32, 1.0);
    p.warning = gpui_kit::hsla(0.09, 0.78, 0.38, 1.0);
    p.danger = gpui_kit::hsla(0.0, 0.72, 0.42, 1.0);
    p
}

#[test]
fn highlight_line_cache_hits_and_distinguishes_languages() {
    let mut cache = HighlightLineCache::with_gen_cap(8);
    let p = test_palette();
    let line = "# comment or rust attr: fn main() {}";
    let mut calls = 0usize;

    let py_first = cache.get_or_highlight_with(line, "py", p, |l, lang, pal| {
        calls += 1;
        compute_code_line_highlights(l, lang, pal)
    });
    let py_second = cache.get_or_highlight_with(line, "py", p, |l, lang, pal| {
        calls += 1;
        compute_code_line_highlights(l, lang, pal)
    });
    assert_eq!(
        calls, 1,
        "repeated call with same line/lang/palette must hit"
    );
    assert!(Arc::ptr_eq(&py_first.highlights, &py_second.highlights));
    assert_eq!(py_first.text.as_ptr(), py_second.text.as_ptr());

    // Same line under `"rs"` must NOT collide with `"py"` (where `#` comments out the line).
    let rs_entry = cache.get_or_highlight_with(line, "rs", p, |l, lang, pal| {
        calls += 1;
        compute_code_line_highlights(l, lang, pal)
    });
    assert_eq!(calls, 2);
    assert_ne!(py_first.highlights.as_ref(), rs_entry.highlights.as_ref());
    assert_eq!(cache.len(), 2);

    // Thread-local helper also returns identical Arc allocations on repeated calls.
    let sample = "let total_count_across_frames: usize = 42;";
    let tl1 = cached_highlight_code_line(sample, "rs", p);
    let tl2 = cached_highlight_code_line(sample, "rs", p);
    assert!(Arc::ptr_eq(&tl1.highlights, &tl2.highlights));
    assert_eq!(tl1.text, tl2.text);
    assert_eq!(tl1.text.as_ptr(), tl2.text.as_ptr());
}

#[test]
fn highlight_line_cache_invalidates_on_theme_and_palette_changes() {
    let mut cache = HighlightLineCache::with_gen_cap(8);
    let dark = test_palette();
    let light = test_light_palette();
    let line = "pub fn answer() -> usize { 42 }";
    let mut calls = 0usize;

    let dark_res = cache.get_or_highlight_with(line, "rs", dark, |l, lang, pal| {
        calls += 1;
        compute_code_line_highlights(l, lang, pal)
    });
    assert_eq!(calls, 1);
    assert_eq!(dark_res.highlights[0].1.color, Some(dark.primary));

    // Switching from dark to light invalidates the cache and produces light colors.
    let light_res = cache.get_or_highlight_with(line, "rs", light, |l, lang, pal| {
        calls += 1;
        compute_code_line_highlights(l, lang, pal)
    });
    assert_eq!(calls, 2, "theme switch must invalidate cached highlights");
    assert_eq!(light_res.highlights[0].1.color, Some(light.primary));
    assert_ne!(
        dark_res.highlights[0].1.color,
        light_res.highlights[0].1.color
    );
    assert_eq!(
        cache.len(),
        1,
        "old theme entries should be cleared on switch"
    );

    // Repeated call under light hits the cache.
    let light_hit = cache.get_or_highlight_with(line, "rs", light, |l, lang, pal| {
        calls += 1;
        compute_code_line_highlights(l, lang, pal)
    });
    assert_eq!(calls, 2);
    assert!(Arc::ptr_eq(&light_res.highlights, &light_hit.highlights));

    // Mutating a single syntax color within the same dark/light mode also invalidates.
    let mut custom_light = light;
    custom_light.primary = gpui_kit::hsla(0.82, 0.70, 0.48, 1.0);
    let custom_res = cache.get_or_highlight_with(line, "rs", custom_light, |l, lang, pal| {
        calls += 1;
        compute_code_line_highlights(l, lang, pal)
    });
    assert_eq!(calls, 3, "palette color change must invalidate cache");
    assert_eq!(custom_res.highlights[0].1.color, Some(custom_light.primary));
}

#[test]
fn highlight_line_cache_enforces_eviction_bound_and_skips_oversized_lines() {
    let mut cache = HighlightLineCache::with_gen_cap(8);
    let p = test_palette();

    for i in 0..100 {
        let line = format!("let value_{i} = {i};");
        let _ = cache.get_or_highlight_with(&line, "rs", p, compute_code_line_highlights);
        assert!(
            cache.len() <= cache.max_entries(),
            "highlight cache len {} exceeded bound {}",
            cache.len(),
            cache.max_entries()
        );
    }
    assert!(cache.len() <= cache.max_entries());

    // Oversized line bypasses the cache without panicking or growing it.
    let before = cache.len();
    let huge = format!(
        "let x = \"{}\";",
        "a".repeat(MAX_CACHED_CODE_LINE_BYTES + 64)
    );
    let res = cache.get_or_highlight_with(&huge, "rs", p, compute_code_line_highlights);
    assert_eq!(res.text.as_ref(), huge.as_str());
    assert_eq!(cache.len(), before);
}

#[test]
fn highlight_line_cache_bounds_retained_weight_for_dense_inputs() {
    let p = test_palette();

    // 1. Pathological dense lines that fit within the 4 KiB source guard yet produce
    //    >2,000 separate numeric spans (e.g. unique prefix + `"1 ".repeat(2040)`).
    let mut ultra_dense_cache = HighlightLineCache::default();
    let normal_line = "pub fn keep_me_hot() -> usize { 42 }";
    let _ =
        ultra_dense_cache.get_or_highlight_with(normal_line, "rs", p, compute_code_line_highlights);
    let normal_weight = ultra_dense_cache.retained_weight_bytes();
    assert!(normal_weight > 0);

    let tail_2040 = "1 ".repeat(2_040);
    for set_offset in [0usize, 2_000usize] {
        for i in set_offset..set_offset + 2_000 {
            let line = format!("{i} {tail_2040}");
            assert!(
                line.len() <= MAX_CACHED_CODE_LINE_BYTES,
                "test line must fit inside the 4 KiB source guard"
            );
            let res = ultra_dense_cache.get_or_highlight_with(
                &line,
                "rs",
                p,
                compute_code_line_highlights,
            );
            assert!(
                res.highlights.len() > 2_000,
                "expected >2,000 numeric spans, got {}",
                res.highlights.len()
            );
        }
        assert_eq!(
            ultra_dense_cache.len(),
            1,
            "ultra-dense lines must be skipped without evicting normal entries"
        );
        assert_eq!(ultra_dense_cache.retained_weight_bytes(), normal_weight);
        assert!(ultra_dense_cache.retained_weight_bytes() <= ultra_dense_cache.max_weight_bytes());
    }

    // 2. Admitted dense lines right at `MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE` across
    //    two distinct 2,000-line sets: retained span bytes across both generations
    //    must remain strictly bounded by `max_weight_bytes()` (`2 * 2 MiB = 4 MiB`).
    let mut admitted_cache = HighlightLineCache::default();
    let dense_tail = "1 ".repeat(MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE - 1);
    let set_a: Vec<String> = (0..2_000).map(|i| format!("{i} {dense_tail}")).collect();
    let set_b: Vec<String> = (2_000..4_000)
        .map(|i| format!("{i} {dense_tail}"))
        .collect();

    for set in [&set_a, &set_b, &set_a, &set_b] {
        for line in set {
            let res =
                admitted_cache.get_or_highlight_with(line, "rs", p, compute_code_line_highlights);
            assert_eq!(res.highlights.len(), MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE);
            assert!(
                admitted_cache.retained_weight_bytes() <= admitted_cache.max_weight_bytes(),
                "retained weight {} exceeded budget {}",
                admitted_cache.retained_weight_bytes(),
                admitted_cache.max_weight_bytes()
            );
            assert!(admitted_cache.len() <= admitted_cache.max_entries());
        }
    }

    assert!(
        admitted_cache.retained_weight_bytes() > 0,
        "admitted dense lines should populate the cache up to the weight budget"
    );
    assert!(
        admitted_cache.retained_weight_bytes() <= admitted_cache.max_weight_bytes(),
        "retained weight {} exceeded budget {} after cycling both sets",
        admitted_cache.retained_weight_bytes(),
        admitted_cache.max_weight_bytes()
    );
    assert!(
        admitted_cache.len() < admitted_cache.max_entries(),
        "byte budget should rotate generations well before 2 * 2,048 dense lines accumulate"
    );

    // Most recently inserted dense line still hits the cache without recomputing.
    let last_line = set_b.last().expect("non-empty set_b");
    let mut calls = 0usize;
    let hit = admitted_cache.get_or_highlight_with(last_line, "rs", p, |l, lang, pal| {
        calls += 1;
        compute_code_line_highlights(l, lang, pal)
    });
    assert_eq!(calls, 0, "recent admitted dense line should hit the cache");
    assert_eq!(hit.highlights.len(), MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE);

    // Theme switch clears retained weight back to a single newly inserted entry.
    let light = test_light_palette();
    let _ = admitted_cache.get_or_highlight_with(
        normal_line,
        "rs",
        light,
        compute_code_line_highlights,
    );
    assert_eq!(admitted_cache.len(), 1);
    assert_eq!(admitted_cache.retained_weight_bytes(), normal_weight);
}

#[test]
fn widest_line_is_highlighted_once_even_when_the_line_cache_skips_it() {
    let long_line = format!("let x = \"{}\";", "a".repeat(MAX_CACHED_CODE_LINE_BYTES));
    let content = format!("fn main() {{}}\n{long_line}");
    let (ranges, total_lines, widest_idx) = compute_code_line_ranges(&content, 100);
    let mut cache = ArtifactCodeLayoutCache {
        content: Arc::new(content),
        line_ranges: Arc::new(ranges),
        total_lines,
        widest_idx,
        ..Default::default()
    };
    let rust = SharedString::from("rust");

    let first = cache.highlighted_widest_line(&rust, test_palette());
    assert_eq!(first.text.as_ref(), long_line);
    let second = cache.highlighted_widest_line(&rust, test_palette());
    assert!(
        Arc::ptr_eq(&first.highlights, &second.highlights),
        "the widest line must not be highlighted again on every build"
    );

    let light = cache.highlighted_widest_line(&rust, test_light_palette());
    assert!(!Arc::ptr_eq(&first.highlights, &light.highlights));
    assert_eq!(
        light.highlights[0].1.color,
        Some(test_light_palette().primary)
    );
}

#[test]
fn only_text_and_markdown_wrap_in_the_code_view() {
    let wraps = |fence_info: Option<&str>| {
        let history = ArtifactHistory::from_ad_hoc(
            shale_core::MessageId::new(),
            0,
            fence_info,
            "some words",
            true,
        );
        wraps_long_lines(history.latest().expect("one revision"))
    };
    for info in [
        None,
        Some("text"),
        Some("txt:notes.txt"),
        Some("markdown"),
        Some("md:README.md"),
        Some(":docs/Guide.MD"),
    ] {
        assert!(wraps(info), "{info:?} must wrap");
    }
    for info in ["rust", "json:data.json", ":src/main.rs", "diff", "html"] {
        assert!(!wraps(Some(info)), "{info} must scroll sideways");
    }
}

#[test]
fn source_lines_text_returns_whole_lines() {
    let long_line = "x".repeat(10_000);
    let content = format!("first\r\n{long_line}\r\nthird\n");
    assert_eq!(source_lines_text(&content, 2, 2), long_line);
    assert_eq!(
        source_lines_text(&content, 1, 2),
        format!("first\r\n{long_line}")
    );
    assert_eq!(source_lines_text(&content, 3, 9), "third");
    assert_eq!(source_lines_text(&content, 4, 4), "");
}

#[test]
fn compute_code_line_ranges_handles_crlf_empty_and_large_cap() {
    let (empty_ranges, empty_total, empty_widest) = compute_code_line_ranges("", 100);
    assert!(empty_ranges.is_empty());
    assert_eq!(empty_total, 0);
    assert_eq!(empty_widest, 0);

    let sample = "first\r\nsecond longest line here\r\nthird\n";
    let (ranges, total, widest) = compute_code_line_ranges(sample, 100);
    assert_eq!(total, 4);
    assert_eq!(widest, 1);
    let slices: Vec<&str> = ranges.iter().map(|r| &sample[r.clone()]).collect();
    assert_eq!(
        slices,
        vec!["first", "second longest line here", "third", ""]
    );

    // 2,500 lines capped at MAX_VISIBLE_ARTIFACT_LINES (2,000).
    let big: String = (1..=2_500)
        .map(|n| format!("let line_{n} = {n};"))
        .collect::<Vec<_>>()
        .join("\n");
    let (big_ranges, big_total, big_widest) =
        compute_code_line_ranges(&big, MAX_VISIBLE_ARTIFACT_LINES);
    assert_eq!(big_total, 2_500);
    assert_eq!(big_ranges.len(), MAX_VISIBLE_ARTIFACT_LINES);
    assert_eq!(&big[big_ranges[0].clone()], "let line_1 = 1;");
    assert_eq!(
        &big[big_ranges[MAX_VISIBLE_ARTIFACT_LINES - 1].clone()],
        "let line_2000 = 2000;"
    );
    assert!(big_widest < MAX_VISIBLE_ARTIFACT_LINES);
}

#[test]
fn compute_code_line_ranges_prefers_display_width_over_utf8_byte_length() {
    // 100 `é` = 200 UTF-8 bytes (100 cols) vs 180 ASCII `x` = 180 UTF-8 bytes (180 cols).
    let accented = "é".repeat(100);
    let ascii = "x".repeat(180);
    assert!(accented.len() > ascii.len());
    let mixed = format!("{accented}\n{ascii}");
    let (_, total, widest) = compute_code_line_ranges(&mixed, 100);
    assert_eq!(total, 2);
    assert_eq!(
        widest, 1,
        "180 ASCII chars must beat 100 multi-byte `é` chars despite smaller byte length"
    );

    // 100 CJK `漢` = 300 bytes (200 display cols) vs 150 ASCII `x` = 150 cols.
    let cjk = "漢".repeat(100);
    let ascii_150 = "x".repeat(150);
    let mixed_cjk = format!("{ascii_150}\n{cjk}");
    let (_, _, widest_cjk) = compute_code_line_ranges(&mixed_cjk, 100);
    assert_eq!(
        widest_cjk, 1,
        "100 double-width CJK chars (200 cols) must beat 150 ASCII chars"
    );

    // 100 Emoji `😀` = 400 bytes (200 display cols) vs 150 ASCII `x` = 150 cols.
    let emoji = "😀".repeat(100);
    let mixed_emoji = format!("{ascii_150}\n{emoji}");
    let (_, _, widest_emoji) = compute_code_line_ranges(&mixed_emoji, 100);
    assert_eq!(
        widest_emoji, 1,
        "100 double-width emoji chars (200 cols) must beat 150 ASCII chars"
    );

    // Combining diacritics (`e\u{0301}` x 100 = 300 bytes, 200 scalar values, 100 cols)
    // vs 120 ASCII `x` (120 cols).
    let combining = "e\u{0301}".repeat(100);
    let ascii_120 = "x".repeat(120);
    let mixed_combining = format!("{combining}\n{ascii_120}");
    let (_, _, widest_combining) = compute_code_line_ranges(&mixed_combining, 100);
    assert_eq!(
        widest_combining, 1,
        "120 ASCII chars must beat 100 base+combining pairs"
    );

    // Upper bound never understates display-column estimate.
    let em = px(7.2);
    for sample in [&accented, &ascii, &cjk, &emoji, &combining, "\t\tfoo"] {
        let cols = estimate_code_line_display_columns(sample) as f32;
        let upper: f32 = upper_bound_code_line_width_px(sample, em, em).into();
        assert!(
            upper >= cols * 7.2 - 0.01,
            "upper bound {upper} must not understate {cols} cols for {sample:?}"
        );
    }
}
