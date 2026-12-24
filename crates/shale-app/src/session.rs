//! Remembers the place and the chat of the last used window between launches.
//!
//! Shale reopens one window. With several windows open, the one that was active
//! last is the one remembered. The standalone Quick Ask window never is.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use gpui_kit::{
    App, Bounds, DisplayId, Entity, Pixels, PlatformDisplay, Window, WindowBounds, WindowId, point,
    px, size,
};
use shale_app::engine::{
    ChatRestoreMark, InitialConversation, persisted_restore_last_conversation,
};
use shale_core::session::{
    LastChat, ReopenedWindow, Screen, ScreenRect, SessionState, WindowMode, WindowPlacement,
};
use shale_store::Store;
use shale_ui::{ShaleRootView, ShaleUiState};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Setting that holds the [`SessionState`]. Local to this device.
const SESSION_SETTING_KEY: &str = "ui.session.v1";

/// How long a window must stay unchanged before its state is saved. Long enough
/// that dragging or an animated zoom counts as one change.
const SAVE_PAUSE: Duration = Duration::from_millis(500);

struct Recorded {
    /// Window whose changes are recorded: the one that was active last.
    last_used: Option<WindowId>,
    session: SessionState,
    saved: SessionState,
}

/// Holds the current [`SessionState`] in memory and writes it to the store.
pub(crate) struct SessionRecorder {
    /// Weak, because shutdown waits until every other user has released the store.
    store: Weak<Store>,
    recorded: Mutex<Recorded>,
    /// Held while writing, so that a slow save never lands after a newer one.
    writing: Mutex<()>,
    chat_restore_mark: Arc<ChatRestoreMark>,
    skipped_last_chat: AtomicBool,
    keep_as_saved: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SessionRecorder {
    /// Reads the session of the last launch. An unreadable one counts as none.
    pub(crate) fn load(store: &Arc<Store>) -> Arc<Self> {
        let session = store
            .get_setting_json::<SessionState>(SESSION_SETTING_KEY)
            .unwrap_or_else(|err| {
                tracing::warn!(error = %err, "failed to load the last window session");
                None
            })
            .unwrap_or_default();
        Arc::new(Self {
            store: Arc::downgrade(store),
            recorded: Mutex::new(Recorded {
                last_used: None,
                saved: session.clone(),
                session,
            }),
            writing: Mutex::new(()),
            chat_restore_mark: ChatRestoreMark::new(store),
            skipped_last_chat: AtomicBool::new(false),
            keep_as_saved: AtomicBool::new(false),
        })
    }

    pub(crate) fn window_placement(&self) -> Option<WindowPlacement> {
        lock(&self.recorded).session.window.clone()
    }

    pub(crate) fn chat_restore_mark(&self) -> Arc<ChatRestoreMark> {
        Arc::clone(&self.chat_restore_mark)
    }

    /// Whether [`Self::initial_conversation`] left out a chat that may crash Shale.
    pub(crate) fn skipped_last_chat(&self) -> bool {
        self.skipped_last_chat.load(Ordering::Relaxed)
    }

    /// Chat to open at launch, following the user's preference. Opens none if the last
    /// launch ended while it was opening one.
    pub(crate) fn initial_conversation(&self) -> InitialConversation {
        let restore = self
            .store
            .upgrade()
            .is_none_or(|store| persisted_restore_last_conversation(&store));
        let interrupted = self.chat_restore_mark.left_by_last_launch();
        if !restore {
            return InitialConversation::NewChat;
        }
        let mut recorded = lock(&self.recorded);
        if interrupted {
            self.skipped_last_chat.store(true, Ordering::Relaxed);
            // Forget the chat, or it would be opened at the launch after this one.
            recorded.session.last_chat = LastChat::NewChat;
        }
        match recorded.session.last_chat {
            LastChat::Unknown => InitialConversation::First,
            LastChat::NewChat => InitialConversation::NewChat,
            LastChat::Open(id) => InitialConversation::Saved(id),
        }
    }

    /// Makes `window` the one whose changes are recorded.
    fn mark_last_used(&self, window: WindowId) {
        lock(&self.recorded).last_used = Some(window);
    }

    /// Records changes of `window`, or ignores them if another one was used later.
    fn record(&self, window: WindowId, placement: Option<WindowPlacement>, chat: Option<LastChat>) {
        let mut recorded = lock(&self.recorded);
        if recorded.last_used != Some(window) {
            return;
        }
        if let Some(placement) = placement {
            recorded.session.window = Some(placement);
        }
        if let Some(chat) = chat {
            recorded.session.last_chat = chat;
        }
    }

    /// Notes that the chat of this launch, or the empty one in its place, was drawn.
    /// Blocks on SQLite.
    fn chat_was_drawn(&self) {
        // First store that a skipped chat is no longer the last one.
        self.save();
        self.chat_restore_mark.clear();
    }

    /// Leaves everything as stored when Shale shuts down after its UI has crashed.
    pub(crate) fn keep_as_saved(&self) {
        self.keep_as_saved.store(true, Ordering::Relaxed);
    }

    /// Writes what is still unsaved as Shale quits. Blocks on SQLite.
    pub(crate) fn save_at_quit(&self) {
        if self.keep_as_saved.load(Ordering::Relaxed) {
            return;
        }
        self.save();
        self.chat_restore_mark.clear_at_quit();
    }

    /// Writes the session if it changed since the last write. Blocks on SQLite.
    pub(crate) fn save(&self) {
        let _writing = lock(&self.writing);
        let session = {
            let recorded = lock(&self.recorded);
            if recorded.session == recorded.saved {
                return;
            }
            recorded.session.clone()
        };
        let Some(store) = self.store.upgrade() else {
            return;
        };
        match store.set_setting_json(SESSION_SETTING_KEY, &session) {
            Ok(()) => lock(&self.recorded).saved = session,
            Err(err) => tracing::warn!(error = %err, "failed to save the window session"),
        }
    }
}

/// Prepares a primary window's state for the chat the engine will load.
pub(crate) fn expect_initial_conversation(state: &mut ShaleUiState, initial: InitialConversation) {
    match initial {
        InitialConversation::First => state.accept_initial_conversation = true,
        // Waiting for this exact chat keeps the window on an empty new chat if it
        // was deleted, instead of adopting the next chat another window opens.
        InitialConversation::Saved(id) => {
            state.pending_conversation_id = Some(id);
            state.initial_conversation_id = Some(id);
        }
        InitialConversation::NewChat => {}
    }
}

/// The chat `state` shows, or `None` while that is not settled yet.
fn shown_chat(state: &ShaleUiState) -> Option<LastChat> {
    if let Some(id) = state.active_conversation_id() {
        return Some(LastChat::Open(id));
    }
    let settled = state.conversations_loaded
        && !state.accept_initial_conversation
        && state.pending_conversation_id.is_none();
    settled.then_some(LastChat::NewChat)
}

fn to_screen_rect(bounds: Bounds<Pixels>) -> ScreenRect {
    ScreenRect {
        x: bounds.origin.x.into(),
        y: bounds.origin.y.into(),
        width: bounds.size.width.into(),
        height: bounds.size.height.into(),
    }
}

fn screen_id(display: &dyn PlatformDisplay) -> Option<String> {
    display.uuid().ok().map(|uuid| uuid.to_string())
}

/// The usable area of a screen, or `None` if `compositor` reports it in another unit
/// than window sizes.
///
/// On Wayland, GPUI divides the size of the panel by the scale rounded up to a whole
/// number and ignores rotation. A 1920x1080 screen at 150% has room for 1280x720, but
/// is reported as 960x540.
fn usable_area(visible_bounds: Bounds<Pixels>, compositor: &str) -> Option<ScreenRect> {
    (compositor != "Wayland").then(|| to_screen_rect(visible_bounds))
}

/// Returns where to open a window saved as `placement`, or `None` when the
/// default place should be used.
pub(crate) fn restored_window_bounds(
    placement: &WindowPlacement,
    min_size: (f32, f32),
    cx: &App,
) -> Option<(DisplayId, WindowBounds)> {
    let displays = cx.displays();
    let screens: Vec<Screen> = displays
        .iter()
        .map(|display| Screen {
            id: screen_id(display.as_ref()),
            usable: usable_area(display.visible_bounds(), cx.compositor_name()),
        })
        .collect();
    let primary_id = cx.primary_display().map(|display| display.id());
    let primary = displays
        .iter()
        .position(|display| Some(display.id()) == primary_id)
        .unwrap_or(0);

    let (index, rect) = placement.fit(&screens, primary, min_size)?;
    let bounds = Bounds::new(
        point(px(rect.x), px(rect.y)),
        size(px(rect.width), px(rect.height)),
    );
    let window_bounds = match placement.mode {
        WindowMode::Normal => WindowBounds::Windowed(bounds),
        // macOS toggles between zoomed and normal, so zooming a window that
        // already fills the screen could shrink it.
        WindowMode::Maximized
            if cfg!(target_os = "macos") && screens[index].usable == Some(rect) =>
        {
            WindowBounds::Windowed(bounds)
        }
        WindowMode::Maximized => WindowBounds::Maximized(bounds),
        WindowMode::FullScreen => WindowBounds::Fullscreen(bounds),
    };
    Some((displays[index].id(), window_bounds))
}

/// Reads the current placement of `window`.
///
/// `normal_bounds` are its last bounds while it was neither maximized nor
/// full-screen. They are used in those modes because not every platform reports
/// them: macOS and X11 give the enlarged bounds of a maximized window.
fn current_placement(window: &Window, normal_bounds: ScreenRect, cx: &App) -> WindowPlacement {
    let reported = window.window_bounds();
    // X11 reports a full-screen window as `Windowed`, macOS a zoomed one.
    let mode = if window.is_fullscreen() || matches!(reported, WindowBounds::Fullscreen(_)) {
        WindowMode::FullScreen
    } else if window.is_maximized() || matches!(reported, WindowBounds::Maximized(_)) {
        WindowMode::Maximized
    } else {
        WindowMode::Normal
    };
    WindowPlacement {
        mode,
        normal_bounds: if mode == WindowMode::Normal {
            to_screen_rect(reported.get_bounds())
        } else {
            normal_bounds
        },
        screen_id: window
            .display(cx)
            .and_then(|display| screen_id(display.as_ref())),
    }
}

/// What is known about the bounds of a tracked window.
struct TrackedBounds {
    /// Updated only after a pause: an animated zoom passes through sizes that are
    /// not reported as maximized, but that the user never chose.
    normal: Cell<ScreenRect>,
    /// `None` for a window that was not restored.
    reopened: RefCell<Option<ReopenedWindow>>,
}

impl TrackedBounds {
    /// Returns the placement of `window` to remember.
    fn placement(&self, window: &Window, cx: &App) -> WindowPlacement {
        let current = current_placement(window, self.normal.get(), cx);
        match &*self.reopened.borrow() {
            Some(reopened) => reopened.chosen_by_user(current),
            None => current,
        }
    }

