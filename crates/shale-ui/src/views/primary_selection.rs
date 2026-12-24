//! PRIMARY selection of X11 and Wayland: selected text is offered to other apps, and the
//! middle mouse button pastes into the text field under the pointer.
//!
//! gpui-kit's inputs do neither, so this listens for the whole window instead of wrapping
//! every field. On other systems only the tests build this module, with a stand-in for the
//! system's selection.

use gpui_kit::base::TextSelection;
use gpui_kit::base::input::{InputBaseState, InputModeKind};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::AnyInputState;
use gpui_kit::{
    App, ClipboardItem, Context, DispatchPhase, Entity, Global, IntoElement, MouseButton,
    MouseDownEvent, MouseUpEvent, Pixels, Point, Styled as _, Subscription, WeakEntity, Window,
    canvas,
};

use super::ShaleRootView;

/// Frames to wait for the field under the pointer to take focus. The press moves the focus,
/// the next frame draws the field and registers it with the window, and the one after that
/// can see it.
const FOCUS_FRAMES: u8 = 2;

/// Text that Shale offered last, so that typing does not offer an old selection again and
/// take PRIMARY away from another app.
struct LastOffered(String);

impl Global for LastOffered {}

/// Invisible element that watches the mouse in the whole window. It works in the capture
/// phase because overlays keep events from the elements behind them, and defers the work
/// until the pressed element has reacted.
pub(super) fn mouse_listeners(cx: &Context<ShaleRootView>) -> impl IntoElement + use<> {
    let view = cx.weak_entity();
    canvas(
        |_, _, _| (),
        move |_, (), window, _| {
            window.on_mouse_event(|event: &MouseUpEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    window.defer(cx, |window, cx| offer_selection(true, window, cx));
                }
            });
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Middle {
                    let view = view.clone();
                    let position = event.position;
                    window.defer(cx, move |window, cx| {
                        paste_at(view, position, FOCUS_FRAMES, window, cx);
                    });
                }
            });
        },
    )
    .absolute()
    .size_0()
}

/// Offers text selected with the keyboard, such as with Shift and the arrow keys.
pub(super) fn publish_after_keystrokes(
    window: &Window,
    cx: &mut Context<ShaleRootView>,
) -> Subscription {
    let own_window = window.window_handle();
    cx.observe_keystrokes(move |_, _, window, cx| {
        if window.window_handle() == own_window {
            window.defer(cx, |window, cx| offer_selection(false, window, cx));
        }
    })
}

/// Writes the selected text to PRIMARY. Without `even_if_unchanged`, only when it differs
/// from the text offered last. An empty selection leaves PRIMARY alone, as usual on Linux.
fn offer_selection(even_if_unchanged: bool, window: &mut Window, cx: &mut App) {
    let Some(text) = selected_text(window, cx).filter(|text| !text.is_empty()) else {
        return;
    };
    let unchanged = cx
        .try_global::<LastOffered>()
        .is_some_and(|last| last.0 == text);
    if unchanged && !even_if_unchanged {
        return;
    }
    write_primary(ClipboardItem::new_string(text.clone()), cx);
    cx.set_global(LastOffered(text));
}

fn selected_text(window: &mut Window, cx: &mut App) -> Option<String> {
    let in_field = match window.focused_input(cx) {
        Some(AnyInputState::Input(state)) => selected_in_field(&state, cx),
        Some(AnyInputState::Textarea(state)) => selected_in_field(&state, cx),
        _ => None,
    };
    in_field.or_else(|| {
        TextSelection::has_selection(window, cx).then(|| TextSelection::selected_text(window, cx))
    })
}

fn selected_in_field<M: InputModeKind>(
    state: &Entity<InputBaseState<M>>,
    cx: &App,
) -> Option<String> {
    let state = state.read(cx);
    // A masked field holds a key or password, which copying does not give away either.
    (!state.presentation().is_masked() && !state.selected_range().is_empty())
        .then(|| state.selected_value().to_string())
}

fn paste_at(
    view: WeakEntity<ShaleRootView>,
    position: Point<Pixels>,
    frames_left: u8,
    window: &mut Window,
    cx: &mut App,
) {
    let pasted = match window.focused_input(cx) {
        Some(AnyInputState::Input(state)) => paste_into(&view, &state, position, window, cx),
        Some(AnyInputState::Textarea(state)) => paste_into(&view, &state, position, window, cx),
        _ => false,
    };
    if !pasted && frames_left > 0 {
        window.on_next_frame(move |window, cx| {
            paste_at(view, position, frames_left - 1, window, cx);
        });
    }
}

