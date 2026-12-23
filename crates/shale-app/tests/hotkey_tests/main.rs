#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use std::time::{Duration, Instant};

use shale_app::hotkey::{
    BackendAvailability, BackendKind, BoundPortalShortcut, DaemonStartOutcome, DaemonState,
    DeferredHotkeyDaemon, GlobalShortcut, HeadlessBackend, HotkeyAction, HotkeyBackend,
    HotkeyDaemon, HotkeyError, HotkeyEvent, HotkeyEventSink, KeyCode, LinuxSessionKind,
    MacOsBackend, MacOsKeySpec, MacOsPermissionState, MockHotkeyBackend, Modifiers, Platform,
    PortalRequest, PortalSessionState, PortalTransport, QUICK_ASK_SHORTCUT_ID,
    RegistrationFailureReason, SessionEnv, ShortcutBinding, ShortcutParseError,
    WaylandPortalBackend, WindowsBackend, WindowsKeySpec, X11Backend, X11KeySpec,
    XDG_GLOBAL_SHORTCUTS_INTERFACE, XDG_PORTAL_BUS_NAME, XDG_PORTAL_OBJECT_PATH,
    XDG_SESSION_INTERFACE, XdgPortalSession, parse_dbus_unix_path, parse_shortcut,
    parse_xdg_trigger, select_linux_backend,
};

mod daemon_lifecycle;
mod deferred_lifecycle;
mod parsing_and_formatting;
mod platform_backends;
mod wayland_portal;

#[cfg(target_os = "windows")]
static WINDOWS_HOTKEY_TEST_LOCK: Mutex<()> = Mutex::new(());
