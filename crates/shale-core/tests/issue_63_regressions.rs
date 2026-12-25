//! Regression tests for Issue #63 across `theme`, `tree`, and `provider`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use chrono::{Duration, TimeZone, Utc};
use shale_core::{
    Conversation, ConversationTree, CoreError, MAX_ZED_THEME_JSON_BYTES, Message, MessageId,
    MessageStatus, ModelPricing, ProviderKind, RgbaColor, ShaleThemeTokens, ThemeAppearance,
    TokenUsage, builtin_themes, default_model_pricing, estimate_cost_for_model,
    import_zed_theme_json, import_zed_themes,
};
use uuid::Uuid;

#[test]
fn zed_import_recomputes_wcag_aa_accent_foreground_for_dark_and_light_accents() {
    // Dark theme with dark/saturated accent (#3b45c2) must switch accent_foreground to light ink.
    let dark_theme_json = r##"{
        "name": "Deep Indigo",
        "themes": [
            {
                "name": "Deep Indigo Dark",
                "appearance": "dark",
                "style": {
                    "background": "#0f1013",
                    "text.accent": "#3b45c2"
                }
            }
        ]
    }"##;
    let dark_imported = import_zed_theme_json(dark_theme_json).expect("import dark theme");
    let dark = &dark_imported[0];
    assert_eq!(dark.accent, RgbaColor::rgb(0x3b, 0x45, 0xc2));
    assert_eq!(dark.accent_foreground, RgbaColor::rgb(0xff, 0xff, 0xff));
    assert!(
        dark.accent.contrast_ratio(dark.accent_foreground) >= 4.5,
        "expected >= 4.5 WCAG-AA contrast, got {}",
        dark.accent.contrast_ratio(dark.accent_foreground)
    );

    // Light theme with bright amber/yellow accent (#fabd2f) must switch accent_foreground to dark ink.
    let light_theme_json = r##"{
        "name": "Amber Light",
        "themes": [
            {
                "name": "Amber Light",
                "appearance": "light",
                "style": {
                    "background": "#ffffff",
                    "text.accent": "#fabd2f"
                }
            }
        ]
    }"##;
    let light_imported = import_zed_theme_json(light_theme_json).expect("import light theme");
    let light = &light_imported[0];
    assert_eq!(light.accent, RgbaColor::rgb(0xfa, 0xbd, 0x2f));
    assert_eq!(light.accent_foreground, RgbaColor::rgb(0x0f, 0x10, 0x13));
    assert!(
        light.accent.contrast_ratio(light.accent_foreground) >= 4.5,
        "expected >= 4.5 WCAG-AA contrast, got {}",
        light.accent.contrast_ratio(light.accent_foreground)
    );

    // Sweep tricky mid-luminance and extreme accents to ensure WCAG-AA >= 4.5 always holds.
    for hex in [
        "#000000", "#ffffff", "#767676", "#777777", "#787878", "#4078f2", "#3b45c2", "#fabd2f",
        "#008080", "#e06c75", "#ff6600", "#808080",
    ] {
        let json = format!(
            r##"{{"name":"Sweep","themes":[{{"name":"T","appearance":"dark","style":{{"text.accent":"{hex}"}}}}]}}"##
        );
        let theme = &import_zed_theme_json(&json).expect("valid sweep theme")[0];
        let cr = theme.accent.contrast_ratio(theme.accent_foreground);
        assert!(
            cr >= 4.5,
            "accent {hex} with foreground {} had WCAG contrast {cr:.2} < 4.5",
            theme.accent_foreground
        );
    }
}

