use gpui_kit::rgb;
use gpui_kit::{FontWeight, Hsla, Overflow, px};

use crate::theme::{ShalePalette, UiFontScale};

use super::find_bar::{
    build_in_chat_highlight_styles, slice_block_matches, strip_code_fence_if_safe,
    strip_heading_prefix_if_safe,
};
use super::markdown::{
    build_markdown_style, build_markdown_style_with_typography, format_tokens_per_sec,
};

fn test_palette() -> ShalePalette {
    let primary: Hsla = rgb(0x7C_8C_FF).into();
    let primary_fg: Hsla = rgb(0x0F_10_13).into();
    let warning: Hsla = rgb(0xE8_B0_4B).into();
    let bg: Hsla = rgb(0x0F_10_13).into();
    ShalePalette {
        is_dark: true,
        background: bg,
        surface: bg,
        sidebar_hover: bg,
        elevated: bg,
        popover: bg,
        muted: bg,
        border: bg,
        border_subtle: bg,
        input_border: bg,
        foreground: primary_fg,
        muted_foreground: primary_fg,
        tertiary: primary_fg,
        primary,
        primary_hover: primary,
        primary_foreground: primary_fg,
        ring: primary,
        selection: primary,
        success: primary,
        warning,
        warning_on_tint: warning,
        primary_on_tint: primary,
        success_on_tint: primary,
        danger_on_tint: warning,
        danger: warning,
        info: primary,
        syntax_key: primary,
        syntax_string: primary,
        syntax_number: primary,
        syntax_punct: primary,
        high_visibility_focus_ring: false,
        always_visible_focus_rings: false,
    }
}

#[test]
fn build_in_chat_highlight_styles_distinguishes_active_and_inactive_matches() {
    let p = test_palette();
    let text = "verified café verified 🚀 end!";
    // `café` is bytes 9..14 (`é` is bytes 12..14), `🚀` is bytes 24..28.
    // Include a mid-codepoint range (12..13), an overlapping range (14..20 after 15..23),
    // and an out-of-bounds range (100..120) — all must be safely skipped.
    let matches = vec![
        (0, 0..8),
        (99, 12..13),  // non-char-boundary inside 'é'
        (1, 15..23),   // active match "verified"
        (98, 20..24),  // overlaps previous match (20 < 23)
        (97, 25..28),  // non-char-boundary inside '🚀'
        (2, 100..120), // out-of-bounds
    ];
    let styles = build_in_chat_highlight_styles(&matches, 1, text, p);
    assert_eq!(
        styles.len(),
        2,
        "malformed, overlapping, non-char-boundary, and out-of-bounds ranges must be skipped"
    );

    // Inactive match 0: translucent warning fill with full-strength text
    assert_eq!(styles[0].0, 0..8);
    assert_eq!(styles[0].1.background_color, Some(p.find_match_tint()));
    assert_eq!(styles[0].1.color, Some(p.foreground));
    assert_eq!(styles[0].1.font_weight, None);

    // Active match 1: strong primary accent fill + contrasting foreground + semibold
    assert_eq!(styles[1].0, 15..23);
    assert_eq!(styles[1].1.background_color, Some(p.primary));
    assert_eq!(styles[1].1.color, Some(p.primary_foreground));
    assert_eq!(styles[1].1.font_weight, Some(FontWeight::SEMIBOLD));
}

#[test]
fn slice_block_matches_and_fence_stripping_preserve_all_occurrences() {
    let code_block = "```rust\nlet verified = true;\n// verified\n```";
    let ranges = crate::state::find_case_insensitive_ranges(code_block, "verified");
    assert_eq!(ranges.len(), 2);
    let indexed: Vec<_> = ranges.into_iter().enumerate().collect();

    let (inner, shifted) = strip_code_fence_if_safe(code_block, true, &indexed);
    assert_eq!(inner, "let verified = true;\n// verified");
    assert_eq!(shifted.len(), 2);
    for (_, r) in &shifted {
        assert_eq!(&inner[r.clone()], "verified");
    }

    // When a match falls inside the opening fence line (e.g. searching "rust"), keep fence intact
    let fence_ranges = crate::state::find_case_insensitive_ranges(code_block, "rust");
    let fence_indexed: Vec<_> = fence_ranges.into_iter().enumerate().collect();
    let (kept, kept_ranges) = strip_code_fence_if_safe(code_block, true, &fence_indexed);
    assert_eq!(kept, code_block);
    assert_eq!(&kept[kept_ranges[0].1.clone()], "rust");

    // Heading prefix stripping preserves matches after `# ` and keeps `#` when searching `#`
    let heading = "## Verified summary";
    let h_ranges: Vec<_> = crate::state::find_case_insensitive_ranges(heading, "verified")
        .into_iter()
        .enumerate()
        .collect();
    let (h_text, h_shifted) = strip_heading_prefix_if_safe(heading, &h_ranges);
    assert_eq!(h_text, "Verified summary");
    assert_eq!(&h_text[h_shifted[0].1.clone()], "Verified");

    // Block slicing translates message-level offsets into block-local offsets
    let projected = slice_block_matches(&[(0, 5..10), (1, 15..20), (2, 30..35)], 12, 25);
    assert_eq!(projected, vec![(1, 3..8)]);
}

#[test]
fn format_tokens_per_sec_never_displays_zero_tok_per_sec() {
    assert_eq!(format_tokens_per_sec(0.0), None);
    assert_eq!(format_tokens_per_sec(-12.5), None);
    assert_eq!(format_tokens_per_sec(0.49), None);
    assert_eq!(format_tokens_per_sec(0.5), Some("1 tok/s".to_string()));
    assert_eq!(format_tokens_per_sec(f64::NAN), None);
    assert_eq!(format_tokens_per_sec(f64::INFINITY), None);
    assert_eq!(format_tokens_per_sec(42.4), Some("42 tok/s".to_string()));
    assert_eq!(format_tokens_per_sec(185.7), Some("186 tok/s".to_string()));
}

#[test]
fn build_markdown_style_uses_explicit_pixel_table_cell_padding_and_scroll() {
    use gpui_kit::{AbsoluteLength, DefiniteLength};

    let p = test_palette();
    let expected_px = Some(DefiniteLength::Absolute(AbsoluteLength::Pixels(px(12.))));
    let expected_py = Some(DefiniteLength::Absolute(AbsoluteLength::Pixels(px(7.))));

    for style in [
        build_markdown_style(p),
        build_markdown_style_with_typography(p, 14.0, 1.55, UiFontScale::default()),
        build_markdown_style_with_typography(p, 20.0, 1.90, UiFontScale::default()),
    ] {
        assert_eq!(
            style.table.overflow.x,
            Some(Overflow::Scroll),
            "tables must scroll horizontally on genuine overflow"
        );
        assert_eq!(
            style.table_cell.padding.left, expected_px,
            "table_cell left padding must be explicit pixels so it stays in sync with gpui-kit measurement across rem scales"
        );
        assert_eq!(
            style.table_cell.padding.right, expected_px,
            "table_cell right padding must be explicit pixels so it stays in sync with gpui-kit measurement across rem scales"
        );
        assert_eq!(style.table_cell.padding.top, expected_py);
        assert_eq!(style.table_cell.padding.bottom, expected_py);
        assert_eq!(
            style.table_cell.text.white_space, None,
            "table cells should still allow long prose columns to wrap"
        );
    }
}