/// Pastes PRIMARY into `state` where the pointer is. Returns `false` if it is elsewhere.
fn paste_into<M: InputModeKind>(
    view: &WeakEntity<ShaleRootView>,
    state: &Entity<InputBaseState<M>>,
    position: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    if !state.read(cx).input_bounds().contains(&position) {
        return false;
    }
    if !state.read(cx).is_editable() {
        return true;
    }
    let Some(item) = read_primary(cx) else {
        return true;
    };
    // The composer turns long text into an attachment, like for a normal paste.
    let taken_by_composer = view
        .update(cx, |view, cx| {
            view.composer_input.entity_id() == state.entity_id()
                && view.handle_composer_paste(&item, window, cx)
        })
        .unwrap_or(false);
    if taken_by_composer {
        return true;
    }
    let Some(mut text) = item.text().filter(|text| !text.is_empty()) else {
        return true;
    };
    state.update(cx, |state, cx| {
        if !state.presentation().is_multi_line() {
            text = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
        }
        let (offset, _) = state.index_for_mouse_position(position);
        state.set_selected_range(offset..offset, cx);
        state.insert(text, window, cx);
    });
    true
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn write_primary(item: ClipboardItem, cx: &mut App) {
    cx.write_to_primary(item);
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn read_primary(cx: &App) -> Option<ClipboardItem> {
    cx.read_from_primary()
}

#[cfg(all(test, not(any(target_os = "linux", target_os = "freebsd"))))]
struct TestPrimary(ClipboardItem);

#[cfg(all(test, not(any(target_os = "linux", target_os = "freebsd"))))]
impl Global for TestPrimary {}

#[cfg(all(test, not(any(target_os = "linux", target_os = "freebsd"))))]
fn write_primary(item: ClipboardItem, cx: &mut App) {
    cx.set_global(TestPrimary(item));
}

#[cfg(all(test, not(any(target_os = "linux", target_os = "freebsd"))))]
fn read_primary(cx: &App) -> Option<ClipboardItem> {
    cx.try_global::<TestPrimary>()
        .map(|primary| primary.0.clone())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::component::Root;
    use gpui_kit::test::{ClickOptions, TestWindowExt as _};
    use gpui_kit::{AppContext as _, TestAppContext, WindowHandle, px, size};

    use super::*;
    use crate::ShaleUiState;

    fn mount(cx: &mut TestAppContext) -> (WindowHandle<Root>, Entity<ShaleRootView>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::register_keybindings(cx);
        });
        let mut content = None;
        let handle = cx.open_window(size(px(1440.), px(900.)), |window, cx| {
            let view = cx.new(|cx| {
                ShaleRootView::with_state(ShaleUiState::default(), Arc::new(|_| {}), window, cx)
            });
            content = Some(view.clone());
            Root::new(view, window, cx)
        });
        (handle, content.expect("root view"))
    }

    fn primary_text(cx: &App) -> Option<String> {
        read_primary(cx).and_then(|item| item.text())
    }

    #[gpui_kit::test]
    fn selecting_offers_text_and_typing_does_not_take_primary_back(cx: &mut TestAppContext) {
        let (window, view) = mount(cx);
        let composer = view.read_with(cx, |view, _| view.composer_input.clone());
        cx.update_window(window.into(), |_, window, cx| {
            composer.update(cx, |state, cx| {
                state.set_value("hello world", window, cx);
                state.focus(window, cx);
            });
            window.render_frame(cx);
            let bounds = composer.read(cx).input_bounds();
            let middle = bounds.origin.y + px(10.);
            window.drag(
                gpui_kit::point(bounds.left() + px(1.), middle),
                gpui_kit::point(bounds.right() - px(2.), middle),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(primary_text(cx).as_deref(), Some("hello world"));
            // Another app selects something while the text here stays selected.
            write_primary(ClipboardItem::new_string("other app".into()), cx);
        });

        cx.simulate_keystrokes(window.into(), "f5");
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(primary_text(cx).as_deref(), Some("other app")));

        // A selection changed with the keyboard is offered again.
        cx.simulate_keystrokes(window.into(), "shift-left");
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(primary_text(cx).as_deref(), Some("hello worl")));
    }

    #[gpui_kit::test]
    fn masked_fields_are_not_offered(cx: &mut TestAppContext) {
        let (window, view) = mount(cx);
        let search = view.read_with(cx, |view, _| view.sidebar_search_input.clone());
        cx.update_window(window.into(), |_, window, cx| {
            search.update(cx, |state, cx| {
                state.set_value("secret", window, cx);
                state.set_masked(true, window, cx);
                state.focus(window, cx);
                state.set_selected_range(0..6, cx);
            });
            window.render_frame(cx);
            offer_selection(true, window, cx);
            assert_eq!(primary_text(cx), None);

            search.update(cx, |state, cx| state.set_masked(false, window, cx));
            offer_selection(true, window, cx);
            assert_eq!(primary_text(cx).as_deref(), Some("secret"));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn middle_button_pastes_at_the_pointer(cx: &mut TestAppContext) {
        let (window, view) = mount(cx);
        let (composer, search) = view.read_with(cx, |view, _| {
            (
                view.composer_input.clone(),
                view.sidebar_search_input.clone(),
            )
        });
        cx.update_window(window.into(), |_, window, cx| {
            write_primary(ClipboardItem::new_string("one\ntwo ".into()), cx);
            search.update(cx, |state, cx| {
                state.set_value("three", window, cx);
                state.focus(window, cx);
                state.set_selected_range(0..5, cx);
            });
            window.render_frame(cx);
            let field = search.read(cx).input_bounds();
            let root = window.find("shale-root").bounds();
            window.click_with_options(
                "shale-root",
                ClickOptions::new()
                    .with_button(MouseButton::Middle)
                    .with_offset(
                        gpui_kit::point(field.left() + px(1.), field.center().y) - root.origin,
                    ),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        // The selected text stays, and the line break becomes a space in a one-line field.
        search.read_with(cx, |state, _| assert_eq!(state.value(), "one two three"));
        composer.read_with(cx, |state, _| assert_eq!(state.value(), ""));

        // Away from the text fields nothing is pasted.
        cx.update_window(window.into(), |_, window, cx| {
            window.click_with_options(
                "shale-root",
                ClickOptions::new().with_button(MouseButton::Middle),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
        search.read_with(cx, |state, _| assert_eq!(state.value(), "one two three"));
        composer.read_with(cx, |state, _| assert_eq!(state.value(), ""));
    }
}
