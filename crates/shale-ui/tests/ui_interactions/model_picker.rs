//! The model picker with a large catalogue. Work is counted, not timed.

use super::helpers::*;
use super::*;

const MODEL_COUNT: usize = 5_000;
/// Rows that fit into the list at its maximum height, with a few drawn past its end.
const MOST_ROWS_DRAWN: usize = 16;

fn providers_updated(state: &shale_ui::ShaleUiState, keys: &[ProviderKind]) -> CoreEvent {
    CoreEvent::ProvidersUpdated {
        providers: state.providers.clone(),
        configured_keys: keys.to_vec(),
        configured_provider_ids: Vec::new(),
        session_only_provider_ids: Vec::new(),
    }
}

fn models_updated(
    state: &shale_ui::ShaleUiState,
    indices: impl Iterator<Item = usize>,
) -> CoreEvent {
    let provider_id = state
        .providers
        .iter()
        .find(|config| config.kind == ProviderKind::OpenRouter)
        .map(|config| config.id);
    let template = shale_core::builtin_model_catalog().swap_remove(0);
    let models = indices
        .map(|index| shale_core::ModelInfo {
            id: format!("vendor/model-{index:04}"),
            display_name: format!("Model {index:04}"),
            provider_kind: ProviderKind::OpenRouter,
            ..template.clone()
        })
        .collect();
    CoreEvent::ModelsUpdated {
        provider_id,
        provider: ProviderKind::OpenRouter,
        models,
    }
}

/// OpenRouter is the only provider with a key, so its 5,000 models are the first group.
fn large_catalog_state() -> shale_ui::ShaleUiState {
    let mut state = shale_ui::ShaleUiState::default();
    let event = providers_updated(&state, &[ProviderKind::OpenRouter]);
    let _ = state.apply_core_event(event);
    let event = models_updated(&state, 0..MODEL_COUNT);
    let _ = state.apply_core_event(event);
    state
}

fn option_id(position: usize) -> gpui_kit::SharedString {
    format!("model-picker-option-{position}").into()
}

/// Positions of the models that have an element in the last frame.
fn drawn_options(window: &gpui_kit::Window) -> Vec<usize> {
    (0..MODEL_COUNT + 100)
        .filter(|position| window.try_find(option_id(*position)).is_some())
        .collect()
}

/// Asserts that the highlighted row lies fully inside the list.
fn assert_selected_in_view(
    view: &Entity<ShaleRootView>,
    window: &gpui_kit::Window,
    cx: &gpui_kit::App,
) {
    let selected = view.read(cx).state().model_picker_selected;
    let row = window.find(option_id(selected)).bounds();
    let list = window.find("model-picker-results").bounds();
    assert!(
        row.top() >= list.top() && row.bottom() <= list.bottom(),
        "row {selected} at {row:?} is outside the list at {list:?}"
    );
}