    /// Like [`Self::placement`], for a window that did not change for a while.
    fn settled_placement(&self, window: &Window, cx: &App) -> WindowPlacement {
        let current = current_placement(window, self.normal.get(), cx);
        self.normal.set(current.normal_bounds);
        if let Some(reopened) = &mut *self.reopened.borrow_mut() {
            reopened.settle(&current);
        }
        self.placement(window, cx)
    }
}

/// Clears the mark of the startup chat once `window` has drawn what it shows now.
fn clear_restore_mark_when_drawn(recorder: &Arc<SessionRecorder>, window: &Window) {
    let recorder = Arc::clone(recorder);
    // The first callback runs just before the frame with the chat is drawn, the second
    // one after it.
    window.on_next_frame(move |window, _| {
        window.on_next_frame(move |_, cx| {
            cx.background_executor()
                .spawn(async move { recorder.chat_was_drawn() })
                .detach();
        });
    });
}

/// Records the place and chat of a window from now on.
///
/// `opened_with` are the normal bounds the window was opened with, and `restored` is
/// the saved placement they were made from. Call this from the window's build closure,
/// like `HotkeyWindowRouter::register`.
pub(crate) fn track_window(
    recorder: &Arc<SessionRecorder>,
    view: &Entity<ShaleRootView>,
    opened_with: Bounds<Pixels>,
    restored: Option<WindowPlacement>,
    ui_stop: CancellationToken,
    window: &mut Window,
    cx: &mut App,
) {
    let handle = window.window_handle();
    let window_id = handle.window_id();
    recorder.mark_last_used(window_id);

    // Changes reach the recorder at once, so that quitting saves the latest state.
    // Only the write waits for a pause. One queued wakeup covers any number of
    // changes, and the channel closes together with the window.
    let (changed_tx, mut changed_rx) = mpsc::channel::<()>(1);
    let opened = to_screen_rect(opened_with);
    let opened_on = window
        .display(cx)
        .and_then(|display| screen_id(display.as_ref()));
    let tracked_bounds = Rc::new(TrackedBounds {
        normal: Cell::new(opened),
        reopened: RefCell::new(
            restored.and_then(|saved| ReopenedWindow::new(saved, opened, opened_on)),
        ),
    });

    view.update(cx, |_, cx| {
        let bounds_recorder = Arc::clone(recorder);
        let bounds_changed = changed_tx.clone();
        let observed_bounds = Rc::clone(&tracked_bounds);
        cx.observe_window_bounds(window, move |_, window, cx| {
            let placement = observed_bounds.placement(window, cx);
            bounds_recorder.record(window_id, Some(placement), None);
            let _ = bounds_changed.try_send(());
        })
        .detach();

        let active_recorder = Arc::clone(recorder);
        let active_changed = changed_tx.clone();
        let active_bounds = Rc::clone(&tracked_bounds);
        cx.observe_window_activation(window, move |view, window, cx| {
            if window.is_window_active() {
                active_recorder.mark_last_used(window_id);
                let placement = active_bounds.placement(window, cx);
                active_recorder.record(window_id, Some(placement), shown_chat(view.state()));
                let _ = active_changed.try_send(());
            }
        })
        .detach();
    });

    let chat_recorder = Arc::clone(recorder);
    let last_chat = Cell::new(None);
    cx.observe(view, move |view, cx| {
        // This runs for every streamed update, so do nothing unless the chat changed.
        let chat = shown_chat(view.read(cx).state());
        if chat.is_some() && last_chat.replace(chat) != chat {
            chat_recorder.record(window_id, None, chat);
            let _ = changed_tx.try_send(());
            if chat_recorder.chat_restore_mark.is_set() {
                let _ = handle.update(cx, |_, window, _| {
                    clear_restore_mark_when_drawn(&chat_recorder, window);
                });
            }
        }
    })
    .detach();

    let recorder = Arc::clone(recorder);
    cx.spawn(async move |cx| {
        loop {
            let mut waiting_for_pause = false;
            loop {
                let paused = tokio::select! {
                    biased;
                    // Shutdown saves whatever is recorded by then.
                    () = ui_stop.cancelled() => return,
                    change = changed_rx.recv() => match change {
                        Some(()) => false,
                        None => return,
                    },
                    () = cx.background_executor().timer(SAVE_PAUSE), if waiting_for_pause => true,
                };
                if paused {
                    break;
                }
                waiting_for_pause = true;
            }

            let settled = handle.update(cx, |_, window, cx| {
                let placement = tracked_bounds.settled_placement(window, cx);
                recorder.record(window_id, Some(placement), None);
            });
            let save_recorder = Arc::clone(&recorder);
            cx.background_executor()
                .spawn(async move { save_recorder.save() })
                .await;
            if settled.is_err() {
                return;
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use gpui::{AnyWindowHandle, AppContext as _, TestAppContext, WindowOptions};
    use shale_core::{AppPreferences, Conversation, ConversationId, ConversationTree, CoreEvent};
    use shale_store::MemorySecretStore;

    use super::*;

    const PREFERENCES_SETTING_KEY: &str = "ui.preferences.v1";

    type OpenWindow = (AnyWindowHandle, Entity<ShaleRootView>);

    fn memory_store() -> Arc<Store> {
        Arc::new(Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("open store"))
    }

    fn saved_session(store: &Store) -> Option<SessionState> {
        store
            .get_setting_json(SESSION_SETTING_KEY)
            .expect("read the session")
    }

    fn rect(x: f32, y: f32, width: f32, height: f32) -> ScreenRect {
        ScreenRect {
            x,
            y,
            width,
            height,
        }
    }

    fn open_tracked_window(
        recorder: &Arc<SessionRecorder>,
        bounds: ScreenRect,
        cx: &mut TestAppContext,
    ) -> OpenWindow {
        open_restored_window(recorder, bounds, None, cx)
    }

    fn open_restored_window(
        recorder: &Arc<SessionRecorder>,
        bounds: ScreenRect,
        restored: Option<WindowPlacement>,
        cx: &mut TestAppContext,
    ) -> OpenWindow {
        let bounds = Bounds::new(
            point(px(bounds.x), px(bounds.y)),
            size(px(bounds.width), px(bounds.height)),
        );
        let recorder = Arc::clone(recorder);
        let opening = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                let mut state = ShaleUiState::default();
                state.multi_window_scoped = true;
                let view =
                    cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
                track_window(
                    &recorder,
                    &view,
                    bounds,
                    restored,
                    CancellationToken::new(),
                    window,
                    cx,
                );
                view
            })
        });
        cx.run_until_parked();
        cx.foreground_executor()
            .block_test(opening)
            .expect("open window")
    }

    fn show_chat(window: &OpenWindow, id: ConversationId, cx: &mut TestAppContext) {
        let mut conversation = Conversation::new("Chat");
        conversation.id = id;
        let event = CoreEvent::ConversationLoaded {
            tree: Box::new(ConversationTree::new(conversation)),
        };
        cx.update_window(window.0, |_, window_ref, cx| {
            window.1.update(cx, |view, cx| {
                view.state_mut().pending_conversation_id = Some(id);
                view.apply_core_event(event, window_ref, cx);
                cx.notify();
            });
        })
        .expect("window is open");
        cx.run_until_parked();
    }

    fn activate(window: &OpenWindow, cx: &mut TestAppContext) {
        cx.update_window(window.0, |_, window, _| window.activate_window())
            .expect("window is open");
        cx.run_until_parked();
    }

    fn pause(cx: &mut TestAppContext) {
        cx.executor().advance_clock(SAVE_PAUSE * 2);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn resizing_saves_once_after_a_pause(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let store = memory_store();
        let recorder = SessionRecorder::load(&store);
        let window = open_tracked_window(&recorder, rect(40.0, 50.0, 1000.0, 700.0), cx);
        pause(cx);
        let before = saved_session(&store);

        for step in 1..=5_u8 {
            cx.simulate_window_resize(window.0, size(px(1000. + f32::from(step)), px(720.)));
            cx.executor().advance_clock(SAVE_PAUSE / 2);
            cx.run_until_parked();
            assert_eq!(saved_session(&store), before, "saved while still resizing");
        }
        pause(cx);

        let placement = saved_session(&store)
            .and_then(|session| session.window)
            .expect("placement is saved");
        assert_eq!(placement.mode, WindowMode::Normal);
        assert_eq!(placement.normal_bounds, rect(40.0, 50.0, 1005.0, 720.0));
    }

    #[gpui::test]
    fn quitting_right_after_a_change_saves_it(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let store = memory_store();
        let recorder = SessionRecorder::load(&store);
        let window = open_tracked_window(&recorder, rect(0.0, 0.0, 1000.0, 700.0), cx);
        let chat = ConversationId::new();
        show_chat(&window, chat, cx);
        cx.simulate_window_resize(window.0, size(px(1100.), px(800.)));
        cx.run_until_parked();

        // What `ShutdownCoordinator` does, without any pause.
        recorder.save();

        let session = saved_session(&store).expect("session is saved");
        assert_eq!(session.last_chat, LastChat::Open(chat));
        assert_eq!(
            session.window.map(|window| window.normal_bounds),
            Some(rect(0.0, 0.0, 1100.0, 800.0))
        );
    }

    #[gpui::test]
    fn the_last_used_window_is_remembered(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let store = memory_store();
        let recorder = SessionRecorder::load(&store);
        let first = open_tracked_window(&recorder, rect(0.0, 0.0, 1000.0, 700.0), cx);
        let second = open_tracked_window(&recorder, rect(0.0, 0.0, 1200.0, 800.0), cx);
        let (first_chat, second_chat) = (ConversationId::new(), ConversationId::new());
        show_chat(&second, second_chat, cx);

        activate(&second, cx);
        activate(&first, cx);
        show_chat(&first, first_chat, cx);
        // A change in the window behind must not replace the one in use.
        cx.simulate_window_resize(second.0, size(px(1300.), px(900.)));
        show_chat(&second, ConversationId::new(), cx);
        pause(cx);

        let session = saved_session(&store).expect("session is saved");
        assert_eq!(session.last_chat, LastChat::Open(first_chat));
        assert_eq!(
            session.window.map(|window| window.normal_bounds),
            Some(rect(0.0, 0.0, 1000.0, 700.0))
        );
    }

    #[gpui::test]
    fn saved_window_reopens_inside_a_connected_screen(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let display = cx.primary_display().expect("test display");
            let own_screen = screen_id(display.as_ref());
            let open = |mode, screen_id: Option<&str>, normal_bounds| {
                let placement = WindowPlacement {
                    mode,
                    normal_bounds,
                    screen_id: screen_id.map(str::to_owned),
                };
                restored_window_bounds(&placement, (900.0, 600.0), cx).expect("a screen exists")
            };

            let saved = rect(40.0, 50.0, 1000.0, 700.0);
            for (mode, wrap) in [
                (
                    WindowMode::Normal,
                    WindowBounds::Windowed as fn(Bounds<Pixels>) -> WindowBounds,
                ),
                (WindowMode::Maximized, WindowBounds::Maximized),
                (WindowMode::FullScreen, WindowBounds::Fullscreen),
            ] {
                let (id, bounds) = open(mode, own_screen.as_deref(), saved);
                assert_eq!(id, display.id());
                assert_eq!(bounds, wrap(bounds.get_bounds()), "{mode:?} is kept");
                assert_eq!(to_screen_rect(bounds.get_bounds()), saved);
            }

            let (id, bounds) = open(
                WindowMode::Normal,
                Some("removed screen"),
                rect(-4000.0, 90.0, 1000.0, 700.0),
            );
            assert_eq!(id, display.id());
            assert_eq!(
                bounds,
                WindowBounds::centered(None, size(px(1000.), px(700.)), cx)
            );
        });
    }

