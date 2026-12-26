//! GPUI window bootstrap, multi-window spawner, and UI-engine event bridge helpers.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, AsyncApp, Bounds, DisplayId, Entity, Pixels, WeakEntity,
    WindowBounds, WindowKind, WindowOptions, px, size,
};
use shale_app::cli::{
    DatabaseLocationNotice, RestoreNotice, StartupNotice, adjust_event_for_secret_status,
    integrity_check_notification, secret_store_status_event, write_bench_latency_capture,
};
use shale_app::engine::InitialConversation;
use shale_app::system_appearance::StartupAppearance;
use shale_app::{
    APP_ID, ActivationToken, CoreEventReceiver, DeferredHotkeyDaemon, ForwardedLaunch, HotkeyEvent,
    HotkeyRequest, LaunchKind, LazyEventBroadcaster, RefusedCommands, RssDemandTracker,
    RssSnapshot, RssTelemetryControl, StartupTracer, rss_bytes_to_mib,
};
use shale_core::session::WindowPlacement;
use shale_core::{
    AppCommand, AppPreferences, ConversationId, CoreEvent, Notice, NoticeScope, NotificationLevel,
    WindowId,
};
use shale_store::secrets::{
    DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS, DeferredSecretStore, IntegrityCheckOutcome,
    run_throttled_integrity_check_weak,
};
use shale_store::{MaintenanceReport, StorageMaintenance, Store};
use shale_ui::{
    CommandCallback, NativeLatencyBenchConfig, NewWindowCallback, PromoteQuickAskCallback,
    RssVisibilityCallback, STANDALONE_QUICK_ASK_MIN_SIZE, ShaleRootView, ShaleUiState,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::app_lifecycle::{ShutdownCoordinator, write_bench_ready_file};
use crate::cursor_display::{cursor_display_id, resolve_display_id};
use crate::hotkey_router::{HotkeyWindowRouter, run_hotkey_event_loop};
use crate::notice_router::{NoticeRouter, run_notice_loop};
use crate::session::{
    SessionRecorder, expect_initial_conversation, restored_window_bounds, track_window,
};

/// Smallest size of a workspace window, in logical pixels.
const MIN_WINDOW_SIZE: (f32, f32) = (900.0, 600.0);

/// Maximum number of queued [`CoreEvent`]s applied per UI event-loop wakeup.
const MAX_EVENTS_PER_TICK: usize = 64;

/// Window creation and activation requests handled by [`spawn_secondary_window_loop`].
pub(crate) enum WindowRequest {
    /// Opens a new workspace window, optionally focused on a conversation.
    Workspace(Option<ConversationId>),
    /// Opens a dedicated floating Quick Ask panel over the active display/Space.
    OpenQuickAsk,
    /// Opens or focuses a workspace window showing a conversation promoted from
    /// `from_window`, closing `from_window` afterward so the app never exits during handoff.
    PromoteQuickAsk {
        from_window: gpui_kit::WindowId,
        conversation_id: ConversationId,
    },
}

/// Returns the user's home directory from the environment, without any filesystem I/O.
fn home_dir_from_env() -> Option<PathBuf> {
    // On Windows, `HOME` may name the private home of an MSYS or Git shell.
    let (first, second) = if cfg!(windows) {
        ("USERPROFILE", "HOME")
    } else {
        ("HOME", "USERPROFILE")
    };
    std::env::var_os(first)
        .or_else(|| std::env::var_os(second))
        .map(PathBuf::from)
}

/// Returns `false` for window-scoped [`CoreEvent`] variants that belong to a
/// different window, avoiding unnecessary cross-window wakes and updates.
fn should_deliver_event_to_window(
    event: &CoreEvent,
    target_window_id: WindowId,
    is_primary: bool,
) -> bool {
    match event {
        CoreEvent::SearchResults { window_id, .. }
        | CoreEvent::SearchConversationHits { window_id, .. }
        | CoreEvent::SearchFailed { window_id, .. }
        | CoreEvent::SaveDestinationChecked { window_id, .. }
        | CoreEvent::LibraryTransferUpdated { window_id, .. }
        | CoreEvent::ArenaSessionsListed { window_id, .. }
        | CoreEvent::ArenaSessionsListFailed { window_id }
        | CoreEvent::ArenaSessionLoaded { window_id, .. }
        | CoreEvent::ComposerDraftLoaded { window_id, .. }
        | CoreEvent::ExportNeedsReplaceConfirmation { window_id, .. } => {
            *window_id == target_window_id
        }
        // `NoticeRouter` picks the window for these.
        CoreEvent::Notification { .. } => false,
        // The engine knows the primary window as `None`.
        CoreEvent::ConversationLoadFailed { window_id, .. }
        | CoreEvent::OpenUrlActionRequested { window_id, .. }
        | CoreEvent::ImportFileProposed { window_id, .. }
        | CoreEvent::McpInstallProposed { window_id, .. } => {
            window_id.map_or(is_primary, |id| id == target_window_id)
        }
        _ => true,
    }
}

struct RssWindowEntry {
    window_id: Option<gpui_kit::WindowId>,
    target: Option<(AnyWindowHandle, WeakEntity<ShaleRootView>)>,
}

struct RssWindowCoordinatorState {
    demand: RssDemandTracker,
    entries: HashMap<u64, RssWindowEntry>,
}

/// Coordinates live-RSS demand and snapshot delivery across all open GPUI windows
/// using a single watch-driven fan-out task and zero per-window polling timers.
pub(crate) struct RssWindowCoordinator {
    inner: Mutex<RssWindowCoordinatorState>,
}

impl RssWindowCoordinator {
    pub(crate) fn new(control: RssTelemetryControl) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(RssWindowCoordinatorState {
                demand: RssDemandTracker::new(control),
                entries: HashMap::new(),
            }),
        })
    }

    fn allocate_slot(&self) -> u64 {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = state.demand.allocate_slot();
        state.entries.insert(
            slot,
            RssWindowEntry {
                window_id: None,
                target: None,
            },
        );
        slot
    }

    fn visibility_callback(self: &Arc<Self>, slot: u64) -> RssVisibilityCallback {
        let coordinator = Arc::clone(self);
        Arc::new(move |visible| {
            coordinator.set_slot_visible(slot, visible);
        })
    }

    fn set_slot_visible(&self, slot: u64, visible: bool) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.entries.contains_key(&slot) {
            state.demand.set_slot_visible(slot, visible);
        }
    }

    fn attach_window(
        &self,
        slot: u64,
        window_handle: AnyWindowHandle,
        view: WeakEntity<ShaleRootView>,
    ) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.entries.get_mut(&slot) {
            entry.window_id = Some(window_handle.window_id());
            entry.target = Some((window_handle, view));
            if state.demand.is_slot_visible(slot) {
                state.demand.trigger_refresh_if_active();
            }
        }
    }

    fn unregister_window(&self, window_id: gpui_kit::WindowId) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matching: Vec<u64> = state
            .entries
            .iter()
            .filter_map(|(&slot, entry)| (entry.window_id == Some(window_id)).then_some(slot))
            .collect();
        for slot in matching {
            state.entries.remove(&slot);
            state.demand.remove_slot(slot);
        }
    }

    fn remove_slots(&self, slots: &[u64]) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for &slot in slots {
            state.entries.remove(&slot);
            state.demand.remove_slot(slot);
        }
    }

    fn visible_targets(&self) -> Vec<(u64, AnyWindowHandle, WeakEntity<ShaleRootView>)> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .entries
            .iter()
            .filter_map(|(&slot, entry)| {
                if !state.demand.is_slot_visible(slot) {
                    return None;
                }
                entry
                    .target
                    .as_ref()
                    .map(|(handle, view)| (slot, *handle, view.clone()))
            })
            .collect()
    }
}

/// Spawns the single watch-driven RSS fan-out task shared across all windows: zero GPUI
/// timers and zero idle wakeups when paused or when RSS remains steady.
pub(crate) fn spawn_rss_fanout_task(
    cx: &mut gpui::App,
    rss_coordinator: Arc<RssWindowCoordinator>,
    mut rss_update_rx: watch::Receiver<RssSnapshot>,
    ui_stop: CancellationToken,
) {
    // A closed window's event task keeps its view alive until the next event, so the
    // view's `Drop` comes too late to end that window's demand for samples.
    let closed_windows = Arc::clone(&rss_coordinator);
    cx.on_window_closed(move |_cx, window_id| closed_windows.unregister_window(window_id))
        .detach();

    cx.spawn(async move |cx| {
        loop {
            let snapshot = tokio::select! {
                biased;
                () = ui_stop.cancelled() => break,
                changed = rss_update_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    *rss_update_rx.borrow_and_update()
                }
            };
            if snapshot.bytes == 0 {
                continue;
            }
            let rss_mb = rss_bytes_to_mib(snapshot.bytes);
            let targets = rss_coordinator.visible_targets();
            if targets.is_empty() {
                continue;
            }
            let mut closed_slots = Vec::new();
            for (slot_id, window_handle, weak_view) in targets {
                let updated = window_handle.update(cx, |_, window, cx| {
                    let _ = weak_view.update(cx, |view, cx| {
                        view.apply_rss_mb_if_visible(rss_mb, window, cx);
                    });
                });
                if updated.is_err() {
                    closed_slots.push(slot_id);
                }
            }
            if !closed_slots.is_empty() {
                rss_coordinator.remove_slots(&closed_slots);
            }
        }
    })
    .detach();
}

/// Tells the engine once `window` has closed, so it can drop that window's queued
/// work. Stops observing when the returned subscription is dropped.
fn report_window_closed(
    cx: &gpui::App,
    window: AnyWindowHandle,
    window_id: WindowId,
    on_command: CommandCallback,
) -> gpui::Subscription {
    cx.on_window_closed(move |_, closed| {
        if closed == window.window_id() {
            on_command(AppCommand::WindowClosed { window_id });
        }
    })
}

pub(crate) struct SecondaryWindowBridgeConfig {
    pub(crate) event_broadcaster: LazyEventBroadcaster,
    pub(crate) new_window_rx: mpsc::Receiver<WindowRequest>,
    /// Requests handed over by later `shale` launches on the same database.
    pub(crate) launch_rx: mpsc::Receiver<ForwardedLaunch>,
    /// URLs delivered by the platform `on_open_urls` hook (macOS).
    pub(crate) open_urls_rx: mpsc::Receiver<String>,
    /// CLI URLs or document paths passed on cold start.
    pub(crate) initial_open_targets: Vec<shale_app::ResolvedOpenTarget>,
    /// Resolves once the primary window is open.
    pub(crate) primary_opened_rx: oneshot::Receiver<()>,
    /// Whether the first workspace window opens at the saved place and with the saved chat,
    /// because the primary window is a Quick Ask one.
    pub(crate) restore_first_workspace: bool,
    /// Sends a command to the engine on behalf of the given secondary window.
    pub(crate) on_window_command: Arc<dyn Fn(WindowId, AppCommand) + Send + Sync>,
    pub(crate) refused_commands: watch::Receiver<RefusedCommands>,
    pub(crate) on_new_window: NewWindowCallback,
    pub(crate) on_promote_to_chat: PromoteQuickAskCallback,
    pub(crate) on_in_app_shortcuts_changed: shale_ui::views::InAppShortcutsCallback,
    pub(crate) rss_atomic: Arc<AtomicU64>,
    pub(crate) rss_coordinator: Arc<RssWindowCoordinator>,
    pub(crate) deferred_secrets: Arc<DeferredSecretStore>,
    pub(crate) hotkey_router: HotkeyWindowRouter,
    pub(crate) session: Arc<SessionRecorder>,
    pub(crate) ui_stop: CancellationToken,
}