#[gpui_kit::test]
fn model_picker_builds_the_catalog_once_and_draws_only_visible_rows(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, large_catalog_state());
    let (builds, filters) = cx
        .update_window(handle.into(), |_, window, cx| {
            window.click("composer-model-picker", cx);
            window.render_frame(cx);
            let (builds, filters) = view.read(cx).state().model_picker_work();
            let drawn = drawn_options(window);
            assert_eq!(drawn.first(), Some(&0));
            assert!((8..=MOST_ROWS_DRAWN).contains(&drawn.len()), "{drawn:?}");

            for _ in 0..5 {
                window.press("down", cx);
                window.render_frame(cx);
            }
            assert_eq!(
                view.read(cx).state().model_picker_work(),
                (builds, filters),
                "moving and redrawing must neither build nor filter"
            );

            window.input("model-49", cx);
            (builds, filters)
        })
        .unwrap();
    // The input reports a change once the update that typed it has ended.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let (builds_after_typing, filters_after_typing) = view.read(cx).state().model_picker_work();
        assert_eq!(builds_after_typing, builds);
        assert!(filters_after_typing > filters);
        assert_eq!(
            view.read(cx).state().model_picker_matches("model-49").len(),
            100
        );
        assert_eq!(view.read(cx).state().model_picker_selected, 0);
        assert!(drawn_options(window).len() <= MOST_ROWS_DRAWN);
        assert_eq!(
            window.find(option_id(0)).label(),
            Some("Model 4900 · OpenRouter · Configured · Vision")
        );
        assert_eq!(
            window.find("model-picker-group-0").label(),
            Some("OpenRouter · Configured")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn model_picker_keys_reach_every_model_and_keep_it_in_view(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, large_catalog_state());
    cx.update_window(handle.into(), |_, window, cx| {
        window.click("composer-model-picker", cx);
        window.render_frame(cx);
        let last = view.read(cx).state().model_picker_matches("").len() - 1;
        assert!(last > MODEL_COUNT, "other providers follow OpenRouter");
        let press = |key: &str, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            window.press(key, cx);
            window.render_frame(cx);
            assert_selected_in_view(&view, window, cx);
            assert!(drawn_options(window).len() <= MOST_ROWS_DRAWN);
            view.read(cx).state().model_picker_selected
        };

        assert_eq!(press("pageup", window, cx), 0);
        let page = press("pagedown", window, cx);
        assert!((5..=11).contains(&page), "one page moved {page} models");
        assert_eq!(press("pagedown", window, cx), 2 * page);
        assert_eq!(press("pageup", window, cx), page);
        assert_eq!(press("end", window, cx), last);
        assert_eq!(press("pagedown", window, cx), last);
        // The arrow keys go round, as before.
        assert_eq!(press("down", window, cx), 0);
        assert!(
            window.find("model-picker-group-0").bounds().top()
                >= window.find("model-picker-results").bounds().top(),
            "the first model brings its heading into view"
        );
        assert_eq!(press("up", window, cx), last);
        assert_eq!(press("home", window, cx), 0);

        // Far down the list Enter picks the highlighted model.
        for _ in 0..3 {
            press("pagedown", window, cx);
        }
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_none());
        assert_eq!(
            view.read(cx).state().active_model_id,
            format!("vendor/model-{:04}", 3 * page)
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn model_picker_keeps_the_scroll_position_and_picks_the_clicked_row(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, large_catalog_state());
    cx.update_window(handle.into(), |_, window, cx| {
        window.click("composer-model-picker", cx);
        window.render_frame(cx);
        window.scroll(
            "model-picker-results",
            gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-36_000.))),
            cx,
        );
        window.render_frame(cx);
        let drawn = drawn_options(window);
        assert!(drawn[0] > 900, "the wheel scrolled the list: {drawn:?}");
        assert!(drawn.len() <= MOST_ROWS_DRAWN);
        window.render_frame(cx);
        assert_eq!(drawn_options(window), drawn, "a redraw keeps the position");

        let clicked = drawn[4];
        window.click(option_id(clicked), cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().active_model_id,
            format!("vendor/model-{clicked:04}")
        );

        // Opened again, or filtered, the list starts at the top.
        window.click("composer-model-picker", cx);
        window.render_frame(cx);
        assert_eq!(drawn_options(window)[0], 0);
        window.press("end", cx);
        window.render_frame(cx);
        window.input("model", cx);
    })
    .unwrap();
    // The input reports a change once the update that typed it has ended.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(drawn_options(window)[0], 0);
    })
    .unwrap();
}

#[gpui_kit::test]
fn model_picker_follows_the_highlighted_model_when_the_catalog_changes(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, large_catalog_state());
    cx.update_window(handle.into(), |_, window, cx| {
        window.click("composer-model-picker", cx);
        window.render_frame(cx);
        for _ in 0..4 {
            window.press("pagedown", cx);
            window.render_frame(cx);
        }
        let before = view.read(cx).state().model_picker_selected;
        let label = window.find(option_id(before)).label().map(str::to_owned);
        let top = window.find(option_id(before)).bounds().top();

        // A key for Anthropic puts its group above OpenRouter's.
        view.update(cx, |view, cx| {
            let event = providers_updated(
                view.state(),
                &[ProviderKind::Anthropic, ProviderKind::OpenRouter],
            );
            view.apply_core_event(event, window, cx);
        });
        window.render_frame(cx);
        let after = view.read(cx).state().model_picker_selected;
        assert!(after > before, "Anthropic's models come first now");
        assert_eq!(
            window.find(option_id(after)).label().map(str::to_owned),
            label
        );
        assert_eq!(window.find(option_id(after)).bounds().top(), top);
    })
    .unwrap();
}

/// The options inside the list box named "Models" in the accessibility tree of the last frame, as
/// `(label, position, set size, selected)`.
fn accessible_options(window: &gpui_kit::Window) -> Vec<(String, u64, u64, bool)> {
    let json = window.debug_a11y_tree_json().expect("accessibility tree");
    let tree: serde_json::Value = serde_json::from_str(&json).unwrap();
    let nodes = tree["nodes"].as_object().unwrap();
    let list = nodes
        .values()
        .find(|node| node["aria"]["role"] == "ListBox" && node["aria"]["label"] == "Models")
        .expect("the list box");
    list["children"]
        .as_array()
        .expect("options in the list box")
        .iter()
        .map(|child| &nodes[child.as_str().unwrap()]["aria"])
        // The headings between the options are in the list as well.
        .filter(|aria| aria["role"] == "ListBoxOption")
        .map(|aria| {
            (
                aria["label"].as_str().expect("label").to_owned(),
                aria["position_in_set"].as_u64().expect("position"),
                aria["size_of_set"].as_u64().expect("set size"),
                aria["selected"].as_bool().expect("selected state"),
            )
        })
        .collect()
}

