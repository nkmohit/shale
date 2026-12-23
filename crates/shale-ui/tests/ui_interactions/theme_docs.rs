//! Keeps the color tables in `docs/THEMES.md` and the documented theme count in sync with the
//! themes that Shale actually applies.

use gpui_kit::component::ThemeColor;
use gpui_kit::{Hsla, Rgba};
use serde_json::Value;
use shale_core::{RgbaColor, ShaleThemeTokens};
use shale_ui::theme::{apply_shale_theme, builtin_all_themes, provider_dot_color};

use super::helpers::*;
use super::*;

const THEMES_MD: &str = include_str!("../../../../docs/THEMES.md");
const README_MD: &str = include_str!("../../../../README.md");

/// Returns the text after the heading line `heading`, up to the next line starting with `end`.
fn section<'a>(heading: &str, end: &str) -> &'a str {
    let start = THEMES_MD
        .match_indices(heading)
        .map(|(index, _)| index + heading.len())
        .find(|&index| THEMES_MD[index..].starts_with(['\r', '\n']))
        .unwrap_or_else(|| panic!("THEMES.md is missing the heading {heading:?}"));
    let body = &THEMES_MD[start..];
    let len = body
        .find(&format!("\n{end}"))
        .unwrap_or_else(|| panic!("no {end:?} after {heading:?} in THEMES.md"));
    &body[..len]
}

/// Splits every Markdown table body row in `text` into trimmed cells.
fn table_rows(text: &str) -> Vec<Vec<&str>> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let mut rows = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let is_separator = line.starts_with("| ---");
        let is_header = lines
            .get(index + 1)
            .is_some_and(|next| next.starts_with("| ---"));
        if line.starts_with('|') && !is_separator && !is_header {
            rows.push(line.trim_matches('|').split('|').map(str::trim).collect());
        }
    }
    rows
}

/// Returns the backtick-quoted names in a table cell, such as "`sidebar` / `title_bar`".
fn code_spans(cell: &str) -> Vec<&str> {
    cell.split('`').skip(1).step_by(2).collect()
}

fn doc_hex(cell: &str) -> String {
    let hex = cell.trim_matches('`');
    RgbaColor::from_hex(hex)
        .unwrap_or_else(|err| panic!("invalid color {cell:?} in THEMES.md: {err}"))
        .to_hex()
}

fn hsla_hex(color: Hsla) -> String {
    let rgba = Rgba::from(color);
    let byte = |channel: f32| (channel * 255.0).round() as u8;
    RgbaColor::rgba(byte(rgba.r), byte(rgba.g), byte(rgba.b), byte(rgba.a)).to_hex()
}

/// Asserts that `rows` documents every color in `shipped` exactly once, with the shipped value in
/// column `column`. `shipped` is a serialized `ShaleThemeTokens` or `SyntaxColors`.
fn assert_colors_documented(theme: &str, rows: &[Vec<&str>], column: usize, shipped: &Value) {
    let colors: Vec<(&String, &str)> = shipped
        .as_object()
        .expect("theme colors serialize as an object")
        .iter()
        .filter_map(|(field, value)| Some((field, value.as_str()?)))
        .filter(|(_, value)| value.starts_with('#'))
        .collect();
    assert!(!colors.is_empty());
    for (field, hex) in colors {
        let documented: Vec<String> = rows
            .iter()
            .filter(|row| code_spans(row[0]).contains(&field.as_str()))
            .map(|row| doc_hex(row[column]))
            .collect();
        assert_eq!(documented, [hex], "{theme}: `{field}` in THEMES.md");
    }
}

fn theme_color_role(colors: &ThemeColor, role: &str) -> Hsla {
    match role {
        "background" => colors.background,
        "sidebar" => colors.sidebar,
        "title_bar" => colors.title_bar,
        "sidebar_accent" => colors.sidebar_accent,
        "secondary" => colors.secondary,
        "popover" => colors.popover,
        "muted" => colors.muted,
        "border" => colors.border,
        "sidebar_border" => colors.sidebar_border,
        "input" => colors.input,
        "foreground" => colors.foreground,
        "muted_foreground" => colors.muted_foreground,
        "primary" => colors.primary,
        "primary_foreground" => colors.primary_foreground,
        "primary_hover" => colors.primary_hover,
        "link" => colors.link,
        "ring" => colors.ring,
        "selection" => colors.selection,
        "success" => colors.success,
        "warning" => colors.warning,
        "danger" => colors.danger,
        "info" => colors.info,
        "scrollbar_thumb" => colors.scrollbar_thumb,
        other => panic!("THEMES.md documents an unknown ThemeColor role `{other}`"),
    }
}

