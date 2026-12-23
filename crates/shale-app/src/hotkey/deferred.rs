//! Non-blocking deferred lifecycle handle for [`HotkeyDaemon`].

use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use super::status::generic_fallback_instructions;
use super::{
    BackendKind, DaemonStartOutcome, GlobalShortcut, HotkeyBackend, HotkeyDaemon, HotkeyError,
    HotkeyEvent, HotkeyEventSink, Platform, QUICK_ASK_SHORTCUT_ID, RegistrationFailureReason,
    select_default_backend,
};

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
    /// Cleanly shut down (or stopped before startup began).
    Stopped { outcome: Option<DaemonStartOutcome> },
}

struct DeferredHotkeyInner {
    state: Mutex<DeferredHotkeyState>,
    changed: Condvar,
    init_thread: Mutex<Option<thread::JoinHandle<()>>>,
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

fn run_deferred_startup<F>(
    inner: &DeferredHotkeyInner,
    sink: HotkeyEventSink,
    factory: F,
) -> Option<DaemonStartOutcome>
where
    F: FnOnce() -> Box<dyn HotkeyBackend>,
{
    let mut panic_guard = SettleStoppedGuard { inner, armed: true };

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
    let mut daemon = HotkeyDaemon::with_sink(backend, sink);
    let outcome = daemon.start_with_quick_ask();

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
            DeferredHotkeyState::Pending { .. } | DeferredHotkeyState::Ready { .. } => true,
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
    pub fn spawn_default() -> (Arc<Self>, mpsc::UnboundedReceiver<HotkeyEvent>) {
        Self::spawn_with_factory(select_default_backend)
    }

    /// Spawns background initialization running `factory` and
    /// [`HotkeyDaemon::start_with_quick_ask`] on a dedicated worker thread,
    /// returning immediately without blocking the caller.
    ///
    /// Callers must only supply backends that are safe to initialize and tear
    /// down off the main thread (never main-thread-only macOS Carbon HIToolbox).
    #[must_use]
    pub fn spawn_with_factory<F>(factory: F) -> (Arc<Self>, mpsc::UnboundedReceiver<HotkeyEvent>)
    where
        F: FnOnce() -> Box<dyn HotkeyBackend> + Send + 'static,
    {
        Self::spawn_with_factory_and_spawner(factory, |task| {
            thread::Builder::new()
                .name("shale-hotkey-init".to_owned())
                .spawn(task)
        })
    }

    pub(super) fn spawn_with_factory_and_spawner<F, S>(
        factory: F,
        spawner: S,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<HotkeyEvent>)
    where
        F: FnOnce() -> Box<dyn HotkeyBackend> + Send + 'static,
        S: FnOnce(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<thread::JoinHandle<()>>,
    {
        let (sink, rx) = HotkeyEventSink::channel();
        let fallback_sink = sink.clone();
        let inner = Arc::new(DeferredHotkeyInner {
            state: Mutex::new(DeferredHotkeyState::Starting),
            changed: Condvar::new(),
            init_thread: Mutex::new(None),
        });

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
                    shortcut: GlobalShortcut::default_quick_ask().normalize_for_platform(platform),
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
    pub fn pending() -> (Arc<Self>, mpsc::UnboundedReceiver<HotkeyEvent>) {
        let (sink, rx) = HotkeyEventSink::channel();
        let inner = Arc::new(DeferredHotkeyInner {
            state: Mutex::new(DeferredHotkeyState::Pending { sink: Some(sink) }),
            changed: Condvar::new(),
            init_thread: Mutex::new(None),
        });
        (Arc::new(Self { inner }), rx)
    }

    /// Wraps an already-started [`HotkeyDaemon`] into a [`DeferredHotkeyDaemon`].
    #[must_use]
    pub fn from_started(daemon: HotkeyDaemon, outcome: DaemonStartOutcome) -> Arc<Self> {
        let inner = Arc::new(DeferredHotkeyInner {
            state: Mutex::new(DeferredHotkeyState::Ready { daemon, outcome }),
            changed: Condvar::new(),
            init_thread: Mutex::new(None),
        });
        Arc::new(Self { inner })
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
            DeferredHotkeyState::Ready { outcome, .. } => Some(outcome.clone()),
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
        matches!(*guard, DeferredHotkeyState::Ready { .. })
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
                DeferredHotkeyState::Ready { outcome, .. } => return Some(outcome.clone()),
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
    pub fn request_shutdown(&self) -> Result<(), HotkeyError> {
        let ready_daemon = {
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let current = std::mem::replace(&mut *guard, DeferredHotkeyState::Starting);
            match current {
                DeferredHotkeyState::Ready { daemon, outcome } => {
                    *guard = DeferredHotkeyState::ShuttingDown {
                        outcome: Some(outcome.clone()),
                    };
                    Some((daemon, outcome))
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
                    return Ok(());
                }
                other @ (DeferredHotkeyState::ShuttingDown { .. }
                | DeferredHotkeyState::Stopped { .. }) => {
                    *guard = other;
                    return Ok(());
                }
            }
        };

        if let Some((mut daemon, outcome)) = ready_daemon {
            let mut panic_guard = SettleStoppedGuard {
                inner: &self.inner,
                armed: true,
            };
            let res = daemon.shutdown();
            drop(daemon);
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = DeferredHotkeyState::Stopped {
                outcome: Some(outcome),
            };
            self.inner.changed.notify_all();
            panic_guard.armed = false;
            return res;
        }

        Ok(())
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
