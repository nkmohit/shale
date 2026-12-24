//! Routes global hotkey events to whichever Shale window should handle them.
//!
//! The hotkey daemon belongs to the process, not to a window, so its events must
//! keep working after any individual window (including the primary one) closes.

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::{AnyWindowHandle, App, AsyncApp, Entity, WeakEntity, Window, WindowId};
use shale_app::{HotkeyEvent, hotkey_event_to_core_event};
use shale_core::{CoreEvent, PreferenceChange};
use shale_ui::ShaleRootView;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct RoutedWindow {
    handle: AnyWindowHandle,
    /// Weak so the router never keeps a closed window's view (and its loaded
    /// conversations) alive.
    view: WeakEntity<ShaleRootView>,
}

/// Open Shale windows ordered from least to most recently active.
///
/// Cloning shares the same list. It is only touched on the GPUI main thread.
#[derive(Clone, Default)]
pub(crate) struct HotkeyWindowRouter {
    windows: Rc<RefCell<Vec<RoutedWindow>>>,
}

impl HotkeyWindowRouter {
    /// Makes `view` eligible for hotkey events and tracks when its window is activated.
    ///
    /// Call this from the window's build closure so there is no moment at which
    /// the window is open but unknown to the router.
    pub(crate) fn register(&self, view: &Entity<ShaleRootView>, window: &mut Window, cx: &mut App) {
        let handle = window.window_handle();
        self.windows.borrow_mut().push(RoutedWindow {
            handle,
            view: view.downgrade(),
        });

        let router = self.clone();
        view.update(cx, |_, cx| {
            cx.observe_window_activation(window, move |_, window, _| {
                if window.is_window_active() {
                    router.mark_most_recent(handle.window_id());
                }
            })
            .detach();
        });
    }

    /// Preference changes of all windows that the engine has not confirmed as saved, oldest
    /// first, so that the latest one wins when two windows changed the same setting.
    ///
    /// Includes changes that were sent, since a stopping engine drops its queued commands.
    pub(crate) fn unsaved_preference_changes(&self, cx: &App) -> Vec<PreferenceChange> {
        let mut unsaved = Vec::new();
        for entry in self.windows.borrow().iter() {
            if let Some(view) = entry.view.upgrade() {
                unsaved.extend_from_slice(&view.read(cx).state().unconfirmed_preferences);
            }
        }
        unsaved.sort_by_key(|pending| pending.changed_at);
        unsaved.into_iter().map(|pending| pending.change).collect()
    }

    /// The window registered or activated last, for tests that open windows through the bridge.
    #[cfg(test)]
    pub(crate) fn newest_window(&self) -> Option<(AnyWindowHandle, WeakEntity<ShaleRootView>)> {
        let windows = self.windows.borrow();
        let entry = windows.last()?;
        Some((entry.handle, entry.view.clone()))
    }

    /// Returns the open windows, starting with the focused or most recently active one.
    pub(crate) fn open_windows(
        &self,
        cx: &mut App,
    ) -> Vec<(AnyWindowHandle, Entity<ShaleRootView>)> {
        if let Some(focused) = cx.active_window() {
            self.mark_most_recent(focused.window_id());
        }
        let open = cx.windows();
        let windows = self.windows.borrow();
        windows
            .iter()
            .rev()
            .filter(|entry| open.contains(&entry.handle))
            .filter_map(|entry| Some((entry.handle, entry.view.upgrade()?)))
            .collect()
    }

    /// Returns the view of a window, which can outlive the window for a moment.
    pub(crate) fn view_of(&self, window_id: WindowId) -> Option<Entity<ShaleRootView>> {
        let windows = self.windows.borrow();
        windows
            .iter()
            .find(|entry| entry.handle.window_id() == window_id)?
            .view
            .upgrade()
    }

    fn mark_most_recent(&self, window_id: WindowId) {
        let mut windows = self.windows.borrow_mut();
        if let Some(index) = windows
            .iter()
            .position(|entry| entry.handle.window_id() == window_id)
        {
            let entry = windows.remove(index);
            windows.push(entry);
        }
    }

