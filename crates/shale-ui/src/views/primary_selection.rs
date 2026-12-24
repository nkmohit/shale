//! PRIMARY selection of X11 and Wayland: selected text is offered to other apps, and the
//! middle mouse button pastes into the text field under the pointer.
//!
//! gpui-kit's inputs do neither, so this listens for the whole window instead of wrapping
//! every field. On other systems only the tests build this module, with a stand-in for the
//! system's selection.

use std::ops::Range;

use gpui_kit::base::TextSelection;
use gpui_kit::base::input::{InputBaseState, InputModeKind};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::AnyInputState;
use gpui_kit::{
    App, ClipboardItem, Context, DispatchPhase, Entity, EntityId, Global, IntoElement, MouseButton,
    MouseDownEvent, MouseUpEvent, Pixels, Point, Styled as _, Subscription, WeakEntity, Window,
    canvas,
};

use super::ShaleRootView;

/// Frames to wait for the field under the pointer to take focus. The press moves the focus,
/// the next frame draws the field and registers it with the window, and the one after that
/// can see it.
const FOCUS_FRAMES: u8 = 2;

/// What is selected in a window: a range in the focused text field, and text in messages.
#[derive(Clone, PartialEq)]
struct Selection {
    field: Option<(EntityId, Range<usize>)>,
    message_text: Option<String>,
}

/// A left press in progress. Only a press that makes or changes a selection offers it. A click
/// on a button leaves the selection of the focused field alone, and offering that one again
/// would take PRIMARY away from another app.
struct LeftPress {
    position: Point<Pixels>,
    before: Selection,
    /// The selection differed from `before` at some point, so selecting the same text again
    /// counts as well: the press first clears it.
    changed: bool,
}

/// The [`LeftPress`] of the only mouse pointer.
struct CurrentPress(Option<LeftPress>);

impl Global for CurrentPress {}

/// The selection before the current keystroke took effect.
struct BeforeKeystroke(Option<Selection>);

impl Global for BeforeKeystroke {}