    #[gpui::test]
    fn a_window_that_shale_shrank_keeps_its_saved_size(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let store = memory_store();
        let saved = SessionState {
            window: Some(WindowPlacement {
                mode: WindowMode::Normal,
                normal_bounds: rect(100.0, 90.0, 2400.0, 1300.0),
                screen_id: Some("unplugged monitor".to_owned()),
            }),
            last_chat: LastChat::NewChat,
        };
        store
            .set_setting_json(SESSION_SETTING_KEY, &saved)
            .expect("save the session");
        let recorder = SessionRecorder::load(&store);
        let window = open_restored_window(
            &recorder,
            rect(0.0, 0.0, 1400.0, 800.0),
            recorder.window_placement(),
            cx,
        );
        activate(&window, cx);
        show_chat(&window, ConversationId::new(), cx);
        pause(cx);
        let session = saved_session(&store).expect("session is saved");
        assert_ne!(session.last_chat, saved.last_chat, "a save took place");
        assert_eq!(session.window, saved.window);

        cx.simulate_window_resize(window.0, size(px(1200.), px(720.)));
        pause(cx);
        assert_eq!(
            saved_session(&store)
                .and_then(|session| session.window)
                .map(|window| window.normal_bounds),
            Some(rect(0.0, 0.0, 1200.0, 720.0))
        );
    }

