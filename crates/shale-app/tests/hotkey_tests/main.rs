#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use std::time::{Duration, Instant};

use shale_app::hotkey::{
    BackendAvailability, BackendKind, BoundPortalShortcut, DaemonStartOutcome, DaemonState,
    DeferredHotkeyDaemon, GlobalShortcut, HeadlessBackend, HotkeyAction, HotkeyBackend,
    HotkeyCommand, HotkeyDaemon, HotkeyError, HotkeyEvent, HotkeyEventSink, HotkeyReply,
    HotkeyRequestSender, InAppShortcut, KeyCode, LinuxSessionKind, MacOsBackend, MacOsKeySpec,
    MockHotkeyBackend, Modifiers, Platform, PortalRequest, PortalSessionState, PortalSignal,
    PortalSignalCallback, PortalTransport, QUICK_ASK_SHORTCUT_ID, QuickAskShortcutConfig,
    RegistrationFailureReason, SessionEnv, ShortcutBinding, ShortcutParseError, ShortcutRejection,
    ShortcutRules, WaylandPortalBackend, WindowsBackend, WindowsKeySpec, X11Backend, X11KeySpec,
    XDG_GLOBAL_SHORTCUTS_INTERFACE, XDG_PORTAL_BUS_NAME, XDG_PORTAL_OBJECT_PATH,
    XDG_SESSION_INTERFACE, XdgPortalSession, macos_hotkey_guidance, parse_dbus_unix_path,
    parse_shortcut, parse_xdg_trigger, select_linux_backend,
};

mod daemon_lifecycle;
mod deferred_lifecycle;
mod parsing_and_formatting;
mod platform_backends;
mod wayland_portal;

/// Held by every test that starts the shortcut backend of the operating system.
///
/// The test harness runs tests on several threads at once. Windows refuses a second registration of
/// the same shortcut, and the first use of Carbon on macOS is not thread-safe: two tests that start
/// it together corrupt the heap and abort the whole test program.
#[cfg(any(target_os = "macos", target_os = "windows"))]
static NATIVE_HOTKEY_TEST_LOCK: Mutex<()> = Mutex::new(());