/// Invisible element that watches the mouse in the whole window. It works in the capture
/// phase because overlays keep events from the elements behind them, and defers the work
/// until the pressed element has reacted.
pub(super) fn mouse_listeners(cx: &Context<ShaleRootView>) -> impl IntoElement + use<> {
    let view = cx.weak_entity();
    canvas(
        |_, _, _| (),
        move |_, (), window, _| {
            window.on_mouse_event(|event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    let before = current_selection(window, cx);
                    cx.set_global(CurrentPress(Some(LeftPress {
                        position: event.position,
                        before,
                        changed: false,
                    })));
                    window.defer(cx, note_change_by_press);
                }
            });
            window.on_mouse_event(|event: &MouseUpEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    window.defer(cx, offer_after_press);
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
) -> [Subscription; 2] {
    let own_window = window.window_handle();
    let before = cx.intercept_keystrokes(move |_, window, cx| {
        if window.window_handle() == own_window {
            let selection = current_selection(window, cx);
            cx.set_global(BeforeKeystroke(Some(selection)));
        }
    });
    let after = cx.observe_keystrokes(move |_, _, window, cx| {
        if window.window_handle() == own_window {
            window.defer(cx, offer_after_keystroke);
        }
    });
    [before, after]
}

/// Records whether the press in progress has changed the selection so far.
fn note_change_by_press(window: &mut Window, cx: &mut App) {
    let Some(before) = cx
        .try_global::<CurrentPress>()
        .and_then(|press| press.0.as_ref())
        .filter(|press| !press.changed)
        .map(|press| press.before.clone())
    else {
        return;
    };
    if current_selection(window, cx) != before
        && let Some(press) = cx.global_mut::<CurrentPress>().0.as_mut()
    {
        press.changed = true;
    }
}

fn offer_after_press(window: &mut Window, cx: &mut App) {
    note_change_by_press(window, cx);
    let Some(press) = cx
        .try_global::<CurrentPress>()
        .is_some()
        .then(|| cx.global_mut::<CurrentPress>().0.take())
        .flatten()
    else {
        return;
    };
    if press.changed {
        offer_selection(&press.before, Some(press.position), window, cx);
    }
}

fn offer_after_keystroke(window: &mut Window, cx: &mut App) {
    let Some(before) = cx
        .try_global::<BeforeKeystroke>()
        .is_some()
        .then(|| cx.global_mut::<BeforeKeystroke>().0.take())
        .flatten()
    else {
        return;
    };
    if current_selection(window, cx) != before {
        offer_selection(&before, None, window, cx);
    }
}

/// Writes the selected text to PRIMARY after a press or keystroke that changed the selection.
///
/// A field that only took the focus, such as with Tab, may still hold an old selection, or one
/// that Shale made. It is offered only if the field had the focus `before` as well, or if the
/// press was on it. An empty selection leaves PRIMARY alone, as usual on Linux.
fn offer_selection(
    before: &Selection,
    pressed_at: Option<Point<Pixels>>,
    window: &mut Window,
    cx: &mut App,
) {
    let now = current_selection(window, cx);
    if let Some((id, _)) = now.field.filter(|(_, range)| !range.is_empty()) {
        let had_focus = before.field.as_ref().is_some_and(|field| field.0 == id);
        let text = match window.focused_input(cx) {
            Some(AnyInputState::Input(state)) => {
                selected_by_user(&state, had_focus, pressed_at, cx)
            }
            Some(AnyInputState::Textarea(state)) => {
                selected_by_user(&state, had_focus, pressed_at, cx)
            }
            _ => None,
        };
        if let Some(text) = text {
            write_primary(ClipboardItem::new_string(text), cx);
        }
    } else if now.message_text != before.message_text
        && let Some(text) = now.message_text
    {
        write_primary(ClipboardItem::new_string(text), cx);
    }
}

fn current_selection(window: &mut Window, cx: &mut App) -> Selection {
    let field = match window.focused_input(cx) {
        Some(AnyInputState::Input(state)) => {
            Some((state.entity_id(), state.read(cx).selected_range()))
        }
        Some(AnyInputState::Textarea(state)) => {
            Some((state.entity_id(), state.read(cx).selected_range()))
        }
        _ => None,
    };
    let message_text = TextSelection::has_selection(window, cx)
        .then(|| TextSelection::selected_text(window, cx))
        .filter(|text| !text.is_empty());
    Selection {
        field,
        message_text,
    }
}

fn selected_by_user<M: InputModeKind>(
    state: &Entity<InputBaseState<M>>,
    had_focus: bool,
    pressed_at: Option<Point<Pixels>>,
    cx: &App,
) -> Option<String> {
    let pressed =
        pressed_at.is_some_and(|position| state.read(cx).input_bounds().contains(&position));
    (had_focus || pressed)
        .then(|| selected_in_field(state, cx))
        .flatten()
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
    use gpui_kit::{
        AppContext as _, Modifiers, TestAppContext, VisualTestContext, WindowHandle, px, size,
    };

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

    /// Selects the first line of the composer with the mouse. Like on a real system, the app
    /// finishes its work after every event.
    fn drag_over_composer(
        window: WindowHandle<Root>,
        view: &Entity<ShaleRootView>,
        cx: &mut TestAppContext,
    ) {
        let bounds = view.read_with(cx, |view, cx| view.composer_input.read(cx).input_bounds());
        let middle = bounds.origin.y + px(10.);
        let start = gpui_kit::point(bounds.left() + px(1.), middle);
        let end = gpui_kit::point(bounds.right() - px(2.), middle);
        let none = Modifiers::default();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.simulate_mouse_move(start, None, none);
        cx.simulate_mouse_down(start, MouseButton::Left, none);
        cx.simulate_mouse_move(end, MouseButton::Left, none);
        cx.simulate_mouse_up(end, MouseButton::Left, none);
    }

    #[gpui_kit::test]
    fn only_a_new_selection_is_offered_not_an_old_one(cx: &mut TestAppContext) {
        let (window, view) = mount(cx);
        let (composer, search) = view.read_with(cx, |view, _| {
            (
                view.composer_input.clone(),
                view.sidebar_search_input.clone(),
            )
        });
        cx.update_window(window.into(), |_, window, cx| {
            search.update(cx, |state, cx| {
                state.set_value("old", window, cx);
                state.set_selected_range(0..3, cx);
            });
            composer.update(cx, |state, cx| {
                state.set_value("hello world", window, cx);
                state.focus(window, cx);
            });
            window.render_frame(cx);
            window.render_frame(cx);
        })
        .unwrap();
        drag_over_composer(window, &view, cx);
        cx.update(|cx| {
            assert_eq!(primary_text(cx).as_deref(), Some("hello world"));
            write_primary(ClipboardItem::new_string("other app".into()), cx);
        });

        // The button leaves the focus and the selection in the composer.
        cx.update_window(window.into(), |_, window, cx| {
            window.click("toggle-theme", cx);
        })
        .unwrap();
        cx.run_until_parked();
        composer.read_with(cx, |state, _| assert_eq!(state.selected_range(), 0..11));
        cx.update(|cx| assert_eq!(primary_text(cx).as_deref(), Some("other app")));

        // A field that takes the focus with an old selection does not offer it either.
        cx.update_window(window.into(), |_, window, cx| {
            let before = current_selection(window, cx);
            search.update(cx, |state, cx| state.focus(window, cx));
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(selected_in_field(&search, cx).is_some());
            let focused = current_selection(window, cx).field;
            assert_eq!(focused, Some((search.entity_id(), 0..3)));
            offer_selection(&before, None, window, cx);
            assert_eq!(primary_text(cx).as_deref(), Some("other app"));
            composer.update(cx, |state, cx| {
                state.focus(window, cx);
                state.set_selected_range(0..11, cx);
            });
            window.render_frame(cx);
            window.render_frame(cx);
            let focused = current_selection(window, cx).field;
            assert_eq!(focused, Some((composer.entity_id(), 0..11)));
        })
        .unwrap();

        // Selecting the same text again is a new selection.
        drag_over_composer(window, &view, cx);
        composer.read_with(cx, |state, _| assert_eq!(state.selected_range(), 0..11));
        cx.update(|cx| assert_eq!(primary_text(cx).as_deref(), Some("hello world")));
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
            let before = Selection {
                field: Some((search.entity_id(), 0..0)),
                message_text: None,
            };
            offer_selection(&before, None, window, cx);
            assert_eq!(primary_text(cx), None);

            search.update(cx, |state, cx| state.set_masked(false, window, cx));
            offer_selection(&before, None, window, cx);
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