    #[test]
    fn wayland_screen_sizes_are_not_trusted() {
        let reported = Bounds::new(point(px(0.), px(0.)), size(px(960.), px(540.)));
        assert_eq!(usable_area(reported, "Wayland"), None);
        // macOS and Windows have no compositor name.
        for compositor in ["", "X11"] {
            assert_eq!(
                usable_area(reported, compositor),
                Some(rect(0.0, 0.0, 960.0, 540.0))
            );
        }
    }

    fn store_with_last_chat() -> (Arc<Store>, ConversationId) {
        let store = memory_store();
        let id = ConversationId::new();
        let session = SessionState {
            last_chat: LastChat::Open(id),
            ..SessionState::default()
        };
        store
            .set_setting_json(SESSION_SETTING_KEY, &session)
            .expect("save the session");
        (store, id)
    }

    #[test]
    fn a_chat_that_ended_the_last_launch_is_not_opened_again() {
        let (store, id) = store_with_last_chat();
        let crashed = SessionRecorder::load(&store);
        assert_eq!(
            crashed.initial_conversation(),
            InitialConversation::Saved(id)
        );
        assert!(!crashed.skipped_last_chat());
        crashed.chat_restore_mark().set();
        // Where a UI panic unwinds, shutdown still runs.
        crashed.keep_as_saved();
        crashed.save_at_quit();

        let next = SessionRecorder::load(&store);
        assert_eq!(next.initial_conversation(), InitialConversation::NewChat);
        assert!(next.skipped_last_chat());
        next.save_at_quit();

        let after = SessionRecorder::load(&store);
        assert_eq!(after.initial_conversation(), InitialConversation::NewChat);
        assert!(!after.skipped_last_chat(), "said only once");
    }

