//! Non-blocking deferred lifecycle handle for [`HotkeyDaemon`].

use std::fmt;
use std::sync::{Arc, Condvar, Mutex, mpsc as std_mpsc};
use std::thread;
use std::time::{Duration, Instant};

use shale_core::{DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT, GlobalHotkeyState, GlobalHotkeyStatus};
use tokio::sync::mpsc;

use super::status::generic_fallback_instructions;
use super::{
    BackendKind, DaemonStartOutcome, GlobalShortcut, HotkeyBackend, HotkeyCommand, HotkeyDaemon,
    HotkeyError, HotkeyEvent, HotkeyEventSink, HotkeyReply, HotkeyRequest, InAppShortcut, Platform,
    QUICK_ASK_SHORTCUT_ID, RegistrationFailureReason, ShortcutRules, parse_shortcut,
    select_default_backend,
};

/// Pause before the first attempt to get a lost shortcut back. It doubles after
/// each failed attempt, up to [`MAX_RECOVERY_PAUSE`].
const FIRST_RECOVERY_PAUSE: Duration = Duration::from_millis(500);
const MAX_RECOVERY_PAUSE: Duration = Duration::from_secs(60);

/// Pause after another loss. `previous` is the last pause, and `lasted` is how long
/// the connection held since then.
///
/// A desktop portal that accepts every connection and closes it at once must not
/// cause attempts and notices twice a second.
fn pause_after_loss(previous: Duration, lasted: Duration) -> Duration {
    if lasted >= MAX_RECOVERY_PAUSE {
        FIRST_RECOVERY_PAUSE
    } else {
        (previous * 2).min(MAX_RECOVERY_PAUSE)
    }
}

enum DeferredHotkeyState {
    /// Created via [`DeferredHotkeyDaemon::pending`]; startup has not begun yet.
    Pending { sink: Option<HotkeyEventSink> },
    /// Background thread (or inline caller) is constructing the backend and
    /// running [`HotkeyDaemon::start_with_quick_ask`].
    Starting,
    /// Shutdown has been requested while startup or teardown is in flight.
    /// Transitions to [`Self::Stopped`] once teardown completes.
    ShuttingDown { outcome: Option<DaemonStartOutcome> },
    /// Startup completed; daemon is live until shut down.
    Ready {
        daemon: HotkeyDaemon,
        outcome: DaemonStartOutcome,
    },
    /// A rebind or refresh has checked the live daemon out of the state mutex,
    /// so a slow backend call never blocks [`DeferredHotkeyDaemon::request_shutdown`]
    /// on the UI thread. Returns to [`Self::Ready`] when it completes.
    Updating { outcome: DaemonStartOutcome },
    /// Cleanly shut down (or stopped before startup began).
    Stopped { outcome: Option<DaemonStartOutcome> },
}

/// The Quick Ask shortcut to register at startup, and the shortcuts it must not take.
#[derive(Debug, Clone)]
pub struct QuickAskShortcutConfig {
    /// Accelerator string from the user's preferences.
    pub shortcut: String,
    /// Shortcuts of Shale's own window, which a global shortcut would hide.
    pub in_app_shortcuts: Vec<InAppShortcut>,
}

impl<S: AsRef<str> + ?Sized> From<&S> for QuickAskShortcutConfig {
    fn from(shortcut: &S) -> Self {
        Self {
            shortcut: shortcut.as_ref().to_owned(),
            in_app_shortcuts: Vec::new(),
        }
    }
}

struct DeferredHotkeyInner {
    state: Mutex<DeferredHotkeyState>,
    changed: Condvar,
    init_thread: Mutex<Option<thread::JoinHandle<()>>>,
    /// Quick Ask accelerator the user configured: the saved preference at
    /// startup, then the latest rebind that was accepted. A rejected shortcut
    /// is never stored here, so a refresh cannot bind it later.
    configured_shortcut: Mutex<String>,
    in_app_shortcuts: Mutex<Vec<InAppShortcut>>,
}

