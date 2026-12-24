//! Offscreen Vulkan/Metal screenshot harness rendering deterministic Shale PNGs
//! across wide (`1440x900`, `900x650`), compact (`1024x700`, `900x600`), localized, and
//! large-text (`140%`) layouts while enforcing geometry/overflow bounds checks
//! in addition to pixel non-blankness checks.
//!
//! The localized captures need a font with Chinese and Japanese glyphs. macOS has one;
//! on Debian and Ubuntu install `fonts-noto-cjk`.
//!
//! Run with:
//! `SHALE_SCREENSHOT_DIR=/tmp/shale-screenshots-v5 cargo test -p shale-ui --test render_screenshots`

#![allow(clippy::expect_used, clippy::unwrap_used)]

#[cfg(any(target_os = "macos", target_os = "linux"))]
extern crate gpui_kit as gpui;

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "common/layout_audit.rs"]
mod layout_audit;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::collections::HashSet;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::PathBuf;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::sync::Arc;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use gpui_kit::assets::Assets;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use gpui_kit::base::Root;
use gpui_kit::component::ActiveTheme as _;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use gpui_kit::test::TestWindowExt as _;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use gpui_kit::{AppContext as _, HeadlessAppContext, px, size};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use shale_core::{
    DiscoveredRuntimeSummary, MessageStatus, ModelInfo, ProviderConfig, ProviderId, ProviderKind,
    UiLocale,
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use shale_ui::i18n::Translate as _;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use shale_ui::{
    AppMode, SettingsTab, ShaleRootView, ShaleUiState, benchmark_10k_state,
    demo_math_mermaid_state, demo_showcase_state, register_keybindings,
};

fn main() {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    run_screenshots();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    println!("render_screenshots: skipped on unsupported platform");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[expect(
    clippy::disallowed_methods,
    reason = "this test writes its screenshots to a folder"
)]
fn run_screenshots() {
    use layout_audit::*;

    let out_dir = std::env::var("SHALE_SCREENSHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp/shale-screenshots-v5"));
    std::fs::create_dir_all(&out_dir).expect("create screenshot output dir");

    let mut cx = HeadlessAppContext::with_platform(
        gpui_kit::platform::current_platform(true).text_system(),
        Arc::new(Assets),
        gpui_kit::platform::current_headless_renderer,
    );
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });

    // 1. Chat Dark (2-tab title bar, subtle User Turn Card, hover-revealed actions, RAG + MCP composer)
    capture_state(
        &mut cx,
        &out_dir,
        "01_chat_dark.png",
        1440,
        900,
        demo_showcase_state(),
        |view, _window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        },
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "01_chat_dark", vw, vh);
            v.extend(audit_composer_toolbar_strict(
                window,
                "01_chat_dark",
                vw,
                vh,
                true,
                false,
            ));
            assert_no_violations(&v);
        },
    );

    // 2. Chat Light (Unified warm-stone Light ink & WCAG AA contrast)
    let mut light_state = demo_showcase_state();
    light_state.is_dark = false;
    light_state.active_theme_name = "Shale Light".into();
    capture_state(
        &mut cx,
        &out_dir,
        "02_chat_light.png",
        1440,
        900,
        light_state,
        |view, _window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        },
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "02_chat_light", vw, vh);
            v.extend(audit_composer_toolbar_strict(
                window,
                "02_chat_light",
                vw,
                vh,
                true,
                false,
            ));
            assert_no_violations(&v);
        },
    );

    // 3. Arena Dark (4-column comparison with live Fastest TTFT / Lowest Cost / Highest tok/s badges)
    let mut arena_state = demo_showcase_state();
    arena_state.mode = AppMode::Arena;
    arena_state.inspector_collapsed = true;
    capture_state(
        &mut cx,
        &out_dir,
        "03_arena_dark.png",
        1440,
        900,
        arena_state,
        |_, _, _| {},
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "03_arena_dark", vw, vh);
            for idx in 0..4 {
                v.extend(audit_arena_column(window, "03_arena_dark", idx, vw, vh));
            }
            assert_no_violations(&v);
        },
    );

    // 4. Empty State Dark (Indigo-glow strata mark + 3 1-click onboarding hero cards)
    let mut empty_state = demo_showcase_state();
    empty_state.active_tree = None;
    empty_state.composer_attachments.clear();
    empty_state.inspector_collapsed = true;
    capture_state(
        &mut cx,
        &out_dir,
        "04_empty_dark.png",
        1440,
        900,
        empty_state,
        |_, _, _| {},
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "04_empty_dark", vw, vh);
            v.extend(check_within_viewport(
                window,
                "04_empty_dark",
                &["shale-empty-state", "empty-state-header"],
                vw,
                vh,
            ));
            v.extend(audit_composer_toolbar_strict(
                window,
                "04_empty_dark",
                vw,
                vh,
                true,
                false,
            ));
            assert_no_violations(&v);
        },
    );

    // 5. Quick Ask Dark
    let mut qa_state = demo_showcase_state();
    qa_state.quick_ask_open = true;
    capture_state(
        &mut cx,
        &out_dir,
        "05_quick_ask_dark.png",
        1440,
        900,
        qa_state,
        |_, _, _| {},
        |window, vw, vh| {
            let v = audit_quick_ask_footer(window, "05_quick_ask_dark", vw, vh);
            assert_no_violations(&v);
        },
    );

    // 6. Settings Usage & Cost Dark (with Monthly Spend Guardrail editor)
    let mut cost_state = demo_showcase_state();
    cost_state.mode = AppMode::Settings;
    cost_state.settings_tab = SettingsTab::UsageCost;
    capture_state(
        &mut cx,
        &out_dir,
        "06_settings_cost_dark.png",
        1440,
        900,
        cost_state,
        |_, _, _| {},
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "06_settings_cost_dark", vw, vh);
            v.extend(check_within_viewport(
                window,
                "06_settings_cost_dark",
                &["shale-settings-view", "settings-nav-Usage & Cost"],
                vw,
                vh,
            ));
            // The page scrolls up and down, so only its width has to fit.
            v.extend(check_horizontal_within_viewport(
                window,
                "06_settings_cost_dark",
                &["settings-usage-cost"],
                vw,
            ));
            assert_no_violations(&v);
        },
    );

    // 7. Command Palette Dark
    let palette_state = demo_showcase_state();
    capture_state(
        &mut cx,
        &out_dir,
        "07_command_palette_dark.png",
        1440,
        900,
        palette_state,
        |view, window, cx| {
            view.update(cx, |v, cx| v.open_command_palette(window, cx));
        },
        |window, vw, vh| {
            let v = check_within_viewport(
                window,
                "07_command_palette_dark",
                &["shale-command-palette"],
                vw,
                vh,
            );
            assert_no_violations(&v);
        },
    );

    // 8. Global Search Dark (parsed highlight spans & filter chips)
    let search_state = demo_showcase_state();
    capture_state(
        &mut cx,
        &out_dir,
        "08_global_search_dark.png",
        1440,
        900,
        search_state,
        |view, window, cx| {
            view.update(cx, |v, cx| v.open_global_search(window, cx));
        },
        |window, vw, vh| {
            let v = check_within_viewport(
                window,
                "08_global_search_dark",
                &["shale-global-search"],
                vw,
                vh,
            );
            assert_no_violations(&v);
        },
    );

    // 9. Settings -> Appearance 6-Theme Interactive Switcher Grid (3x2 live previews + Zed import)
    let mut appearance_state = demo_showcase_state();
    appearance_state.mode = AppMode::Settings;
    appearance_state.settings_tab = SettingsTab::Appearance;
    capture_state(
        &mut cx,
        &out_dir,
        "09_settings_appearance_themes_dark.png",
        1440,
        900,
        appearance_state,
        |_, _, _| {},
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "09_settings_appearance_themes_dark", vw, vh);
            v.extend(check_within_viewport(
                window,
                "09_settings_appearance_themes_dark",
                &["shale-settings-view", "settings-nav-Appearance"],
                vw,
                vh,
            ));
            v.extend(check_horizontal_within_viewport(
                window,
                "09_settings_appearance_themes_dark",
                &["settings-appearance-view"],
                vw,
            ));
            assert_no_violations(&v);
        },
    );

    // 10. Composer Slash Commands (`/`) + `[1]` Sources Drawer expanded
    let mut slash_state = demo_showcase_state();
    if let Some(a1_id) = slash_state.active_messages().get(1).map(|m| m.id) {
        slash_state.expanded_sources.insert(a1_id);
    }
    capture_state(
        &mut cx,
        &out_dir,
        "10_slash_commands_dark.png",
        1440,
        900,
        slash_state,
        |view, window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| {
                s.scroll_to_offset(
                    gpui_kit::ListOffset {
                        item_ix: 1,
                        offset_in_item: px(120.),
                    },
                    cx,
                );
            });
            let composer = view.read(cx).composer_input().clone();
            composer.update(cx, |s, cx| {
                s.set_value("/", window, cx);
                s.focus(window, cx);
            });
            view.update(cx, |v, cx| {
                v.state_mut().slash_menu_open = true;
                v.state_mut().slash_menu_selected = 2; // highlight /review
                cx.notify();
            });
        },
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "10_slash_commands_dark", vw, vh);
            v.extend(check_within_viewport(
                window,
                "10_slash_commands_dark",
                &["shale-slash-menu", "shale-composer-card"],
                vw,
                vh,
            ));
            assert_no_violations(&v);
        },
    );

    // 11. Responsive Compact Chat at 1024x700 (auto-collapsed Inspector, zero clipping)
    let compact_state = demo_showcase_state();
    capture_state(
        &mut cx,
        &out_dir,
        "11_chat_compact_1024x700.png",
        1024,
        700,
        compact_state,
        |view, _window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        },
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "11_chat_compact_1024x700", vw, vh);
            v.extend(audit_composer_toolbar_strict(
                window,
                "11_chat_compact_1024x700",
                vw,
                vh,
                true,
                false,
            ));
            assert_no_violations(&v);
        },
    );

    // 12. Elevated Empty State & 1-Click Migration Hero (Dark)
    let mut empty_hero_state = demo_showcase_state();
    empty_hero_state.active_tree = None;
    empty_hero_state.composer_attachments.clear();
    empty_hero_state.inspector_collapsed = true;
    capture_state(
        &mut cx,
        &out_dir,
        "12_empty_state_dark.png",
        1440,
        900,
        empty_hero_state,
        |_, _, _| {},
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "12_empty_state_dark", vw, vh);
            v.extend(check_within_viewport(
                window,
                "12_empty_state_dark",
                &["shale-empty-state", "empty-state-header"],
                vw,
                vh,
            ));
            v.extend(audit_composer_toolbar_strict(
                window,
                "12_empty_state_dark",
                vw,
                vh,
                true,
                false,
            ));
            assert_no_violations(&v);
        },
    );

    // 13. Native GPUI LaTeX Math Display Cards + Native Mermaid Flowchart Diagram
    let mut math_mermaid_state = demo_math_mermaid_state();
    math_mermaid_state.inspector_collapsed = true;
    capture_state(
        &mut cx,
        &out_dir,
        "13_math_mermaid_dark.png",
        1440,
        900,
        math_mermaid_state,
        |view, _window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        },
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "13_math_mermaid_dark", vw, vh);
            v.extend(audit_composer_toolbar_strict(
                window,
                "13_math_mermaid_dark",
                vw,
                vh,
                true,
                false,
            ));
            assert_no_violations(&v);
        },
    );

    // 14. Arena Mode with Myers "Diff vs Winner" toggled ON
    let mut arena_diff_state = demo_showcase_state();
    arena_diff_state.mode = AppMode::Arena;
    arena_diff_state.inspector_collapsed = true;
    arena_diff_state.arena_diff_mode = true;
    capture_state(
        &mut cx,
        &out_dir,
        "14_arena_diff_dark.png",
        1440,
        900,
        arena_diff_state,
        |_, _, _| {},
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "14_arena_diff_dark", vw, vh);
            v.extend(check_within_viewport(
                window,
                "14_arena_diff_dark",
                &["shale-arena-view", "arena-col-model-0", "arena-col-model-3"],
                vw,
                vh,
            ));
            assert_no_violations(&v);
        },
    );

    // 15. Settings -> Providers with Local Runtime Auto-Discovery + 8 One-Click Presets + Multi-Instance Groq/DeepSeek
    let mut providers_state = demo_showcase_state();
    providers_state.mode = AppMode::Settings;
    providers_state.settings_tab = SettingsTab::Providers;
    let groq_id = ProviderId::new();
    let deepseek_id = ProviderId::new();
    providers_state.providers.insert(
        0,
        ProviderConfig {
            id: deepseek_id,
            kind: ProviderKind::OpenAiCompatible,
            display_name: "DeepSeek".into(),
            base_url: "https://api.deepseek.com/v1".into(),
            enabled: true,
            keychain_account: "provider:deepseek".into(),
        },
    );
    providers_state.providers.insert(
        0,
        ProviderConfig {
            id: groq_id,
            kind: ProviderKind::OpenAiCompatible,
            display_name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            enabled: true,
            keychain_account: "provider:groq".into(),
        },
    );
    providers_state.configured_provider_ids.push(groq_id);
    providers_state.models_by_provider_id.insert(
        groq_id,
        vec![
            ModelInfo {
                id: "llama-3.3-70b-versatile".into(),
                display_name: "Llama 3.3 70B Versatile".into(),
                provider_kind: ProviderKind::OpenAiCompatible,
                context_window: 128_000,
                max_output_tokens: 32_768,
                supports_vision: Some(false),
                supports_tools: true,
                supports_reasoning: false,
                supports_image_output: false,
                pricing: None,
            },
            ModelInfo {
                id: "deepseek-r1-distill-llama-70b".into(),
                display_name: "DeepSeek R1 Distill 70B".into(),
                provider_kind: ProviderKind::OpenAiCompatible,
                context_window: 128_000,
                max_output_tokens: 16_384,
                supports_vision: Some(false),
                supports_tools: true,
                supports_reasoning: true,
                supports_image_output: false,
                pricing: None,
            },
        ],
    );
    providers_state.discovered_runtimes = vec![
        DiscoveredRuntimeSummary {
            preset_id: "ollama".into(),
            display_name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: "http://127.0.0.1:11434".into(),
            online: true,
            models: vec![ModelInfo {
                id: "llama3.3:70b".into(),
                display_name: "Llama 3.3 70B".into(),
                provider_kind: ProviderKind::Ollama,
                context_window: 131_072,
                max_output_tokens: 8_192,
                supports_vision: Some(false),
                supports_tools: true,
                supports_reasoning: false,
                supports_image_output: false,
                pricing: None,
            }],
            detected_server: Some("Ollama".into()),
        },
        DiscoveredRuntimeSummary {
            preset_id: "lm-studio".into(),
            display_name: "LM Studio".into(),
            kind: ProviderKind::LmStudio,
            base_url: "http://127.0.0.1:1234/v1".into(),
            online: true,
            models: vec![ModelInfo {
                id: "qwen2.5-coder-32b".into(),
                display_name: "Qwen 2.5 Coder 32B".into(),
                provider_kind: ProviderKind::LmStudio,
                context_window: 32_768,
                max_output_tokens: 8_192,
                supports_vision: Some(false),
                supports_tools: true,
                supports_reasoning: false,
                supports_image_output: false,
                pricing: None,
            }],
            detected_server: Some("LM Studio".into()),
        },
    ];
    capture_state(
        &mut cx,
        &out_dir,
        "15_settings_providers_migration_dark.png",
        1440,
        900,
        providers_state,
        |_, _, _| {},
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "15_settings_providers_migration_dark", vw, vh);
            v.extend(check_within_viewport(
                window,
                "15_settings_providers_migration_dark",
                &["shale-settings-view", "settings-nav-Providers"],
                vw,
                vh,
            ));
            assert_no_violations(&v);
        },
    );

    // 16. Compact Chat at 1024x700 with 140% large-text scale and sidebar visible
    let mut compact_140_state = demo_showcase_state();
    compact_140_state.ui_font_scale = 1.4;
    compact_140_state.sidebar_collapsed = false;
    capture_state(
        &mut cx,
        &out_dir,
        "16_chat_compact_1024x700_140pct.png",
        1024,
        700,
        compact_140_state,
        |view, _window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        },
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "16_chat_compact_1024x700_140pct", vw, vh);
            v.extend(audit_composer_toolbar_strict(
                window,
                "16_chat_compact_1024x700_140pct",
                vw,
                vh,
                true,
                false,
            ));
            assert_no_violations(&v);
        },
    );

    // 17. Minimum viewport Chat at 900x600 with 140% large-text scale and sidebar visible
    let mut min_140_state = demo_showcase_state();
    min_140_state.ui_font_scale = 1.4;
    min_140_state.sidebar_collapsed = false;
    capture_state(
        &mut cx,
        &out_dir,
        "17_chat_min_900x600_140pct.png",
        900,
        600,
        min_140_state,
        |view, _window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        },
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "17_chat_min_900x600_140pct", vw, vh);
            v.extend(check_within_viewport(
                window,
                "17_chat_min_900x600_140pct",
                &["shale-sidebar", "shale-thread-pane"],
                vw,
                vh,
            ));
            v.extend(audit_composer_toolbar_strict(
                window,
                "17_chat_min_900x600_140pct",
                vw,
                vh,
                true,
                false,
            ));
            assert_no_violations(&v);
        },
    );

    // 18. benchmark_10k_state() at 900x600 (100% scale, sidebar visible) verifying intact short table cells
    let mut bench_900_state = benchmark_10k_state();
    bench_900_state.ui_font_scale = 1.0;
    bench_900_state.sidebar_collapsed = false;
    capture_state(
        &mut cx,
        &out_dir,
        "18_bench10k_table_900x600_100pct.png",
        900,
        600,
        bench_900_state,
        |view, _window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        },
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "18_bench10k_table_900x600_100pct", vw, vh);
            v.extend(audit_composer_toolbar_strict(
                window,
                "18_bench10k_table_900x600_100pct",
                vw,
                vh,
                false,
                true,
            ));
            v.extend(check_short_table_cells_intact(
                window,
                "18_bench10k_table_900x600_100pct",
                "Metric",
                BENCH10K_SHORT_TABLE_CELLS,
                SINGLE_LINE_HEIGHT_RATIO,
            ));
            assert_no_violations(&v);
        },
    );

    // 19. Standalone Quick Ask at 900x650 (140% scale) with long response (wide control for footer visibility)
    let mut standalone_qa_state = demo_showcase_state();
    standalone_qa_state.ui_font_scale = 1.4;
    standalone_qa_state.quick_ask.prompt = "Explain SQLite WAL checkpoint trade-offs".into();
    standalone_qa_state.quick_ask.answered_prompt =
        Some(standalone_qa_state.quick_ask.prompt.clone());
    standalone_qa_state.quick_ask.response = long_quick_ask_response();
    standalone_qa_state.quick_ask.is_streaming = false;
    standalone_qa_state.quick_ask.response_status = Some(MessageStatus::Complete);
    capture_standalone_quick_ask(
        &mut cx,
        &out_dir,
        "19_quick_ask_standalone_900x650_140pct.png",
        900,
        650,
        standalone_qa_state,
        |window, vw, vh| {
            let v =
                audit_quick_ask_footer(window, "19_quick_ask_standalone_900x650_140pct", vw, vh);
            assert_no_violations(&v);
        },
    );

    // 20. Settings -> Presets at 1440x900 (140% scale, wide control for header & form containment)
    let mut presets_140_state = demo_showcase_state();
    presets_140_state.ui_font_scale = 1.4;
    presets_140_state.mode = AppMode::Settings;
    presets_140_state.settings_tab = SettingsTab::Presets;
    capture_state(
        &mut cx,
        &out_dir,
        "20_settings_presets_1440x900_140pct.png",
        1440,
        900,
        presets_140_state,
        |_, _, _| {},
        |window, vw, vh| {
            let mut v = audit_titlebar(window, "20_settings_presets_1440x900_140pct", vw, vh);
            let actions = [
                "settings-new-preset-btn",
                "settings-reset-builtin-presets-btn",
            ];
            v.extend(check_within_viewport(
                window,
                "20_settings_presets_1440x900_140pct",
                &actions,
                vw,
                vh,
            ));
            v.extend(check_within_container(
                window,
                "20_settings_presets_1440x900_140pct",
                "shale-settings-view",
                &actions,
            ));
            assert_no_violations(&v);
        },
    );

    // 21. Compact Arena at 1024x700 (140% scale, sidebar visible) after jumping to the last column
    let mut arena_compact_140 = demo_showcase_state();
    arena_compact_140.ui_font_scale = 1.4;
    arena_compact_140.sidebar_collapsed = false;
    arena_compact_140.mode = AppMode::Arena;
    capture_state(
        &mut cx,
        &out_dir,
        "21_arena_compact_1024x700_140pct.png",
        1024,
        700,
        arena_compact_140,
        |_, window, cx| window.click("arena-col-nav-3", cx),
        |window, vw, vh| {
            let surface = "21_arena_compact_1024x700_140pct";
            let mut v = audit_titlebar(window, surface, vw, vh);
            v.extend(audit_arena_column(window, surface, 3, vw, vh));
            assert_no_violations(&v);
        },
    );

    // 22-24. Localized compact layouts: CJK glyph fallback and the longest labels (German)
    assert_cjk_fonts_available(&mut cx);
    let mut zh_state = demo_showcase_state();
    zh_state.language = UiLocale::ZhCn;
    zh_state.active_tree = None;
    zh_state.composer_attachments.clear();
    capture_state(
        &mut cx,
        &out_dir,
        "22_empty_zh_cn_1024x700.png",
        1024,
        700,
        zh_state,
        |_, _, _| {},
        |window, vw, vh| {
            let surface = "22_empty_zh_cn_1024x700";
            let mut v = audit_titlebar(window, surface, vw, vh);
            v.extend(audit_composer_toolbar_strict(
                window, surface, vw, vh, true, false,
            ));
            assert_no_violations(&v);
        },
    );
    for (locale, tab, filename) in [
        (
            UiLocale::De,
            SettingsTab::General,
            "23_settings_general_de_1024x700.png",
        ),
        (
            UiLocale::Ja,
            SettingsTab::Appearance,
            "24_settings_appearance_ja_1024x700.png",
        ),
    ] {
        let mut state = demo_showcase_state();
        state.language = locale;
        state.mode = AppMode::Settings;
        state.settings_tab = tab;
        capture_state(
            &mut cx,
            &out_dir,
            filename,
            1024,
            700,
            state,
            |_, _, _| {},
            |window, vw, vh| {
                let mut v = audit_titlebar(window, filename, vw, vh);
                v.extend(check_within_viewport(
                    window,
                    filename,
                    &["shale-settings-view", "settings-nav-General"],
                    vw,
                    vh,
                ));
                assert_no_violations(&v);
            },
        );
    }

    println!(
        "All 24 Shale screenshots rendered and geometry-audited cleanly into {}",
        out_dir.display()
    );

    for (theme_name, is_dark) in [("Shale Light", false), ("Shale Dark", true)] {
        assert_focus_rings_keep_controls_readable(&mut cx, theme_name, is_dark);
    }
}