    #[test]
    fn quitting_before_the_chat_was_drawn_is_not_a_crash() {
        let (store, id) = store_with_last_chat();
        let recorder = SessionRecorder::load(&store);
        recorder.chat_restore_mark().set();
        recorder.save_at_quit();
        // The engine may still be starting while Shale quits.
        recorder.chat_restore_mark().set();

        let next = SessionRecorder::load(&store);
        assert_eq!(next.initial_conversation(), InitialConversation::Saved(id));
    }

    #[gpui::test]
    fn drawing_the_chat_clears_its_mark(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (store, id) = store_with_last_chat();
        let recorder = SessionRecorder::load(&store);
        let mark = recorder.chat_restore_mark();
        let window = open_tracked_window(&recorder, rect(0.0, 0.0, 1000.0, 700.0), cx);
        mark.set();
        show_chat(&window, id, cx);
        let next_frame = |cx: &mut TestAppContext| {
            cx.update_window(window.0, |_, window, cx| window.simulate_next_frame(cx))
                .expect("window is open");
            cx.run_until_parked();
        };

        next_frame(cx);
        assert!(mark.is_set(), "cleared before the chat was drawn");
        next_frame(cx);
        assert!(!mark.is_set());
        assert!(!ChatRestoreMark::new(&store).left_by_last_launch());
    }

