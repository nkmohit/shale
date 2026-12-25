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

    /// Returns the live window handle for `window_id`, if still open.
    pub(crate) fn handle_of(&self, window_id: WindowId, cx: &App) -> Option<AnyWindowHandle> {
        let open = cx.windows();
        let windows = self.windows.borrow();
        windows
            .iter()
            .find(|entry| entry.handle.window_id() == window_id && open.contains(&entry.handle))
            .map(|entry| entry.handle)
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

    /// Returns the most recently active live standalone Quick Ask panel, if any.
    ///
    /// Inspects open registered windows directly rather than `cx.active_window()`,
    /// because on macOS `WindowKind::PopUp` uses `NSPanel`, which `App::active_window`
    /// excludes.
    pub(crate) fn open_standalone_quick_ask(
        &self,
        cx: &mut App,
    ) -> Option<(AnyWindowHandle, Entity<ShaleRootView>)> {
        self.open_windows(cx)
            .into_iter()
            .find(|(_, view)| view.read(cx).state().standalone_quick_ask)
    }

    /// Returns the most recently active live workspace (non-Quick-Ask) window, if any.
    pub(crate) fn most_recent_workspace_window(
        &self,
        cx: &mut App,
    ) -> Option<(AnyWindowHandle, Entity<ShaleRootView>)> {
        self.open_windows(cx)
            .into_iter()
            .find(|(_, view)| !view.read(cx).state().standalone_quick_ask)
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
    /// an already-focused window handled it.
    ///
    /// Never raises or activates a background workspace window, so another app (or a
    /// full-screen Space on macOS) is never pulled away; when no Shale window is focused,
    /// the caller opens a standalone floating Quick Ask panel instead.
    pub(crate) fn show_quick_ask(&self, cx: &mut App) -> bool {
        let is_focused = cx.active_window().is_some_and(|focused| {
            let windows = self.windows.borrow();
            windows
                .iter()
                .any(|entry| entry.handle.window_id() == focused.window_id())
        });
        is_focused && self.deliver(CoreEvent::QuickAskTriggered, cx)
    }

    /// Toggles the dedicated floating Quick Ask panel for the global hotkey without
    /// activating or raising the main workspace window.
    ///
    /// If a standalone Quick Ask panel is already open (and not mid-save), dismisses it.
    /// Otherwise calls `on_open` to spawn a fresh floating panel on the active display.
    pub(crate) fn toggle_floating_quick_ask(&self, on_open: &dyn Fn(), cx: &mut App) {
        if let Some((handle, view)) = self.open_standalone_quick_ask(cx) {
            if !view.read(cx).is_saving_standalone_quick_ask() {
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| view.dismiss_quick_ask(window, cx));
                });
            }
            return;
        }
        on_open();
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

