//! Desktop runtime, CLI, process RSS telemetry, demo seeder, and async
//! background engine for Shale.

// The engine reports failures from panicking tasks and keeps running, which only
// works when panics unwind. `panic = "abort"` would silently disable all of it.
#[cfg(not(panic = "unwind"))]
compile_error!("shale-app requires `panic = \"unwind\"` in every build profile");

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
pub mod diagnostics;
pub mod engine;
pub mod event_channel;
pub mod hotkey;
pub mod keymap_file;
pub mod os_proxy;
mod recovery;
pub mod rss;
pub mod rss_sampler;
pub mod single_instance;
pub mod startup;
pub mod startup_trace;
pub mod system_activity;
pub mod system_appearance;
pub mod voice;
pub mod windows_console;
mod windows_dialog;

pub use cli::{
    APP_VERSION, BENCH_LATENCY_CONFIG_ENV, BENCH_LATENCY_OUT_ENV, BENCH_READY_FILE_ENV, CliAction,
    CliConfig, ResolvedOpenTarget, audit_attachments_summary, backup_summary,
    bench_ready_file_from_env, compact_db_summary, default_db_path, execute_audit_attachments,
    execute_backup_db, execute_compact_db, execute_compact_db_with_space_probe,
    execute_gc_attachments, execute_restore_db, gc_attachments_summary, help_text, parse_args,
    parse_bench_latency_config, resolve_bench_latency_out, resolve_cli_open_targets,
    resolve_cli_open_targets_from, restore_summary, version_text, write_bench_latency_capture,
    write_bench_ready_file,
};
pub use demo::seed_demo_data;
pub use engine::{
    BrowserOpener, CommandSender, DEFAULT_MAX_TOOL_ROUNDS, DEFAULT_RSS_POLL_INTERVAL,
    DEFAULT_STREAM_PERSIST_INTERVAL, EngineConfig, EngineHandle, EngineRegistrySnapshot,
    KnowledgeSourceAction, KnowledgeSourceOpener, LazyEventBroadcaster, MAX_CACHED_TREES,
    MAX_TERMINAL_SNAPSHOTS, RefusedCommands, ShaleEngine, persisted_quick_ask_shortcut,
    persisted_startup_preferences, resolve_secret_store, save_preference_changes_after_shutdown,
};
pub use event_channel::CoreEventReceiver;
pub use hotkey::{
    BackendAvailability, BackendKind, ConflictReport, DaemonStartOutcome, DaemonState,
    DeferredHotkeyDaemon, GlobalShortcut, HeadlessBackend, HotkeyAction, HotkeyBackend,
    HotkeyCommand, HotkeyDaemon, HotkeyError, HotkeyEvent, HotkeyEventSink, HotkeyReply,
    HotkeyRequest, HotkeyRequestSender, KeyCode, LinuxSessionKind, MockHotkeyBackend,
    MockHotkeyController, Modifiers, Platform, QUICK_ASK_SHORTCUT_ID, QuickAskShortcutConfig,
    RegisteredShortcut, RegistrationFailureReason, SessionEnv, ShortcutBinding, ShortcutParseError,
    WaylandPortalBackend, XdgPortalSession, hotkey_event_to_core_event, parse_shortcut,
    parse_xdg_trigger,
};
pub use rss::{format_rss_mb, sample_process_rss_bytes, sample_process_rss_mb};
pub use rss_sampler::{RssDemandTracker, RssSnapshot, RssTelemetryControl, rss_bytes_to_mib};
pub use shale_mcp::ToolOutputBudget;
pub use single_instance::{
    ActivationToken, DEFAULT_CLAIM_TIMEOUT, ForwardedLaunch, InstanceLock, InstanceVersion,
    LaunchClaim, LaunchKind, LaunchRequest, RunningInstance, claim_or_forward,
    claim_or_forward_with_version, forward_to_running, forward_to_running_with_version,
};
pub use startup_trace::{
    SHALE_STARTUP_TRACE_ENV, StartupPhaseSample, StartupTracer, startup_trace_enabled_from_env,
    startup_trace_enabled_from_value,
};
pub use voice::{AudioBackend, AudioClip, AudioError, Recording, native_audio_backend};