/// Compares the painted pixels of controls with no background or a translucent one before and
/// after they show the keyboard focus ring. The ring must stand out from both sides (WCAG 2.2
/// SC 1.4.11), and nothing inside it may change, so text keeps its contrast.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn assert_focus_rings_keep_controls_readable(
    cx: &mut HeadlessAppContext,
    theme_name: &str,
    is_dark: bool,
) {
    let mut state = demo_showcase_state();
    state.is_dark = is_dark;
    state.active_theme_name = theme_name.into();
    let handle: gpui_kit::AnyWindowHandle = cx
        .open_window(size(px(1440.), px(900.)), |window, cx| {
            let view = cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
            cx.new(|cx| Root::new(view, window, cx))
        })
        .expect("open headless window")
        .into();
    for _ in 0..3 {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }

    let empty_titlebar_spot = gpui_kit::point(px(560.), px(16.));
    for id in [
        "mode-arena",
        "sidebar-folder-0",
        "sidebar-cost-meter",
        "composer-attach-btn",
        "composer-preset-pill",
        "composer-mcp-toggle",
    ] {
        let label = format!("{theme_name} {id}");
        let bounds = cx
            .update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                window.find(id).bounds()
            })
            .unwrap();
        let unfocused = cx.capture_screenshot(handle).expect("capture window");

        cx.update_window(handle, |_, window, cx| {
            // Pressing the mouse focuses the control. Releasing it elsewhere avoids a click, and
            // an unbound key then switches the window to keyboard input so the ring shows.
            // Press near the left edge: the middle of a folder row is one of its own buttons,
            // which would then get the focus.
            let press_spot = gpui_kit::point(bounds.left() + px(8.), bounds.center().y);
            window.drag(press_spot, empty_titlebar_spot, cx);
            window.press("f13", cx);
            window.render_frame(cx);
            assert_eq!(
                window.find(id).focused(),
                Some(true),
                "{label}: not focused"
            );
        })
        .unwrap();
        let focused = cx.capture_screenshot(handle).expect("capture window");
        assert_focus_ring_pixels(&label, bounds, &unfocused, &focused);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn assert_focus_ring_pixels(
    label: &str,
    bounds: gpui_kit::Bounds<gpui_kit::Pixels>,
    unfocused: &image::RgbaImage,
    focused: &image::RgbaImage,
) {
    let scale = focused.width() as f32 / 1440.;
    let device = |v: gpui_kit::Pixels| f32::from(v) * scale;
    let (left, right) = (device(bounds.left()), device(bounds.right()));
    let (top, bottom) = (device(bounds.top()), device(bounds.bottom()));

    // The ring is 2px wide. Skip two more pixels, which its rounded corners reach into.
    let inner = 4. * scale;
    for y in (top + inner).ceil() as u32..(bottom - inner).floor() as u32 {
        for x in (left + inner).ceil() as u32..(right - inner).floor() as u32 {
            assert_eq!(
                focused.get_pixel(x, y),
                unfocused.get_pixel(x, y),
                "{label}: focus changed the inside of the control at {x},{y}"
            );
        }
    }

    // Sample along the top edge, away from the rounded corners: outside, on the ring, inside.
    let x = ((left + right) / 2.) as u32;
    let color_at = |offset: f32| {
        let pixel = focused.get_pixel(x, (top + offset * scale) as u32);
        shale_core::RgbaColor::rgb(pixel[0], pixel[1], pixel[2])
    };
    let ring = color_at(1.);
    for (side, neighbor) in [("outside", color_at(-1.5)), ("inside", color_at(3.))] {
        let ratio = ring.contrast_ratio(neighbor);
        assert!(
            ratio >= 3.0,
            "{label}: focus ring {ring} is {ratio:.2}:1 against {neighbor} on the {side}"
        );
    }
}

