//! Linux session detection, XDG portal transport trait, and [`WaylandPortalBackend`].

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::status::lost_binding_status;
use super::{
    BackendAvailability, BackendKind, BoundPortalShortcut, GlobalShortcut, HotkeyAction,
    HotkeyBackend, HotkeyError, HotkeyEvent, HotkeyEventSink, LinuxDbusPortalTransport, Platform,
    PortalRequest, RegisteredShortcut, ShortcutBinding, XdgPortalSession,
};

// ---------------------------------------------------------------------------
// Desktop Session Detection (Linux Wayland / X11 / Headless)
// ---------------------------------------------------------------------------

/// Linux desktop session transport classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinuxSessionKind {
    Wayland,
    X11,
    Headless,
}

/// Snapshot of desktop session environment variables used for backend selection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionEnv {
    pub wayland_display: Option<String>,
    pub x11_display: Option<String>,
    pub xdg_session_type: Option<String>,
    pub xdg_current_desktop: Option<String>,
    pub dbus_session_bus_address: Option<String>,
    pub xdg_runtime_dir: Option<String>,
}

impl SessionEnv {
    /// Captures the current process environment.
    #[must_use]
    pub fn from_process_env() -> Self {
        fn non_empty_var(name: &str) -> Option<String> {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        }

        Self {
            wayland_display: non_empty_var("WAYLAND_DISPLAY"),
            x11_display: non_empty_var("DISPLAY"),
            xdg_session_type: non_empty_var("XDG_SESSION_TYPE"),
            xdg_current_desktop: non_empty_var("XDG_CURRENT_DESKTOP"),
            dbus_session_bus_address: non_empty_var("DBUS_SESSION_BUS_ADDRESS"),
            xdg_runtime_dir: non_empty_var("XDG_RUNTIME_DIR"),
        }
    }

    /// Classifies the Linux graphical session into Wayland, X11, or Headless.
    #[must_use]
    pub fn detect_linux_session(&self) -> LinuxSessionKind {
        if let Some(session_type) = &self.xdg_session_type {
            let lower = session_type.to_ascii_lowercase();
            if lower == "wayland" {
                return LinuxSessionKind::Wayland;
            }
            if lower == "x11" {
                return LinuxSessionKind::X11;
            }
        }
        if self.wayland_display.is_some() {
            return LinuxSessionKind::Wayland;
        }
        if self.x11_display.is_some() {
            return LinuxSessionKind::X11;
        }
        LinuxSessionKind::Headless
    }

    /// Resolves a D-Bus Unix socket path from `DBUS_SESSION_BUS_ADDRESS` or
    /// `$XDG_RUNTIME_DIR/bus`.
    #[must_use]
    pub fn dbus_unix_socket_path(&self) -> Option<String> {
        if let Some(addr) = &self.dbus_session_bus_address
            && let Some(path) = parse_dbus_unix_path(addr)
        {
            return Some(path);
        }
        self.xdg_runtime_dir
            .as_ref()
            .map(|dir| format!("{}/bus", dir.trim_end_matches('/')))
    }

    /// Returns tailored compositor fallback instructions for the active desktop.
    #[must_use]
    pub fn wayland_fallback_instructions(&self) -> String {
        let desktop = self
            .xdg_current_desktop
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();

        if desktop.contains("hyprland") {
            "XDG GlobalShortcuts portal is unavailable. On Hyprland, add `bind = CTRL SHIFT, space, exec, shale --quick-ask` to `~/.config/hypr/hyprland.conf`, or install `xdg-desktop-portal-hyprland`.".to_owned()
        } else if desktop.contains("sway") {
            "XDG GlobalShortcuts portal is unavailable. On Sway, add `bindsym Control+Shift+space exec shale --quick-ask` to `~/.config/sway/config`.".to_owned()
        } else if desktop.contains("kde") || desktop.contains("plasma") {
            "XDG GlobalShortcuts portal is unavailable. In KDE Plasma, ensure `xdg-desktop-portal-kde` is running or add a custom shortcut for `shale --quick-ask` in System Settings -> Shortcuts.".to_owned()
        } else if desktop.contains("gnome") {
            "XDG GlobalShortcuts portal is unavailable. On GNOME, ensure `xdg-desktop-portal-gnome` (>= 48) is active or bind `shale --quick-ask` in Settings -> Keyboard -> Custom Shortcuts.".to_owned()
        } else {
            "XDG GlobalShortcuts portal (`org.freedesktop.portal.GlobalShortcuts`) is unavailable. Install a portal backend for your compositor or bind `shale --quick-ask` in your desktop shortcut settings.".to_owned()
        }
    }
}

