//! Entry point for the Shale desktop application.

// Release builds are GUI-subsystem executables on Windows. A console-subsystem
// build opens a console window next to the app, and closing that window kills
// the process before `ShutdownCoordinator` can persist streams and checkpoint
// the WAL. Debug builds keep the console so `cargo run` shows logs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

mod app_lifecycle;
mod hotkey_router;
mod startup_error_window;
#[cfg(unix)]
mod termination_signals;
mod window_bridge;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use shale_app::cli::{database_location_notices, shared_folder_warning};
use shale_app::diagnostics::{self, Diagnostics};
#[cfg(unix)]
use shale_app::startup::report_startup_error;
use shale_app::startup::{StartupResources, prepare_startup};
use shale_app::windows_console::attach_parent_console;
use shale_app::{
    APP_ID, APP_NAME, CliAction, CliConfig, DeferredHotkeyDaemon, EngineConfig,
    HotkeyRequestSender, ShaleEngine, backup_summary, execute_backup_db, execute_restore_db,
    help_text, parse_args, persisted_quick_ask_shortcut, restore_summary, version_text,
};
use shale_core::{AppCommand, ConversationId, SecretStore};
use shale_store::secrets::DeferredSecretStore;
use shale_ui::{CommandCallback, NewWindowCallback, apply_shale_dark, register_keybindings};
use tokio::sync::mpsc;

#[cfg(unix)]
use crate::app_lifecycle::quit_on_termination_signal;
use crate::app_lifecycle::{
    SHALE_BENCH_READY_FILE_ENV, ShutdownCoordinator, bench_ready_file_path, install_quit_hooks,
};
use crate::hotkey_router::HotkeyWindowRouter;
use crate::startup_error_window::WindowStartupErrorPresenter;
use crate::window_bridge::{
    PrimaryWindowBridgeConfig, SecondaryWindowBridgeConfig, spawn_hotkey_request_loop,
    spawn_primary_window_bridge, spawn_secondary_window_loop,
};