#[test]
fn zed_import_handles_translucent_accent_contrast_over_background() {
    // Semi-transparent yellow over dark background yields dark muted accent -> light ink;
    // semi-transparent yellow over white background stays bright -> dark ink.
    let over_dark = r##"{
        "name": "Translucent",
        "themes": [
            {
                "name": "Over Dark",
                "appearance": "dark",
                "style": {
                    "background": "#101014",
                    "text.accent": "#fabd2f33"
                }
            },
            {
                "name": "Over Light",
                "appearance": "light",
                "style": {
                    "background": "#ffffff",
                    "text.accent": "#fabd2fcc"
                }
            }
        ]
    }"##;
    let imported = import_zed_theme_json(over_dark).expect("import translucent accents");
    assert_eq!(imported[0].accent, RgbaColor::rgba(0xfa, 0xbd, 0x2f, 0x33));
    assert_eq!(
        imported[0].accent_foreground,
        RgbaColor::rgb(0xff, 0xff, 0xff)
    );
    assert_eq!(imported[1].accent, RgbaColor::rgba(0xfa, 0xbd, 0x2f, 0xcc));
    assert_eq!(
        imported[1].accent_foreground,
        RgbaColor::rgb(0x0f, 0x10, 0x13)
    );
}

#[test]
fn zed_import_supports_jsonc_comments_trailing_commas_and_preserves_strings() {
    let jsonc = "\u{feff}/* Leading block comment\n * spanning multiple lines */\n\
        {\n\
            \"$schema\": \"https://zed.dev/schema/themes/v0.2.0.json\", // URL with // inside string\n\
            \"name\": \"JSONC // Family /* not a comment, } \\\"escaped\\\" \\\\ \",\n\
            // Line comment before themes array\n\
            \"themes\": [\n\
                {\n\
                    \"name\": \"My /* Quoted */ Dark\",\n\
                    \"appearance\": \"Dark\",\n\
                    \"style\": {\n\
                        \"editor.background\": \"#1e1e2e\", /* inline block comment */\n\
                        \"surface.background\": \"#181825\",\n\
                        \"text\": \"#cdd6f4\",\n\
                        \"text.accent\": \"#cba6f7\", // trailing comma follows\n\
                    }, /* trailing comma after style */\n\
                },\n\
                {\n\
                    \"name\": \"My Light\",\n\
                    \"appearance\": \"LIGHT\",\n\
                    \"style\": {\n\
                        \"background\": \"#fafafa\",\n\
                        \"text.accent\": \"#1d4ed8\",\n\
                    },\n\
                }, // trailing comma in array\n\
            ],\n\
        }\n";

    let imported = import_zed_theme_json(jsonc).expect("valid JSONC Zed theme");
    assert_eq!(imported.len(), 2);

    assert_eq!(imported[0].name, "My /* Quoted */ Dark");
    assert_eq!(imported[0].appearance, ThemeAppearance::Dark);
    assert_eq!(imported[0].background, RgbaColor::rgb(0x1e, 0x1e, 0x2e));
    assert_eq!(imported[0].surface, RgbaColor::rgb(0x18, 0x18, 0x25));
    assert_eq!(imported[0].accent, RgbaColor::rgb(0xcb, 0xa6, 0xf7));
    assert!(
        imported[0]
            .accent
            .contrast_ratio(imported[0].accent_foreground)
            >= 4.5
    );

    assert_eq!(imported[1].name, "My Light");
    assert_eq!(imported[1].appearance, ThemeAppearance::Light);
    assert_eq!(imported[1].background, RgbaColor::rgb(0xfa, 0xfa, 0xfa));
    assert_eq!(
        imported[1].accent_foreground,
        RgbaColor::rgb(0xff, 0xff, 0xff)
    );

    // Unterminated block comments and invalid double commas are still rejected cleanly.
    assert!(matches!(
        import_zed_theme_json("/* unterminated {\"themes\": []}"),
        Err(CoreError::InvalidThemeJson(_))
    ));
    assert!(matches!(
        import_zed_theme_json(r#"{"themes": [ , ]}"#),
        Err(CoreError::InvalidThemeJson(_))
    ));
}

#[test]
fn zed_import_skips_transparent_and_non_hex_fallbacks_and_expands_syntax_keys() {
    let vibrancy_json = r##"{
        "name": "Vibrancy",
        "themes": [
            {
                "name": "Vibrancy Dark",
                "appearance": "Dark",
                "style": {
                    "editor.background": "transparent",
                    "background": "#1a1b26",
                    "surface.background": "#00000000",
                    "panel.background": "#16161eff",
                    "elevated_surface.background": "var(--elevated)",
                    "link_text.hover": "#2b3a99",
                    "syntax": {
                        "number": { "color": "#00000000" },
                        "constant.numeric": { "color": "#ff9e64" },
                        "punctuation.delimiter": { "color": "#89ddff" }
                    }
                }
            },
            {
                "name": "All Transparent Surfaces",
                "appearance": "light",
                "style": {
                    "editor.background": "#00000000",
                    "background": "transparent",
                    "surface.background": "#11223300",
                    "panel.background": "transparent",
                    "elevated_surface.background": "#00000000"
                }
            }
        ]
    }"##;

    let imported = import_zed_theme_json(vibrancy_json).expect("import vibrancy family");
    assert_eq!(imported.len(), 2);

    let vib = &imported[0];
    assert_eq!(vib.background, RgbaColor::rgb(0x1a, 0x1b, 0x26));
    assert_eq!(vib.surface, RgbaColor::rgb(0x16, 0x16, 0x1e));
    // elevated_surface skips non-hex `var(--elevated)` and transparent `surface.background`,
    // landing on opaque `panel.background`.
    assert_eq!(vib.elevated_surface, RgbaColor::rgb(0x16, 0x16, 0x1e));
    // link_text.hover fallback populates accent and recomputes contrasting foreground.
    assert_eq!(vib.accent, RgbaColor::rgb(0x2b, 0x3a, 0x99));
    assert_eq!(vib.text_accent, RgbaColor::rgb(0x2b, 0x3a, 0x99));
    assert_eq!(vib.accent_foreground, RgbaColor::rgb(0xff, 0xff, 0xff));
    assert!(vib.accent.contrast_ratio(vib.accent_foreground) >= 4.5);
    // Expanded Zed syntax fallbacks.
    assert_eq!(vib.syntax.number, RgbaColor::rgb(0xff, 0x9e, 0x64));
    assert_eq!(vib.syntax.punctuation, RgbaColor::rgb(0x89, 0xdd, 0xff));

    // When every surface key is fully transparent, built-in opaque defaults are preserved.
    let all_trans = &imported[1];
    let light_defaults = ShaleThemeTokens::shale_light();
    assert_eq!(all_trans.background, light_defaults.background);
    assert_eq!(all_trans.surface, light_defaults.surface);
    assert_eq!(all_trans.elevated_surface, light_defaults.elevated_surface);

    // If no valid fallback exists for an invalid hex color, InvalidColor is still returned.
    let only_invalid = r##"{
        "name": "Bad",
        "themes": [
            {
                "name": "Bad",
                "appearance": "dark",
                "style": {
                    "background": "not-a-hex-color"
                }
            }
        ]
    }"##;
    assert!(matches!(
        import_zed_theme_json(only_invalid),
        Err(CoreError::InvalidColor(_))
    ));
}