    /// Applies `event` to every open window.
    fn deliver_to_all(&self, event: &CoreEvent, cx: &mut App) {
        // End the borrow before updating a window: its callbacks may re-enter
        // the router.
        let targets: Vec<_> = self
            .windows
            .borrow()
            .iter()
            .map(|entry| (entry.handle, entry.view.clone()))
            .collect();
        for (handle, view) in targets {
            if let Some(view) = view.upgrade() {
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.apply_core_event(event.clone(), window, cx);
                    });
                });
            }
        }
    }

    /// Shows Quick Ask for a launch that another process handed over, and returns whether
    /// an open window could do that.
    ///
    /// Without `can_raise_windows`, only the focused window is good enough: anywhere else
    /// the overlay would open out of sight.
    pub(crate) fn show_quick_ask(&self, can_raise_windows: bool, cx: &mut App) -> bool {
        let is_focused = cx.active_window().is_some_and(|focused| {
            let windows = self.windows.borrow();
            windows
                .iter()
                .any(|entry| entry.handle.window_id() == focused.window_id())
        });
        (can_raise_windows || is_focused) && self.deliver(CoreEvent::QuickAskTriggered, cx)
    }

    /// Closes standalone Quick Ask windows other than `keep` that hold no text or answer,
    /// so that pressing the shortcut again does not collect empty windows.
    pub(crate) fn close_unused_quick_asks(&self, keep: WindowId, cx: &mut App) {
        let unused: Vec<AnyWindowHandle> = self
            .windows
            .borrow()
            .iter()
            .filter(|entry| entry.handle.window_id() != keep)
            .filter(|entry| {
                entry
                    .view
                    .upgrade()
                    .is_some_and(|view| view.read(cx).is_unused_quick_ask_window(cx))
            })
            .map(|entry| entry.handle)
            .collect();
        for handle in unused {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
    }

    /// Applies `event` to the focused window, else the most recently active live one.
    ///
    /// Closed windows are forgotten along the way. Returns `false` when no window
    /// is left to receive the event.
    fn deliver(&self, event: CoreEvent, cx: &mut App) -> bool {
        // The platform reports no active window while another application is in
        // front, which is the usual case for a global hotkey. The activation
        // order then decides.
        if let Some(focused) = cx.active_window() {
            self.mark_most_recent(focused.window_id());
        }

        let mut undelivered = Some(event);
        loop {
            // End the borrow before updating the window: its callbacks may
            // re-enter the router.
            let target = self
                .windows
                .borrow()
                .last()
                .map(|entry| (entry.handle, entry.view.clone()));
            let Some((handle, view)) = target else {
                return false;
            };

            if let Some(view) = view.upgrade() {
                let _ = handle.update(cx, |_, window, cx| {
                    if let Some(event) = undelivered.take() {
                        view.update(cx, |view, cx| view.apply_core_event(event, window, cx));
                    }
                });
            }
            if undelivered.is_none() {
                return true;
            }
            self.windows
                .borrow_mut()
                .retain(|entry| entry.handle.window_id() != handle.window_id());
        }
    }
}