/// Extracts the filesystem path from a D-Bus address such as
/// `"unix:path=/run/user/1000/bus,guid=..."`.
#[must_use]
pub fn parse_dbus_unix_path(address: &str) -> Option<String> {
    for entry in address.split(';') {
        let Some(params) = entry.trim().strip_prefix("unix:") else {
            continue;
        };
        for kv in params.split(',') {
            if let Some(path) = kv.trim().strip_prefix("path=")
                && !path.is_empty()
            {
                return Some(path.to_owned());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Wayland Portal Transport & Backend
// ---------------------------------------------------------------------------

/// Incoming signal delivered asynchronously from a live `org.freedesktop.portal.GlobalShortcuts` transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalSignal {
    Activated {
        session_handle: String,
        shortcut_id: String,
        timestamp_ms: u64,
    },
    Deactivated {
        session_handle: String,
        shortcut_id: String,
    },
    ShortcutsChanged {
        session_handle: String,
        shortcuts: Vec<BoundPortalShortcut>,
    },
    /// The portal closed the session, the portal service went away, or the
    /// session bus disconnected. No other signal follows for this session.
    SessionLost {
        session_handle: String,
        /// What happened, as a sentence without the final period.
        reason: String,
    },
}

/// Thread-safe callback invoked by a live [`PortalTransport`] when D-Bus portal signals arrive.
pub type PortalSignalCallback = Arc<dyn Fn(PortalSignal) + Send + Sync>;

/// Transport hook used by [`WaylandPortalBackend`] to exchange requests with
/// `org.freedesktop.portal.GlobalShortcuts`.
pub trait PortalTransport: Send + Sync {
    /// Checks whether the XDG Desktop Portal GlobalShortcuts interface is reachable.
    fn probe(&self, env: &SessionEnv) -> BackendAvailability;

    /// Optionally attaches a callback to receive asynchronous portal signals
    /// (`Activated`, `Deactivated`, `ShortcutsChanged`).
    fn attach_signal_callback(&mut self, _callback: PortalSignalCallback) {}

    /// Executes a `CreateSession` call and returns `(response_code, session_handle)`.
    fn create_session(&mut self, request: &PortalRequest) -> Result<(u32, Option<String>), String>;

    /// Executes a `BindShortcuts` call and returns `(response_code, bound_shortcuts)`.
    fn bind_shortcuts(
        &mut self,
        request: &PortalRequest,
    ) -> Result<(u32, Vec<BoundPortalShortcut>), String>;

    /// Executes a `Session.Close` call.
    fn close_session(&mut self, request: &PortalRequest) -> Result<(), String>;
}

#[derive(Debug, Default)]
struct WaylandSignalDispatchState {
    session_handle: Option<String>,
    sink: Option<HotkeyEventSink>,
    actions: BTreeMap<String, (HotkeyAction, GlobalShortcut)>,
    /// Shortcuts that the portal granted in this session.
    granted: Vec<RegisteredShortcut>,
    /// Why the session ended, if it did so without a request from Shale.
    lost: Option<String>,
    /// Told each time that `lost` is set.
    watcher: Option<std::sync::mpsc::Sender<()>>,
}

/// Wayland [`HotkeyBackend`] driven by [`XdgPortalSession`] and a [`PortalTransport`].
pub struct WaylandPortalBackend {
    env: SessionEnv,
    session: XdgPortalSession,
    transport: Box<dyn PortalTransport>,
    sink: Option<HotkeyEventSink>,
    bindings: BTreeMap<String, ShortcutBinding>,
    active: BTreeMap<String, RegisteredShortcut>,
    signal_state: Arc<Mutex<WaylandSignalDispatchState>>,
    /// Whether the current portal session already used its one `BindShortcuts`.
    bind_attempted: bool,
}

impl WaylandPortalBackend {
    /// Creates a Wayland portal backend using the native Linux D-Bus portal transport.
    #[must_use]
    pub fn new(env: SessionEnv) -> Self {
        let transport = LinuxDbusPortalTransport::new(env.clone());
        Self::with_transport(env, Box::new(transport))
    }

    /// Creates a Wayland portal backend with a custom [`PortalTransport`] (e.g. in tests).
    #[must_use]
    pub fn with_transport(env: SessionEnv, transport: Box<dyn PortalTransport>) -> Self {
        Self {
            env,
            session: XdgPortalSession::new("shale"),
            transport,
            sink: None,
            bindings: BTreeMap::new(),
            active: BTreeMap::new(),
            signal_state: Arc::new(Mutex::new(WaylandSignalDispatchState::default())),
            bind_attempted: false,
        }
    }

    /// Returns a read-only view of the underlying XDG portal session state machine.
    #[must_use]
    pub fn session(&self) -> &XdgPortalSession {
        &self.session
    }

    /// Delivers a portal `Activated` signal into the session and forwards it to the event sink.
    pub fn handle_activated_signal(
        &mut self,
        session_handle: &str,
        shortcut_id: &str,
        timestamp_ms: u64,
    ) -> bool {
        let Some(event) =
            self.session
                .on_activated_signal(session_handle, shortcut_id, timestamp_ms)
        else {
            return false;
        };
        self.sink.as_ref().is_some_and(|sink| sink.emit(event))
    }

    fn sync_signal_state(&self) {
        if let Ok(mut guard) = self.signal_state.lock() {
            guard.session_handle = self.session.session_handle().map(str::to_owned);
            guard.sink = self.sink.clone();
            guard.actions.clear();
            for (id, binding) in &self.bindings {
                guard.actions.insert(
                    id.clone(),
                    (
                        binding.action.clone(),
                        binding.shortcut.normalize_for_platform(Platform::Linux),
                    ),
                );
            }
            for (id, reg) in &self.active {
                guard
                    .actions
                    .insert(id.clone(), (reg.action.clone(), reg.effective));
            }
            guard.granted = self.active.values().cloned().collect();
        }
    }

    fn open_session(&mut self) -> Result<(), HotkeyError> {
        let req = self.session.begin_create_session()?;
        let (code, handle) = self.transport.create_session(&req).map_err(|detail| {
            HotkeyError::PortalUnavailable {
                backend: BackendKind::WaylandXdgPortal,
                reason: detail,
                fallback_instructions: self.env.wayland_fallback_instructions(),
            }
        })?;
        self.session.on_create_session_response(code, handle)?;
        self.bind_attempted = false;
        // What the previous session granted ended with it.
        self.active.clear();
        self.signal_state().lost = None;
        self.sync_signal_state();
        Ok(())
    }

    fn signal_state(&self) -> std::sync::MutexGuard<'_, WaylandSignalDispatchState> {
        self.signal_state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn close_session(&mut self) {
        // The end of the connection that follows is wanted, so it is no loss.
        self.signal_state().session_handle = None;
        if let Some(close_req) = self.session.close() {
            let _ = self.transport.close_session(&close_req);
        }
    }

    fn sync_portal_bindings(&mut self) -> Result<(), HotkeyError> {
        // The portal lets an application attempt BindShortcuts only once per
        // session, so any later change (such as a rebind) needs a new session.
        if self.bind_attempted {
            self.close_session();
            self.open_session()?;
        }
        self.bind_attempted = true;
        self.sync_signal_state();
        let all_bindings: Vec<ShortcutBinding> = self.bindings.values().cloned().collect();
        let req = self.session.begin_bind_shortcuts("", &all_bindings)?;
        let (code, granted) = self.transport.bind_shortcuts(&req).map_err(|detail| {
            HotkeyError::PortalUnavailable {
                backend: BackendKind::WaylandXdgPortal,
                reason: detail,
                fallback_instructions: self.env.wayland_fallback_instructions(),
            }
        })?;

        let bound_list = self.session.on_bind_shortcuts_response(code, granted)?;
        self.active.clear();
        for item in bound_list {
            if let Some(binding) = self.bindings.get(&item.id) {
                let effective = item
                    .effective_shortcut
                    .unwrap_or_else(|| binding.shortcut.normalize_for_platform(Platform::Linux));
                self.active.insert(
                    item.id.clone(),
                    RegisteredShortcut {
                        id: item.id,
                        action: binding.action.clone(),
                        requested: binding.shortcut,
                        effective,
                        description: item.description,
                        backend: BackendKind::WaylandXdgPortal,
                        portal_trigger_description: Some(item.trigger_description),
                    },
                );
            }
        }
        self.sync_signal_state();
        Ok(())
    }
}

impl HotkeyBackend for WaylandPortalBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::WaylandXdgPortal
    }

    fn platform(&self) -> Platform {
        Platform::Linux
    }

    fn availability(&self) -> BackendAvailability {
        self.transport.probe(&self.env)
    }

    fn start(&mut self, sink: HotkeyEventSink) -> Result<(), HotkeyError> {
        let signal_state = Arc::clone(&self.signal_state);
        self.transport
            .attach_signal_callback(Arc::new(move |signal| match signal {
                PortalSignal::Activated {
                    session_handle,
                    shortcut_id,
                    timestamp_ms,
                } => {
                    if let Ok(guard) = signal_state.lock()
                        && guard.session_handle.as_deref() == Some(session_handle.as_str())
                        && let Some((action, shortcut)) = guard.actions.get(&shortcut_id)
                        && let Some(event_sink) = &guard.sink
                    {
                        event_sink.emit(HotkeyEvent::Triggered {
                            id: shortcut_id,
                            action: action.clone(),
                            shortcut: *shortcut,
                            backend: BackendKind::WaylandXdgPortal,
                            timestamp_ms: Some(timestamp_ms),
                        });
                    }
                }
                PortalSignal::Deactivated { .. } => {}
                PortalSignal::ShortcutsChanged {
                    session_handle,
                    shortcuts,
                } => {
                    if let Ok(mut guard) = signal_state.lock()
                        && guard.session_handle.as_deref() == Some(session_handle.as_str())
                    {
                        for item in shortcuts {
                            if let (Some(effective), Some((_action, existing_shortcut))) =
                                (item.effective_shortcut, guard.actions.get_mut(&item.id))
                            {
                                *existing_shortcut = effective;
                            }
                        }
                    }
                }
                PortalSignal::SessionLost {
                    session_handle,
                    reason,
                } => {
                    if let Ok(mut guard) = signal_state.lock()
                        && guard.session_handle.as_deref() == Some(session_handle.as_str())
                        && guard.lost.is_none()
                    {
                        tracing::warn!(reason = %reason, "global shortcuts portal session ended");
                        let problem = format!("{reason}. Shale tries to connect again");
                        if let Some(event_sink) = &guard.sink {
                            for registered in &guard.granted {
                                event_sink.emit(HotkeyEvent::StatusChanged(lost_binding_status(
                                    registered,
                                    Platform::Linux,
                                    problem.clone(),
                                )));
                            }
                        }
                        guard.lost = Some(problem);
                        if let Some(watcher) = &guard.watcher {
                            let _ = watcher.send(());
                        }
                    }
                }
            }));

        self.open_session()?;
        self.sink = Some(sink);
        self.sync_signal_state();
        Ok(())
    }

    fn register(&mut self, binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        let previous = self.bindings.insert(binding.id.clone(), binding.clone());
        if let Err(err) = self.sync_portal_bindings() {
            if let Some(prev) = previous {
                self.bindings.insert(binding.id.clone(), prev);
            } else {
                self.bindings.remove(&binding.id);
            }
            self.sync_signal_state();
            return Err(err);
        }
        match self.active.get(&binding.id).cloned() {
            Some(registered) => Ok(registered),
            None => {
                if let Some(prev) = previous {
                    self.bindings.insert(binding.id.clone(), prev);
                } else {
                    self.bindings.remove(&binding.id);
                }
                self.sync_signal_state();
                Err(HotkeyError::BackendFailure {
                    backend: BackendKind::WaylandXdgPortal,
                    detail: format!(
                        "portal BindShortcuts response omitted shortcut '{}'",
                        binding.id
                    ),
                })
            }
        }
    }

    fn unregister(&mut self, id: &str) -> Result<(), HotkeyError> {
        self.bindings.remove(id);
        self.active.remove(id);
        self.sync_signal_state();
        if self.session.session_handle().is_some() && !self.bindings.is_empty() {
            self.sync_portal_bindings()?;
        }
        Ok(())
    }

    fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        if self.signal_state().lost.is_some() {
            return Vec::new();
        }
        self.active.values().cloned().collect()
    }

    fn binding_problem(&self, id: &str) -> Option<String> {
        if !self.bindings.contains_key(id) {
            return None;
        }
        self.signal_state().lost.clone().or_else(|| {
            (!self.active.contains_key(id)).then(|| {
                "The desktop portal ended the session of the shortcut, and the shortcut is not \
                 bound again. The desktop may ask you when it is bound, so Shale tries this by \
                 itself only once after each start"
                    .to_owned()
            })
        })
    }

    fn restore_binding(&mut self, id: &str) -> Result<RegisteredShortcut, HotkeyError> {
        self.reconnect()?;
        self.sync_portal_bindings()?;
        self.active
            .get(id)
            .cloned()
            .ok_or_else(|| HotkeyError::NotRegistered { id: id.to_owned() })
    }

    fn watch_connection(&mut self, lost: std::sync::mpsc::Sender<()>) -> bool {
        self.signal_state().watcher = Some(lost);
        true
    }

    fn reconnect(&mut self) -> Result<(), HotkeyError> {
        if self.signal_state().lost.is_none() {
            return Ok(());
        }
        self.close_session();
        self.open_session()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        self.bindings.clear();
        self.active.clear();
        self.sink = None;
        self.close_session();
        self.sync_signal_state();
        Ok(())
    }
}