fn import_single_theme(appearance: &str, style: &str) -> shale_core::ImportedZedTheme {
    let json = format!(
        r##"{{"name": "Family", "themes": [{{"name": "T", {appearance} "style": {style}}}]}}"##
    );
    import_zed_themes(&json).expect("valid Zed theme").remove(0)
}

/// Asserts the minimums that an imported theme must meet on every surface it paints text on.
fn assert_readable(theme: &ShaleThemeTokens, case: &str) {
    let surfaces = [theme.background, theme.surface, theme.elevated_surface];
    let syntax = &theme.syntax;
    let text = [
        ("text", theme.text, 4.5),
        ("text_muted", theme.text_muted, 4.5),
        ("success", theme.success, 4.5),
        ("warning", theme.warning, 4.5),
        ("error", theme.error, 4.5),
    ];
    for (name, color, minimum) in text {
        assert_eq!(color.a, 255, "{case}: {name} is translucent");
        for surface in surfaces {
            let ratio = color.contrast_ratio(surface);
            assert!(
                ratio >= minimum,
                "{case}: {name} {color} on {surface} is {ratio:.2}:1"
            );
        }
    }
    // Tool approvals paint code on a surface between these two, so it passes as well.
    for color in [
        syntax.keyword,
        syntax.string,
        syntax.comment,
        syntax.function,
        syntax.type_name,
        syntax.number,
        syntax.operator,
        syntax.constant,
        syntax.variable,
        syntax.punctuation,
    ] {
        assert_eq!(color.a, 255, "{case}: translucent syntax color");
        for surface in [theme.background, theme.surface] {
            let ratio = color.contrast_ratio(surface);
            assert!(
                ratio >= 3.0,
                "{case}: syntax {color} on {surface} is {ratio:.2}:1"
            );
        }
    }
}

