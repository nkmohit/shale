//! Cross-platform global hotkey subsystem and XDG Wayland `GlobalShortcuts`
//! portal integration for Shale.
//!
//! This module provides:
//! - Re-exports of the accelerator parser, formatter, and
//!   [`ShortcutRules`] that live in [`shale_core::shortcut`], so that Settings
//!   and the daemon judge a shortcut by the same rules.
//! - A platform-agnostic [`HotkeyBackend`] trait, non-blocking
//!   [`HotkeyEventSink`] channel delivery (zero busy-waiting), and
//!   [`HotkeyDaemon`] lifecycle manager with conflict detection, atomic
//!   rebinding, graceful non-fatal degradation on headless or unsupported
//!   desktops, and clean unregistration on shutdown and drop.
//! - Concrete backend implementations and adapters behind clean `#[cfg]`
//!   platform boundaries:
//!   - Wayland `org.freedesktop.portal.GlobalShortcuts` session state machine
//!     ([`XdgPortalSession`] and [`WaylandPortalBackend`])
//!   - Linux X11 key-grab backend ([`X11Backend`])
//!   - macOS Carbon hotkey backend, which needs no privacy permission
//!     ([`MacOsBackend`])
//!   - Windows `RegisterHotKey` message-only window backend ([`WindowsBackend`])
//!   - Headless fallback backend ([`HeadlessBackend`])
//!   - Deterministic [`MockHotkeyBackend`] + [`MockHotkeyController`] for tests

mod deferred;
mod macos;
#[cfg(target_os = "macos")]
mod macos_carbon;
#[cfg(target_os = "macos")]
mod macos_layout;
mod mock;
#[cfg(target_os = "linux")]
mod portal_ashpd;
mod portal_transport;
mod registry;
mod request;
mod status;
#[cfg(test)]
mod tests;
mod types;
mod wayland;
mod wayland_session;
#[cfg(target_os = "windows")]
mod win32_hotkey;
#[cfg(any(target_os = "windows", test))]
mod win_queue;
mod windows;
mod x11;
#[cfg(target_os = "linux")]
mod x11_native;

pub use deferred::{DeferredHotkeyDaemon, QuickAskShortcutConfig};
pub use macos::{
    CARBON_EVENT_NOT_HANDLED_ERR, CARBON_HOT_KEY_SIGNATURE, CARBON_NO_ERR, MacOsBackend,
    MacOsKeySpec, dispatch_macos_carbon_hotkey, keycode_to_macos_vk, macos_hotkey_guidance,
};
pub use mock::{MockHotkeyBackend, MockHotkeyController};
pub use portal_transport::LinuxDbusPortalTransport;
pub use registry::{DaemonStartOutcome, DaemonState, HotkeyDaemon};
pub use request::{HotkeyCommand, HotkeyReply, HotkeyRequest, HotkeyRequestSender};
pub use shale_core::shortcut::{
    GlobalShortcut, InAppShortcut, KeyCode, Modifiers, Platform, ShortcutParseError,
    ShortcutRejection, ShortcutRules, parse_shortcut, parse_xdg_trigger,
};
pub use status::probe_default_hotkey_status;
pub use types::{
    BackendAvailability, BackendKind, ConflictReport, HotkeyAction, HotkeyBackend, HotkeyError,
    HotkeyEvent, HotkeyEventSink, RegisteredShortcut, RegistrationFailureReason, ShortcutBinding,
    hotkey_event_to_core_event,
};
pub use wayland::{
    LinuxSessionKind, PortalSignal, PortalSignalCallback, PortalTransport, SessionEnv,
    WaylandPortalBackend, parse_dbus_unix_path,
};
pub use wayland_session::{
    BoundPortalShortcut, PortalRequest, PortalSessionState, PortalShortcutSpec, XdgPortalSession,
};
pub use windows::{WindowsBackend, WindowsKeySpec, keycode_to_windows_vk};
pub use x11::{X11Backend, X11KeySpec, keycode_to_x11_keysym};