/// Shapes translated text with the interface font, which has no CJK glyphs itself, and
/// checks that the platform substitutes a font that does instead of drawing empty boxes.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn assert_cjk_fonts_available(cx: &mut HeadlessAppContext) {
    let handle = cx
        .open_window(size(px(200.), px(100.)), |_, cx| cx.new(|_| gpui::Empty))
        .expect("open headless window")
        .into();
    cx.update_window(handle, |_, window, cx| {
        for locale in [UiLocale::ZhCn, UiLocale::Ja] {
            let text = locale.t("empty-title");
            let mut style = window.text_style();
            style.font_family = cx.theme().font_family.clone();
            let run = style.to_run(text.len());
            let line = window
                .text_system()
                .shape_line(text.clone(), px(14.), &[run], None);
            let mut glyphs = line.runs.iter().flat_map(|run| run.glyphs.iter());
            assert!(
                line.runs.iter().any(|run| !run.glyphs.is_empty())
                    && glyphs.all(|glyph| glyph.id.0 != 0),
                "no installed font covers {text:?}; on Linux install fonts-noto-cjk"
            );
        }
    })
    .unwrap();
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn capture_state(
    cx: &mut HeadlessAppContext,
    out_dir: &std::path::Path,
    filename: &str,
    width_px: u32,
    height_px: u32,
    state: ShaleUiState,
    after_mount: impl FnOnce(
        &gpui_kit::Entity<ShaleRootView>,
        &mut gpui_kit::Window,
        &mut gpui_kit::App,
    ),
    audit: impl FnOnce(&gpui_kit::Window, f32, f32),
) {
    let mut view_slot = None;
    let handle = cx
        .open_window(
            size(px(width_px as f32), px(height_px as f32)),
            |window, cx| {
                let view =
                    cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
                view_slot = Some(view.clone());
                cx.new(|cx| Root::new(view, window, cx))
            },
        )
        .expect("open headless window")
        .into();

    let view = view_slot.expect("view mounted");
    settle_audit_and_save(
        cx,
        handle,
        out_dir,
        filename,
        width_px,
        height_px,
        |window, cx| after_mount(&view, window, cx),
        audit,
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn capture_standalone_quick_ask(
    cx: &mut HeadlessAppContext,
    out_dir: &std::path::Path,
    filename: &str,
    width_px: u32,
    height_px: u32,
    state: ShaleUiState,
    audit: impl FnOnce(&gpui_kit::Window, f32, f32),
) {
    let handle = cx
        .open_window(
            size(px(width_px as f32), px(height_px as f32)),
            |window, cx| {
                let view = cx
                    .new(|cx| ShaleRootView::quick_ask_window(state, Arc::new(|_| {}), window, cx));
                cx.new(|cx| Root::new(view, window, cx))
            },
        )
        .expect("open headless standalone quick ask window")
        .into();

    settle_audit_and_save(
        cx,
        handle,
        out_dir,
        filename,
        width_px,
        height_px,
        |_, _| {},
        audit,
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn settle_audit_and_save(
    cx: &mut HeadlessAppContext,
    handle: gpui_kit::AnyWindowHandle,
    out_dir: &std::path::Path,
    filename: &str,
    width_px: u32,
    height_px: u32,
    after_mount: impl FnOnce(&mut gpui_kit::Window, &mut gpui_kit::App),
    audit: impl FnOnce(&gpui_kit::Window, f32, f32),
) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        after_mount(window, cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    // Second settle frame ensures async Markdown TextView parses & MessageScroller layout commit.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    let mut audit_opt = Some(audit);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        if let Some(check) = audit_opt.take() {
            check(window, width_px as f32, height_px as f32);
        }
    })
    .unwrap();

    let img = cx
        .capture_screenshot(handle)
        .expect("offscreen Vulkan/Metal renderer must be available");
    assert!(
        img.width() >= width_px && img.width().is_multiple_of(width_px),
        "{filename}: unexpected width {} (expected multiple of {width_px})",
        img.width()
    );
    assert!(
        img.height() >= height_px && img.height().is_multiple_of(height_px),
        "{filename}: unexpected height {} (expected multiple of {height_px})",
        img.height()
    );
    assert_eq!(
        img.width() / width_px,
        img.height() / height_px,
        "{filename}: non-uniform scale factor ({}x{})",
        img.width(),
        img.height()
    );

    // Verify image is genuinely rendered and non-blank (sampled grid has rich color diversity).
    let mut distinct_rgb: HashSet<(u8, u8, u8)> = HashSet::new();
    for y in (0..img.height()).step_by(8) {
        for x in (0..img.width()).step_by(8) {
            let px_rgba = img.get_pixel(x, y);
            distinct_rgb.insert((px_rgba[0], px_rgba[1], px_rgba[2]));
        }
    }
    assert!(
        distinct_rgb.len() > 20,
        "{filename}: expected non-blank UI render, found only {} distinct sampled colors",
        distinct_rgb.len()
    );

    let path = out_dir.join(filename);
    img.save(&path).expect("save screenshot PNG");
    println!(
        "Captured {} ({}x{}, {} distinct sampled colors, geometry audit OK)",
        path.display(),
        img.width(),
        img.height(),
        distinct_rgb.len()
    );
}