pub(crate) struct PrimaryWindowBridgeConfig {
    pub(crate) quick_ask: bool,
    pub(crate) startup_notices: Vec<StartupNotice>,
    pub(crate) restore_notice: Option<RestoreNotice>,
    pub(crate) location_notices: Vec<DatabaseLocationNotice>,
    /// Shown once when other users can write to the database folder.
    pub(crate) folder_warning: Option<String>,
    /// Warning when `keymap.json` exists but could not be read or parsed.
    pub(crate) keymap_warning: Option<String>,
    /// Invalid keymap entries skipped while loading `keymap.json` and saved preferences.
    pub(crate) startup_keymap_issues: Vec<shale_ui::KeymapIssue>,
    /// Sanitized override blocks loaded from `keymap.json` at startup.
    pub(crate) file_keybindings: Vec<shale_core::shortcut::KeymapOverrideBlock>,
    /// Preferences the first frame takes its theme from.
    pub(crate) startup_preferences: AppPreferences,
    /// The system's light or dark setting for the first frame, where GPUI learns it later.
    pub(crate) startup_appearance: StartupAppearance,
    pub(crate) bench_ready_file: Option<PathBuf>,
    /// Opt-in native-window latency probe output path & config (`None` in normal launches).
    pub(crate) bench_latency: Option<(PathBuf, NativeLatencyBenchConfig)>,
    pub(crate) startup_trace: StartupTracer,
    pub(crate) on_command: CommandCallback,
    pub(crate) on_new_window: NewWindowCallback,
    pub(crate) on_open_quick_ask: Arc<dyn Fn() + Send + Sync>,
    pub(crate) on_promote_to_chat: PromoteQuickAskCallback,
    pub(crate) on_in_app_shortcuts_changed: shale_ui::views::InAppShortcutsCallback,
    pub(crate) event_rx: CoreEventReceiver,
    pub(crate) notice_rx: Option<mpsc::Receiver<Notice>>,
    pub(crate) refused_commands: watch::Receiver<RefusedCommands>,
    pub(crate) hotkey_rx: mpsc::Receiver<HotkeyEvent>,
    pub(crate) primary_opened_tx: oneshot::Sender<()>,
    pub(crate) hotkey_router: HotkeyWindowRouter,
    pub(crate) session: Arc<SessionRecorder>,
    pub(crate) initial_conversation: InitialConversation,
    /// Optional main-thread hotkey starter scheduled after the first frame
    /// (populated on macOS where Carbon HIToolbox APIs are main-thread-only).
    pub(crate) deferred_hotkey_inline: Option<Arc<DeferredHotkeyDaemon>>,
    pub(crate) deferred_secrets: Arc<DeferredSecretStore>,
    pub(crate) rss_atomic: Arc<AtomicU64>,
    pub(crate) rss_coordinator: Arc<RssWindowCoordinator>,
    pub(crate) integrity_store: Weak<Store>,
    pub(crate) integrity_db_path: PathBuf,
    pub(crate) shutdown: Arc<ShutdownCoordinator>,
}

/// Time between background storage maintenance passes. This is also the longest
/// time that deleted text normally stays in the `-wal` file of a running app.
const STORAGE_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(30);

/// Time without database writes before an older database is compacted. The last
/// part of a compaction cannot be cancelled, so it must not start while a reply
/// is being saved or the user is working.
const COMPACTION_QUIET_PERIOD: Duration = Duration::from_secs(2 * 60);

/// Applies Shale's application id to `options`.
///
/// Without an id, GPUI leaves the Wayland app id and X11 `WM_CLASS` unset, so shells
/// cannot match the window to its desktop entry, and `Window::activate_window` does
/// nothing on Wayland. Every window Shale opens must therefore go through this.
pub(crate) fn with_app_id(options: WindowOptions) -> WindowOptions {
    WindowOptions {
        app_id: Some(APP_ID.to_owned()),
        ..options
    }
}

/// Trades the strong root view handle for a weak one, plus a token that is cancelled when
/// the view is released (as soon as its window closes) or when the UI stops.
///
/// Per-window tasks end on this token. It takes the strong handle by value because one left
/// in a long-lived task, even as a shadowed variable, would keep the closed window's whole
/// UI state in memory and the token pending.
fn release_view_to_window(
    view: Entity<ShaleRootView>,
    ui_stop: &CancellationToken,
    cx: &gpui::App,
) -> (WeakEntity<ShaleRootView>, CancellationToken) {
    let closed = ui_stop.child_token();
    let on_release = closed.clone();
    cx.observe_release(&view, move |_, _| on_release.cancel())
        .detach();
    (view.downgrade(), closed)
}

/// Bounds of a window that is about to open while it is neither maximized nor full-screen.
fn normal_bounds(options: &WindowOptions) -> Bounds<Pixels> {
    options.window_bounds.unwrap_or_default().get_bounds()
}

/// Options for the standalone floating Quick Ask panel.
///
/// Uses [`WindowKind::PopUp`] so macOS places it in a non-activating `NSPanel` at
/// `NSPopUpWindowLevel` with `CanJoinAllSpaces | FullScreenAuxiliary` (so it appears
/// over full-screen apps without switching Spaces), and Windows creates a borderless
/// topmost tool window. The panel is centered on `cursor_display` when connected,
/// falling back to the active window's display and then the primary display.
pub(crate) fn quick_ask_window_options(
    cursor_display: Option<DisplayId>,
    cx: &mut gpui::App,
) -> WindowOptions {
    let active_window_display = cx.active_window().and_then(|handle| {
        handle
            .update(cx, |_, window, cx| window.display(cx).map(|d| d.id()))
            .ok()
            .flatten()
    });
    let available: Vec<DisplayId> = cx.displays().into_iter().map(|d| d.id()).collect();
    let primary = cx.primary_display().map(|d| d.id());
    let display_id = resolve_display_id(cursor_display, active_window_display, &available, primary);
    let (min_width, min_height) = STANDALONE_QUICK_ASK_MIN_SIZE;
    with_app_id(WindowOptions {
        kind: WindowKind::PopUp,
        window_bounds: Some(WindowBounds::centered(
            display_id,
            size(px(680.), px(420.)),
            cx,
        )),
        display_id,
        window_min_size: Some(size(px(min_width), px(min_height))),
        titlebar: None,
        focus: true,
        show: true,
        ..Default::default()
    })
}

/// Options of the first window. `last_placement` is where the last used workspace
/// window was. Quick Ask always opens centered as a floating panel on the cursor display.
fn primary_window_options(
    quick_ask: bool,
    last_placement: Option<&WindowPlacement>,
    cx: &mut gpui::App,
) -> WindowOptions {
    if quick_ask {
        return quick_ask_window_options(cursor_display_id(cx), cx);
    }
    let (display_id, window_bounds) = last_placement
        .and_then(|placement| restored_window_bounds(placement, MIN_WINDOW_SIZE, cx))
        .map_or_else(
            || {
                let default_size = size(px(1440.), px(900.));
                (None, WindowBounds::centered(None, default_size, cx))
            },
            |(display_id, bounds)| (Some(display_id), bounds),
        );
    with_app_id(WindowOptions {
        window_bounds: Some(window_bounds),
        // The bounds are only valid on this screen.
        display_id,
        window_min_size: Some(size(px(MIN_WINDOW_SIZE.0), px(MIN_WINDOW_SIZE.1))),
        ..TitleBar::window_options()
    })
}

fn secondary_window_options(cx: &gpui::App) -> WindowOptions {
    with_app_id(WindowOptions {
        window_bounds: Some(WindowBounds::centered(None, size(px(1360.), px(860.)), cx)),
        window_min_size: Some(size(px(MIN_WINDOW_SIZE.0), px(MIN_WINDOW_SIZE.1))),
        ..TitleBar::window_options()
    })
}