#[test]
fn issue_686_light_background_without_appearance_gets_readable_text() {
    let imported = import_single_theme("", r##"{"background": "#fafafa"}"##);
    let theme = &imported.tokens;
    assert_eq!(theme.appearance, ThemeAppearance::Light);
    assert_eq!(theme.background, RgbaColor::rgb(0xfa, 0xfa, 0xfa));
    assert_eq!(theme.text, ShaleThemeTokens::shale_light().text);
    assert_readable(theme, "inferred light");

    let dark = import_single_theme("", r##"{"background": "#1e1e2e"}"##);
    assert_eq!(dark.tokens.appearance, ThemeAppearance::Dark);
    // Without a background there is nothing to infer from.
    let empty = import_single_theme("", "{}");
    assert_eq!(empty.tokens.appearance, ThemeAppearance::Dark);
    assert_eq!(empty.contrast.summary(), None);

    // A wrong `appearance` is kept, but the text is still corrected.
    let mislabeled =
        import_single_theme(r#""appearance": "dark","#, r##"{"background": "#fafafa"}"##);
    assert_eq!(mislabeled.tokens.appearance, ThemeAppearance::Dark);
    assert!(mislabeled.contrast.corrected.contains(&"text"));
    assert_readable(&mislabeled.tokens, "mislabeled");
}

#[test]
fn issue_686_translucent_text_is_flattened_and_corrected() {
    let imported = import_single_theme(
        r#""appearance": "dark","#,
        r##"{
            "background": "#1e1e2e",
            "text": "#ffffffe6",
            "text.muted": "#ffffff40",
            "syntax": {
                "comment": { "color": "#ffffff30" },
                "string": { "color": "#a6e3a1" },
                "keyword": { "color": "#8a70a8" }
            }
        }"##,
    );
    let theme = &imported.tokens;
    assert_readable(theme, "translucent");

    // Readable translucent text keeps the look it has when painted.
    let painted = RgbaColor::rgba(0xff, 0xff, 0xff, 0xe6).composite_over(theme.background);
    assert_eq!(theme.text, painted);
    // Muted text is raised only as far as needed, so it does not become the normal text color.
    let muted_ratio = theme.text_muted.contrast_ratio(theme.surface);
    assert!(
        (4.5..4.7).contains(&muted_ratio),
        "muted is {muted_ratio:.2}:1"
    );
    // A readable color is not touched. A weak one is kept, but named.
    assert_eq!(theme.syntax.string, RgbaColor::rgb(0xa6, 0xe3, 0xa1));
    assert_eq!(theme.syntax.keyword, RgbaColor::rgb(0x8a, 0x70, 0xa8));
    assert_eq!(imported.contrast.corrected, ["muted text", "comments"]);
    assert_eq!(imported.contrast.weak_syntax, ["keywords"]);
    assert_eq!(
        imported.contrast.summary().as_deref(),
        Some(
            "Adjusted for readability: muted text, comments. \
             Low contrast in code, left as is: keywords."
        )
    );
}

#[test]
fn issue_686_no_combination_of_surfaces_is_left_unreadable() {
    let grays = [
        "#000000",
        "#1e1e2e",
        "#767676",
        "#808080",
        "#ffffff",
        "#ffffff80",
    ];
    for appearance in ["", r#""appearance": "dark","#, r#""appearance": "light","#] {
        for background in grays {
            for panel in grays {
                for text in ["#ffffff", "#000000", "#80808080"] {
                    let style = format!(
                        r##"{{"background": "{background}", "panel.background": "{panel}",
                             "text": "{text}", "text.muted": "{text}", "text.accent": "{text}"}}"##
                    );
                    let imported = import_single_theme(appearance, &style);
                    let case = format!("{appearance} {style}");
                    assert_readable(&imported.tokens, &case);

                    let applied = imported.tokens.with_readable_colors();
                    assert_readable(&applied, &case);
                    for surface in [
                        applied.background,
                        applied.surface,
                        applied.elevated_surface,
                    ] {
                        assert!(applied.accent.contrast_ratio(surface) >= 4.5, "{case}");
                        assert!(applied.text_accent.contrast_ratio(surface) >= 4.5, "{case}");
                    }
                    let label = applied.accent.contrast_ratio(applied.accent_foreground);
                    assert!(label >= 4.5, "{case}: accent label is {label:.2}:1");
                    assert_eq!(
                        applied.with_readable_colors(),
                        applied,
                        "{case}: not stable"
                    );
                }
            }
        }
    }
}