impl DeferredHotkeyInner {
    fn new(state: DeferredHotkeyState, config: QuickAskShortcutConfig) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(state),
            changed: Condvar::new(),
            init_thread: Mutex::new(None),
            configured_shortcut: Mutex::new(config.shortcut),
            in_app_shortcuts: Mutex::new(config.in_app_shortcuts),
        })
    }

    fn in_app_shortcuts(&self) -> Vec<InAppShortcut> {
        self.in_app_shortcuts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_in_app_shortcuts(&self, shortcuts: Vec<InAppShortcut>) {
        *self
            .in_app_shortcuts
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = shortcuts;
    }

    fn configured_shortcut(&self) -> String {
        self.configured_shortcut
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_configured_shortcut(&self, shortcut: &str) {
        shortcut.clone_into(
            &mut self
                .configured_shortcut
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
    }

    /// Parses the configured shortcut, falling back to the default so a corrupt
    /// preference never leaves Quick Ask without any global shortcut.
    fn startup_shortcut(&self) -> GlobalShortcut {
        let configured = self.configured_shortcut();
        parse_shortcut(&configured).unwrap_or_else(|err| {
            tracing::warn!(
                shortcut = %configured,
                error = %err,
                "saved global Quick Ask shortcut is invalid; using the default"
            );
            self.set_configured_shortcut(DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT);
            GlobalShortcut::default_quick_ask()
        })
    }

    /// Runs `update` on the live daemon, waiting for any in-flight startup or
    /// update first. If shutdown is requested meanwhile, the daemon is torn down
    /// on this thread as soon as `update` returns. Without a live daemon, the
    /// returned status names `shortcut`.
    fn with_live_daemon(
        &self,
        shortcut: &str,
        update: impl FnOnce(&mut HotkeyDaemon) -> GlobalHotkeyStatus,
    ) -> GlobalHotkeyStatus {
        let (mut daemon, outcome) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                match std::mem::replace(&mut *guard, DeferredHotkeyState::Starting) {
                    DeferredHotkeyState::Ready { daemon, outcome } => {
                        *guard = DeferredHotkeyState::Updating {
                            outcome: outcome.clone(),
                        };
                        break (daemon, outcome);
                    }
                    busy @ (DeferredHotkeyState::Starting
                    | DeferredHotkeyState::Updating { .. }) => {
                        *guard = busy;
                        guard = self.changed.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    // Never wait here: a pending daemon is started later by this
                    // same thread, and will pick up the configured shortcut then.
                    pending @ DeferredHotkeyState::Pending { .. } => {
                        *guard = pending;
                        return unavailable_status(
                            shortcut,
                            None,
                            "Global hotkey daemon has not started yet.",
                        );
                    }
                    stopped @ (DeferredHotkeyState::ShuttingDown { .. }
                    | DeferredHotkeyState::Stopped { .. }) => {
                        let outcome = match &stopped {
                            DeferredHotkeyState::Stopped { outcome } => outcome.clone(),
                            _ => None,
                        };
                        *guard = stopped;
                        return unavailable_status(
                            shortcut,
                            outcome,
                            "Global hotkey daemon is not running.",
                        );
                    }
                }
            }
        };

        let mut panic_guard = SettleStoppedGuard {
            inner: self,
            armed: true,
        };
        let status = update(&mut daemon);
        // Probing a degraded daemon again can change how it started.
        let outcome = daemon.current_outcome().unwrap_or(outcome);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        panic_guard.armed = false;
        if matches!(*guard, DeferredHotkeyState::Updating { .. }) {
            *guard = DeferredHotkeyState::Ready { daemon, outcome };
            self.changed.notify_all();
        } else {
            drop(guard);
            if let Err(err) = self.stop_daemon(daemon, outcome) {
                tracing::warn!(
                    error = %err,
                    "global hotkey daemon shutdown reported an error"
                );
            }
        }
        status
    }

    /// Waits for `pause`. Returns `false` at once if the daemon stops meanwhile.
    fn pause_while_live(&self, pause: Duration) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (_guard, wait) = self
            .changed
            .wait_timeout_while(guard, pause, |state| {
                !matches!(
                    state,
                    DeferredHotkeyState::ShuttingDown { .. } | DeferredHotkeyState::Stopped { .. }
                )
            })
            .unwrap_or_else(|e| e.into_inner());
        wait.timed_out()
    }

    /// Shuts `daemon` down on the calling thread and settles to `Stopped`.
    fn stop_daemon(
        &self,
        mut daemon: HotkeyDaemon,
        outcome: DaemonStartOutcome,
    ) -> Result<(), HotkeyError> {
        let mut panic_guard = SettleStoppedGuard {
            inner: self,
            armed: true,
        };
        let res = daemon.shutdown();
        drop(daemon);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = DeferredHotkeyState::Stopped {
            outcome: Some(outcome),
        };
        self.changed.notify_all();
        panic_guard.armed = false;
        res
    }
}