    #[test]
    fn initial_chat_follows_the_session_and_the_preference() {
        let store = memory_store();
        let initial = || SessionRecorder::load(&store).initial_conversation();
        let save = |last_chat| {
            let session = SessionState {
                last_chat,
                ..SessionState::default()
            };
            store
                .set_setting_json(SESSION_SETTING_KEY, &session)
                .expect("save the session");
        };

        assert_eq!(initial(), InitialConversation::First);
        save(LastChat::NewChat);
        assert_eq!(initial(), InitialConversation::NewChat);
        let id = ConversationId::new();
        save(LastChat::Open(id));
        assert_eq!(initial(), InitialConversation::Saved(id));

        let preferences = AppPreferences {
            restore_last_conversation: false,
            ..AppPreferences::default()
        };
        store
            .set_setting_json(PREFERENCES_SETTING_KEY, &preferences)
            .expect("save preferences");
        assert_eq!(initial(), InitialConversation::NewChat);
    }

    #[test]
    fn deleted_last_chat_leaves_an_empty_chat_that_ignores_other_windows() {
        let mut state = ShaleUiState::default();
        state.multi_window_scoped = true;
        expect_initial_conversation(
            &mut state,
            InitialConversation::Saved(ConversationId::new()),
        );
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(ConversationTree::new(Conversation::new("Other window"))),
        });
        assert_eq!(state.active_conversation_id(), None);
    }
}