#[test]
fn issue_686_accent_is_saved_as_written_but_corrected_when_applied() {
    let imported = import_single_theme(
        r#""appearance": "dark","#,
        r##"{"background": "#1a1b26", "text.accent": "#2b3a99"}"##,
    );
    assert_eq!(imported.tokens.accent, RgbaColor::rgb(0x2b, 0x3a, 0x99));
    assert_eq!(imported.contrast.corrected, ["accent"]);
    let applied = imported.tokens.with_readable_colors();
    assert_ne!(applied.accent, imported.tokens.accent);
    assert!(applied.accent.contrast_ratio(applied.background) >= 4.5);

    for theme in builtin_themes() {
        assert_eq!(
            theme.with_readable_colors(),
            theme,
            "{} changed",
            theme.name
        );
    }
}

#[test]
fn issue_686_oversized_theme_documents_are_rejected() {
    let theme = r#"{"name": "F", "themes": [{"name": "T", "style": {}}]}"#;
    let at_limit = format!(
        "{theme}{}",
        " ".repeat(MAX_ZED_THEME_JSON_BYTES - theme.len())
    );
    assert_eq!(import_zed_themes(&at_limit).expect("at the limit").len(), 1);
    assert!(matches!(
        import_zed_themes(&format!("{at_limit} ")),
        Err(CoreError::InvalidThemeJson(message)) if message.contains("2 MiB")
    ));
}