/// Status reported when no live daemon can serve a request.
fn unavailable_status(
    shortcut: &str,
    outcome: Option<DaemonStartOutcome>,
    diagnostic: &str,
) -> GlobalHotkeyStatus {
    let shortcut = parse_shortcut(shortcut)
        .map(|parsed| parsed.format_for_platform(Platform::current()))
        .unwrap_or_else(|_| shortcut.to_owned());
    match outcome {
        Some(DaemonStartOutcome::Degraded {
            backend,
            reason,
            fallback_instructions,
        }) => GlobalHotkeyStatus {
            state: GlobalHotkeyState::Degraded,
            backend: backend.to_string(),
            shortcut,
            portal_trigger_description: None,
            diagnostic: Some(reason),
            fallback_instructions: Some(fallback_instructions),
        },
        _ => GlobalHotkeyStatus {
            state: GlobalHotkeyState::Inactive,
            backend: "Global Hotkey".to_owned(),
            shortcut,
            portal_trigger_description: None,
            diagnostic: Some(diagnostic.to_owned()),
            fallback_instructions: None,
        },
    }
}

/// Ensures [`DeferredHotkeyInner`] always settles to [`DeferredHotkeyState::Stopped`]
/// and notifies waiters even if a backend factory or shutdown call panics.
struct SettleStoppedGuard<'a> {
    inner: &'a DeferredHotkeyInner,
    armed: bool,
}

impl Drop for SettleStoppedGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(*guard, DeferredHotkeyState::Stopped { .. }) {
                *guard = DeferredHotkeyState::Stopped { outcome: None };
                self.inner.changed.notify_all();
            }
        }
    }
}

/// Gets the Quick Ask shortcut back each time that `lost` reports a lost
/// connection. Returns when the daemon stops.
fn run_recovery(inner: &DeferredHotkeyInner, lost: &std_mpsc::Receiver<()>) {
    let mut may_bind = true;
    let mut pause = FIRST_RECOVERY_PAUSE;
    let mut connected_at = None::<Instant>;
    // The sender belongs to the backend and goes away with it.
    while lost.recv().is_ok() {
        if let Some(connected_at) = connected_at {
            pause = pause_after_loss(pause, connected_at.elapsed());
        }
        loop {
            if !inner.pause_while_live(pause) {
                return;
            }
            let mut try_again = false;
            inner.with_live_daemon(&inner.configured_shortcut(), |daemon| {
                try_again = daemon.recover_quick_ask(&mut may_bind);
                daemon.status_snapshot(QUICK_ASK_SHORTCUT_ID, "")
            });
            if !try_again {
                break;
            }
            pause = (pause * 2).min(MAX_RECOVERY_PAUSE);
        }
        connected_at = Some(Instant::now());
    }
}