/// Brings a window that was opened for another process to the front.
///
/// On Wayland this needs the activation token that the compositor gave that process.
/// Without one, the compositor alone decides whether the new window gets the focus.
fn bring_launched_window_forward(
    activation_token: Option<&ActivationToken>,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) {
    #[cfg(target_os = "linux")]
    if let Some(token) = activation_token
        && crate::wayland_activation::activate_with_token(window, token)
    {
        return;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = activation_token;
    cx.activate(true);
    window.activate_window();
}

/// Gives keyboard focus to a floating Quick Ask panel without activating the whole
/// application (`cx.activate(true)`), so macOS never switches Spaces away from a
/// full-screen app to reveal the main workspace window.
fn focus_quick_ask_panel(activation_token: Option<&ActivationToken>, window: &mut gpui::Window) {
    #[cfg(target_os = "linux")]
    {
        if let Some(token) = activation_token
            && crate::wayland_activation::activate_with_token(window, token)
        {
            return;
        }
        if let Ok(raw_window) = raw_window_handle::HasWindowHandle::window_handle(window)
            && let raw_window_handle::RawWindowHandle::Xcb(xcb) = raw_window.as_raw()
        {
            // X11 `WindowKind::PopUp` sets `override_redirect`, so the window manager
            // ignores `_NET_ACTIVE_WINDOW`. Raise and focus the mapped window directly.
            let xid = xcb.window.get();
            window.on_next_frame(move |_, cx| {
                cx.background_executor()
                    .spawn(async move { focus_x11_popup(xid) })
                    .detach();
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = activation_token;
    window.activate_window();
}

/// Raises and sets input focus on an X11 `override_redirect` Quick Ask popup window.
#[cfg(target_os = "linux")]
fn focus_x11_popup(xid: u32) {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt as _, InputFocus, StackMode};

    let Ok((conn, _)) = x11rb::connect(None) else {
        return;
    };
    let _ = conn.configure_window(xid, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, xid, x11rb::CURRENT_TIME);
    let _ = conn.flush();
}

/// Whether a launch from another process can bring an open window to the front.
///
/// Wayland does not let an application raise its own window, and X11 window managers
/// often only mark it as urgent. A new window does appear in front of the user there.
const LAUNCH_CAN_RAISE_WINDOWS: bool = !cfg!(any(target_os = "linux", target_os = "freebsd"));

/// Routes an incoming URL or file command to the most recently active workspace
/// window (never a standalone Quick Ask window), raising it when possible.
fn route_command_to_workspace_window(
    hotkey_router: &HotkeyWindowRouter,
    on_window_command: &Arc<dyn Fn(WindowId, AppCommand) + Send + Sync>,
    activation_token: Option<&ActivationToken>,
    cmd: &AppCommand,
    cx: &mut AsyncApp,
) -> bool {
    let target = cx.update(|cx| {
        let open = hotkey_router.open_windows(cx);
        let (handle, view) = open
            .into_iter()
            .find(|(_, view)| !view.read(cx).state().standalone_quick_ask)?;
        let win_id = view.read(cx).state().window_id;
        if LAUNCH_CAN_RAISE_WINDOWS || activation_token.is_some() {
            let _ = handle.update(cx, |_, window, cx| {
                bring_launched_window_forward(activation_token, window, cx);
            });
        }
        Some(win_id)
    });
    let Some(win_id) = target else {
        return false;
    };
    on_window_command(win_id, cmd.clone());
    true
}

/// Spawns the listener that opens further windows sharing the single `ShaleEngine` & `Store`,
/// for in-app requests, global Quick Ask triggers, promote-to-chat handoffs, and launches
/// forwarded by a second `shale` process.
pub(crate) fn spawn_secondary_window_loop(cx: &mut gpui::App, cfg: SecondaryWindowBridgeConfig) {
    let SecondaryWindowBridgeConfig {
        event_broadcaster,
        mut new_window_rx,
        mut launch_rx,
        mut open_urls_rx,
        initial_open_targets,
        primary_opened_rx,
        mut restore_first_workspace,
        on_window_command,
        refused_commands,
        on_new_window,
        on_promote_to_chat,
        on_in_app_shortcuts_changed,
        rss_atomic,
        rss_coordinator,
        deferred_secrets,
        hotkey_router,
        session,
        ui_stop,
    } = cfg;

    cx.spawn(async move |cx| {
        // A launch can arrive before the first window is up. That window may be the one
        // to answer it, and in-app requests cannot come from anywhere else.
        tokio::select! {
            biased;
            () = ui_stop.cancelled() => return,
            _ = primary_opened_rx => {}
        }
        let mut pending_initial = std::collections::VecDeque::from(initial_open_targets);
        // The launch channel is closed when this process runs without the
        // single-instance guard, which must not end in-app window requests.
        let mut launch_open = true;
        let mut open_urls_open = true;
        loop {
            let (mut target_conv, quick_ask, launch, close_after_open, mut pending_open_cmd) =
                if let Some(target) = pending_initial.pop_front() {
                    let cmd = match target {
                        shale_app::ResolvedOpenTarget::Url(url) => AppCommand::OpenUrl { url },
                        shale_app::ResolvedOpenTarget::File(path) => AppCommand::ImportFile { path },
                    };
                    if route_command_to_workspace_window(
                        &hotkey_router,
                        &on_window_command,
                        None,
                        &cmd,
                        cx,
                    ) {
                        continue;
                    }
                    (None, false, None, None, Some(cmd))
                } else {
                    tokio::select! {
                        biased;
                        () = ui_stop.cancelled() => break,
                        req = new_window_rx.recv() => match req {
                            Some(WindowRequest::Workspace(conv_id)) => {
                                (conv_id, false, None, None, None)
                            }
                            Some(WindowRequest::OpenQuickAsk) => (None, true, None, None, None),
                            Some(WindowRequest::PromoteQuickAsk { from_window, conversation_id }) => {
                                let existing = cx.update(|cx| {
                                    hotkey_router.most_recent_workspace_window(cx)
                                });
                                if let Some((ws_handle, ws_view)) = existing {
                                    cx.update(|cx| {
                                        let _ = ws_handle.update(cx, |_, window, cx| {
                                            ws_view.update(cx, |view, cx| {
                                                view.open_conversation_in_chat(conversation_id, window, cx);
                                            });
                                            cx.activate(true);
                                            window.activate_window();
                                        });
                                        if let Some(qa_handle) = hotkey_router.handle_of(from_window, cx) {
                                            let _ = qa_handle.update(cx, |_, window, _| {
                                                window.remove_window();
                                            });
                                        }
                                    });
                                    continue;
                                }
                                (Some(conversation_id), false, None, Some(from_window), None)
                            }
                            None => break,
                        },
                        req = launch_rx.recv(), if launch_open => match req {
                            Some(launch) if launch.is_abandoned() => continue,
                            Some(launch) => {
                                let is_qa = launch.request().kind == LaunchKind::QuickAsk;
                                (None, is_qa, Some(launch), None, None)
                            }
                            None => {
                                launch_open = false;
                                continue;
                            }
                        },
                        url = open_urls_rx.recv(), if open_urls_open => match url {
                            Some(url) => {
                                let cmd = AppCommand::OpenUrl { url };
                                if route_command_to_workspace_window(
                                    &hotkey_router,
                                    &on_window_command,
                                    None,
                                    &cmd,
                                    cx,
                                ) {
                                    continue;
                                }
                                (None, false, None, None, Some(cmd))
                            }
                            None => {
                                open_urls_open = false;
                                continue;
                            }
                        },
                    }
                };

            if let Some(launch_ref) = launch.as_ref()
                && matches!(
                    launch_ref.request().kind,
                    LaunchKind::OpenUrl | LaunchKind::ImportFile
                )
            {
                let cmd = match (launch_ref.request().kind, launch_ref.request().target.clone()) {
                    (LaunchKind::OpenUrl, Some(url)) => AppCommand::OpenUrl { url },
                    (LaunchKind::ImportFile, Some(path)) => AppCommand::ImportFile { path },
                    _ => continue,
                };
                let token = launch_ref.request().activation_token.as_ref();
                if route_command_to_workspace_window(
                    &hotkey_router,
                    &on_window_command,
                    token,
                    &cmd,
                    cx,
                ) {
                    if let Some(launch) = launch {
                        launch.confirm_shown();
                    }
                    continue;
                }
                pending_open_cmd = Some(cmd);
            }

            if quick_ask && launch.is_some() && cx.update(|cx| hotkey_router.show_quick_ask(cx)) {
                if let Some(launch) = launch {
                    launch.confirm_shown();
                }
                continue;
            }

            let mut win_rx = event_broadcaster.subscribe();
            let mut win_state = ShaleUiState::default();
            let win_id = win_state.window_id;
            // Tag everything this window sends (including its own lag resyncs) so its
            // selections never supersede another window's in-flight load.
            let send_window_command = Arc::clone(&on_window_command);
            let on_command: CommandCallback =
                Arc::new(move |cmd: AppCommand| send_window_command(win_id, cmd));
            let win_cmd = Arc::clone(&on_command);
            let win_new_win = Arc::clone(&on_new_window);
            let win_promote = Arc::clone(&on_promote_to_chat);
            let win_shortcuts_cb = Arc::clone(&on_in_app_shortcuts_changed);
            let win_secrets = Arc::clone(&deferred_secrets);
            let win_hotkeys = hotkey_router.clone();
            let win_session = Arc::clone(&session);
            let session_stop = ui_stop.clone();

            win_state.home_dir = home_dir_from_env();
            win_state.multi_window_scoped = true;
            win_state.inherit_global_theme = true;
            win_state.notices_shown_by_app = true;
            win_state.pending_conversation_id = target_conv;
            let restore = !quick_ask && std::mem::take(&mut restore_first_workspace);
            let last_placement = session.window_placement().filter(|_| restore);
            if restore && target_conv.is_none() && pending_open_cmd.is_none() {
                let chat_session = Arc::clone(&session);
                let initial = cx
                    .background_executor()
                    .spawn(async move { chat_session.initial_conversation() })
                    .await;
                if session.skipped_last_chat() {
                    notify_last_chat_skipped(&mut win_state);
                }
                // Without a saved chat, the engine loads none for this window.
                if let InitialConversation::Saved(id) = initial {
                    expect_initial_conversation(&mut win_state, initial);
                    target_conv = Some(id);
                }
            }
            win_state.perf.rss_mb = rss_bytes_to_mib(rss_atomic.load(Ordering::Relaxed));

            let sec_rss_slot = rss_coordinator.allocate_slot();
            let sec_rss_cb = rss_coordinator.visibility_callback(sec_rss_slot);
            let open_secondary = cx.update(|cx| {
                let opts = if quick_ask {
                    quick_ask_window_options(cursor_display_id(cx), cx)
                } else if restore {
                    primary_window_options(false, last_placement.as_ref(), cx)
                } else {
                    secondary_window_options(cx)
                };
                let opened_with = normal_bounds(&opts);
                gpui_kit::open_window(opts, cx, move |window, cx| {
                    let view = cx.new(|cx| {
                        let view = if quick_ask {
                            ShaleRootView::quick_ask_window(win_state, win_cmd, window, cx)
                                .with_new_window_callback(win_new_win)
                                .with_promote_to_chat_callback(win_promote)
                        } else {
                            ShaleRootView::with_state(win_state, win_cmd, window, cx)
                                .with_new_window_callback(win_new_win)
                        };
                        view.with_in_app_shortcuts_callback(win_shortcuts_cb)
                            .with_rss_visibility_callback(sec_rss_cb)
                    });
                    win_hotkeys.register(&view, window, cx);
                    if !quick_ask {
                        track_window(
                            &win_session,
                            &view,
                            opened_with,
                            last_placement,
                            session_stop,
                            window,
                            cx,
                        );
                    }
                    view
                })
            });

            let Ok((win_handle, win_view)) = open_secondary.await else {
                rss_coordinator.remove_slots(&[sec_rss_slot]);
                // Dropping `launch` tells the other process that nothing was shown.
                tracing::warn!("failed to open another Shale window");
                continue;
            };
            let (win_view, win_closed) =
                cx.update(|cx| release_view_to_window(win_view, &ui_stop, cx));

            rss_coordinator.attach_window(sec_rss_slot, win_handle, win_view.clone());

            let close_cmd = Arc::clone(&on_command);
            let close_subscription = cx
                .update(|cx| report_window_closed(cx, win_handle, win_id, close_cmd));

            if quick_ask {
                let token = launch
                    .as_ref()
                    .and_then(|l| l.request().activation_token.as_ref());
                let _ = win_handle.update(cx, |_, window, cx| {
                    focus_quick_ask_panel(token, window);
                    let _ = win_view.update(cx, |view, cx| {
                        view.focus_quick_ask_input(window, cx);
                    });
                });
                cx.update(|cx| {
                    hotkey_router.close_unused_quick_asks(win_handle.window_id(), cx);
                });
            } else if let Some(ref launch) = launch {
                let _ = win_handle.update(cx, |_, window, cx| {
                    let token = launch.request().activation_token.as_ref();
                    bring_launched_window_forward(token, window, cx);
                });
            } else if close_after_open.is_some() {
                let _ = win_handle.update(cx, |_, window, cx| {
                    cx.activate(true);
                    window.activate_window();
                });
            }
            if let Some(launch) = launch {
                launch.confirm_shown();
            }
            if let Some(from_window) = close_after_open {
                cx.update(|cx| {
                    if let Some(qa_handle) = hotkey_router.handle_of(from_window, cx) {
                        let _ = qa_handle.update(cx, |_, window, _| window.remove_window());
                    }
                });
            }

            if let Some(cmd) = pending_open_cmd.take() {
                (on_command)(cmd);
            }

            // Hydrate SecretStoreStatus on the secondary window without duplicating
            // the startup warning notification toast.
            let probe_view = win_view.clone();
            let probe_secrets = Arc::clone(&win_secrets);
            let win_status_secrets = Arc::clone(&win_secrets);
            let probe_win = win_handle;
            cx.spawn(async move |cx| {
                let status = cx
                    .background_executor()
                    .spawn(async move { probe_secrets.wait_status() })
                    .await;
                let _ = probe_win.update(cx, |_, window, cx| {
                    // A late probe may have upgraded the store since the wait ended;
                    // never overwrite its event with the older status.
                    let status = win_status_secrets.try_status().unwrap_or(status);
                    let status_event = secret_store_status_event(&status);
                    let _ = probe_view.update(cx, |v, cx| {
                        v.apply_core_event(status_event, window, cx);
                    });
                });
            })
            .detach();

            // Hydrate the newly opened window with current state & requested conversation.
            (on_command)(AppCommand::SyncWindowState);
            if let Some(conv_id) = target_conv {
                (on_command)(AppCommand::SelectConversation {
                    conversation_id: conv_id,
                });
            }

            // Per-window broadcast CoreEvent consumer.
            let resync_cmd = Arc::clone(&on_command);
            let mut refused_rx = refused_commands.clone();
            refused_rx.borrow_and_update();
            cx.spawn(async move |cx| {
                let _close_subscription = close_subscription;
                loop {
                    let mut lagged_skipped: u64 = 0;
                    let first_event = tokio::select! {
                        biased;
                        () = win_closed.cancelled() => break,
                        // Reload as after a lag: the window may already show the result
                        // of a refused command, or wait for a chat nobody is loading.
                        Ok(()) = refused_rx.changed() => {
                            refused_rx.borrow_and_update();
                            lagged_skipped = 1;
                            None
                        }
                        res = win_rx.recv() => match res {
                            Ok(ev) => Some(ev),
                            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                                lagged_skipped = lagged_skipped.saturating_add(skipped);
                                None
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        },
                    };

                    let mut batch = Vec::with_capacity(8);
                    if let Some(ev) = first_event {
                        if should_deliver_event_to_window(&ev, win_id, false) {
                            batch.push(ev);
                        }
                        let mut drained = 1usize;
                        while drained < MAX_EVENTS_PER_TICK {
                            match win_rx.try_recv() {
                                Ok(ev) => {
                                    drained += 1;
                                    if should_deliver_event_to_window(&ev, win_id, false) {
                                        batch.push(ev);
                                    }
                                }
                                Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                                    lagged_skipped = lagged_skipped.saturating_add(skipped);
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                    }

                    if !batch.is_empty() {
                        let secret_status = win_secrets.try_status();
                        let updated = win_handle.update(cx, |_, window, cx| {
                            win_view.update(cx, |v, cx| {
                                for ev in batch {
                                    let ev =
                                        adjust_event_for_secret_status(ev, secret_status.as_ref());
                                    v.apply_broadcast_core_event(ev, window, cx);
                                }
                                // After another lag, the resync below chooses again.
                                if lagged_skipped == 0 {
                                    v.state_mut().take_deferred_resync()
                                } else {
                                    None
                                }
                            })
                        });
                        match updated.flatten() {
                            Ok(Some(conversation_id)) => {
                                (resync_cmd)(AppCommand::SelectConversation { conversation_id });
                            }
                            Ok(None) => {}
                            Err(_) => break,
                        }
                    }

                    if lagged_skipped > 0 {
                        tracing::warn!(
                            skipped = lagged_skipped,
                            "secondary window missed events or had a command refused; resyncing workspace state"
                        );
                        // Before the resync, which announces deletions that still wait.
                        let resync_conv = win_handle.update(cx, |_, _, cx| {
                            win_view.update(cx, |v, cx| {
                                v.forget_after_missed_events(cx);
                                v.recover_activity(cx);
                                v.state_mut().begin_lag_resync()
                            })
                        });
                        (resync_cmd)(AppCommand::SyncWindowState);
                        match resync_conv.flatten() {
                            Ok(Some(conv_id)) => {
                                (resync_cmd)(AppCommand::SelectConversation {
                                    conversation_id: conv_id,
                                });
                            }
                            Ok(None) => {}
                            Err(_) => break,
                        }
                    }
                }
            })
            .detach();
        }
    })
    .detach();
}

/// Serves engine rebind and refresh requests on the app's single hotkey daemon,
/// one at a time, independently of which windows are open.
///
/// macOS Carbon calls must stay on the main thread, where this foreground task
/// runs. Other backends run on the background executor because a Wayland portal
/// can block on a user prompt.
pub(crate) fn spawn_hotkey_request_loop(
    cx: &mut gpui::App,
    mut requests: mpsc::Receiver<HotkeyRequest>,
    daemon: Arc<DeferredHotkeyDaemon>,
    ui_stop: CancellationToken,
) {
    cx.spawn(async move |cx| {
        loop {
            let request = tokio::select! {
                biased;
                () = ui_stop.cancelled() => break,
                request = requests.recv() => match request {
                    Some(request) => request,
                    None => break,
                },
            };
            if cfg!(target_os = "macos") {
                daemon.handle_request(request);
            } else {
                let daemon = Arc::clone(&daemon);
                cx.background_executor()
                    .spawn(async move { daemon.handle_request(request) })
                    .await;
            }
        }
    })
    .detach();
}

/// Says why the window does not show the last chat.
fn notify_last_chat_skipped(state: &mut ShaleUiState) {
    state.push_notification(
        NotificationLevel::Warning,
        "Last Chat Not Reopened",
        "Shale closed unexpectedly while it was opening your last chat, so it started \
         with an empty one. Your chats are still in the sidebar.",
    );
}

/// Opens the primary GPUI window and bridges CoreEvents, keychain probe status,
/// and throttled SQLite integrity checks into it. Also starts the global hotkey loop,
/// which serves every window and outlives the primary one.
pub(crate) fn spawn_primary_window_bridge(cx: &mut gpui::App, cfg: PrimaryWindowBridgeConfig) {
    let PrimaryWindowBridgeConfig {
        quick_ask,
        startup_notices,
        restore_notice,
        location_notices,
        folder_warning,
        keymap_warning,
        startup_keymap_issues,
        file_keybindings,
        startup_preferences,
        startup_appearance,
        bench_ready_file,
        bench_latency,
        startup_trace,
        on_command,
        on_new_window,
        on_open_quick_ask,
        on_promote_to_chat,
        on_in_app_shortcuts_changed,
        event_rx,
        notice_rx,
        refused_commands,
        primary_opened_tx,
        hotkey_rx,
        hotkey_router,
        session,
        initial_conversation,
        deferred_hotkey_inline,
        deferred_secrets,
        rss_atomic,
        rss_coordinator,
        integrity_store,
        integrity_db_path,
        shutdown,
    } = cfg;

    let mut initial_state = ShaleUiState::default();
    if session.skipped_last_chat() {
        notify_last_chat_skipped(&mut initial_state);
    }
    let primary_window_id = initial_state.window_id;
    initial_state.home_dir = home_dir_from_env();
    initial_state.multi_window_scoped = true;
    initial_state.notices_shown_by_app = true;
    initial_state.perf.rss_mb = rss_bytes_to_mib(rss_atomic.load(Ordering::Relaxed));
    initial_state.file_keybindings = file_keybindings;
    initial_state.keybindings = startup_preferences.keybindings.clone();
    if !quick_ask {
        expect_initial_conversation(&mut initial_state, initial_conversation);
    }
    if startup_preferences.theme_follows_system {
        initial_state.reported_system_is_dark = startup_appearance.is_dark();
    }
    initial_state.load_theme_choice(&startup_preferences);

    for notice in startup_notices {
        initial_state.push_startup_notice(
            Some(&notice.acknowledge_id),
            NotificationLevel::Warning,
            "Database Recovered",
            notice.message,
        );
    }
    for notice in location_notices {
        initial_state.push_startup_notice(
            notice.acknowledge_id.as_deref(),
            notice.level,
            notice.title,
            notice.message,
        );
    }
    if let Some(message) = folder_warning {
        initial_state.push_notification(
            NotificationLevel::Warning,
            "Database Folder Is Shared",
            message,
        );
    }
    if let Some(message) = keymap_warning {
        initial_state.push_notification(
            NotificationLevel::Warning,
            "Could Not Load keymap.json",
            message,
        );
    }
    if !startup_keymap_issues.is_empty() {
        let messages: Vec<String> = startup_keymap_issues
            .into_iter()
            .map(|issue| issue.message)
            .collect();
        for message in &messages {
            initial_state.push_notification(
                NotificationLevel::Warning,
                "Invalid keybinding override",
                message.clone(),
            );
        }
        initial_state.last_keymap_issues = messages;
    }

    let resync_cmd = Arc::clone(&on_command);
    if let Some(notice) = restore_notice {
        initial_state.database_restore_prepared = notice.still_pending;
        // Stays until dismissed: it says where the previous database is.
        initial_state.upsert_keyed_notification(
            "database-restore",
            notice.level,
            notice.title,
            notice.message,
            None,
        );
    }

    let (bench_done_tx, bench_done_rx) = if bench_latency.is_some() {
        let (tx, rx) = mpsc::unbounded_channel::<()>();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let notices = NoticeRouter::new(hotkey_router.clone(), Arc::clone(&deferred_secrets), cx);
    // A latency run always measures the default window, which must not become the saved one.
    let track_session = !quick_ask && bench_latency.is_none();
    let last_placement = session.window_placement().filter(|_| track_session);
    let options = primary_window_options(quick_ask, last_placement.as_ref(), cx);
    let opened_with = normal_bounds(&options);
    let session_stop = shutdown.ui_stop_token();
    let primary_rss_slot = (!quick_ask).then(|| rss_coordinator.allocate_slot());
    let primary_rss_cb = primary_rss_slot.map(|slot| rss_coordinator.visibility_callback(slot));
    let primary_hotkeys = hotkey_router.clone();
    let close_cmd = Arc::clone(&on_command);
    let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
        let view = cx.new(|cx| {
            let view = if quick_ask {
                ShaleRootView::quick_ask_window(initial_state, on_command, window, cx)
                    .with_new_window_callback(on_new_window)
                    .with_promote_to_chat_callback(on_promote_to_chat)
            } else {
                let view = ShaleRootView::with_state(initial_state, on_command, window, cx)
                    .with_new_window_callback(on_new_window);
                if let Some(cb) = primary_rss_cb {
                    view.with_rss_visibility_callback(cb)
                } else {
                    view
                }
            };
            view.with_in_app_shortcuts_callback(on_in_app_shortcuts_changed)
        });
        if quick_ask {
            focus_quick_ask_panel(None, window);
        }
        primary_hotkeys.register(&view, window, cx);
        if track_session {
            track_window(
                &session,
                &view,
                opened_with,
                last_placement,
                session_stop,
                window,
                cx,
            );
        }
        startup_trace.mark("primary_window_open");
        if bench_ready_file.is_some() || startup_trace.is_enabled() {
            window.on_next_frame(move |_window, _cx| {
                if let Some(ready_path) = bench_ready_file
                    && let Err(err) = write_bench_ready_file(&ready_path)
                {
                    tracing::warn!(
                        path = %ready_path.display(),
                        error = %err,
                        "failed to write SHALE_BENCH_READY_FILE sentinel"
                    );
                }
                if startup_trace.is_enabled() {
                    startup_trace.mark("first_frame_ready");
                    startup_trace.emit_stderr();
                }
            });
        }
        if let Some((out_path, latency_cfg)) = bench_latency {
            // Ensure the benchmark window is active so GPUI runs at full foreground
            // display refresh rate rather than inactive-window frame throttling.
            cx.activate(true);
            window.activate_window();
            view.update(cx, |v, cx| {
                v.attach_native_latency_probe(
                    latency_cfg,
                    Arc::new(move |capture| {
                        if let Err(err) = write_bench_latency_capture(&out_path, &capture) {
                            tracing::error!(
                                path = %out_path.display(),
                                error = %err,
                                "failed to write native latency capture JSON"
                            );
                        }
                        if let Some(tx) = &bench_done_tx {
                            let _ = tx.send(());
                        }
                    }),
                    window,
                    cx,
                );
            });
        }
        if let Some(hotkey_starter) = deferred_hotkey_inline {
            window.on_next_frame(move |_window, app| {
                app.spawn(async move |_cx| {
                    let _outcome = hotkey_starter.start_default_inline();
                })
                .detach();
            });
        }
        view
    });

    if let Some(mut done_rx) = bench_done_rx {
        let bench_shutdown = Arc::clone(&shutdown);
        let bench_stop = shutdown.ui_stop_token();
        cx.spawn(async move |cx| {
            let completed = tokio::select! {
                biased;
                () = bench_stop.cancelled() => false,
                res = done_rx.recv() => res.is_some(),
            };
            if completed {
                bench_shutdown.begin_shutdown(Vec::new());
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    }

    // Bridge CoreEvents and off-thread keychain probe status into the primary
    // ShaleRootView without blocking the UI thread.
    cx.spawn(async move |cx| {
        let (window_handle, view) = match open_task.await {
            Ok(pair) => pair,
            Err(err) => {
                if let Some(slot) = primary_rss_slot {
                    rss_coordinator.remove_slots(&[slot]);
                }
                tracing::error!(error = %err, "failed to open Shale window");
                shutdown.begin_shutdown(Vec::new());
                cx.update(|cx| cx.quit());
                return;
            }
        };
        let (view, window_closed) =
            cx.update(|cx| release_view_to_window(view, &shutdown.ui_stop_token(), cx));

        if let Some(slot) = primary_rss_slot {
            rss_coordinator.attach_window(slot, window_handle, view.clone());
        }

        // Held until this task ends, which is after the window has closed.
        let _close_subscription = cx.update(|cx| {
            report_window_closed(cx, window_handle, primary_window_id, close_cmd)
        });

        // Launches that other processes handed over can be answered from now on.
        let _ = primary_opened_tx.send(());

        // Monitor background OS keychain probe, inform the UI of the
        // resolved backend mode (keychain vs volatile session-only), and
        // surface an explicit warning notification if we fell back to
        // volatile memory.
        let probe_view = view.clone();
        let probe_secrets = Arc::clone(&deferred_secrets);
        let status_secrets = Arc::clone(&deferred_secrets);
        let status_notices = notices.clone();
        cx.spawn(async move |cx| {
            let status = cx
                .background_executor()
                .spawn(async move { probe_secrets.wait_status() })
                .await;
            // A late probe may have upgraded the store since the wait ended;
            // never overwrite its event with the older status.
            let status = status_secrets.try_status().unwrap_or(status);
            let status_event = secret_store_status_event(&status);
            let _ = window_handle.update(cx, |_, window, cx| {
                let _ = probe_view.update(cx, |v, cx| {
                    v.apply_core_event(status_event, window, cx);
                });
            });
            if let Some(message) = status.warning_message() {
                tracing::warn!(
                    backend = status.label(),
                    "running with volatile in-memory secret store"
                );
                let notice = Notice {
                    scope: NoticeScope::App,
                    level: NotificationLevel::Warning,
                    title: "OS Keychain Unavailable".to_owned(),
                    message,
                    only_when_hidden: false,
                };
                cx.update(|cx| status_notices.show(notice, cx));
            }
        })
        .detach();

        // Run a throttled weekly SQLite integrity check off the UI
        // thread after the window has opened so cold start never blocks
        // on a full-DB scan. Uses a Weak<Store> + separate read-only
        // connection + sqlite3_interrupt handle so it never blocks
        // interactive queries or shutdown drain / WAL checkpoint.
        let maintenance_store = Weak::clone(&integrity_store);
        let integrity_notices = notices.clone();
        let integrity_stop = shutdown.ui_stop_token();
        let integrity_cancel = shutdown.integrity_cancel_handle();
        cx.spawn(async move |cx| {
            let cancelled = tokio::select! {
                biased;
                () = integrity_stop.cancelled() => true,
                () = cx.background_executor().timer(Duration::from_secs(2)) => false,
            };
            if cancelled || integrity_stop.is_cancelled() || integrity_cancel.is_cancelled() {
                return;
            }
            let check_result = cx
                .background_executor()
                .spawn(async move {
                    run_throttled_integrity_check_weak(
                        &integrity_store,
                        chrono::Utc::now().timestamp(),
                        DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS,
                        &integrity_cancel,
                    )
                })
                .await;
            if integrity_stop.is_cancelled() {
                return;
            }
            match check_result {
                Ok(outcome) => {
                    match &outcome {
                        IntegrityCheckOutcome::Skipped => {}
                        IntegrityCheckOutcome::Healthy => {
                            tracing::debug!("background SQLite quick_check passed");
                        }
                        IntegrityCheckOutcome::Repaired { initial_finding } => {
                            tracing::warn!(
                                finding = %initial_finding,
                                "background SQLite quick_check repaired index inconsistency"
                            );
                        }
                        IntegrityCheckOutcome::NeedsUserAttention { detail } => {
                            tracing::warn!(
                                path = %integrity_db_path.display(),
                                detail = %detail,
                                "background SQLite quick_check reported an unresolved integrity issue"
                            );
                        }
                    }
                    if let Some(notice) =
                        integrity_check_notification(&integrity_db_path, &outcome)
                            .and_then(|event| event.notice())
                    {
                        cx.update(|cx| integrity_notices.show(notice, cx));
                    }
                }
                Err(err) => {
                    tracing::debug!(
                        error = %err,
                        "background SQLite integrity check skipped due to error"
                    );
                }
            }
        })
        .detach();

        // Truncate the WAL and return space freed by deletes to the OS while
        // the app is running. Each pass runs off the UI thread, does no
        // database work when nothing was written, gives way to user writes,
        // and stops on shutdown.
        let maintenance_stop = shutdown.ui_stop_token();
        let maintenance_cancel = shutdown.integrity_cancel_handle();
        cx.spawn(async move |cx| {
            let mut maintenance = StorageMaintenance::new()
                .with_compaction_quiet_period(COMPACTION_QUIET_PERIOD);
            loop {
                let stopped = tokio::select! {
                    biased;
                    () = maintenance_stop.cancelled() => true,
                    () = cx.background_executor().timer(STORAGE_MAINTENANCE_INTERVAL) => false,
                };
                if stopped {
                    break;
                }
                let pass_store = Weak::clone(&maintenance_store);
                let pass_cancel = maintenance_cancel.clone();
                let (returned, result) = cx
                    .background_executor()
                    .spawn(async move {
                        let result = maintenance.run(&pass_store, &pass_cancel);
                        (maintenance, result)
                    })
                    .await;
                maintenance = returned;
                match result {
                    Ok(report) if report == MaintenanceReport::default() => {}
                    Ok(report) => tracing::debug!(?report, "storage maintenance pass finished"),
                    Err(err) => tracing::warn!(error = %err, "storage maintenance pass failed"),
                }
            }
        })
        .detach();

        // Route global hotkey events to the focused or most recently active
        // window. This starts once the primary window exists, so events emitted
        // during startup stay queued, but it outlives that window.
        let hotkey_stop = shutdown.ui_stop_token();
        cx.spawn(async move |cx| {
            run_hotkey_event_loop(hotkey_router, hotkey_rx, on_open_quick_ask, hotkey_stop, cx)
                .await;
        })
        .detach();

        // Show the engine's notices. Like the hotkey loop, this starts once the primary
        // window exists, so earlier notices stay queued, and it outlives that window.
        if let Some(notice_rx) = notice_rx {
            let notice_stop = shutdown.ui_stop_token();
            cx.spawn(async move |cx| {
                run_notice_loop(notices, notice_rx, notice_stop, cx).await;
            })
            .detach();
        }

        // The queue was created before startup bootstrap, so no early event is missed. It
        // is dropped if this window closes while secondary windows stay open.
        let bridge = PrimaryEventBridge {
            window_handle,
            view,
            window_id: primary_window_id,
            event_rx,
            refused_commands,
            on_command: resync_cmd,
            deferred_secrets,
            ui_stop: window_closed,
        };
        bridge.run(cx).await;
    })
    .detach();
}

/// Applies engine events to the primary window until it closes or the app quits.
struct PrimaryEventBridge {
    window_handle: AnyWindowHandle,
    view: WeakEntity<ShaleRootView>,
    window_id: WindowId,
    event_rx: CoreEventReceiver,
    refused_commands: watch::Receiver<RefusedCommands>,
    on_command: CommandCallback,
    deferred_secrets: Arc<DeferredSecretStore>,
    /// Ends when the window closes or the app quits.
    ui_stop: CancellationToken,
}

impl PrimaryEventBridge {
    async fn run(self, cx: &mut AsyncApp) {
        let Self {
            window_handle,
            view,
            window_id,
            mut event_rx,
            refused_commands: mut refused_rx,
            on_command,
            deferred_secrets,
            ui_stop,
        } = self;
        loop {
            let mut must_resync = false;
            let first_event = tokio::select! {
                biased;
                () = ui_stop.cancelled() => break,
                // See the secondary window's loop.
                Ok(()) = refused_rx.changed() => {
                    refused_rx.borrow_and_update();
                    must_resync = true;
                    None
                }
                event = event_rx.recv() => match event {
                    Some(event) => Some(event),
                    None => break,
                },
            };

            let mut batch = Vec::with_capacity(8);
            if let Some(first_event) = first_event {
                batch.push(first_event);
                while batch.len() < MAX_EVENTS_PER_TICK
                    && let Ok(event) = event_rx.try_recv()
                {
                    batch.push(event);
                }
                batch.retain(|event| should_deliver_event_to_window(event, window_id, true));
            }

            let missed = event_rx.take_missed();
            if missed > 0 {
                tracing::warn!(
                    missed,
                    "primary window fell behind; resyncing workspace state"
                );
                must_resync = true;
            }
            if batch.is_empty() && !must_resync {
                continue;
            }

            let secret_status = deferred_secrets.try_status();
            let updated = window_handle.update(cx, |_, window, cx| {
                view.update(cx, |v, cx| {
                    for event in batch {
                        let event = adjust_event_for_secret_status(event, secret_status.as_ref());
                        v.apply_broadcast_core_event(event, window, cx);
                    }
                    if must_resync {
                        // As in the secondary window's loop.
                        v.forget_after_missed_events(cx);
                        v.recover_activity(cx);
                        v.state_mut().begin_lag_resync()
                    } else {
                        v.state_mut().take_deferred_resync()
                    }
                })
            });
            let Ok(reload) = updated.flatten() else {
                break;
            };
            if must_resync {
                on_command(AppCommand::SyncWindowState);
            }
            if let Some(conversation_id) = reload {
                on_command(AppCommand::SelectConversation { conversation_id });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use shale_app::event_channel::{CORE_EVENT_QUEUE_CAPACITY, core_event_channel};
    use shale_app::rss_sampler::rss_telemetry_channel;
    use shale_app::{EngineConfig, HotkeyDaemon, MockHotkeyBackend, Platform, ShaleEngine};
    use shale_core::{Conversation, ConversationTree, SecretStore};
    use shale_store::secrets::MemorySecretStore;
    use shale_ui::state::PendingSend;

    use super::*;

    fn memory_secrets() -> Arc<DeferredSecretStore> {
        DeferredSecretStore::from_probe_fn(Duration::from_secs(5), || {
            Ok(Arc::new(MemorySecretStore::new()) as Arc<dyn SecretStore>)
        })
    }

    fn empty_session() -> Arc<SessionRecorder> {
        let store = shale_store::Store::open_in_memory(Arc::new(MemorySecretStore::new()))
            .expect("open store");
        SessionRecorder::load(&Arc::new(store))
    }

    /// Closes the newest window and asserts that nothing keeps its view alive afterwards.
    ///
    /// The test clock stands still, so a task that only notices the closed window on its
    /// next one-second tick fails this too.
    fn close_newest_and_assert_released(router: &HotkeyWindowRouter, cx: &mut TestAppContext) {
        let (handle, view) = router.newest_window().expect("a registered window");
        assert!(view.upgrade().is_some(), "the view lives while it is open");
        cx.update_window(handle, |_, window, _| window.remove_window())
            .expect("window is open");
        cx.run_until_parked();
        assert!(
            view.upgrade().is_none(),
            "a closed window must release its root view"
        );
    }

    #[gpui::test]
    fn closed_secondary_window_releases_its_view_and_tasks(cx: &mut TestAppContext) {
        let router = HotkeyWindowRouter::default();
        let ui_stop = CancellationToken::new();
        let (events, initial_rx) = broadcast::channel(16);
        drop(initial_rx);
        let (new_window_tx, new_window_rx) = mpsc::channel(4);
        cx.update(|cx| {
            gpui_kit::init(cx);
            spawn_secondary_window_loop(
                cx,
                SecondaryWindowBridgeConfig {
                    session: empty_session(),
                    launch_rx: mpsc::channel(1).1,
                    open_urls_rx: mpsc::channel(1).1,
                    initial_open_targets: Vec::new(),
                    primary_opened_rx: oneshot::channel().1,
                    restore_first_workspace: false,
                    event_broadcaster: events.clone().into(),
                    new_window_rx,
                    on_window_command: Arc::new(|_, _| {}),
                    refused_commands: watch::channel(RefusedCommands::default()).1,
                    on_new_window: Arc::new(|_| {}),
                    on_promote_to_chat: Arc::new(|_, _| {}),
                    on_in_app_shortcuts_changed: Arc::new(|_| {}),
                    rss_atomic: Arc::new(AtomicU64::new(0)),
                    rss_coordinator: RssWindowCoordinator::new(rss_telemetry_channel(0).0),
                    deferred_secrets: memory_secrets(),
                    hotkey_router: router.clone(),
                    ui_stop: ui_stop.clone(),
                },
            );
        });
        cx.run_until_parked();

        for _ in 0..2 {
            new_window_tx
                .try_send(WindowRequest::Workspace(None))
                .expect("window loop is alive");
            cx.run_until_parked();
            assert_eq!(events.receiver_count(), 1);

            close_newest_and_assert_released(&router, cx);
            assert_eq!(
                events.receiver_count(),
                0,
                "the engine must stop copying events for a closed window"
            );
        }
        ui_stop.cancel();
        cx.run_until_parked();
    }

    #[gpui::test]
    fn closed_primary_window_releases_its_view_and_tasks(cx: &mut TestAppContext) {
        // The shutdown coordinator needs an engine. It is not connected to the window.
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("open store"));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build runtime");
        let engine_config = EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        };
        let (engine, _engine_rx) =
            ShaleEngine::spawn_on(runtime.handle(), Arc::clone(&store), secrets, engine_config);
        let (backend, _hotkeys) = MockHotkeyBackend::new(Platform::MacOs);
        let (mut daemon, hotkey_rx) = HotkeyDaemon::new(Box::new(backend));
        let outcome = daemon.start_with_quick_ask();
        let shutdown = ShutdownCoordinator::new(
            engine,
            DeferredHotkeyDaemon::from_started(daemon, outcome),
            runtime,
            Arc::clone(&store),
        );

        let router = HotkeyWindowRouter::default();
        let (event_tx, event_rx) = core_event_channel();
        let rss_atomic = Arc::new(AtomicU64::new(0));
        cx.update(|cx| {
            gpui_kit::init(cx);
            spawn_primary_window_bridge(
                cx,
                PrimaryWindowBridgeConfig {
                    session: empty_session(),
                    initial_conversation: InitialConversation::First,
                    primary_opened_tx: oneshot::channel().0,
                    quick_ask: false,
                    startup_notices: Vec::new(),
                    restore_notice: None,
                    location_notices: Vec::new(),
                    folder_warning: None,
                    keymap_warning: None,
                    startup_keymap_issues: Vec::new(),
                    file_keybindings: Vec::new(),
                    startup_preferences: AppPreferences::default(),
                    startup_appearance: StartupAppearance::request(),
                    bench_ready_file: None,
                    bench_latency: None,
                    startup_trace: StartupTracer::disabled(),
                    on_command: Arc::new(|_| {}),
                    on_new_window: Arc::new(|_| {}),
                    on_open_quick_ask: Arc::new(|| {}),
                    on_promote_to_chat: Arc::new(|_, _| {}),
                    on_in_app_shortcuts_changed: Arc::new(|_| {}),
                    event_rx,
                    notice_rx: None,
                    refused_commands: watch::channel(RefusedCommands::default()).1,
                    hotkey_rx,
                    hotkey_router: router.clone(),
                    deferred_hotkey_inline: None,
                    deferred_secrets: memory_secrets(),
                    rss_atomic: Arc::clone(&rss_atomic),
                    rss_coordinator: RssWindowCoordinator::new(rss_telemetry_channel(0).0),
                    integrity_store: Arc::downgrade(&store),
                    integrity_db_path: PathBuf::from("unused.db"),
                    shutdown: Arc::clone(&shutdown),
                },
            );
        });
        cx.run_until_parked();

        close_newest_and_assert_released(&router, cx);
        assert!(
            !event_tx.send(CoreEvent::QuickAskTriggered),
            "the event task must end with its window"
        );
        assert_eq!(
            Arc::strong_count(&rss_atomic),
            1,
            "the memory readout task must end with its window"
        );
        assert!(
            !shutdown.ui_stop_token().is_cancelled(),
            "closing one window must not stop the others"
        );
        shutdown.shutdown_and_wait();
        cx.run_until_parked();
    }

    #[test]
    fn window_bridge_filters_events_of_other_windows_and_all_notices() {
        let win_a = WindowId::new();
        let win_b = WindowId::new();

        let ev_a = CoreEvent::SearchResults {
            window_id: win_a,
            request_seq: 1,
            query: "alpha".into(),
            hits: Vec::new(),
            elapsed_ms: 2,
            offset: 0,
            has_more: false,
            query_truncated: false,
        };
        let ev_b = CoreEvent::SearchResults {
            window_id: win_b,
            request_seq: 1,
            query: "beta".into(),
            hits: Vec::new(),
            elapsed_ms: 3,
            offset: 0,
            has_more: false,
            query_truncated: false,
        };
        let failed_a = CoreEvent::SearchFailed {
            window_id: win_a,
            request_seq: 2,
            group_seq: None,
            message: "disk I/O error".into(),
        };
        let list_a = CoreEvent::ArenaSessionsListed {
            window_id: win_a,
            sessions: Vec::new(),
            has_more: false,
        };
        let shared = CoreEvent::ArenaRunEnded {
            session_id: shale_core::ArenaSessionId::new(),
        };
        let notice = CoreEvent::Notification {
            level: NotificationLevel::Info,
            title: "Info".into(),
            message: "Shown by the notice router".into(),
        };

        assert!(should_deliver_event_to_window(&ev_a, win_a, false));
        assert!(!should_deliver_event_to_window(&ev_a, win_b, false));
        assert!(should_deliver_event_to_window(&ev_b, win_b, false));
        assert!(!should_deliver_event_to_window(&ev_b, win_a, false));
        assert!(should_deliver_event_to_window(&failed_a, win_a, false));
        assert!(!should_deliver_event_to_window(&failed_a, win_b, false));
        assert!(should_deliver_event_to_window(&shared, win_a, false));
        assert!(should_deliver_event_to_window(&shared, win_b, false));

        // Two windows can export the same thread to the same file, so only the window that sent
        // the export may hear about the file that is in the way.
        let checked = CoreEvent::SaveDestinationChecked {
            window_id: win_a,
            request_id: 1,
            permission: shale_core::SavePermission::CreateOnly,
        };
        let question = CoreEvent::ExportNeedsReplaceConfirmation {
            window_id: win_a,
            conversation_id: ConversationId::new(),
            format: shale_core::ExportFormat::Markdown,
            destination: "notes.md".into(),
            existing: shale_core::FileIdentity {
                file_id: None,
                size: 0,
                modified: None,
            },
        };
        for event in [checked, question] {
            assert!(should_deliver_event_to_window(&event, win_a, false));
            assert!(!should_deliver_event_to_window(&event, win_b, false));
        }
        // Every window lists a run that is going, so that it can be stopped from there.
        let started = CoreEvent::ArenaStarted {
            window_id: win_a,
            session: Box::new(
                shale_core::ArenaSession::new(
                    "Compare",
                    vec![shale_core::ArenaColumn::new(
                        shale_core::ProviderKind::OpenAi,
                        "gpt-4.1",
                        shale_core::ModelParams::default(),
                    )],
                )
                .expect("valid session"),
            ),
        };
        assert!(should_deliver_event_to_window(&started, win_b, false));
        assert!(should_deliver_event_to_window(&list_a, win_a, false));
        assert!(!should_deliver_event_to_window(&list_a, win_b, false));
        assert!(!should_deliver_event_to_window(&notice, win_a, false));
    }

    #[test]
    fn failed_load_reaches_only_the_window_that_asked() {
        let (window, other) = (WindowId::new(), WindowId::new());
        let failed = |window_id| CoreEvent::ConversationLoadFailed {
            window_id,
            conversation_id: ConversationId::new(),
        };

        let secondary = failed(Some(window));
        assert!(should_deliver_event_to_window(&secondary, window, false));
        assert!(!should_deliver_event_to_window(&secondary, other, false));
        assert!(!should_deliver_event_to_window(&secondary, other, true));

        let primary = failed(None);
        assert!(should_deliver_event_to_window(&primary, window, true));
        assert!(!should_deliver_event_to_window(&primary, window, false));
    }

    /// A process that was started for Quick Ask has no other window that would do this.
    #[gpui::test]
    fn first_workspace_window_of_a_quick_ask_process_opens_the_saved_chat(cx: &mut TestAppContext) {
        let saved_id = ConversationId::new();
        let store = Arc::new(
            shale_store::Store::open_in_memory(Arc::new(MemorySecretStore::new()))
                .expect("open store"),
        );
        store
            .set_setting_json(
                "ui.session.v1",
                &shale_core::session::SessionState {
                    window: None,
                    last_chat: shale_core::session::LastChat::Open(saved_id),
                },
            )
            .expect("save the session");
        let (events, _) = broadcast::channel::<CoreEvent>(2);
        let (new_window_tx, new_window_rx) = mpsc::channel(1);
        let (command_tx, mut command_rx) = mpsc::channel(64);
        let ui_stop = CancellationToken::new();
        let _stop_on_exit = ui_stop.clone().drop_guard();
        cx.update(|cx| {
            gpui_kit::init(cx);
            spawn_secondary_window_loop(
                cx,
                SecondaryWindowBridgeConfig {
                    session: SessionRecorder::load(&store),
                    launch_rx: mpsc::channel(1).1,
                    open_urls_rx: mpsc::channel(1).1,
                    initial_open_targets: Vec::new(),
                    primary_opened_rx: oneshot::channel().1,
                    restore_first_workspace: true,
                    event_broadcaster: events.clone().into(),
                    new_window_rx,
                    on_window_command: Arc::new(move |_, command| {
                        command_tx.try_send(command).expect("room for the command");
                    }),
                    refused_commands: watch::channel(RefusedCommands::default()).1,
                    on_new_window: Arc::new(|_| {}),
                    on_promote_to_chat: Arc::new(|_, _| {}),
                    on_in_app_shortcuts_changed: Arc::new(|_| {}),
                    rss_atomic: Arc::new(AtomicU64::new(0)),
                    rss_coordinator: RssWindowCoordinator::new(rss_telemetry_channel(0).0),
                    deferred_secrets: memory_secrets(),
                    hotkey_router: HotkeyWindowRouter::default(),
                    ui_stop,
                },
            );
        });
        for expected in [vec![saved_id], Vec::new()] {
            new_window_tx
                .try_send(WindowRequest::Workspace(None))
                .expect("window loop runs");
            cx.run_until_parked();
            let selected: Vec<_> = std::iter::from_fn(|| command_rx.try_recv().ok())
                .filter_map(|command| match command {
                    AppCommand::SelectConversation { conversation_id } => Some(conversation_id),
                    _ => None,
                })
                .collect();
            assert_eq!(selected, expected);
        }
    }

    /// Issue #482: a window that lags while it waits for a chat that cannot be opened must
    /// reload the chat on screen, both at once and after every later lag.
    #[gpui::test]
    fn lagging_secondary_window_recovers_from_selecting_a_deleted_chat(cx: &mut TestAppContext) {
        let (events, _) = broadcast::channel(2);
        let (new_window_tx, new_window_rx) = mpsc::channel(1);
        let (command_tx, mut command_rx) = mpsc::channel(64);
        let ui_stop = CancellationToken::new();
        let _stop_on_exit = ui_stop.clone().drop_guard();
        let secrets = DeferredSecretStore::from_probe_fn(Duration::from_secs(5), || {
            Ok(Arc::new(MemorySecretStore::new()) as Arc<dyn SecretStore>)
        });
        cx.update(|cx| {
            gpui_kit::init(cx);
            spawn_secondary_window_loop(
                cx,
                SecondaryWindowBridgeConfig {
                    session: empty_session(),
                    launch_rx: mpsc::channel(1).1,
                    open_urls_rx: mpsc::channel(1).1,
                    initial_open_targets: Vec::new(),
                    primary_opened_rx: oneshot::channel().1,
                    restore_first_workspace: false,
                    event_broadcaster: events.clone().into(),
                    new_window_rx,
                    on_window_command: Arc::new(move |_, command| {
                        command_tx.try_send(command).expect("room for the command");
                    }),
                    refused_commands: watch::channel(RefusedCommands::default()).1,
                    on_new_window: Arc::new(|_| {}),
                    on_promote_to_chat: Arc::new(|_, _| {}),
                    on_in_app_shortcuts_changed: Arc::new(|_| {}),
                    rss_atomic: Arc::new(AtomicU64::new(0)),
                    rss_coordinator: RssWindowCoordinator::new(rss_telemetry_channel(0).0),
                    deferred_secrets: secrets,
                    hotkey_router: HotkeyWindowRouter::default(),
                    ui_stop,
                },
            );
        });
        let mut selected = || {
            std::iter::from_fn(|| command_rx.try_recv().ok())
                .filter_map(|command| match command {
                    AppCommand::SelectConversation { conversation_id } => Some(conversation_id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let lose_events = |cx: &mut TestAppContext| {
            for _ in 0..8 {
                let _ = events.send(CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Info".into(),
                    message: "Filler".into(),
                });
            }
            cx.run_until_parked();
        };

        let open_chat = Conversation::new("Open");
        let open_id = open_chat.id;
        new_window_tx
            .try_send(WindowRequest::Workspace(Some(open_id)))
            .expect("window loop runs");
        cx.run_until_parked();
        let _ = events.send(CoreEvent::ConversationLoaded {
            tree: Box::new(ConversationTree::new(open_chat)),
        });
        cx.run_until_parked();
        assert_eq!(selected(), [open_id]);

        let deleted_id = ConversationId::new();
        let window = cx.windows()[0].downcast::<gpui_kit::base::Root>();
        let view = window
            .expect("root view")
            .read_with(cx, |root, _| {
                root.view().clone().downcast::<ShaleRootView>()
            })
            .expect("window is open")
            .expect("Shale view");
        cx.update(|cx| {
            view.update(cx, |view, _| {
                view.state_mut().pending_conversation_id = Some(deleted_id);
            });
        });

        lose_events(cx);
        assert_eq!(selected(), [deleted_id], "the user's click comes first");

        // The engine's answer to a selection of a deleted chat.
        let _ = events.send(CoreEvent::ConversationDeleted {
            conversation_id: deleted_id,
        });
        cx.run_until_parked();
        assert_eq!(selected(), [open_id], "the skipped chat is reloaded");

        lose_events(cx);
        assert_eq!(selected(), [open_id], "later lags reload the open chat");
        cx.update(|cx| {
            assert_eq!(
                view.read(cx).state().active_conversation_id(),
                Some(open_id)
            );
        });
    }

    type Commands = mpsc::Receiver<AppCommand>;

    /// Opens a primary window showing `state` and runs its event loop.
    fn open_primary(
        state: ShaleUiState,
        event_rx: CoreEventReceiver,
        refused_commands: watch::Receiver<RefusedCommands>,
        cx: &mut TestAppContext,
    ) -> (Entity<ShaleRootView>, Commands, tokio_util::sync::DropGuard) {
        let ui_stop = CancellationToken::new();
        let stop_on_exit = ui_stop.clone().drop_guard();
        let (command_tx, command_rx) = mpsc::channel(64);
        let on_command: CommandCallback = Arc::new(move |command| {
            command_tx.try_send(command).expect("room for the command");
        });
        let deferred_secrets = DeferredSecretStore::from_probe_fn(Duration::from_secs(5), || {
            Ok(Arc::new(MemorySecretStore::new()) as Arc<dyn SecretStore>)
        });
        let opened_view = std::rc::Rc::new(std::cell::RefCell::new(None));
        let view_slot = std::rc::Rc::clone(&opened_view);
        cx.update(|cx| {
            gpui_kit::init(cx);
            let window_id = state.window_id;
            let window_command = Arc::clone(&on_command);
            let opened = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| ShaleRootView::with_state(state, window_command, window, cx))
            });
            cx.spawn(async move |cx| {
                let (window_handle, view) = opened.await.expect("open window");
                *view_slot.borrow_mut() = Some(view.clone());
                let bridge = PrimaryEventBridge {
                    window_handle,
                    view: view.downgrade(),
                    window_id,
                    event_rx,
                    refused_commands,
                    on_command,
                    deferred_secrets,
                    ui_stop,
                };
                bridge.run(cx).await;
            })
            .detach();
        });
        cx.run_until_parked();
        let view = opened_view.borrow_mut().take().expect("window is open");
        (view, command_rx, stop_on_exit)
    }

    /// The commands with which a window loads its state again.
    fn resyncs(commands: &mut Commands) -> Vec<Option<ConversationId>> {
        std::iter::from_fn(|| commands.try_recv().ok())
            .filter_map(|command| match command {
                AppCommand::SyncWindowState => Some(None),
                AppCommand::SelectConversation { conversation_id } => Some(Some(conversation_id)),
                _ => None,
            })
            .collect()
    }

    fn window_showing(conversation: Conversation) -> ShaleUiState {
        let mut state = ShaleUiState::default();
        state.multi_window_scoped = true;
        state.active_tree = Some(ConversationTree::new(conversation));
        state
    }

    /// Issue #292: a primary window that was too slow loads its state again, first the chat
    /// the user clicked and then the open one, even if no event in the batch is for it.
    #[gpui::test]
    fn primary_window_loads_its_state_again_after_an_overflow(cx: &mut TestAppContext) {
        let (events, event_rx) = core_event_channel();
        let open_chat = Conversation::new("Open");
        let open_id = open_chat.id;
        let clicked_id = ConversationId::new();
        let mut state = window_showing(open_chat);
        state.pending_conversation_id = Some(clicked_id);

        // The first batch holds nothing for this window.
        for _ in 0..=CORE_EVENT_QUEUE_CAPACITY {
            events.send(CoreEvent::ConversationLoadFailed {
                window_id: Some(WindowId::new()),
                conversation_id: open_id,
            });
        }
        events.send(CoreEvent::ConversationUpdated {
            conversation: Conversation::new("Dropped"),
        });
        let (_, refused) = watch::channel(RefusedCommands::default());
        let (view, mut commands, _stop) = open_primary(state, event_rx, refused, cx);
        assert_eq!(resyncs(&mut commands), [None, Some(clicked_id)]);

        events.send(CoreEvent::ConversationLoadFailed {
            window_id: None,
            conversation_id: clicked_id,
        });
        cx.run_until_parked();
        assert_eq!(resyncs(&mut commands), [Some(open_id)]);
        let shown = cx.update(|cx| view.read(cx).state().active_conversation_id());
        assert_eq!(shown, Some(open_id));
    }

    /// Issue #292: a refused command makes the window load its state again, and a refused first
    /// message comes back instead of being lost.
    #[gpui::test]
    fn refused_creation_returns_the_first_message_to_the_composer(cx: &mut TestAppContext) {
        // The engine gets no processor time until `block_on`, so its queue fills up.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("in-memory store"));
        let config = EngineConfig {
            auto_detect_local: false,
            ..EngineConfig::default()
        };
        let (engine, mut engine_events) =
            ShaleEngine::spawn_on(runtime.handle(), store, secrets, config);
        let refused = engine.refused_commands();
        while engine
            .send(AppCommand::CancelQuickAsk {
                window_id: WindowId::new(),
                request_id: None,
            })
            .is_ok()
        {}

        let mut state = ShaleUiState::default();
        let request_id = state.begin_create_conversation();
        let first_message = PendingSend {
            request_id,
            content: "first message".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: state.active_provider,
            model_id: state.active_model_id.clone(),
            params: state.model_params.clone(),
            use_knowledge: false,
            knowledge_overrides: Default::default(),
        };
        engine
            .send(AppCommand::StartConversation {
                folder_id: None,
                selection: None,
                request_id: Some(request_id),
                conversation_id: ConversationId::new(),
                title: None,
                preset_id: shale_core::ActivePreset::None,
                content: first_message.content.clone(),
                attachments: Vec::new(),
                provider_id: None,
                provider: first_message.provider,
                model_id: first_message.model_id.clone(),
                params: first_message.params.clone(),
                use_knowledge: false,
                knowledge_overrides: Default::default(),
            })
            .expect_err("the queue is full");
        state.pending_sends.push(first_message);
        let failed = runtime.block_on(async {
            loop {
                let event = engine_events.recv().await.expect("the refusal is reported");
                if matches!(event, CoreEvent::ConversationCreateFailed { .. }) {
                    break event;
                }
            }
        });

        let (events, event_rx) = core_event_channel();
        events.send(failed);
        let (view, mut commands, _stop) = open_primary(state, event_rx, refused, cx);
        assert_eq!(resyncs(&mut commands), [None]);
        cx.update(|cx| {
            let view = view.read(cx);
            assert!(view.state().pending_sends.is_empty());
            assert!(view.state().pending_create_request_id.is_none());
            let composer = view.composer_input().read(cx).value();
            assert_eq!(composer.as_ref(), "first message");
        });
    }

    #[gpui::test]
    fn every_window_carries_the_desktop_entry_app_id(cx: &mut TestAppContext) {
        // The release guard `linux_desktop_entry_matches_window_app_id` ties `APP_ID`
        // to the packaged desktop file.
        cx.update(|cx| {
            for (window, options) in [
                ("primary", primary_window_options(false, None, cx)),
                ("Quick Ask", primary_window_options(true, None, cx)),
                ("secondary", secondary_window_options(cx)),
                (
                    "damaged database",
                    crate::damaged_database_window::window_options(cx),
                ),
            ] {
                assert_eq!(
                    options.app_id.as_deref(),
                    Some(APP_ID),
                    "{window} window must carry the application id"
                );
            }
        });
    }

    #[gpui::test]
    fn quick_ask_window_options_uses_popup_kind_and_cursor_display(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let primary = cx.primary_display().map(|d| d.id());
            let opts = quick_ask_window_options(primary, cx);
            assert_eq!(opts.kind, WindowKind::PopUp);
            assert_eq!(opts.display_id, primary);
            assert_eq!(opts.app_id.as_deref(), Some(APP_ID));
            assert!(opts.titlebar.is_none());
            assert!(opts.focus);
            assert!(opts.show);
            assert!(opts.window_bounds.is_some());

            // A disconnected cursor display falls back cleanly to the primary display.
            let stale = DisplayId::new(u64::MAX);
            let fallback = quick_ask_window_options(Some(stale), cx);
            assert_eq!(fallback.kind, WindowKind::PopUp);
            assert_eq!(fallback.display_id, primary);
        });
    }

    /// Two production secondary windows, both with the performance chip on, plus the
    /// fan-out task, driven by hand-published readings instead of the engine's sampler.
    struct RssHarness {
        control: RssTelemetryControl,
        readings: watch::Sender<RssSnapshot>,
        coordinator: Arc<RssWindowCoordinator>,
        windows: Vec<RssTestWindow>,
        ui_stop: CancellationToken,
        _new_window_tx: mpsc::Sender<WindowRequest>,
        _events: LazyEventBroadcaster,
    }

    struct RssTestWindow {
        slot: u64,
        handle: AnyWindowHandle,
        view: gpui_kit::Entity<ShaleRootView>,
        repaints: Arc<AtomicU64>,
        _observer: gpui_kit::Subscription,
    }

    impl RssHarness {
        fn new(cx: &mut TestAppContext) -> Self {
            let (control, _control_rx, readings) = rss_telemetry_channel(0);
            let coordinator = RssWindowCoordinator::new(control.clone());
            let ui_stop = CancellationToken::new();
            let events = LazyEventBroadcaster::default();
            let (new_window_tx, new_window_rx) = mpsc::channel(4);
            let secrets = DeferredSecretStore::from_probe_fn(Duration::from_secs(5), || {
                Ok(Arc::new(MemorySecretStore::new()) as Arc<dyn SecretStore>)
            });
            cx.update(|cx| {
                gpui_kit::init(cx);
                spawn_rss_fanout_task(
                    cx,
                    Arc::clone(&coordinator),
                    readings.subscribe(),
                    ui_stop.clone(),
                );
                spawn_secondary_window_loop(
                    cx,
                    SecondaryWindowBridgeConfig {
                        session: empty_session(),
                        launch_rx: mpsc::channel(1).1,
                        open_urls_rx: mpsc::channel(1).1,
                        initial_open_targets: Vec::new(),
                        primary_opened_rx: oneshot::channel().1,
                        restore_first_workspace: false,
                        event_broadcaster: events.clone(),
                        new_window_rx,
                        on_window_command: Arc::new(|_, _| {}),
                        refused_commands: watch::channel(RefusedCommands::default()).1,
                        on_new_window: Arc::new(|_| {}),
                        on_promote_to_chat: Arc::new(|_, _| {}),
                        on_in_app_shortcuts_changed: Arc::new(|_| {}),
                        rss_atomic: Arc::new(AtomicU64::new(0)),
                        rss_coordinator: Arc::clone(&coordinator),
                        deferred_secrets: secrets,
                        hotkey_router: HotkeyWindowRouter::default(),
                        ui_stop: ui_stop.clone(),
                    },
                );
            });
            for _ in 0..2 {
                new_window_tx
                    .try_send(WindowRequest::Workspace(None))
                    .expect("window loop is alive");
            }
            cx.run_until_parked();

            let mut targets: Vec<_> = {
                let state = coordinator.inner.lock().unwrap();
                state
                    .entries
                    .iter()
                    .map(|(&slot, entry)| (slot, entry.target.clone().expect("window attached")))
                    .collect()
            };
            targets.sort_by_key(|(slot, _)| *slot);
            let windows: Vec<_> = targets
                .into_iter()
                .map(|(slot, (handle, view))| {
                    let view = view.upgrade().expect("view is open");
                    cx.update_window(handle, |_, window, cx| {
                        view.update(cx, |view, cx| view.set_show_perf_chip(true, window, cx));
                    })
                    .unwrap();
                    let repaints = Arc::new(AtomicU64::new(0));
                    let counter = Arc::clone(&repaints);
                    let observer = cx.update(|cx| {
                        cx.observe(&view, move |_, _| {
                            counter.fetch_add(1, Ordering::SeqCst);
                        })
                    });
                    RssTestWindow {
                        slot,
                        handle,
                        view,
                        repaints,
                        _observer: observer,
                    }
                })
                .collect();
            assert_eq!(windows.len(), 2);
            Self {
                control,
                readings,
                coordinator,
                windows,
                ui_stop,
                _new_window_tx: new_window_tx,
                _events: events,
            }
        }

        fn focus(&self, index: usize, cx: &mut TestAppContext) {
            cx.update_window(self.windows[index].handle, |_, window, _| {
                window.activate_window();
            })
            .unwrap();
            cx.run_until_parked();
        }

        /// Publishes a reading and returns how often each window's view was notified for it.
        fn publish(&self, mib: u64, cx: &mut TestAppContext) -> Vec<u64> {
            for window in &self.windows {
                window.repaints.store(0, Ordering::SeqCst);
            }
            self.readings.send_modify(|snapshot| {
                snapshot.bytes = mib * 1024 * 1024;
                snapshot.seq += 1;
            });
            cx.run_until_parked();
            self.windows
                .iter()
                .map(|window| window.repaints.load(Ordering::SeqCst))
                .collect()
        }

        fn shown_mib(&self, cx: &mut TestAppContext) -> Vec<f32> {
            cx.read(|cx| {
                self.windows
                    .iter()
                    .map(|window| window.view.read(cx).state().perf.rss_mb)
                    .collect()
            })
        }

        fn visible_slots(&self) -> Vec<u64> {
            self.coordinator
                .visible_targets()
                .into_iter()
                .map(|(slot, ..)| slot)
                .collect()
        }
    }

    impl Drop for RssHarness {
        fn drop(&mut self) {
            self.ui_stop.cancel();
        }
    }

    #[gpui::test]
    fn rss_readings_reach_and_wake_only_the_focused_window(cx: &mut TestAppContext) {
        let harness = RssHarness::new(cx);

        harness.focus(0, cx);
        assert!(harness.control.is_active());
        assert_eq!(harness.visible_slots(), [harness.windows[0].slot]);
        assert_eq!(harness.publish(64, cx), [1, 0]);
        assert_eq!(harness.shown_mib(cx), [64.0, 0.0]);

        // The newly focused window asks for a fresh reading, and demand moves to it.
        let refreshes = harness.control.refresh_gen();
        harness.focus(1, cx);
        assert!(harness.control.is_active());
        assert!(harness.control.refresh_gen() > refreshes);
        assert_eq!(harness.visible_slots(), [harness.windows[1].slot]);
        assert_eq!(harness.publish(80, cx), [0, 1]);
        assert_eq!(harness.shown_mib(cx), [64.0, 80.0]);
    }

    #[gpui::test]
    fn closing_the_focused_window_pauses_rss_sampling(cx: &mut TestAppContext) {
        let harness = RssHarness::new(cx);
        harness.focus(1, cx);
        assert!(harness.control.is_active());

        // The harness still holds the closed window's view, as that window's event task does
        // in the app, so only the close handler can end its demand.
        cx.update_window(harness.windows[1].handle, |_, window, _| {
            window.remove_window();
        })
        .unwrap();
        cx.run_until_parked();
        assert!(!harness.control.is_active());
        assert!(harness.visible_slots().is_empty());
        assert_eq!(harness.coordinator.inner.lock().unwrap().entries.len(), 1);
        assert_eq!(harness.publish(64, cx), [0, 0]);

        // The remaining window still works.
        harness.focus(0, cx);
        assert!(harness.control.is_active());
        assert_eq!(harness.publish(72, cx), [1, 0]);
    }
}