#[test]
fn conversation_tree_insert_message_matches_from_messages_sibling_order() {
    let base = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    let conv = Conversation::new("Ordering Parity");
    let conv_id = conv.id;

    let mut live_tree = ConversationTree::new(conv.clone());
    let mut all_msgs = Vec::new();

    // Insert root messages out of chronological order (t=200, then t=100, then t=150).
    let mut r_late = Message::user(conv_id, None, "Root t=200");
    r_late.created_at = base + Duration::seconds(200);
    let r_late_id = r_late.id;
    all_msgs.push(r_late.clone());
    live_tree.insert_message(r_late).unwrap();

    let mut r_early = Message::user(conv_id, None, "Root t=100");
    r_early.created_at = base + Duration::seconds(100);
    let r_early_id = r_early.id;
    all_msgs.push(r_early.clone());
    live_tree.insert_message(r_early).unwrap();

    let mut r_mid = Message::user(conv_id, None, "Root t=150");
    r_mid.created_at = base + Duration::seconds(150);
    let r_mid_id = r_mid.id;
    all_msgs.push(r_mid.clone());
    live_tree.insert_message(r_mid).unwrap();

    assert_eq!(
        live_tree.children_of(None),
        &[r_early_id, r_mid_id, r_late_id]
    );

    // Insert child siblings under `r_early` with out-of-order timestamps + equal-timestamp tie-break by ID.
    let low_id = MessageId::from_uuid(Uuid::from_u128(10));
    let high_id = MessageId::from_uuid(Uuid::from_u128(20));

    let mut c_300 = Message::assistant(
        conv_id,
        Some(r_early_id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "t=300",
        MessageStatus::Complete,
    );
    c_300.created_at = base + Duration::seconds(300);
    let c_300_id = c_300.id;

    let mut c_200_hi = Message::assistant(
        conv_id,
        Some(r_early_id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "t=200 hi",
        MessageStatus::Complete,
    );
    c_200_hi.id = high_id;
    c_200_hi.created_at = base + Duration::seconds(200);

    let mut c_200_lo = Message::assistant(
        conv_id,
        Some(r_early_id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "t=200 lo",
        MessageStatus::Complete,
    );
    c_200_lo.id = low_id;
    c_200_lo.created_at = base + Duration::seconds(200);

    let mut c_400 = Message::assistant(
        conv_id,
        Some(r_early_id),
        ProviderKind::OpenAi,
        "gpt-4.1",
        "t=400 fast path",
        MessageStatus::Complete,
    );
    c_400.created_at = base + Duration::seconds(400);
    let c_400_id = c_400.id;

    for msg in [c_300, c_200_hi, c_200_lo, c_400] {
        all_msgs.push(msg.clone());
        live_tree.insert_message(msg).unwrap();
    }

    let expected_children = [low_id, high_id, c_300_id, c_400_id];
    assert_eq!(live_tree.children_of(Some(r_early_id)), &expected_children);

    // Reload via `from_messages` and verify exact parity across every sibling list and index.
    let mut conv_for_reload = conv;
    conv_for_reload.active_leaf = live_tree.conversation().active_leaf;
    let reloaded = ConversationTree::from_messages(conv_for_reload, all_msgs).unwrap();

    assert_eq!(live_tree.children_of(None), reloaded.children_of(None));
    assert_eq!(
        live_tree.children_of(Some(r_early_id)),
        reloaded.children_of(Some(r_early_id))
    );
    for id in [
        r_early_id, r_mid_id, r_late_id, low_id, high_id, c_300_id, c_400_id,
    ] {
        assert_eq!(live_tree.siblings(id), reloaded.siblings(id));
        assert_eq!(live_tree.sibling_slice(id), reloaded.sibling_slice(id));
    }
    assert_eq!(live_tree.subtree_map(), reloaded.subtree_map());
}

#[test]
fn default_model_pricing_enforces_delimiter_boundaries_and_prices_o1_pro() {
    // o1-pro must not fall through to o1 (10x higher pricing).
    let o1 = default_model_pricing("o1").expect("o1 pricing");
    let o1_pro = default_model_pricing("o1-pro").expect("o1-pro pricing");
    assert_eq!(o1_pro, ModelPricing::new(150.00, 600.00));
    assert_eq!(
        default_model_pricing("openai/o1-pro-2025-03-19"),
        Some(o1_pro)
    );
    assert!(o1_pro.input_per_million_usd > o1.input_per_million_usd * 5.0);

    // Valid delimiter boundaries (-, ., :, _, end-of-string) match cleanly.
    assert_eq!(default_model_pricing("o1-2024-12-17"), Some(o1));
    assert_eq!(
        default_model_pricing("o3-2025-04-16"),
        default_model_pricing("o3")
    );
    assert_eq!(
        default_model_pricing("o3:high"),
        default_model_pricing("o3")
    );
    assert_eq!(
        default_model_pricing("o3_preview"),
        default_model_pricing("o3")
    );
    assert_eq!(
        default_model_pricing("gpt-5.1"),
        default_model_pricing("gpt-5")
    );
    assert_eq!(
        default_model_pricing("gpt-5.2"),
        Some(ModelPricing::with_cached(1.75, 14.00, 0.175))
    );
    assert_eq!(
        default_model_pricing("gpt-5.2-2025-12-11"),
        default_model_pricing("gpt-5.2")
    );
    assert_eq!(
        default_model_pricing("deepseek-r1:14b"),
        default_model_pricing("deepseek-r1")
    );
    // OpenRouter `:free` variants cost $0 rather than the base model's rates (#400).
    assert_eq!(
        default_model_pricing("deepseek-r1:free"),
        Some(ModelPricing::free())
    );

    // Un-delimited prefixes must NOT match unrelated identifiers.
    for unmatched in [
        "o300",
        "o10",
        "o1pro",
        "o3pro",
        "gpt-50",
        "gpt-4.10",
        "gpt-4o2",
        "claude-opus-40",
        "claude-sonnet-45",
        "gemini-2.5-pro2",
        "deepseek-v30",
        "codestral2",
        "philosophy-7b",
        "llamacpp-proxy",
    ] {
        assert_eq!(
            default_model_pricing(unmatched),
            None,
            "unexpected pricing match for {unmatched:?}"
        );
    }

    // Bare open-weight model ids are NOT assumed free on cloud providers; they resolve
    // as $0 only when running on local providers (Ollama / LmStudio) or with an explicit
    // local runtime prefix.
    let probe_usage = TokenUsage {
        input_tokens: 10_000,
        output_tokens: 2_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    };
    for local in [
        "llama",
        "llama3.2:3b",
        "llama-3.3-70b",
        "qwen3:8b",
        "qwen2.5-coder:14b",
        "phi-3-mini",
        "phi3:mini",
        "phi4:14b",
        "gemma2:9b",
        "gemma-2-27b",
    ] {
        assert_eq!(
            default_model_pricing(local),
            None,
            "bare open-weight id {local:?} must not silently bill $0 on cloud providers"
        );
        assert_eq!(
            default_model_pricing(&format!("ollama/{local}")),
            Some(ModelPricing::free()),
            "explicit ollama prefix for {local:?} must be free"
        );
        assert_eq!(
            estimate_cost_for_model(ProviderKind::Ollama, local, &probe_usage),
            Some(0.0),
            "expected free pricing for Ollama model {local:?}"
        );
        assert_eq!(
            estimate_cost_for_model(ProviderKind::LmStudio, local, &probe_usage),
            Some(0.0),
            "expected free pricing for LmStudio model {local:?}"
        );
        assert_eq!(
            estimate_cost_for_model(ProviderKind::OpenAiCompatible, local, &probe_usage),
            None,
            "hosted OpenAiCompatible model {local:?} must be unpriced"
        );
    }
}

#[test]
fn openrouter_free_variants_cost_nothing() {
    let usage = TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..Default::default()
    };
    for free_id in [
        "deepseek/deepseek-r1:free",
        " DeepSeek/DeepSeek-R1:FREE ",
        // No table entry for the base model: still known to be free, not unpriced.
        "meta-llama/llama-3.3-70b-instruct:free",
    ] {
        assert_eq!(
            estimate_cost_for_model(ProviderKind::OpenRouter, free_id, &usage),
            Some(0.0),
            "{free_id:?} must be free on OpenRouter"
        );
    }

    // Paid ids, other variants, and names that merely contain "free" keep the base rates.
    let paid = estimate_cost_for_model(ProviderKind::OpenRouter, "deepseek/deepseek-r1", &usage);
    assert!(paid.is_some_and(|usd| usd > 0.0));
    for paid_id in [
        "deepseek/deepseek-r1:nitro",
        "deepseek/deepseek-r1:14b",
        "deepseek/deepseek-r1-free",
        "deepseek/deepseek-r1:freeform",
    ] {
        assert_eq!(
            estimate_cost_for_model(ProviderKind::OpenRouter, paid_id, &usage),
            paid,
            "{paid_id:?} must keep the base model's pricing"
        );
    }
}