fn run_deferred_startup<F>(
    inner: &Arc<DeferredHotkeyInner>,
    sink: HotkeyEventSink,
    factory: F,
) -> Option<DaemonStartOutcome>
where
    F: FnOnce() -> Box<dyn HotkeyBackend>,
{
    let mut panic_guard = SettleStoppedGuard {
        inner: inner.as_ref(),
        armed: true,
    };

    // Fast abort if shutdown was already requested before startup ran.
    {
        let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            *guard,
            DeferredHotkeyState::ShuttingDown { .. } | DeferredHotkeyState::Stopped { .. }
        ) {
            *guard = DeferredHotkeyState::Stopped { outcome: None };
            inner.changed.notify_all();
            panic_guard.armed = false;
            return None;
        }
    }

    let backend = factory();
    let mut daemon =
        HotkeyDaemon::with_sink(backend, sink).with_in_app_shortcuts(inner.in_app_shortcuts());
    let mut shortcut = inner.startup_shortcut();
    // Earlier versions saved shortcuts that the rules now refuse. Use the
    // default instead, and tell the user. The saved preference stays as it is,
    // so Settings can still show it.
    if let Err(rejection) = daemon.rules.check(shortcut) {
        tracing::warn!(
            shortcut = %shortcut,
            error = %rejection,
            "saved global Quick Ask shortcut is not allowed; using the default"
        );
        let platform = daemon.platform();
        let refused = shortcut.normalize_for_platform(platform);
        shortcut = GlobalShortcut::default_quick_ask();
        daemon.report_refusal(
            QUICK_ASK_SHORTCUT_ID,
            refused,
            &HotkeyError::from_rejection(QUICK_ASK_SHORTCUT_ID, refused, rejection),
            format!(
                "Shale falls back to {}. Choose another shortcut in Settings -> Keybindings.",
                shortcut.format_for_platform(platform)
            ),
        );
        inner.set_configured_shortcut(DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT);
    }
    let (lost_tx, lost_rx) = std_mpsc::channel();
    if daemon.watch_connection(lost_tx) {
        let recovery = Arc::clone(inner);
        let spawned = thread::Builder::new()
            .name("shale-hotkey-recovery".to_owned())
            .spawn(move || run_recovery(&recovery, &lost_rx));
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "a lost global shortcut will not be bound again");
        }
    }
    let outcome = daemon.start_with_quick_ask_shortcut(shortcut);

    let should_shutdown_immediately = {
        let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            DeferredHotkeyState::Starting => {
                *guard = DeferredHotkeyState::Ready {
                    daemon,
                    outcome: outcome.clone(),
                };
                inner.changed.notify_all();
                panic_guard.armed = false;
                return Some(outcome);
            }
            DeferredHotkeyState::ShuttingDown { .. } | DeferredHotkeyState::Stopped { .. } => {
                *guard = DeferredHotkeyState::ShuttingDown {
                    outcome: Some(outcome.clone()),
                };
                true
            }
            DeferredHotkeyState::Pending { .. }
            | DeferredHotkeyState::Ready { .. }
            | DeferredHotkeyState::Updating { .. } => true,
        }
    };

    if should_shutdown_immediately {
        if let Err(err) = daemon.shutdown() {
            tracing::warn!(
                error = %err,
                "deferred global hotkey daemon shutdown reported an error"
            );
        }
        drop(daemon);
        let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = DeferredHotkeyState::Stopped {
            outcome: Some(outcome.clone()),
        };
        inner.changed.notify_all();
        panic_guard.armed = false;
    }

    Some(outcome)
}

/// Non-blocking lifecycle handle for [`HotkeyDaemon`] that defers backend
/// initialization and Quick Ask shortcut registration off the cold-start
/// critical path while preserving race-free shutdown and thread draining.
///
/// Mirrors the pattern of `DeferredSecretStore::spawn_probe()`:
/// - On Linux and Windows, `spawn_default()` starts backend discovery and
///   [`HotkeyDaemon::start_with_quick_ask`] on a dedicated background thread so
///   slow Wayland `xdg-desktop-portal` D-Bus calls (up to 35s), X11 grabs, or
///   Win32 `RegisterHotKey` setup never block window creation.
/// - On macOS, Carbon HIToolbox APIs are main-thread-only, so `spawn_default()`
///   is disabled at compile time and callers use [`Self::pending`] to wire the
///   event channel immediately and defer [`Self::start_default_inline`] until
///   after the first GPUI window frame renders.
/// - [`Self::request_shutdown`] stops an already-ready daemon synchronously on
///   the calling thread (preserving Carbon main-thread teardown) or marks an
///   in-flight background startup so it tears down immediately upon completion,
///   without blocking the UI thread.
pub struct DeferredHotkeyDaemon {
    inner: Arc<DeferredHotkeyInner>,
}