#[gpui_kit::test]
fn themes_md_flagship_tables_match_applied_themes(cx: &mut TestAppContext) {
    let themes = builtin_all_themes();
    let (handle, _, _) = mount_window(cx, demo_showcase_state());
    cx.update_window(handle.into(), |_, _, cx| {
        for name in ["Shale Dark", "Shale Light"] {
            let tokens = themes.iter().find(|t| t.name == name).expect("flagship");
            let shipped = serde_json::to_value(tokens).unwrap();
            let roles = table_rows(section(&format!("### {name}"), "#### "));

            // Drop the role column so that the token field comes first and the hex second.
            let fields: Vec<Vec<&str>> = roles.iter().map(|row| row[1..].to_vec()).collect();
            assert_colors_documented(name, &fields, 1, &shipped);

            // Derived chrome has no token field, so compare each role with the applied theme.
            apply_shale_theme(tokens, cx);
            for row in &roles {
                for role in code_spans(row[0]) {
                    assert_eq!(
                        doc_hex(row[2]),
                        hsla_hex(theme_color_role(&cx.theme().colors, role)),
                        "{name}: ThemeColor `{role}` in THEMES.md"
                    );
                }
            }

            let heading = format!("#### {name} Syntax Palette (`SyntaxColors`)");
            assert_colors_documented(
                name,
                &table_rows(section(&heading, "---")),
                1,
                &shipped["syntax"],
            );
        }
    })
    .unwrap();
}

#[test]
fn themes_md_comparison_tables_match_shipped_tokens() {
    let mut high_contrast = Vec::new();
    let mut community = Vec::new();
    for theme in builtin_all_themes() {
        match theme.name.as_str() {
            "Shale Dark" | "Shale Light" => {}
            name if name.starts_with("Shale High-Contrast") => high_contrast.push(theme),
            _ => community.push(theme),
        }
    }

    let check = |themes: &[ShaleThemeTokens], surface_heading: &str, syntax_heading: &str| {
        let surface = section(surface_heading, "### ");
        let syntax = section(syntax_heading, "---");
        for (index, theme) in themes.iter().enumerate() {
            let column = index + 1;
            for table in [surface, syntax] {
                let header = table.lines().find(|l| l.starts_with('|')).expect("header");
                let title = header.trim_matches('|').split('|').nth(column).unwrap();
                assert!(title.trim().starts_with(&theme.name), "{title}");
            }
            let shipped = serde_json::to_value(theme).unwrap();
            assert_colors_documented(&theme.name, &table_rows(surface), column, &shipped);
            assert_colors_documented(&theme.name, &table_rows(syntax), column, &shipped["syntax"]);
        }
    };
    check(
        &high_contrast,
        "### High-Contrast Surface & Semantic Tokens",
        "### High-Contrast Syntax Palettes (`SyntaxColors`)",
    );
    check(
        &community,
        "### Surface & Semantic Tokens",
        "### Community Syntax Palettes (`SyntaxColors`)",
    );
}

#[test]
fn docs_list_every_built_in_theme() {
    let themes = builtin_all_themes();
    let overview = table_rows(section("## Built-In Themes Overview", "---"));
    let documented: Vec<&str> = overview.iter().map(|r| r[0].trim_matches('*')).collect();
    let mut shipped: Vec<&str> = themes.iter().map(|t| t.name.as_str()).collect();
    let mut sorted = documented.clone();
    sorted.sort_unstable();
    shipped.sort_unstable();
    assert_eq!(sorted, shipped, "THEMES.md overview table");

    for (row, name) in overview.iter().zip(documented) {
        let theme = themes.iter().find(|t| t.name == name).unwrap();
        assert_eq!(row[1], format!("{:?}", theme.appearance), "{name}");
        let colors = [theme.background, theme.surface, theme.text, theme.accent];
        for (cell, color) in row[3..].iter().zip(colors) {
            assert_eq!(doc_hex(cell), color.to_hex(), "{name} overview row");
        }
    }

    let feature = README_MD
        .lines()
        .find(|line| line.starts_with(&format!("- **{} Built-in Themes", themes.len())))
        .expect("README feature bullet states the shipped theme count");
    for theme in &themes {
        assert!(
            feature.contains(&format!("**{}**", theme.name)),
            "README does not list {}",
            theme.name
        );
    }
}

#[test]
fn themes_md_provider_dots_match_shipped_colors() {
    let rows = table_rows(section("### Provider Identity Dots", "---"));
    for (label, kind) in [
        ("OpenAI", ProviderKind::OpenAi),
        ("Anthropic", ProviderKind::Anthropic),
        ("Google Gemini", ProviderKind::Google),
        ("OpenRouter", ProviderKind::OpenRouter),
        ("Ollama", ProviderKind::Ollama),
        ("LM Studio", ProviderKind::LmStudio),
        ("OpenAI-Compatible / Custom", ProviderKind::OpenAiCompatible),
    ] {
        let row = rows
            .iter()
            .find(|row| row[0] == label)
            .unwrap_or_else(|| panic!("THEMES.md has no provider dot row for {label}"));
        assert_eq!(doc_hex(row[1]), hsla_hex(provider_dot_color(kind, true)));
        assert_eq!(doc_hex(row[2]), hsla_hex(provider_dot_color(kind, false)));
    }
}
