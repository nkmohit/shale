//! Desktop runtime, CLI, process RSS telemetry, demo seeder, and async
//! background engine for Shale.

/// Reverse-DNS application identifier shared by every Shale window.
///
/// Linux shells match a running window to its launcher by this id: GPUI writes it
/// as the Wayland `xdg_toplevel` app id and as the X11 `WM_CLASS` instance and class.
/// It must equal the basename and `StartupWMClass` of
/// `packaging/linux/dev.shale.app.desktop`. On Windows it is the AppUserModelID.
pub const APP_ID: &str = "dev.shale.app";

/// User-visible application name registered with the operating system.
pub const APP_NAME: &str = "Shale";

pub mod cli;
pub mod demo;
pub mod engine;
pub mod hotkey;
pub mod rss;
pub mod rss_sampler;

pub use cli::{
    APP_VERSION, BENCH_READY_FILE_ENV, CliAction, CliConfig, bench_ready_file_from_env,
    default_db_path, help_text, parse_args, version_text, write_bench_ready_file,
};
pub use demo::seed_demo_data;
pub use engine::{
    DEFAULT_MAX_TOOL_ROUNDS, DEFAULT_RSS_POLL_INTERVAL, DEFAULT_STREAM_PERSIST_INTERVAL,
    EngineConfig, EngineHandle, ShaleEngine, persisted_quick_ask_shortcut, resolve_secret_store,
};
pub use hotkey::{
    BackendAvailability, BackendKind, ConflictReport, DaemonStartOutcome, DaemonState,
    DeferredHotkeyDaemon, GlobalShortcut, HeadlessBackend, HotkeyAction, HotkeyBackend,
    HotkeyCommand, HotkeyDaemon, HotkeyError, HotkeyEvent, HotkeyEventSink, HotkeyReply,
    HotkeyRequest, HotkeyRequestSender, KeyCode, LinuxSessionKind, MockHotkeyBackend,
    MockHotkeyController, Modifiers, Platform, QUICK_ASK_SHORTCUT_ID, RegisteredShortcut,
    RegistrationFailureReason, SessionEnv, ShortcutBinding, ShortcutParseError,
    WaylandPortalBackend, XdgPortalSession, hotkey_event_to_core_event, parse_shortcut,
    parse_xdg_trigger,
};
pub use rss::{format_rss_mb, sample_process_rss_bytes, sample_process_rss_mb};
pub use rss_sampler::{
    AdaptiveRssConfig, MAX_ADAPTIVE_RSS_POLL_INTERVAL, RSS_CHANGE_THRESHOLD_MIB, RssDemandTracker,
    RssSnapshot, RssTelemetryControl, next_adaptive_rss_interval, rss_bytes_to_mib,
    rss_mib_changed,
};
pub use shale_mcp::ToolOutputBudget;
