//! Desktop runtime, CLI, process RSS telemetry, demo seeder, and async
//! background engine for Shale.

pub mod cli;
pub mod demo;
pub mod engine;
pub mod event_channel;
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
    ENGINE_COMMAND_CHANNEL_CAPACITY, ENGINE_CONTROL_COMMAND_CHANNEL_CAPACITY, EngineCommandSender,
    EngineConfig, EngineHandle, ShaleEngine, resolve_secret_store,
};
pub use event_channel::{
    CORE_EVENT_QUEUE_CAPACITY, CoreEventReceiver, MAX_COALESCED_DELTA_BYTES,
    MAX_TOTAL_COALESCED_DELTA_BYTES, TRUNCATED_STREAM_ERROR,
};
pub use hotkey::{
    BackendAvailability, BackendKind, ConflictReport, DaemonStartOutcome, DaemonState,
    GlobalShortcut, HOTKEY_EVENT_CHANNEL_CAPACITY, HeadlessBackend, HotkeyAction, HotkeyBackend,
    HotkeyDaemon, HotkeyError, HotkeyEvent, HotkeyEventSink, KeyCode, LinuxSessionKind,
    MockHotkeyBackend, MockHotkeyController, Modifiers, Platform, QUICK_ASK_SHORTCUT_ID,
    RegisteredShortcut, RegistrationFailureReason, SessionEnv, ShortcutBinding, ShortcutParseError,
    WaylandPortalBackend, XdgPortalSession, hotkey_event_to_core_event, parse_shortcut,
    parse_xdg_trigger,
};
pub use rss::{format_rss_mb, sample_process_rss_bytes, sample_process_rss_mb};
pub use shale_mcp::ToolOutputBudget;
