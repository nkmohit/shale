//! Cross-platform global hotkey subsystem and XDG Wayland `GlobalShortcuts`
//! portal integration for Shale.
//!
//! This module provides:
//! - A pure-Rust accelerator parser, normalizer, and formatter supporting
//!   canonical strings (`"CmdOrCtrl+Shift+Space"`), platform display labels
//!   (`"⌘⇧Space"` on macOS, `"Ctrl+Shift+Space"` on Linux/Windows), GPUI
//!   keystrokes (`"cmd-shift-space"` / `"ctrl-shift-space"`), and XDG Desktop
//!   Portal trigger strings (`"<Control><Shift>space"`).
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
//!   - macOS Carbon/CGEvent hotkey backend with Accessibility permission
//!     guidance ([`MacOsBackend`])
//!   - Windows `RegisterHotKey` message-only window backend ([`WindowsBackend`])
//!   - Headless fallback backend ([`HeadlessBackend`])
//!   - Deterministic [`MockHotkeyBackend`] + [`MockHotkeyController`] for tests

mod deferred;
mod keycode;
mod macos;
#[cfg(target_os = "macos")]
mod macos_carbon;
mod mock;
#[cfg(target_os = "linux")]
mod portal_ashpd;
mod portal_transport;
mod registry;
mod request;
mod shortcut;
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

use std::ops::{BitAnd, BitOr, BitOrAssign};

pub use deferred::DeferredHotkeyDaemon;
pub use keycode::KeyCode;
pub use macos::{
    CARBON_EVENT_NOT_HANDLED_ERR, CARBON_HOT_KEY_SIGNATURE, CARBON_NO_ERR, MacOsBackend,
    MacOsKeySpec, MacOsPermissionState, dispatch_macos_carbon_hotkey, keycode_to_macos_vk,
    macos_permission_guidance,
};
pub use mock::{MockHotkeyBackend, MockHotkeyController};
pub use portal_transport::LinuxDbusPortalTransport;
pub use registry::{DaemonStartOutcome, DaemonState, HotkeyDaemon};
pub use request::{HotkeyCommand, HotkeyReply, HotkeyRequest, HotkeyRequestSender};
pub use shortcut::{GlobalShortcut, ShortcutParseError, parse_shortcut, parse_xdg_trigger};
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

/// Target desktop operating system for shortcut normalization and formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Platform {
    MacOs,
    Windows,
    Linux,
}

impl Platform {
    /// Returns the compile-time target platform.
    #[must_use]
    pub const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::Linux
        }
    }

    /// Returns a human-readable platform label.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::MacOs => "macOS",
            Self::Windows => "Windows",
            Self::Linux => "Linux",
        }
    }
}

/// Bitmask of keyboard modifiers for a [`GlobalShortcut`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub struct Modifiers(u8);

impl Modifiers {
    /// No modifiers.
    pub const NONE: Self = Self(0);
    /// Control (`Ctrl` / `⌃`).
    pub const CTRL: Self = Self(1 << 0);
    /// Alt / Option (`Alt` / `⌥`).
    pub const ALT: Self = Self(1 << 1);
    /// Shift (`Shift` / `⇧`).
    pub const SHIFT: Self = Self(1 << 2);
    /// Super / Command / Windows (`Super` / `⌘` / `Win`).
    pub const SUPER: Self = Self(1 << 3);
    /// Cross-platform primary modifier: resolves to `⌘` on macOS and `Ctrl` elsewhere.
    pub const CMD_OR_CTRL: Self = Self(1 << 4);

    /// Returns an empty modifier set.
    #[must_use]
    pub const fn empty() -> Self {
        Self::NONE
    }

    /// Returns `true` if no modifier flags are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns the raw underlying bitmask.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if all flags in `other` are set in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns `true` if any flag in `other` is set in `self`.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns the union of two modifier sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Adds all flags from `other` into `self`.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Clears all flags in `other` from `self`.
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// Returns `true` if at least one non-Shift command modifier is present.
    #[must_use]
    pub const fn has_primary_modifier(self) -> bool {
        self.intersects(Self(
            Self::CTRL.0 | Self::ALT.0 | Self::SUPER.0 | Self::CMD_OR_CTRL.0,
        ))
    }

    /// Resolves [`Self::CMD_OR_CTRL`] into [`Self::SUPER`] on macOS or
    /// [`Self::CTRL`] on Linux and Windows.
    #[must_use]
    pub const fn resolve_for_platform(self, platform: Platform) -> Self {
        if !self.contains(Self::CMD_OR_CTRL) {
            return self;
        }
        let stripped = self.0 & !Self::CMD_OR_CTRL.0;
        let resolved = match platform {
            Platform::MacOs => stripped | Self::SUPER.0,
            Platform::Windows | Platform::Linux => stripped | Self::CTRL.0,
        };
        Self(resolved)
    }
}

impl BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Modifiers {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for Modifiers {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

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