/// Forwards hotkey events until shutdown (which begins when the last window closes)
/// or until the daemon drops its sender.
///
/// Global Quick Ask triggers open or toggle the standalone floating panel instead of
/// activating a workspace window.
pub(crate) async fn run_hotkey_event_loop(
    router: HotkeyWindowRouter,
    mut hotkey_rx: mpsc::Receiver<HotkeyEvent>,
    on_open_quick_ask: std::sync::Arc<dyn Fn() + Send + Sync>,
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
            Some(CoreEvent::QuickAskTriggered) => {
                let on_open = std::sync::Arc::clone(&on_open_quick_ask);
                cx.update(|cx| router.toggle_floating_quick_ask(on_open.as_ref(), cx));
            }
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
        ForwardedLaunch, HotkeyDaemon, LaunchKind, LaunchRequest, MockHotkeyBackend,
        MockHotkeyController, Platform, QUICK_ASK_SHORTCUT_ID, RefusedCommands, ShortcutBinding,
        rss_sampler::rss_telemetry_channel,
    };
    use shale_core::{AppCommand, Conversation, ConversationTree, SecretStore};
    use shale_store::secrets::{DeferredSecretStore, MemorySecretStore};
    use shale_ui::{CommandCallback, PromoteQuickAskCallback, ShaleUiState};
    use tokio::sync::{broadcast, oneshot, watch};

    use super::*;
    use crate::window_bridge::{
        RssWindowCoordinator, SecondaryWindowBridgeConfig, WindowRequest,
        spawn_secondary_window_loop,
    };

    type OpenWindow = (AnyWindowHandle, WeakEntity<ShaleRootView>);

    /// A primary window plus the production secondary-window and hotkey loops,
    /// driven by a mock backend that never touches OS shortcuts.
    struct Harness {
        router: HotkeyWindowRouter,
        primary: OpenWindow,
        new_window_tx: mpsc::Sender<WindowRequest>,
        launch_tx: mpsc::Sender<ForwardedLaunch>,
        commands_rx: mpsc::Receiver<AppCommand>,
        hotkeys: MockHotkeyController,
        ui_stop: CancellationToken,
        events: broadcast::Sender<CoreEvent>,
        _daemon: HotkeyDaemon,
    }

    impl Harness {
        fn new(cx: &mut TestAppContext) -> Self {
            Self::build(false, cx)
        }

        fn standalone_primary(cx: &mut TestAppContext) -> Self {
            Self::build(true, cx)
        }

        fn build(primary_is_quick_ask: bool, cx: &mut TestAppContext) -> Self {
            let (backend, hotkeys) = MockHotkeyBackend::new(Platform::MacOs);
            let (mut daemon, hotkey_rx) = HotkeyDaemon::new(Box::new(backend));
            daemon.start();
            daemon
                .register(ShortcutBinding::default_quick_ask())
                .expect("register mock Quick Ask shortcut");

            let router = HotkeyWindowRouter::default();
            let ui_stop = CancellationToken::new();
            let (commands_tx, commands_rx) = mpsc::channel(64);
            let primary_cmd_tx = commands_tx.clone();
            let on_command: CommandCallback = Arc::new(move |cmd| {
                let _ = primary_cmd_tx.try_send(cmd);
            });
            let win_cmd_tx = commands_tx;
            let (events, _) = broadcast::channel(16);
            let (new_window_tx, new_window_rx) = mpsc::channel(8);
            let qa_tx = new_window_tx.clone();
            let on_open_quick_ask: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                let _ = qa_tx.try_send(WindowRequest::OpenQuickAsk);
            });
            let promote_tx = new_window_tx.clone();
            let on_promote_to_chat: PromoteQuickAskCallback =
                Arc::new(move |from_window, conversation_id| {
                    let _ = promote_tx.try_send(WindowRequest::PromoteQuickAsk {
                        from_window,
                        conversation_id,
                    });
                });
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
                let primary_promote = Arc::clone(&on_promote_to_chat);
                gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
                    let view = cx.new(|cx| {
                        if primary_is_quick_ask {
                            ShaleRootView::quick_ask_window(
                                ShaleUiState::default(),
                                primary_command,
                                window,
                                cx,
                            )
                            .with_promote_to_chat_callback(primary_promote)
                        } else {
                            ShaleRootView::with_state(
                                ShaleUiState::default(),
                                primary_command,
                                window,
                                cx,
                            )
                        }
                    });
                    primary_router.register(&view, window, cx);
                    view
                })
                .detach();

                spawn_secondary_window_loop(
                    cx,
                    SecondaryWindowBridgeConfig {
                        event_broadcaster: events.clone().into(),
                        new_window_rx,
                        launch_rx,
                        open_urls_rx: mpsc::channel(1).1,
                        initial_open_targets: Vec::new(),
                        primary_opened_rx,
                        restore_first_workspace: false,
                        on_window_command: Arc::new(move |_, cmd| {
                            let _ = win_cmd_tx.try_send(cmd);
                        }),
                        refused_commands: watch::channel(RefusedCommands::default()).1,
                        on_new_window: Arc::new(|_| {}),
                        on_promote_to_chat,
                        on_in_app_shortcuts_changed: Arc::new(|_| {}),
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
                    run_hotkey_event_loop(loop_router, hotkey_rx, on_open_quick_ask, loop_stop, cx)
                        .await;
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
                commands_rx,
                hotkeys,
                ui_stop,
                events,
                _daemon: daemon,
            }
        }

        fn open_secondary(&self, cx: &mut TestAppContext) -> OpenWindow {
            let before = self.router.windows.borrow().len();
            self.new_window_tx
                .try_send(WindowRequest::Workspace(None))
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

    #[gpui::test]
    fn hotkey_opens_and_toggles_floating_quick_ask_without_activating_workspace(
        cx: &mut TestAppContext,
    ) {
        let harness = Harness::new(cx);
        deactivate(cx);

        // First press opens a dedicated standalone floating Quick Ask panel.
        harness.press_quick_ask(cx);
        assert_eq!(cx.windows().len(), 2);
        let panel = newest_window(&harness.router);
        assert_ne!(panel.0, harness.primary.0);
        assert!(is_standalone(&panel, cx));
        assert!(!quick_ask_open(&harness.primary, cx));
        assert_ne!(
            cx.update(|cx| cx.active_window()),
            Some(harness.primary.0),
            "global Quick Ask hotkey must never activate the main workspace window"
        );
        assert_eq!(cx.update(|cx| cx.active_window()), Some(panel.0));

        // Second press toggles the floating Quick Ask panel closed cleanly, even while
        // another app is in front.
        deactivate(cx);
        harness.press_quick_ask(cx);
        assert_eq!(cx.windows().len(), 1);
        assert!(!quick_ask_open(&harness.primary, cx));
        assert!(
            cx.update(|cx| cx.active_window()).is_none(),
            "dismissing Quick Ask must not activate the main workspace window"
        );
    }

    #[gpui::test]
    fn hotkey_reaches_floating_panel_after_primary_closes(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
        let secondary = harness.open_secondary(cx);
        // The closed window must be skipped even when it was the most recent one.
        activate(&harness.primary, cx);
        close(&harness.primary, cx);
        deactivate(cx);

        // The issue reports that every later press is lost too, so toggle twice.
        for _ in 0..2 {
            harness.press_quick_ask(cx);
            assert_eq!(cx.windows().len(), 2);
            let panel = newest_window(&harness.router);
            assert!(is_standalone(&panel, cx));
            assert!(!quick_ask_open(&secondary, cx));

            harness.press_quick_ask(cx);
            assert_eq!(cx.windows().len(), 1);
            assert!(!quick_ask_open(&secondary, cx));
        }
    }

    #[gpui::test]
    fn escape_dismisses_floating_quick_ask_panel_cleanly(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
        deactivate(cx);

        harness.press_quick_ask(cx);
        assert_eq!(cx.windows().len(), 2);
        let panel = newest_window(&harness.router);
        assert!(is_standalone(&panel, cx));

        let mut vcx = VisualTestContext::from_window(panel.0, cx);
        vcx.simulate_keystrokes("escape");
        cx.run_until_parked();

        assert_eq!(cx.windows().len(), 1);
        assert_eq!(cx.windows()[0].window_id(), harness.primary.0.window_id());
        assert!(!quick_ask_open(&harness.primary, cx));
    }

    #[gpui::test]
    fn promote_to_chat_activates_existing_workspace_window_and_closes_panel(
        cx: &mut TestAppContext,
    ) {
        let mut harness = Harness::new(cx);
        deactivate(cx);
        harness.press_quick_ask(cx);
        let panel = newest_window(&harness.router);
        assert!(is_standalone(&panel, cx));
        let panel_view = panel.1.upgrade().expect("panel alive");

        // Trigger Promote-to-Chat inside the floating panel and emit the saved event.
        cx.update_window(panel.0, |_, window, cx| {
            panel_view.update(cx, |view, cx| {
                view.state_mut().quick_ask.prompt = "Hello floating panel".into();
                view.state_mut().quick_ask.answered_prompt = Some("Hello floating panel".into());
                view.state_mut().quick_ask.response = "Hi there".into();
                view.state_mut().quick_ask.response_status =
                    Some(shale_core::MessageStatus::Complete);
                view.state_mut().quick_ask.provider = shale_core::ProviderKind::Ollama;
                view.state_mut().quick_ask.model_id = "llama3".into();
                view.state_mut()
                    .configured_keys
                    .push(shale_core::ProviderKind::Ollama);
                let input = view.quick_ask_input().clone();
                input.update(cx, |i, cx| i.set_value("Hello floating panel", window, cx));
                view.apply_core_event(CoreEvent::QuickAskTriggered, window, cx);
                assert!(view.state().standalone_quick_ask);
            });
        })
        .expect("panel open");
        let mut vcx = VisualTestContext::from_window(panel.0, cx);
        vcx.dispatch_action(shale_ui::actions::SendPrompt);
        cx.run_until_parked();

        let promoted_id = std::iter::from_fn(|| harness.commands_rx.try_recv().ok())
            .find_map(|cmd| match cmd {
                AppCommand::PromoteQuickAsk {
                    conversation_id, ..
                } => conversation_id,
                _ => None,
            })
            .expect("PromoteQuickAsk command emitted");

        let mut conv = Conversation::new("Promoted");
        conv.id = promoted_id;
        let _ = harness.events.send(CoreEvent::ConversationLoaded {
            tree: Box::new(ConversationTree::new(conv)),
        });
        cx.run_until_parked();

        assert_eq!(cx.windows().len(), 1);
        assert_eq!(cx.update(|cx| cx.active_window()), Some(harness.primary.0));
        let selected: Vec<_> = std::iter::from_fn(|| harness.commands_rx.try_recv().ok())
            .filter_map(|cmd| match cmd {
                AppCommand::SelectConversation { conversation_id } => Some(conversation_id),
                _ => None,
            })
            .collect();
        assert_eq!(selected, [promoted_id]);
    }

    #[gpui::test]
    fn promote_to_chat_from_sole_quick_ask_opens_workspace_before_closing_panel(
        cx: &mut TestAppContext,
    ) {
        let mut harness = Harness::standalone_primary(cx);
        let saw_empty = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_empty_hook = Arc::clone(&saw_empty);
        cx.update(|cx| {
            cx.on_window_closed(move |cx, _| {
                if cx.windows().is_empty() {
                    saw_empty_hook.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            })
            .detach();
        });

        let panel_view = harness.primary.1.upgrade().expect("panel alive");
        cx.update_window(harness.primary.0, |_, window, cx| {
            panel_view.update(cx, |view, cx| {
                view.state_mut().quick_ask.prompt = "Start a chat".into();
                view.state_mut().quick_ask.answered_prompt = Some("Start a chat".into());
                view.state_mut().quick_ask.response = "Started".into();
                view.state_mut().quick_ask.response_status =
                    Some(shale_core::MessageStatus::Complete);
                view.state_mut().quick_ask.provider = shale_core::ProviderKind::Ollama;
                view.state_mut().quick_ask.model_id = "llama3".into();
                let input = view.quick_ask_input().clone();
                input.update(cx, |i, cx| i.set_value("Start a chat", window, cx));
            });
        })
        .expect("panel open");
        let mut vcx = VisualTestContext::from_window(harness.primary.0, cx);
        vcx.dispatch_action(shale_ui::actions::SendPrompt);
        cx.run_until_parked();

        let promoted_id = std::iter::from_fn(|| harness.commands_rx.try_recv().ok())
            .find_map(|cmd| match cmd {
                AppCommand::PromoteQuickAsk {
                    conversation_id, ..
                } => conversation_id,
                _ => None,
            })
            .expect("PromoteQuickAsk emitted");
        // Primary standalone window does not subscribe to `events`, so deliver directly.
        cx.update_window(harness.primary.0, |_, window, cx| {
            let mut conv = Conversation::new("Started");
            conv.id = promoted_id;
            panel_view.update(cx, |view, cx| {
                view.apply_core_event(
                    CoreEvent::ConversationLoaded {
                        tree: Box::new(ConversationTree::new(conv)),
                    },
                    window,
                    cx,
                );
            });
        })
        .expect("panel open");
        cx.run_until_parked();

        assert!(
            !saw_empty.load(std::sync::atomic::Ordering::SeqCst),
            "app must never hit zero open windows while promoting Quick Ask to a workspace window"
        );
        assert_eq!(cx.windows().len(), 1);
        let opened = newest_window(&harness.router);
        assert_ne!(opened.0, harness.primary.0);
        assert!(!is_standalone(&opened, cx));
        assert_eq!(cx.update(|cx| cx.active_window()), Some(opened.0));
    }

    #[gpui::test]
    fn non_quick_ask_event_prefers_focused_then_most_recently_active_window(
        cx: &mut TestAppContext,
    ) {
        let harness = Harness::new(cx);
        let second = harness.open_secondary(cx);
        let third = harness.open_secondary(cx);

        let notify = |title: &str| CoreEvent::Notification {
            level: shale_core::NotificationLevel::Info,
            title: title.into(),
            message: "detail".into(),
        };

        activate(&second, cx);
        activate(&harness.primary, cx);
        cx.update(|cx| assert!(harness.router.deliver(notify("first"), cx)));
        assert_eq!(
            cx.update(|cx| harness
                .primary
                .1
                .upgrade()
                .unwrap()
                .read(cx)
                .state()
                .notifications
                .len()),
            1
        );
        assert!(cx.update(|cx| {
            second
                .1
                .upgrade()
                .unwrap()
                .read(cx)
                .state()
                .notifications
                .is_empty()
        }));
        assert!(cx.update(|cx| {
            third
                .1
                .upgrade()
                .unwrap()
                .read(cx)
                .state()
                .notifications
                .is_empty()
        }));

        // `second` was active more recently than `third`, although `third` is newer.
        close(&harness.primary, cx);
        cx.update(|cx| assert!(harness.router.deliver(notify("second"), cx)));
        assert_eq!(
            cx.update(|cx| second
                .1
                .upgrade()
                .unwrap()
                .read(cx)
                .state()
                .notifications
                .len()),
            1
        );
        assert!(cx.update(|cx| {
            third
                .1
                .upgrade()
                .unwrap()
                .read(cx)
                .state()
                .notifications
                .is_empty()
        }));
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
    fn forwarded_quick_ask_opens_a_floating_panel_without_raising_workspace(
        cx: &mut TestAppContext,
    ) {
        let harness = Harness::new(cx);
        deactivate(cx);
        assert!(harness.launch(LaunchKind::QuickAsk, cx));
        let first = newest_window(&harness.router);
        assert!(is_standalone(&first, cx));
        assert!(!quick_ask_open(&harness.primary, cx));
        assert_ne!(cx.update(|cx| cx.active_window()), Some(harness.primary.0));
        assert_eq!(cx.windows().len(), 2);

        // It has the focus now, so invoking Quick Ask again does not add a window.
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
        let harness = Harness::new(cx);
        activate(&harness.primary, cx);
        assert!(harness.launch(LaunchKind::QuickAsk, cx));
        assert!(quick_ask_open(&harness.primary, cx));
        assert_eq!(cx.windows().len(), 1);
    }

    #[gpui::test]
    fn forwarded_plain_launch_opens_a_focused_workspace_window(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
        deactivate(cx);
        assert!(harness.launch(LaunchKind::OpenWindow, cx));
        let opened = newest_window(&harness.router);
        assert_eq!(cx.windows().len(), 2);
        assert!(!is_standalone(&opened, cx));
        assert_eq!(cx.update(|cx| cx.active_window()), Some(opened.0));
    }

    #[gpui::test]
    fn launch_that_gave_up_opens_nothing(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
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