/// Forwards hotkey events to a live window until shutdown (which begins when the
/// last window closes) or until the daemon drops its sender.
pub(crate) async fn run_hotkey_event_loop(
    router: HotkeyWindowRouter,
    mut hotkey_rx: mpsc::Receiver<HotkeyEvent>,
    ui_stop: CancellationToken,
    cx: &mut AsyncApp,
) {
    loop {
        let event = tokio::select! {
            biased;
            () = ui_stop.cancelled() => break,
            maybe_event = hotkey_rx.recv() => match maybe_event {
                Some(event) => event,
                None => break,
            },
        };
        match hotkey_event_to_core_event(event) {
            // Each window has its own Settings and shortcut hints.
            Some(event @ CoreEvent::GlobalHotkeyStatusUpdated { .. }) => {
                cx.update(|cx| router.deliver_to_all(&event, cx));
            }
            Some(event) => {
                if !cx.update(|cx| router.deliver(event, cx)) {
                    tracing::warn!("no open window to receive a global hotkey event");
                }
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;

    use gpui_kit::component::ActiveTheme as _;
    use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext, WindowOptions};
    use shale_app::{
        ForwardedLaunch, HotkeyDaemon, LaunchKind, LaunchRequest, LazyEventBroadcaster,
        MockHotkeyBackend, MockHotkeyController, Platform, QUICK_ASK_SHORTCUT_ID, RefusedCommands,
        ShortcutBinding, rss_sampler::rss_telemetry_channel,
    };
    use shale_core::{ConversationId, SecretStore};
    use shale_store::secrets::{DeferredSecretStore, MemorySecretStore};
    use shale_ui::{CommandCallback, ShaleUiState};
    use tokio::sync::{oneshot, watch};

    use super::*;
    use crate::window_bridge::{
        RssWindowCoordinator, SecondaryWindowBridgeConfig, spawn_secondary_window_loop,
    };

    type OpenWindow = (AnyWindowHandle, WeakEntity<ShaleRootView>);

    /// A primary window plus the production secondary-window and hotkey loops,
    /// driven by a mock backend that never touches OS shortcuts.
    struct Harness {
        router: HotkeyWindowRouter,
        primary: OpenWindow,
        new_window_tx: mpsc::Sender<Option<ConversationId>>,
        launch_tx: mpsc::Sender<ForwardedLaunch>,
        hotkeys: MockHotkeyController,
        ui_stop: CancellationToken,
        _daemon: HotkeyDaemon,
        _events: LazyEventBroadcaster,
    }

    impl Harness {
        fn new(cx: &mut TestAppContext) -> Self {
            Self::with_launches(true, cx)
        }

        fn with_launches(launch_can_raise_windows: bool, cx: &mut TestAppContext) -> Self {
            let (backend, hotkeys) = MockHotkeyBackend::new(Platform::MacOs);
            let (mut daemon, hotkey_rx) = HotkeyDaemon::new(Box::new(backend));
            daemon.start();
            daemon
                .register(ShortcutBinding::default_quick_ask())
                .expect("register mock Quick Ask shortcut");

            let router = HotkeyWindowRouter::default();
            let ui_stop = CancellationToken::new();
            let on_command: CommandCallback = Arc::new(|_| {});
            let events = LazyEventBroadcaster::default();
            let (new_window_tx, new_window_rx) = mpsc::channel(4);
            let (launch_tx, launch_rx) = mpsc::channel(4);
            let (primary_opened_tx, primary_opened_rx) = oneshot::channel();
            primary_opened_tx.send(()).expect("receiver is alive");
            let secrets = DeferredSecretStore::from_probe_fn(Duration::from_secs(5), || {
                Ok(Arc::new(MemorySecretStore::new()) as Arc<dyn SecretStore>)
            });

            cx.update(|cx| {
                gpui_kit::init(cx);

                let primary_router = router.clone();
                let primary_command = on_command;
                gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
                    let view = cx.new(|cx| {
                        ShaleRootView::with_state(
                            ShaleUiState::default(),
                            primary_command,
                            window,
                            cx,
                        )
                    });
                    primary_router.register(&view, window, cx);
                    view
                })
                .detach();

                spawn_secondary_window_loop(
                    cx,
                    SecondaryWindowBridgeConfig {
                        event_broadcaster: events.clone(),
                        new_window_rx,
                        launch_rx,
                        primary_opened_rx,
                        launch_can_raise_windows,
                        restore_first_workspace: false,
                        on_window_command: Arc::new(|_, _| {}),
                        refused_commands: watch::channel(RefusedCommands::default()).1,
                        on_new_window: Arc::new(|_| {}),
                        rss_atomic: Arc::new(AtomicU64::new(0)),
                        rss_coordinator: RssWindowCoordinator::new(rss_telemetry_channel(0).0),
                        deferred_secrets: secrets,
                        hotkey_router: router.clone(),
                        session: crate::session::SessionRecorder::load(&Arc::new(
                            shale_store::Store::open_in_memory(Arc::new(MemorySecretStore::new()))
                                .expect("open store"),
                        )),
                        ui_stop: ui_stop.clone(),
                    },
                );

                let loop_router = router.clone();
                let loop_stop = ui_stop.clone();
                cx.spawn(async move |cx| {
                    run_hotkey_event_loop(loop_router, hotkey_rx, loop_stop, cx).await;
                })
                .detach();
            });
            cx.run_until_parked();

            let primary = newest_window(&router);
            Self {
                router,
                primary,
                new_window_tx,
                launch_tx,
                hotkeys,
                ui_stop,
                _daemon: daemon,
                _events: events,
            }
        }

        fn open_secondary(&self, cx: &mut TestAppContext) -> OpenWindow {
            let before = self.router.windows.borrow().len();
            self.new_window_tx
                .try_send(None)
                .expect("window loop is alive");
            cx.run_until_parked();
            assert_eq!(self.router.windows.borrow().len(), before + 1);
            newest_window(&self.router)
        }

        /// Hands over a launch as the listener does, with every window in the background
        /// unless one was activated. Returns whether a window was reported as shown.
        fn launch(&self, kind: LaunchKind, cx: &mut TestAppContext) -> bool {
            let (launch, mut shown) = ForwardedLaunch::new(LaunchRequest::new(kind));
            self.launch_tx
                .try_send(launch)
                .expect("window loop is alive");
            cx.run_until_parked();
            shown.try_recv().is_ok()
        }

        /// Presses the mock shortcut, asserting that the loop still owns the channel.
        fn press_quick_ask(&self, cx: &mut TestAppContext) {
            assert!(
                self.hotkeys.simulate_trigger(QUICK_ASK_SHORTCUT_ID, None),
                "hotkey receiver must stay alive while a window is open"
            );
            cx.run_until_parked();
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            self.ui_stop.cancel();
        }
    }

    fn newest_window(router: &HotkeyWindowRouter) -> OpenWindow {
        router.newest_window().expect("a registered window")
    }

    fn activate(window: &OpenWindow, cx: &mut TestAppContext) {
        cx.update_window(window.0, |_, window, _| window.activate_window())
            .expect("window is open");
        cx.run_until_parked();
    }

    /// Puts another application in front.
    fn deactivate(cx: &mut TestAppContext) {
        if let Some(active) = cx.update(|cx| cx.active_window()) {
            VisualTestContext::from_window(active, cx).deactivate_window();
        }
        assert!(cx.update(|cx| cx.active_window()).is_none());
    }

    fn is_standalone(window: &OpenWindow, cx: &mut TestAppContext) -> bool {
        let view = window.1.upgrade().expect("view is alive");
        cx.update(|cx| view.read(cx).state().standalone_quick_ask)
    }

    fn close(window: &OpenWindow, cx: &mut TestAppContext) {
        cx.update_window(window.0, |_, window, _| window.remove_window())
            .expect("window is open");
        cx.run_until_parked();
    }

    fn quick_ask_open(window: &OpenWindow, cx: &mut TestAppContext) -> bool {
        let view = window.1.upgrade().expect("view is alive");
        cx.update(|cx| view.read(cx).state().quick_ask_open)
    }

    fn dismiss_quick_ask(window: &OpenWindow, cx: &mut TestAppContext) {
        let view = window.1.upgrade().expect("view is alive");
        cx.update_window(window.0, |_, window, cx| {
            view.update(cx, |view, cx| view.toggle_quick_ask(window, cx));
        })
        .expect("window is open");
        cx.run_until_parked();
    }

    #[gpui::test]
    fn hotkey_reaches_secondary_window_after_primary_closes(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
        let secondary = harness.open_secondary(cx);
        // The closed window must be skipped even when it was the most recent one.
        activate(&harness.primary, cx);
        close(&harness.primary, cx);

        // The issue reports that every later press is lost too, so press twice.
        for _ in 0..2 {
            harness.press_quick_ask(cx);
            assert!(quick_ask_open(&secondary, cx));
            dismiss_quick_ask(&secondary, cx);
            assert!(!quick_ask_open(&secondary, cx));
        }
    }

    #[gpui::test]
    fn hotkey_prefers_focused_then_most_recently_active_window(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
        let second = harness.open_secondary(cx);
        let third = harness.open_secondary(cx);

        activate(&second, cx);
        activate(&harness.primary, cx);
        harness.press_quick_ask(cx);
        assert!(quick_ask_open(&harness.primary, cx));
        assert!(!quick_ask_open(&second, cx));
        assert!(!quick_ask_open(&third, cx));

        // `second` was active more recently than `third`, although `third` is newer.
        close(&harness.primary, cx);
        harness.press_quick_ask(cx);
        assert!(quick_ask_open(&second, cx));
        assert!(!quick_ask_open(&third, cx));
    }

    /// The theme is app-wide, so the production window loop must not reset it (#549).
    #[gpui::test]
    fn secondary_window_keeps_the_current_theme(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
        cx.update(|cx| {
            // The primary window starts dark, so light can only survive if it is inherited.
            assert!(cx.theme().is_dark());
            shale_ui::theme::apply_shale_light(cx);
            assert!(!cx.theme().is_dark());
        });

        harness.open_secondary(cx);

        cx.update(|cx| assert!(!cx.theme().is_dark()));
    }

    #[gpui::test]
    fn status_reaches_every_window(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
        let second = harness.open_secondary(cx);
        let event = CoreEvent::GlobalHotkeyStatusUpdated {
            status: shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::Degraded,
                ..Default::default()
            },
        };
        cx.update(|cx| harness.router.deliver_to_all(&event, cx));
        for window in [&harness.primary, &second] {
            let view = window.1.upgrade().expect("view is alive");
            let state = cx.update(|cx| view.read(cx).state().global_hotkey_status.state);
            assert_eq!(state, shale_core::GlobalHotkeyState::Degraded);
        }
    }

    #[gpui::test]
    fn forwarded_quick_ask_opens_a_new_window_when_none_can_be_raised(cx: &mut TestAppContext) {
        let harness = Harness::with_launches(false, cx);
        deactivate(cx);
        assert!(harness.launch(LaunchKind::QuickAsk, cx));
        let first = newest_window(&harness.router);
        assert!(is_standalone(&first, cx));
        assert!(!quick_ask_open(&harness.primary, cx));
        assert_eq!(cx.windows().len(), 2);

        // It has the focus now, so pressing the shortcut again does not add a window.
        assert!(harness.launch(LaunchKind::QuickAsk, cx));
        assert_eq!(cx.windows().len(), 2);

        // Left empty in the background, it is replaced.
        deactivate(cx);
        assert!(harness.launch(LaunchKind::QuickAsk, cx));
        assert_eq!(cx.windows().len(), 2);
        let second = newest_window(&harness.router);
        assert_ne!(second.0, first.0);

        // With an answer in it, it is kept.
        let view = second.1.upgrade().expect("view is alive");
        cx.update(|cx| {
            view.update(cx, |view, _| {
                view.state_mut().quick_ask.response = "42".into()
            });
        });
        drop(view);
        deactivate(cx);
        assert!(harness.launch(LaunchKind::QuickAsk, cx));
        assert_eq!(cx.windows().len(), 3);
        assert!(!quick_ask_open(&harness.primary, cx));
    }

    #[gpui::test]
    fn forwarded_quick_ask_uses_the_focused_window(cx: &mut TestAppContext) {
        let harness = Harness::with_launches(false, cx);
        activate(&harness.primary, cx);
        assert!(harness.launch(LaunchKind::QuickAsk, cx));
        assert!(quick_ask_open(&harness.primary, cx));
        assert_eq!(cx.windows().len(), 1);
    }

    #[gpui::test]
    fn forwarded_quick_ask_raises_the_last_window_where_possible(cx: &mut TestAppContext) {
        let harness = Harness::with_launches(true, cx);
        deactivate(cx);
        assert!(harness.launch(LaunchKind::QuickAsk, cx));
        assert!(quick_ask_open(&harness.primary, cx));
        assert_eq!(cx.windows().len(), 1);
        assert_eq!(cx.update(|cx| cx.active_window()), Some(harness.primary.0));
    }

    #[gpui::test]
    fn forwarded_plain_launch_opens_a_focused_workspace_window(cx: &mut TestAppContext) {
        let harness = Harness::with_launches(false, cx);
        deactivate(cx);
        assert!(harness.launch(LaunchKind::OpenWindow, cx));
        let opened = newest_window(&harness.router);
        assert_eq!(cx.windows().len(), 2);
        assert!(!is_standalone(&opened, cx));
        assert_eq!(cx.update(|cx| cx.active_window()), Some(opened.0));
    }

    #[gpui::test]
    fn launch_that_gave_up_opens_nothing(cx: &mut TestAppContext) {
        let harness = Harness::with_launches(false, cx);
        deactivate(cx);
        let (launch, shown) = ForwardedLaunch::new(LaunchRequest::new(LaunchKind::QuickAsk));
        drop(shown);
        harness
            .launch_tx
            .try_send(launch)
            .expect("window loop is alive");
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 1);
        // The loop still serves the next one.
        assert!(harness.launch(LaunchKind::QuickAsk, cx));
    }

    #[gpui::test]
    fn hotkey_loop_stops_on_shutdown(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
        close(&harness.primary, cx);
        harness.ui_stop.cancel();
        cx.run_until_parked();

        assert!(
            !harness
                .hotkeys
                .simulate_trigger(QUICK_ASK_SHORTCUT_ID, None),
            "the loop must release the hotkey receiver on shutdown"
        );
    }
}
