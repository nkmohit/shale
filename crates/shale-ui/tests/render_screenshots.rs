//! Offscreen Vulkan/Metal screenshot harness rendering 11 deterministic Shale PNGs
//! (10 at 1440x900 plus 1 responsive 1024x700 compact layout proof).
//!
//! Run with:
//! `SHALE_SCREENSHOT_DIR=/tmp/shale-screenshots-v4 cargo test -p shale-ui --test render_screenshots`

extern crate gpui_kit as gpui;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::assets::Assets;
use gpui_kit::base::Root;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, HeadlessAppContext, px, size};
use shale_ui::{
    AppMode, SettingsTab, ShaleRootView, ShaleUiState, demo_showcase_state, register_keybindings,
};

fn main() {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    run_screenshots();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    println!("render_screenshots: skipped on unsupported platform");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn run_screenshots() {
    let out_dir = std::env::var("SHALE_SCREENSHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp/shale-screenshots-v4"));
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

    // 1. Chat Dark (Hero state with blockquote, citations, MCP approval, Inspector)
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
    );

    // 3. Arena Dark (4-column comparison)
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
    );

    // 4. Empty State Dark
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
    );

    // 5. Quick Ask Dark
    let mut qa_state = demo_showcase_state();
    qa_state.mode = AppMode::QuickAsk;
    capture_state(
        &mut cx,
        &out_dir,
        "05_quick_ask_dark.png",
        1440,
        900,
        qa_state,
        |_, _, _| {},
    );

    // 6. Settings Usage & Cost Dark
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
    );

    // 8. Global Search Dark (parsed <mark> highlight spans & filter chips)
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
    );

    println!(
        "All 11 Shale screenshots rendered cleanly into {}",
        out_dir.display()
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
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
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        after_mount(&view, window, cx);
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
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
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
        "Captured {} ({}x{}, {} distinct sampled colors)",
        path.display(),
        img.width(),
        img.height(),
        distinct_rgb.len()
    );
}