impl DeferredHotkeyDaemon {
    /// Spawns background initialization using [`select_default_backend`] and
    /// [`HotkeyDaemon::start_with_quick_ask`], returning immediately along with
    /// the asynchronous [`HotkeyEvent`] receiver.
    ///
    /// Unavailable on macOS because Carbon HIToolbox (`InstallEventHandler`,
    /// `RegisterEventHotKey`, `RemoveEventHandler`) requires main-thread
    /// initialization and teardown; use [`Self::pending`] with
    /// [`Self::start_default_inline`] on the main thread instead.
    #[cfg(not(target_os = "macos"))]
    #[must_use]
    pub fn spawn_default() -> (Arc<Self>, mpsc::Receiver<HotkeyEvent>) {
        Self::spawn_with_factory(select_default_backend)
    }

    /// Like [`Self::spawn_default`], but registers `shortcut` (the user's saved
    /// preference) instead of the built-in default.
    #[cfg(not(target_os = "macos"))]
    #[must_use]
    pub fn spawn_default_with_shortcut(
        shortcut: impl Into<QuickAskShortcutConfig>,
    ) -> (Arc<Self>, mpsc::Receiver<HotkeyEvent>) {
        Self::spawn_with_factory_and_shortcut(select_default_backend, shortcut)
    }

    /// Spawns background initialization running `factory` and
    /// [`HotkeyDaemon::start_with_quick_ask`] on a dedicated worker thread,
    /// returning immediately without blocking the caller.
    ///
    /// Callers must only supply backends that are safe to initialize and tear
    /// down off the main thread (never main-thread-only macOS Carbon HIToolbox).
    #[must_use]
    pub fn spawn_with_factory<F>(factory: F) -> (Arc<Self>, mpsc::Receiver<HotkeyEvent>)
    where
        F: FnOnce() -> Box<dyn HotkeyBackend> + Send + 'static,
    {
        Self::spawn_with_factory_and_shortcut(factory, DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT)
    }

    /// Like [`Self::spawn_with_factory`], but registers `shortcut` at startup
    /// instead of the built-in default.
    #[must_use]
    pub fn spawn_with_factory_and_shortcut<F>(
        factory: F,
        shortcut: impl Into<QuickAskShortcutConfig>,
    ) -> (Arc<Self>, mpsc::Receiver<HotkeyEvent>)
    where
        F: FnOnce() -> Box<dyn HotkeyBackend> + Send + 'static,
    {
        Self::spawn_configured(factory, shortcut, |task| {
            thread::Builder::new()
                .name("shale-hotkey-init".to_owned())
                .spawn(task)
        })
    }

    pub(super) fn spawn_configured<F, S>(
        factory: F,
        shortcut: impl Into<QuickAskShortcutConfig>,
        spawner: S,
    ) -> (Arc<Self>, mpsc::Receiver<HotkeyEvent>)
    where
        F: FnOnce() -> Box<dyn HotkeyBackend> + Send + 'static,
        S: FnOnce(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<thread::JoinHandle<()>>,
    {
        let (sink, rx) = HotkeyEventSink::channel();
        let fallback_sink = sink.clone();
        let inner = DeferredHotkeyInner::new(DeferredHotkeyState::Starting, shortcut.into());

        let bg = Arc::clone(&inner);
        let spawned = spawner(Box::new(move || {
            let _ = run_deferred_startup(&bg, sink, factory);
        }));

        match spawned {
            Ok(handle) => {
                drop(fallback_sink);
                let mut thread_guard = inner.init_thread.lock().unwrap_or_else(|e| e.into_inner());
                *thread_guard = Some(handle);
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to spawn global hotkey startup thread; running in degraded mode"
                );
                let platform = Platform::current();
                let reason = format!("failed to spawn global hotkey startup thread: {err}");
                let fallback_instructions =
                    generic_fallback_instructions(platform, BackendKind::HeadlessFallback);
                fallback_sink.emit(HotkeyEvent::RegistrationFailed {
                    id: QUICK_ASK_SHORTCUT_ID.to_owned(),
                    shortcut: inner.startup_shortcut().normalize_for_platform(platform),
                    reason: RegistrationFailureReason::BackendUnavailable {
                        detail: reason.clone(),
                    },
                    fallback_instructions: fallback_instructions.clone(),
                });
                drop(fallback_sink);
                let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                *guard = DeferredHotkeyState::Stopped {
                    outcome: Some(DaemonStartOutcome::Degraded {
                        backend: BackendKind::HeadlessFallback,
                        reason,
                        fallback_instructions,
                    }),
                };
                inner.changed.notify_all();
            }
        }

        (Arc::new(Self { inner }), rx)
    }