/// D-Bus well-known bus name for the XDG Desktop Portal.
pub const XDG_PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
/// D-Bus object path for the XDG Desktop Portal.
pub const XDG_PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
/// D-Bus interface name for XDG Desktop Portal GlobalShortcuts v1.
pub const XDG_GLOBAL_SHORTCUTS_INTERFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
/// D-Bus interface name for XDG Desktop Portal sessions.
pub const XDG_SESSION_INTERFACE: &str = "org.freedesktop.portal.Session";
/// D-Bus interface name for XDG Desktop Portal requests.
pub const XDG_REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";

/// Stable shortcut identifier for toggling Shale's Quick Ask overlay.
pub const QUICK_ASK_SHORTCUT_ID: &str = "toggle_quick_ask";

// ---------------------------------------------------------------------------
// Headless Fallback Backend
// ---------------------------------------------------------------------------

/// Non-fatal fallback backend used in headless, SSH, container, or unsupported sessions.
#[derive(Debug, Clone)]
pub struct HeadlessBackend {
    platform: Platform,
    reason: String,
    fallback_instructions: String,
}

impl HeadlessBackend {
    /// Creates a headless fallback backend with explicit reason and user guidance.
    #[must_use]
    pub fn new(
        platform: Platform,
        reason: impl Into<String>,
        fallback_instructions: impl Into<String>,
    ) -> Self {
        Self {
            platform,
            reason: reason.into(),
            fallback_instructions: fallback_instructions.into(),
        }
    }

    /// Creates a default headless backend for `platform`.
    #[must_use]
    pub fn for_platform(platform: Platform) -> Self {
        let local_key = GlobalShortcut::default_quick_ask().format_for_platform(platform);
        Self::new(
            platform,
            "no active graphical display session detected (headless environment)",
            format!(
                "Global hotkeys are disabled in headless mode. Launch inside a desktop session or use {local_key} within Shale."
            ),
        )
    }
}

impl HotkeyBackend for HeadlessBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::HeadlessFallback
    }

    fn platform(&self) -> Platform {
        self.platform
    }

    fn availability(&self) -> BackendAvailability {
        BackendAvailability::Unavailable {
            reason: self.reason.clone(),
            fallback_instructions: self.fallback_instructions.clone(),
        }
    }

    fn start(&mut self, _sink: HotkeyEventSink) -> Result<(), HotkeyError> {
        Err(HotkeyError::PortalUnavailable {
            backend: BackendKind::HeadlessFallback,
            reason: self.reason.clone(),
            fallback_instructions: self.fallback_instructions.clone(),
        })
    }

    fn register(&mut self, _binding: &ShortcutBinding) -> Result<RegisteredShortcut, HotkeyError> {
        Err(HotkeyError::PortalUnavailable {
            backend: BackendKind::HeadlessFallback,
            reason: self.reason.clone(),
            fallback_instructions: self.fallback_instructions.clone(),
        })
    }

    fn unregister(&mut self, _id: &str) -> Result<(), HotkeyError> {
        Ok(())
    }

    fn active_bindings(&self) -> Vec<RegisteredShortcut> {
        Vec::new()
    }

    fn stop(&mut self) -> Result<(), HotkeyError> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Platform Backend Selection
// ---------------------------------------------------------------------------

/// Selects the appropriate Linux hotkey backend for the given [`SessionEnv`].
#[must_use]
pub fn select_linux_backend(env: SessionEnv) -> Box<dyn HotkeyBackend> {
    match env.detect_linux_session() {
        LinuxSessionKind::Wayland => Box::new(WaylandPortalBackend::new(env)),
        LinuxSessionKind::X11 => Box::new(X11Backend::new(env)),
        LinuxSessionKind::Headless => Box::new(HeadlessBackend::for_platform(Platform::Linux)),
    }
}

/// Selects the default [`HotkeyBackend`] for the current compile-time OS and
/// runtime desktop session.
#[must_use]
pub fn select_default_backend() -> Box<dyn HotkeyBackend> {
    #[cfg(target_os = "macos")]
    {
        Box::new(MacOsBackend::new())
    }
    #[cfg(target_os = "windows")]
    {
        Box::new(WindowsBackend::new())
    }
    #[cfg(target_os = "linux")]
    {
        select_linux_backend(SessionEnv::from_process_env())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        Box::new(HeadlessBackend::for_platform(Platform::current()))
    }
}
