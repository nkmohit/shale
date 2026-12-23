//! Entry point for the Shale desktop application.

extern crate gpui_kit as gpui;

mod app_lifecycle;
mod window_bridge;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use shale_app::cli::open_store_with_recovery;
use shale_app::{
    CliAction, CliConfig, DEFAULT_CLAIM_TIMEOUT, DeferredHotkeyDaemon, EngineConfig, LaunchClaim,
    LaunchRequest, ShaleEngine, claim_or_forward, help_text, parse_args, seed_demo_data,
    serve_launch_requests, version_text,
};
use shale_core::{AppCommand, ConversationId, SecretStore};
use shale_store::secrets::DeferredSecretStore;
use shale_ui::{CommandCallback, NewWindowCallback, apply_shale_dark, register_keybindings};
use tokio::runtime::Builder as RuntimeBuilder;
use tokio::sync::{mpsc, oneshot};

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
    // Decide who owns the database before touching SQLite, the keychain, or the
    // global hotkey: a second launch only hands its request over and exits.
    let db_path = config.resolved_db_path();
    let launch_request = if config.quick_ask {
        LaunchRequest::QuickAsk
    } else {
        LaunchRequest::OpenWindow
    };
    let instance_lock = match claim_or_forward(&db_path, launch_request, DEFAULT_CLAIM_TIMEOUT)? {
        LaunchClaim::Primary(lock) => lock,
        LaunchClaim::Forwarded => {
            tracing::info!("Shale is already running; handed this launch to that instance");
            if config.demo_seed {
                tracing::warn!("--demo-seed was ignored because Shale is already running");
            }
            return Ok(());
        }
    };

    // Launch OS keychain availability probe off the UI/startup thread so a
    // locked keychain prompt or slow Secret Service daemon never stalls startup.
    let deferred_secrets = DeferredSecretStore::spawn_probe();
    let secrets: Arc<dyn SecretStore> = Arc::clone(&deferred_secrets) as Arc<dyn SecretStore>;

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
        instance_lock: instance_lock.clone(),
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

    // Defer OS global hotkey initialization and Quick Ask registration off the
    // synchronous cold-start path (following `DeferredSecretStore::spawn_probe()`):
    // - Linux/Windows: run immediately on a dedicated background thread so slow
    //   Wayland xdg-desktop-portal IPC (up to 35s), X11, or Win32 setup never
    //   delays window creation or first-frame rendering.
    // - macOS: Carbon HIToolbox APIs are main-thread-only, so `spawn_default()`
    //   is compile-time gated out and we wire the event channel now, triggering
    //   inline startup on the main thread right after the first GPUI frame.
    #[cfg(target_os = "macos")]
    let (deferred_hotkey, hotkey_rx) = DeferredHotkeyDaemon::pending();
    #[cfg(not(target_os = "macos"))]
    let (deferred_hotkey, hotkey_rx) = DeferredHotkeyDaemon::spawn_default();

    #[cfg(target_os = "macos")]
    let deferred_hotkey_inline = Some(Arc::clone(&deferred_hotkey));
    #[cfg(not(target_os = "macos"))]
    let deferred_hotkey_inline = None;

    let (launch_tx, launch_rx) = mpsc::unbounded_channel();
    let (primary_window_tx, primary_window_rx) = oneshot::channel();
    let runtime_handle = runtime.handle().clone();
    let shutdown = ShutdownCoordinator::new(engine_handle, deferred_hotkey, runtime, store);
    let app_shutdown = Arc::clone(&shutdown);

    if let Some(lock) = &instance_lock {
        // Stops with the UI, so a launch during shutdown is not acknowledged and
        // waits for the lock instead.
        runtime_handle.spawn(serve_launch_requests(
            Arc::clone(lock),
            launch_tx,
            shutdown.ui_stop_token(),
        ));
    }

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
                    launch_rx,
                    primary_window_rx,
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
                    primary_window_tx,
                    hotkey_rx,
                    deferred_hotkey_inline,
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

    // Release the database only now that the engine and the WAL are settled.
    drop(instance_lock);

    Ok(())
}