fn main() -> ExitCode {
    let cli_action = match parse_args(std::env::args().skip(1)) {
        Ok(action) => action,
        Err(err) => {
            attach_parent_console();
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    let config = match cli_action {
        CliAction::PrintHelp => {
            attach_parent_console();
            print!("{}", help_text());
            return ExitCode::SUCCESS;
        }
        CliAction::PrintVersion => {
            attach_parent_console();
            println!("{}", version_text());
            return ExitCode::SUCCESS;
        }
        // The console is attached only after the work. Closing the terminal would
        // otherwise end Shale in the middle of a restore.
        CliAction::BackupDb {
            db_path,
            dest_path,
            existing,
        } => {
            let result = execute_backup_db(db_path.as_deref(), &dest_path, existing);
            return report_command("backup", result.map(|report| backup_summary(&report)));
        }
        CliAction::RestoreDb {
            db_path,
            source_path,
        } => {
            let result = execute_restore_db(db_path.as_deref(), &source_path);
            return report_command("restore", result.map(|report| restore_summary(&report)));
        }
        CliAction::Run(cfg) => cfg,
    };

    let diagnostics = diagnostics::init();
    run_app(config, &diagnostics)
}

/// Prints the result of a command that runs without a window.
fn report_command(name: &str, result: anyhow::Result<String>) -> ExitCode {
    attach_parent_console();
    match result {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{name} failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_app(config: CliConfig, diagnostics: &Diagnostics) -> ExitCode {
    // Launch OS keychain availability probe off the UI/startup thread so a
    // locked keychain prompt or slow Secret Service daemon never stalls startup.
    let deferred_secrets = DeferredSecretStore::spawn_probe();
    let secrets: Arc<dyn SecretStore> = Arc::clone(&deferred_secrets) as Arc<dyn SecretStore>;

    let Ok(StartupResources {
        database,
        opened,
        runtime,
    }) = prepare_startup(
        &config,
        Arc::clone(&secrets),
        diagnostics,
        &WindowStartupErrorPresenter,
    )
    else {
        return ExitCode::FAILURE;
    };
    let db_path = database.path.clone();
    let store = opened.store;
    let recovery_notice = opened.recovery_notice;
    let restore_notice = opened.restore_notice;
    let location_notices = database_location_notices(&store, &database);
    let folder_warning = shared_folder_warning(&db_path);

    // From here on SIGTERM, SIGINT and SIGHUP drain the engine instead of
    // killing the process. A signal that arrives before the event loop starts
    // is kept and handled on its first turn. Failing to set this up is fatal,
    // since a half-installed handler would swallow the signal.
    #[cfg(unix)]
    let termination_signal = match termination_signals::watch() {
        Ok(termination_signal) => termination_signal,
        Err(err) => {
            // The error window ends the process without running destructors.
            drop(store);
            drop(runtime);
            report_startup_error(
                &format!("could not prepare for a clean shutdown: {err}. Try starting Shale again"),
                &db_path,
                diagnostics,
                &WindowStartupErrorPresenter,
            );
            return ExitCode::FAILURE;
        }
    };

    // The UI owns the only global hotkey daemon; the engine reaches it through
    // this channel, drained by `spawn_hotkey_request_loop`.
    let quick_ask_shortcut = persisted_quick_ask_shortcut(&store);
    let (hotkey_requests, hotkey_request_rx) = HotkeyRequestSender::channel();

    let engine_cfg = EngineConfig {
        rss_poll_interval: Duration::from_secs(1),
        quick_ask_mode: config.quick_ask,
        hotkey_requests: Some(hotkey_requests),
        ..EngineConfig::default()
    };
    let (engine_handle, primary_event_rx) =
        ShaleEngine::spawn_on(runtime.handle(), Arc::clone(&store), secrets, engine_cfg);
    // Reload credentials if the keychain probe answers after its timeout.
    engine_handle.follow_secret_store(&deferred_secrets);

    let event_broadcaster = engine_handle.event_broadcaster();
    let cmd_tx = engine_handle.command_sender();
    let on_command: CommandCallback = Arc::new(move |cmd: AppCommand| {
        if let Err(err) = cmd_tx.send(cmd) {
            tracing::warn!(error = %err, "engine command channel closed");
        }
    });

    let (new_window_tx, new_window_rx) = mpsc::unbounded_channel::<Option<ConversationId>>();
    let on_new_window: NewWindowCallback = Arc::new(move |conv_id: Option<ConversationId>| {
        if let Err(err) = new_window_tx.send(conv_id) {
            tracing::warn!(error = %err, "new-window channel closed");
        }
    });

    let rss_atomic = engine_handle.rss_bytes_atomic();
    let quick_ask = config.quick_ask;
    let bench_ready_file = bench_ready_file_path(std::env::var_os(SHALE_BENCH_READY_FILE_ENV));
    let integrity_store = Arc::downgrade(&store);
    let integrity_db_path = db_path;

    // Defer OS global hotkey initialization and Quick Ask registration off the
    // synchronous cold-start path (following `DeferredSecretStore::spawn_probe()`):
    // - Linux/Windows: run immediately on a dedicated background thread so slow
    //   Wayland xdg-desktop-portal IPC (up to 35s), X11, or Win32 setup never
    //   delays window creation or first-frame rendering.
    // - macOS: Carbon HIToolbox APIs are main-thread-only, so `spawn_default*()`
    //   is compile-time gated out and we wire the event channel now, triggering
    //   inline startup on the main thread right after the first GPUI frame.
    #[cfg(target_os = "macos")]
    let (deferred_hotkey, hotkey_rx) =
        DeferredHotkeyDaemon::pending_with_shortcut(&quick_ask_shortcut);
    #[cfg(not(target_os = "macos"))]
    let (deferred_hotkey, hotkey_rx) =
        DeferredHotkeyDaemon::spawn_default_with_shortcut(&quick_ask_shortcut);

    #[cfg(target_os = "macos")]
    let deferred_hotkey_inline = Some(Arc::clone(&deferred_hotkey));
    #[cfg(not(target_os = "macos"))]
    let deferred_hotkey_inline = None;

    let request_hotkey = Arc::clone(&deferred_hotkey);
    let shutdown = ShutdownCoordinator::new(engine_handle, deferred_hotkey, runtime, store);
    let app_shutdown = Arc::clone(&shutdown);

    // A panic on the UI thread cannot be recovered, but where it unwinds this far
    // (Linux) the engine still gets to flush active streams and checkpoint SQLite.
    // Platform callbacks on macOS and Windows abort instead, after the panic hook
    // has written the crash report.
    let run_ui = AssertUnwindSafe(move || {
        gpui_kit::application()
            .with_assets(gpui_kit::assets::Assets)
            .run(move |cx| {
                // GPUI requires the process identity to be set before any window opens.
                cx.set_app_identity(APP_ID, APP_NAME);
                gpui_kit::init(cx);
                register_keybindings(cx);
                // Only macOS has a system menu bar; it reads the keymap set above.
                #[cfg(target_os = "macos")]
                shale_ui::register_app_menus(cx);
                apply_shale_dark(cx);

                install_quit_hooks(cx, &app_shutdown);
                #[cfg(unix)]
                quit_on_termination_signal(cx, &app_shutdown, termination_signal);

                spawn_hotkey_request_loop(
                    cx,
                    hotkey_request_rx,
                    request_hotkey,
                    app_shutdown.ui_stop_token(),
                );

                let hotkey_router = HotkeyWindowRouter::default();

                spawn_secondary_window_loop(
                    cx,
                    SecondaryWindowBridgeConfig {
                        event_broadcaster,
                        new_window_rx,
                        on_command: Arc::clone(&on_command),
                        on_new_window: Arc::clone(&on_new_window),
                        rss_atomic: Arc::clone(&rss_atomic),
                        deferred_secrets: Arc::clone(&deferred_secrets),
                        hotkey_router: hotkey_router.clone(),
                        ui_stop: app_shutdown.ui_stop_token(),
                    },
                );

                spawn_primary_window_bridge(
                    cx,
                    PrimaryWindowBridgeConfig {
                        quick_ask,
                        recovery_notice,
                        restore_notice,
                        location_notices,
                        folder_warning,
                        bench_ready_file,
                        on_command,
                        on_new_window,
                        event_rx: primary_event_rx,
                        hotkey_rx,
                        hotkey_router,
                        deferred_hotkey_inline,
                        deferred_secrets,
                        rss_atomic,
                        integrity_store,
                        integrity_db_path,
                        shutdown: app_shutdown,
                    },
                );
            });
    });
    let ui_result = catch_unwind(run_ui);

    // `run` returns only on Linux and after a normal Windows quit; macOS and a
    // Windows session end call `exit()` first, so the quit hook above does the
    // drain. This covers what is left where `run` does return: a hotkey thread
    // that outlived the hook's budget, or an exit that skipped the hook.
    shutdown.shutdown_and_wait();

    if ui_result.is_err() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