    /// Creates a deferred handle whose [`HotkeyEvent`] channel is ready
    /// immediately, while backend initialization is deferred until
    /// [`Self::start_default_inline`] or [`Self::start_inline_with_factory`] is
    /// called (used on macOS so Carbon HIToolbox calls run on the main thread
    /// after the first GPUI frame).
    #[must_use]
    pub fn pending() -> (Arc<Self>, mpsc::Receiver<HotkeyEvent>) {
        Self::pending_with_shortcut(DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT)
    }

    /// Like [`Self::pending`], but registers `shortcut` (the user's saved
    /// preference) once started instead of the built-in default.
    #[must_use]
    pub fn pending_with_shortcut(
        shortcut: impl Into<QuickAskShortcutConfig>,
    ) -> (Arc<Self>, mpsc::Receiver<HotkeyEvent>) {
        let (sink, rx) = HotkeyEventSink::channel();
        let inner = DeferredHotkeyInner::new(
            DeferredHotkeyState::Pending { sink: Some(sink) },
            shortcut.into(),
        );
        (Arc::new(Self { inner }), rx)
    }

    /// Wraps an already-started [`HotkeyDaemon`] into a [`DeferredHotkeyDaemon`].
    #[must_use]
    pub fn from_started(daemon: HotkeyDaemon, outcome: DaemonStartOutcome) -> Arc<Self> {
        let shortcut = daemon.get_binding(QUICK_ASK_SHORTCUT_ID).map_or_else(
            || DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.to_owned(),
            |binding| binding.requested.to_string(),
        );
        let inner = DeferredHotkeyInner::new(
            DeferredHotkeyState::Ready { daemon, outcome },
            QuickAskShortcutConfig::from(&shortcut),
        );
        Arc::new(Self { inner })
    }

    /// Serves one engine [`HotkeyRequest`] on the calling thread and replies
    /// with the resulting status, and whether a requested rebind was accepted.
    ///
    /// On macOS this must run on the main thread (Carbon HIToolbox). Elsewhere
    /// it must run off the UI thread, because it waits for in-flight startup and
    /// a Wayland portal may block on a user prompt.
    pub fn handle_request(&self, request: HotkeyRequest) {
        let reply = match request.command {
            HotkeyCommand::RebindQuickAsk { shortcut } => self.rebind_quick_ask(&shortcut),
            HotkeyCommand::RefreshStatus => {
                let configured = self.inner.configured_shortcut();
                HotkeyReply {
                    status: self.inner.with_live_daemon(&configured, |daemon| {
                        daemon.refresh_quick_ask_status(&configured)
                    }),
                    accepted_rebind: false,
                }
            }
        };
        // The engine stops waiting when it shuts down; nobody is left to inform.
        let _ = request.reply.send(reply);
    }

    /// Replaces the in-app shortcut set used to detect conflicts with global Quick Ask hotkeys.
    pub fn set_in_app_shortcuts(&self, shortcuts: Vec<InAppShortcut>) {
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.set_in_app_shortcuts(shortcuts.clone());
        if let DeferredHotkeyState::Ready { daemon, .. } = &mut *guard {
            daemon.rules =
                ShortcutRules::for_platform(daemon.platform()).with_in_app_shortcuts(shortcuts);
        }
    }

    /// Rebinds Quick Ask and remembers `shortcut` only if it was accepted.
    ///
    /// A running daemon accepts a shortcut by binding it. Without a working
    /// backend nothing can be bound, so any valid shortcut is accepted and tried
    /// once the backend works.
    fn rebind_quick_ask(&self, shortcut: &str) -> HotkeyReply {
        let mut live_verdict = None;
        let status = self.inner.with_live_daemon(shortcut, |daemon| {
            let latest = self.inner.in_app_shortcuts();
            daemon.rules =
                ShortcutRules::for_platform(daemon.platform()).with_in_app_shortcuts(latest);
            let status = daemon.apply_quick_ask_shortcut(shortcut);
            live_verdict = Some(if daemon.is_degraded() {
                status.state != GlobalHotkeyState::Error
            } else {
                status.state == GlobalHotkeyState::Active
            });
            status
        });
        let accepted_rebind = live_verdict.unwrap_or_else(|| {
            let rules = ShortcutRules::for_platform(Platform::current())
                .with_in_app_shortcuts(self.inner.in_app_shortcuts());
            parse_shortcut(shortcut).is_ok_and(|parsed| rules.check(parsed).is_ok())
        });
        if accepted_rebind {
            self.inner.set_configured_shortcut(shortcut);
        }
        HotkeyReply {
            status,
            accepted_rebind,
        }
    }