#[gpui_kit::test]
fn model_picker_rows_reach_the_accessibility_tree(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, large_catalog_state());
    // GPUI builds the tree only while assistive technology is connected.
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-model-picker", cx);
        window.render_frame(cx);
        let total = view.read(cx).state().model_picker_matches("").len() as u64;
        let options = accessible_options(window);
        assert!(options.len() <= MOST_ROWS_DRAWN);
        assert_eq!(
            options[0],
            (
                "Model 0000 · OpenRouter · Configured · Vision".to_owned(),
                1,
                total,
                true
            )
        );
        assert_eq!(options[1].1, 2);
        assert!(!options[1].3);

        // The last model is announced as "n of n" although few rows exist.
        window.press("end", cx);
        window.render_frame(cx);
        let options = accessible_options(window);
        let selected: Vec<_> = options.iter().filter(|option| option.3).collect();
        assert_eq!(selected.len(), 1);
        assert_eq!((selected[0].1, selected[0].2), (total, total));
    })
    .unwrap();
}

#[gpui_kit::test]
fn model_picker_marks_the_nearest_model_when_the_marked_one_disappears(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, large_catalog_state());
    let (removed, model_before) = cx
        .update_window(handle.into(), |_, window, cx| {
            window.click("composer-model-picker", cx);
            window.render_frame(cx);
            for _ in 0..4 {
                window.press("pagedown", cx);
                window.render_frame(cx);
            }
            let removed = view.read(cx).state().model_picker_selected;
            // The user looks at another part of the list, so the mark is out of sight.
            window.scroll(
                "model-picker-results",
                gpui_kit::ScrollDelta::Pixels(point(px(0.), px(36_000.))),
                cx,
            );
            window.render_frame(cx);
            assert!(window.try_find(option_id(removed)).is_none());

            view.update(cx, |view, cx| {
                // The model above is one row away, the next one below is ten.
                let left =
                    (0..MODEL_COUNT).filter(|index| !(removed..removed + 10).contains(index));
                let event = models_updated(view.state(), left);
                view.apply_core_event(event, window, cx);
            });
            // The event itself may let a ready model stand in for the untouched default.
            let model_before = view.read(cx).state().active_model_id.clone();
            // The new mark was not on screen yet. GPUI draws it before it handles the key, but
            // the user has not seen that frame.
            window.press("enter", cx);
            (removed, model_before)
        })
        .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_some());
        assert_eq!(view.read(cx).state().active_model_id, model_before);
        assert_eq!(view.read(cx).state().model_picker_selected, removed - 1);
        assert_selected_in_view(&view, window, cx);

        window.simulate_next_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_none());
        assert_eq!(
            view.read(cx).state().active_model_id,
            format!("vendor/model-{:04}", removed - 1)
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn model_picker_scrolls_to_the_new_row_when_the_list_changes_before_a_frame(
    cx: &mut TestAppContext,
) {
    let (handle, view, _) = mount_window(cx, large_catalog_state());
    cx.update_window(handle.into(), |_, window, cx| {
        window.click("composer-model-picker", cx);
        window.render_frame(cx);
        for _ in 0..4 {
            window.press("pagedown", cx);
            window.render_frame(cx);
        }
        let last_drawn = view.read(cx).state().model_picker_selected;
        // The scroll for this key is still waiting when Anthropic's group moves to the top.
        // `press` would draw a frame after the key.
        window.dispatch_keystroke(gpui_kit::Keystroke::parse("pagedown").unwrap(), cx);
        let before = view.read(cx).state().model_picker_selected;
        view.update(cx, |view, cx| {
            let event = providers_updated(
                view.state(),
                &[ProviderKind::Anthropic, ProviderKind::OpenRouter],
            );
            view.apply_core_event(event, window, cx);
        });
        window.render_frame(cx);
        assert!(before > last_drawn, "the key moved the mark");
        assert!(view.read(cx).state().model_picker_selected > before);
        assert_selected_in_view(&view, window, cx);
    })
    .unwrap();
}

#[gpui_kit::test]
fn home_and_end_move_the_text_cursor_when_no_model_matches(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, large_catalog_state());
    // The input reports a change once the update that typed it has ended.
    for (key, text) in [(None, "zzz"), (Some("home"), "a"), (Some("end"), "b")] {
        cx.update_window(handle.into(), |_, window, cx| {
            if let Some(key) = key {
                window.press(key, cx);
            } else {
                window.click("composer-model-picker", cx);
            }
            window.render_frame(cx);
            window.input(text, cx);
        })
        .unwrap();
    }
    assert_eq!(
        cx.read(|cx| view.read(cx).state().model_picker_query.clone()),
        "azzzb"
    );
}
