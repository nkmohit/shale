//! Desktop runtime, CLI, process RSS telemetry, demo seeder, and async
//! background engine for Shale.

pub mod cli;
pub mod demo;
pub mod engine;
pub mod hotkey;
pub mod portal_dbus;
pub mod rss;

pub use cli::{
    APP_VERSION, BENCH_READY_FILE_ENV, CliAction, CliConfig, bench_ready_file_from_env,
    default_db_path, help_text, parse_args, version_text, write_bench_ready_file,
};
pub use demo::seed_demo_data;
pub use engine::{
    DEFAULT_MAX_TOOL_ROUNDS, DEFAULT_RSS_POLL_INTERVAL, DEFAULT_STREAM_PERSIST_INTERVAL,
    EngineConfig, EngineHandle, ShaleEngine, resolve_secret_store,
};
pub use hotkey::{
    BackendAvailability, BackendKind, ConflictReport, DaemonStartOutcome, DaemonState,
    GlobalShortcut, HeadlessBackend, HotkeyAction, HotkeyBackend, HotkeyDaemon, HotkeyError,
    HotkeyEvent, HotkeyEventSink, KeyCode, LinuxSessionKind, MockHotkeyBackend,
    MockHotkeyController, Modifiers, Platform, QUICK_ASK_SHORTCUT_ID, RegisteredShortcut,
    RegistrationFailureReason, SessionEnv, ShortcutBinding, ShortcutParseError,
    WaylandPortalBackend, XdgPortalSession, hotkey_event_to_core_event, parse_shortcut,
    parse_xdg_trigger,
};
pub use rss::{
    AdaptiveRssConfig, MAX_ADAPTIVE_RSS_POLL_INTERVAL, RSS_CHANGE_THRESHOLD_MIB, RssDemandTracker,
    RssSnapshot, RssTelemetryControl, format_rss_mb, next_adaptive_rss_interval, rss_bytes_to_mib,
    rss_mib_changed, sample_process_rss_bytes, sample_process_rss_mb,
};
pub use shale_mcp::ToolOutputBudget;