    /// Runs default backend initialization inline on the calling thread for a
    /// [`Self::pending`] handle. Returns `None` if already started or stopped.
    pub fn start_default_inline(&self) -> Option<DaemonStartOutcome> {
        self.start_inline_with_factory(select_default_backend)
    }

    /// Runs `factory` + [`HotkeyDaemon::start_with_quick_ask`] inline on the
    /// calling thread for a [`Self::pending`] handle.
    ///
    /// If shutdown was already requested before this call, returns `None`
    /// immediately without invoking `factory`.
    pub fn start_inline_with_factory<F>(&self, factory: F) -> Option<DaemonStartOutcome>
    where
        F: FnOnce() -> Box<dyn HotkeyBackend>,
    {
        let sink = {
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            match &mut *guard {
                DeferredHotkeyState::Pending { sink } => {
                    let taken = sink.take()?;
                    *guard = DeferredHotkeyState::Starting;
                    taken
                }
                _ => return None,
            }
        };
        run_deferred_startup(&self.inner, sink, factory)
    }

    /// Non-blocking inspection of the daemon's startup outcome.
    ///
    /// Returns `Some(outcome)` once startup has completed (including after
    /// subsequent shutdown), or `None` if still starting or stopped before
    /// startup finished.
    #[must_use]
    pub fn try_outcome(&self) -> Option<DaemonStartOutcome> {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            DeferredHotkeyState::Ready { outcome, .. }
            | DeferredHotkeyState::Updating { outcome } => Some(outcome.clone()),
            DeferredHotkeyState::ShuttingDown { outcome }
            | DeferredHotkeyState::Stopped { outcome } => outcome.clone(),
            DeferredHotkeyState::Pending { .. } | DeferredHotkeyState::Starting => None,
        }
    }

    /// Returns `true` if startup completed and the daemon is currently live
    /// (not yet shut down).
    #[must_use]
    pub fn is_ready(&self) -> bool {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        matches!(
            *guard,
            DeferredHotkeyState::Ready { .. } | DeferredHotkeyState::Updating { .. }
        )
    }

    /// Returns `true` once the daemon has reached the terminal stopped state.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        matches!(*guard, DeferredHotkeyState::Stopped { .. })
    }

    /// Waits up to `timeout` for startup to settle, returning its
    /// [`DaemonStartOutcome`] if startup completed before stopping or timing out.
    #[must_use]
    pub fn wait_ready_timeout(&self, timeout: Duration) -> Option<DaemonStartOutcome> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*guard {
                DeferredHotkeyState::Ready { outcome, .. }
                | DeferredHotkeyState::Updating { outcome } => return Some(outcome.clone()),
                DeferredHotkeyState::Stopped { outcome } => return outcome.clone(),
                DeferredHotkeyState::Pending { .. }
                | DeferredHotkeyState::Starting
                | DeferredHotkeyState::ShuttingDown { .. } => {
                    let now = Instant::now();
                    if now >= deadline {
                        return None;
                    }
                    let (next_guard, _) = self
                        .inner
                        .changed
                        .wait_timeout(guard, deadline.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    guard = next_guard;
                }
            }
        }
    }

    /// Requests clean shutdown of the deferred hotkey daemon (idempotent).
    ///
    /// - If startup already completed (`Ready`), stops the [`HotkeyDaemon`]
    ///   synchronously on the calling thread before returning (required for
    ///   macOS Carbon HIToolbox teardown).
    /// - If startup has not begun yet (`Pending`), cancels it immediately.
    /// - If background startup is still in flight (`Starting`), marks shutdown
    ///   without blocking the caller so the background thread shuts down
    ///   immediately once `start_with_quick_ask()` returns.
    /// - If a rebind or refresh is in flight (`Updating`), marks shutdown the
    ///   same way; the updating thread tears the daemon down when it finishes.
    pub fn request_shutdown(&self) -> Result<(), HotkeyError> {
        let ready_daemon = {
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let current = std::mem::replace(&mut *guard, DeferredHotkeyState::Starting);
            match current {
                DeferredHotkeyState::Ready { daemon, outcome } => {
                    *guard = DeferredHotkeyState::ShuttingDown {
                        outcome: Some(outcome.clone()),
                    };
                    (daemon, outcome)
                }
                DeferredHotkeyState::Pending { sink } => {
                    *guard = DeferredHotkeyState::Stopped { outcome: None };
                    self.inner.changed.notify_all();
                    drop(guard);
                    drop(sink);
                    return Ok(());
                }
                DeferredHotkeyState::Starting => {
                    *guard = DeferredHotkeyState::ShuttingDown { outcome: None };
                    // Release requests waiting for startup to finish.
                    self.inner.changed.notify_all();
                    return Ok(());
                }
                DeferredHotkeyState::Updating { outcome } => {
                    *guard = DeferredHotkeyState::ShuttingDown {
                        outcome: Some(outcome),
                    };
                    self.inner.changed.notify_all();
                    return Ok(());
                }
                other @ (DeferredHotkeyState::ShuttingDown { .. }
                | DeferredHotkeyState::Stopped { .. }) => {
                    *guard = other;
                    return Ok(());
                }
            }
        };

        let (daemon, outcome) = ready_daemon;
        self.inner.stop_daemon(daemon, outcome)
    }

    /// Waits up to `timeout` for shutdown to reach the stopped state and, if
    /// settled, joins the background startup thread (if any).
    ///
    /// Returns `true` if the daemon is completely stopped and joined, or
    /// `false` if `timeout` elapsed while an external backend call (such as a
    /// stalled Wayland portal prompt) was still in flight.
    #[must_use]
    pub fn wait_shutdown(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let stopped = {
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if matches!(*guard, DeferredHotkeyState::Stopped { .. }) {
                    break true;
                }
                let now = Instant::now();
                if now >= deadline {
                    break false;
                }
                let (next_guard, _) = self
                    .inner
                    .changed
                    .wait_timeout(guard, deadline.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
            }
        };

        if stopped {
            let handle = self
                .inner
                .init_thread
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(handle) = handle {
                let _ = handle.join();
            }
        }
        stopped
    }

    /// Convenience helper calling [`Self::request_shutdown`] followed by
    /// [`Self::wait_shutdown`].
    pub fn shutdown_and_wait(&self, timeout: Duration) -> Result<bool, HotkeyError> {
        let res = self.request_shutdown();
        let drained = self.wait_shutdown(timeout);
        res.map(|()| drained)
    }
}

