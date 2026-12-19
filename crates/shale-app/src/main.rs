//! Entry point for the Shale desktop application.

extern crate gpui_kit as gpui;

mod app_lifecycle;
mod window_bridge;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use shale_app::cli::open_store_with_recovery;
use shale_app::{
    CliAction, CliConfig, EngineConfig, HotkeyDaemon, ShaleEngine, execute_backup_db,
    execute_restore_db, help_text, parse_args, seed_demo_data, version_text,
};
use shale_core::{AppCommand, ConversationId, SecretStore};
use shale_store::secrets::DeferredSecretStore;
use shale_ui::{CommandCallback, NewWindowCallback, apply_shale_dark, register_keybindings};
use tokio::runtime::Builder as RuntimeBuilder;
use tokio::sync::mpsc;

use crate::app_lifecycle::{
    SHALE_BENCH_READY_FILE_ENV, ShutdownCoordinator, bench_ready_file_path,
};
use crate::window_bridge::{
    PrimaryWindowBridgeConfig, SecondaryWindowBridgeConfig, spawn_primary_window_bridge,
    spawn_secondary_window_loop,
};

fn main() -> ExitCode {
    let cli_action = match parse_args(std::env::args().skip(1)) {
        Ok(action) => action,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    let config = match cli_action {
        CliAction::PrintHelp => {
            print!("{}", help_text());
            return ExitCode::SUCCESS;
        }
        CliAction::PrintVersion => {
            println!("{}", version_text());
            return ExitCode::SUCCESS;
        }
        CliAction::BackupDb { db_path, dest_path } => {
            match execute_backup_db(db_path.as_deref(), &dest_path) {
                Ok(report) => {
                    println!(
                        "Verified SQLite backup written to {} ({} bytes, schema v{}).",
                        report.destination.display(),
                        report.bytes,
                        report.schema_version
                    );
                    return ExitCode::SUCCESS;
                }
                Err(err) => {
                    eprintln!("backup failed: {err}");
                    return ExitCode::FAILURE;
                }
            }
        }
        CliAction::RestoreDb {
            db_path,
            source_path,
        } => match execute_restore_db(db_path.as_deref(), &source_path) {
            Ok(report) => {
                if let Some(prev) = &report.previous_db_backup {
                    println!(
                        "Verified SQLite backup restored from {} to {} ({} bytes, schema v{}; previous database saved to {}).",
                        report.source_backup.display(),
                        report.target_db.display(),
                        report.bytes,
                        report.schema_version,
                        prev.display()
                    );
                } else {
                    println!(
                        "Verified SQLite backup restored from {} to {} ({} bytes, schema v{}).",
                        report.source_backup.display(),
                        report.target_db.display(),
                        report.bytes,
                        report.schema_version
                    );
                }
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                eprintln!("restore failed: {err}");
                return ExitCode::FAILURE;
            }
        },
        CliAction::Run(cfg) => cfg,
    };

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    if let Err(err) = run_app(config) {
        eprintln!("shale failed to start: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn run_app(config: CliConfig) -> anyhow::Result<()> {
    // Launch OS keychain availability probe off the UI/startup thread so a
    // locked keychain prompt or slow Secret Service daemon never stalls startup.
    let deferred_secrets = DeferredSecretStore::spawn_probe();
    let secrets: Arc<dyn SecretStore> = Arc::clone(&deferred_secrets) as Arc<dyn SecretStore>;

    let db_path = config.resolved_db_path();
    let opened = open_store_with_recovery(&db_path, Arc::clone(&secrets))?;
    let store = opened.store;
    let recovery_notice = opened.recovery_notice;

    if config.demo_seed {
        let seeded = seed_demo_data(&store)?;
        if seeded > 0 {
            tracing::info!(seeded, "seeded demo conversations into local database");
        }
    }

    let runtime = RuntimeBuilder::new_multi_thread()
        .worker_threads(4)
        .thread_name("shale-engine")
        .enable_all()
        .build()?;

    let engine_cfg = EngineConfig {
        rss_poll_interval: Duration::from_secs(1),
        quick_ask_mode: config.quick_ask,
        ..EngineConfig::default()
    };
    let (engine_handle, primary_event_rx) =
        ShaleEngine::spawn_on(runtime.handle(), Arc::clone(&store), secrets, engine_cfg);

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

    // Start the OS global hotkey daemon and register Quick Ask (degrades
    // non-fatally on headless/Wayland/unsupported sessions).
    let (mut hotkey_daemon, hotkey_rx) = HotkeyDaemon::with_default_backend();
    let _hotkey_outcome = hotkey_daemon.start_with_quick_ask();

    let shutdown = ShutdownCoordinator::new(engine_handle, hotkey_daemon, runtime, store);
    let app_shutdown = Arc::clone(&shutdown);

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            register_keybindings(cx);
            apply_shale_dark(cx);

            // Trigger clean engine shutdown and app exit immediately when the
            // last window closes (even when idle with no incoming CoreEvents).
            let close_shutdown = Arc::clone(&app_shutdown);
            cx.on_window_closed(move |cx, _window_id| {
                if cx.windows().is_empty() {
                    close_shutdown.begin_shutdown();
                    cx.quit();
                }
            })
            .detach();

            // Trigger and await clean engine drain + WAL checkpoint on app quit.
            let quit_shutdown = Arc::clone(&app_shutdown);
            cx.on_app_quit(move |cx| {
                quit_shutdown.begin_shutdown();
                let waiter = Arc::clone(&quit_shutdown);
                cx.background_executor().spawn(async move {
                    waiter.wait_finished();
                })
            })
            .detach();

            spawn_secondary_window_loop(
                cx,
                SecondaryWindowBridgeConfig {
                    event_broadcaster,
                    new_window_rx,
                    on_command: Arc::clone(&on_command),
                    on_new_window: Arc::clone(&on_new_window),
                    rss_atomic: Arc::clone(&rss_atomic),
                    deferred_secrets: Arc::clone(&deferred_secrets),
                    ui_stop: app_shutdown.ui_stop_token(),
                },
            );

            spawn_primary_window_bridge(
                cx,
                PrimaryWindowBridgeConfig {
                    quick_ask,
                    recovery_notice,
                    bench_ready_file,
                    on_command,
                    on_new_window,
                    event_rx: primary_event_rx,
                    hotkey_rx,
                    deferred_secrets,
                    rss_atomic,
                    integrity_store,
                    integrity_db_path,
                    shutdown: app_shutdown,
                },
            );
        });

    // Guarantee engine drain and SQLite WAL checkpoint complete cleanly before
    // process exit even if GPUI's short on_app_quit grace timeout elapsed first.
    shutdown.shutdown_and_wait();

    Ok(())
}