impl fmt::Debug for DeferredHotkeyDaemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state_label = {
            let guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                DeferredHotkeyState::Pending { .. } => "Pending",
                DeferredHotkeyState::Starting => "Starting",
                DeferredHotkeyState::ShuttingDown { .. } => "ShuttingDown",
                DeferredHotkeyState::Ready { .. } => "Ready",
                DeferredHotkeyState::Updating { .. } => "Updating",
                DeferredHotkeyState::Stopped { .. } => "Stopped",
            }
        };
        f.debug_struct("DeferredHotkeyDaemon")
            .field("state", &state_label)
            .finish()
    }
}

impl Drop for DeferredHotkeyDaemon {
    fn drop(&mut self) {
        if let Err(err) = self.request_shutdown() {
            tracing::debug!(
                error = %err,
                "error while requesting deferred hotkey daemon shutdown on drop"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_grows_until_a_connection_holds() {
        let short = Duration::from_millis(20);
        let mut pause = FIRST_RECOVERY_PAUSE;
        for expected in [1, 2, 4, 8, 16, 32, 60, 60] {
            pause = pause_after_loss(pause, short);
            assert_eq!(pause, Duration::from_secs(expected));
        }
        assert_eq!(
            pause_after_loss(pause, MAX_RECOVERY_PAUSE),
            FIRST_RECOVERY_PAUSE
        );
    }
}
