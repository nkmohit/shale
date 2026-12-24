//! Entry point for the Shale desktop application.

// Release builds are GUI-subsystem executables on Windows. A console-subsystem
// build opens a console window next to the app, and closing that window kills
// the process before `ShutdownCoordinator` can persist streams and checkpoint
// the WAL. Debug builds keep the console so `cargo run` shows logs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

mod app_lifecycle;
mod damaged_database_window;
mod hotkey_router;
mod startup_error_window;
#[cfg(unix)]
mod termination_signals;
#[cfg(target_os = "linux")]
mod wayland_activation;
mod window_bridge;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Weak};
use std::time::Duration;

use shale_app::cli::{
    DatabaseLocationNotice, StartupNotice, database_location_notices, shared_folder_warning,
};
use shale_app::diagnostics::{self, Diagnostics};
use shale_app::startup::{
    StartupFailed, StartupResources, claim_startup_database, prepare_startup, report_startup_error,
};
use shale_app::windows_console::attach_parent_console;
use shale_app::{
    APP_ID, APP_NAME, CliAction, CliConfig, DEFAULT_CLAIM_TIMEOUT, DeferredHotkeyDaemon,
    EngineConfig, ForwardedLaunch, HotkeyEvent, HotkeyRequest, HotkeyRequestSender, LaunchRequest,
    RunningInstance, ShaleEngine, forward_to_running, help_text, parse_args,
    persisted_quick_ask_shortcut, version_text,
};
use shale_core::{AppCommand, ConversationId, CoreEvent, SecretStore};
use shale_store::Store;
use shale_store::secrets::DeferredSecretStore;
use shale_ui::{CommandCallback, NewWindowCallback, apply_shale_dark, register_keybindings};
use tokio::sync::{broadcast, mpsc, oneshot};

#[cfg(unix)]
use crate::app_lifecycle::quit_on_termination_signal;
use crate::app_lifecycle::{
    SHALE_BENCH_READY_FILE_ENV, ShutdownCoordinator, bench_ready_file_path, install_quit_hooks,
};
use crate::hotkey_router::HotkeyWindowRouter;
use crate::startup_error_window::WindowStartupErrorPresenter;
use crate::window_bridge::{
    LAUNCH_CAN_RAISE_WINDOWS, PrimaryWindowBridgeConfig, SecondaryWindowBridgeConfig,
    spawn_hotkey_request_loop, spawn_primary_window_bridge, spawn_secondary_window_loop,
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
        CliAction::Run(cfg) => cfg,
    };

    // Before `diagnostics::init`: a shortcut bound to `shale --quick-ask` can start this
    // often, and each start would otherwise write to the running instance's log.
    let launch = LaunchRequest::from_environment(config.quick_ask);
    let db_path = config.resolved_db_path();
    let handed_over = forward_to_running(&db_path, &launch, DEFAULT_CLAIM_TIMEOUT);
    if matches!(handed_over, Ok(true)) {
        return finish_forwarded_launch(&config);
    }

    let diagnostics = diagnostics::init();
    if let Err(err) = handed_over {
        report_startup_error(
            &format!("{err:#}"),
            &db_path,
            &diagnostics,
            &WindowStartupErrorPresenter,
        );
        return ExitCode::FAILURE;
    }
    run_app(config, &launch, &diagnostics)
}

/// Ends this process after the running instance has shown a window for it.
fn finish_forwarded_launch(config: &CliConfig) -> ExitCode {
    if config.demo_seed {
        attach_parent_console();
        eprintln!("shale: --demo-seed was ignored because Shale is already running");
    }
    ExitCode::SUCCESS
}

fn run_app(config: CliConfig, launch: &LaunchRequest, diagnostics: &Diagnostics) -> ExitCode {
    // Decide who owns the database before touching SQLite, the keychain, or the global
    // hotkey, so that two processes never recover or migrate it at the same time.
    let claimed = match claim_startup_database(
        &config,
        launch,
        DEFAULT_CLAIM_TIMEOUT,
        diagnostics,
        &WindowStartupErrorPresenter,
    ) {
        Ok(claimed) => claimed,
        Err(StartupFailed::Forwarded) => return finish_forwarded_launch(&config),
        Err(_) => return ExitCode::FAILURE,
    };

    // Launch OS keychain availability probe off the UI/startup thread so a
    // locked keychain prompt or slow Secret Service daemon never stalls startup.
    let deferred_secrets = DeferredSecretStore::spawn_probe();
    let secrets: Arc<dyn SecretStore> = Arc::clone(&deferred_secrets) as Arc<dyn SecretStore>;

    let resources = match prepare_startup(
        &config,
        claimed,
        secrets,
        diagnostics,
        &WindowStartupErrorPresenter,
    ) {
        Ok(resources) => resources,
        Err(StartupFailed::Forwarded) => return finish_forwarded_launch(&config),
        Err(StartupFailed::Presented) => return ExitCode::FAILURE,
        // Starting without the user's history needs their consent first.
        Err(StartupFailed::HistoryUnreadable(history)) => {
            return damaged_database_window::run(*history, config, deferred_secrets, diagnostics);
        }
    };
    let db_path = resources.database.path.clone();
    let app = match PreparedApp::new(&config, resources, deferred_secrets) {
        Ok(app) => app,
        Err(err) => {
            report_startup_error(
                &format!("{err:#}"),
                &db_path,
                diagnostics,
                &WindowStartupErrorPresenter,
            );
            return ExitCode::FAILURE;
        }
    };
    let shutdown = Arc::clone(&app.shutdown);
    let instance = Arc::clone(&app.instance);
    let ui_result = run_event_loop(move |cx| app.open_windows(cx));

    // `run` returns only on Linux and after a normal Windows quit; macOS and a
    // Windows session end call `exit()` first, so the quit hook above does the
    // drain. This covers what is left where `run` does return: a hotkey thread
    // that outlived the hook's budget, or an exit that skipped the hook.
    shutdown.shutdown_and_wait();

    // Release the database only now that the engine and the WAL are settled.
    drop(instance);

    if ui_result.is_err() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Runs the GPUI event loop, starting with `open_windows`.
///
/// A panic on the UI thread cannot be recovered, but where it unwinds this far
/// (Linux) the engine still gets to flush active streams and checkpoint SQLite.
/// Platform callbacks on macOS and Windows abort instead, after the panic hook
/// has written the crash report.
fn run_event_loop(open_windows: impl FnOnce(&mut gpui::App) + 'static) -> std::thread::Result<()> {
    catch_unwind(AssertUnwindSafe(move || {
        gpui_kit::application()
            .with_assets(gpui_kit::assets::Assets)
            .run(move |cx| {
                init_ui(cx);
                open_windows(cx);
            });
    }))
}

/// Sets up what every window needs, including the damaged database question.
///
/// The menu bar is left to [`PreparedApp::open_windows`]: "Quit Shale" would end
/// the process while the question window is moving files.
fn init_ui(cx: &mut gpui::App) {
    // GPUI requires the process identity to be set before any window opens.
    cx.set_app_identity(APP_ID, APP_NAME);
    gpui_kit::init(cx);
    register_keybindings(cx);
    apply_shale_dark(cx);
}

/// The running engine and everything the first window needs.
struct PreparedApp {
    quick_ask: bool,
    startup_notices: Vec<StartupNotice>,
    location_notices: Vec<DatabaseLocationNotice>,
    folder_warning: Option<String>,
    bench_ready_file: Option<PathBuf>,
    event_broadcaster: broadcast::Sender<CoreEvent>,
    primary_event_rx: mpsc::UnboundedReceiver<CoreEvent>,
    new_window_rx: mpsc::UnboundedReceiver<Option<ConversationId>>,
    /// Keeps other launches away from the database while the windows are open.
    instance: Arc<RunningInstance>,
    launch_rx: mpsc::UnboundedReceiver<ForwardedLaunch>,
    on_command: CommandCallback,
    on_new_window: NewWindowCallback,
    rss_atomic: Arc<AtomicU64>,
    hotkey_rx: mpsc::UnboundedReceiver<HotkeyEvent>,
    hotkey_request_rx: mpsc::UnboundedReceiver<HotkeyRequest>,
    request_hotkey: Arc<DeferredHotkeyDaemon>,
    #[cfg(unix)]
    termination_signal: termination_signals::TerminationSignalReceiver,
    deferred_hotkey_inline: Option<Arc<DeferredHotkeyDaemon>>,
    deferred_secrets: Arc<DeferredSecretStore>,
    integrity_store: Weak<Store>,
    integrity_db_path: PathBuf,
    shutdown: Arc<ShutdownCoordinator>,
}

impl PreparedApp {
    /// Starts the engine on the opened store. Must run on the main thread.
    fn new(
        config: &CliConfig,
        resources: StartupResources,
        deferred_secrets: Arc<DeferredSecretStore>,
    ) -> anyhow::Result<Self> {
        let secrets: Arc<dyn SecretStore> = Arc::clone(&deferred_secrets) as Arc<dyn SecretStore>;
        let StartupResources {
            database,
            opened,
            runtime,
            instance,
        } = resources;
        let store = opened.store;
        let startup_notices = opened.notices;
        let location_notices = database_location_notices(&store, &database);
        let folder_warning = shared_folder_warning(&database.path);

        // From here on SIGTERM, SIGINT and SIGHUP drain the engine instead of
        // killing the process. A signal that arrives before the event loop starts
        // is kept and handled on its first turn. Failing to set this up is fatal,
        // since a half-installed handler would swallow the signal.
        #[cfg(unix)]
        let termination_signal = termination_signals::watch().map_err(|err| {
            anyhow::anyhow!(
                "could not prepare for a clean shutdown: {err}. Try starting Shale again"
            )
        })?;

        // The UI owns the only global hotkey daemon; the engine reaches it through
        // this channel, drained by `spawn_hotkey_request_loop`.
        let quick_ask_shortcut = persisted_quick_ask_shortcut(&store);
        let (hotkey_requests, hotkey_request_rx) = HotkeyRequestSender::channel();

        let engine_cfg = EngineConfig {
            rss_poll_interval: Duration::from_secs(1),
            quick_ask_mode: config.quick_ask,
            hotkey_requests: Some(hotkey_requests),
            instance_lock: instance.lock(),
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
        let integrity_db_path = database.path;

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

        let (launch_tx, launch_rx) = mpsc::unbounded_channel();
        instance.serve(launch_tx, shutdown.ui_stop_token());

        Ok(Self {
            quick_ask,
            startup_notices,
            location_notices,
            folder_warning,
            bench_ready_file,
            event_broadcaster,
            primary_event_rx,
            new_window_rx,
            instance,
            launch_rx,
            on_command,
            on_new_window,
            rss_atomic,
            hotkey_rx,
            hotkey_request_rx,
            request_hotkey,
            #[cfg(unix)]
            termination_signal,
            deferred_hotkey_inline,
            deferred_secrets,
            integrity_store,
            integrity_db_path,
            shutdown,
        })
    }

    /// Opens the first window and keeps the process alive until all are closed.
    fn open_windows(self, cx: &mut gpui::App) {
        // Only macOS has a system menu bar; it reads the keymap set by `init_ui`.
        #[cfg(target_os = "macos")]
        shale_ui::register_app_menus(cx);

        install_quit_hooks(cx, &self.shutdown);
        #[cfg(unix)]
        quit_on_termination_signal(cx, &self.shutdown, self.termination_signal);

        spawn_hotkey_request_loop(
            cx,
            self.hotkey_request_rx,
            self.request_hotkey,
            self.shutdown.ui_stop_token(),
        );

        let hotkey_router = HotkeyWindowRouter::default();
        let (primary_opened_tx, primary_opened_rx) = oneshot::channel();

        spawn_secondary_window_loop(
            cx,
            SecondaryWindowBridgeConfig {
                event_broadcaster: self.event_broadcaster,
                new_window_rx: self.new_window_rx,
                launch_rx: self.launch_rx,
                primary_opened_rx,
                launch_can_raise_windows: LAUNCH_CAN_RAISE_WINDOWS,
                on_command: Arc::clone(&self.on_command),
                on_new_window: Arc::clone(&self.on_new_window),
                rss_atomic: Arc::clone(&self.rss_atomic),
                deferred_secrets: Arc::clone(&self.deferred_secrets),
                hotkey_router: hotkey_router.clone(),
                ui_stop: self.shutdown.ui_stop_token(),
            },
        );

        spawn_primary_window_bridge(
            cx,
            PrimaryWindowBridgeConfig {
                quick_ask: self.quick_ask,
                startup_notices: self.startup_notices,
                location_notices: self.location_notices,
                folder_warning: self.folder_warning,
                bench_ready_file: self.bench_ready_file,
                on_command: self.on_command,
                on_new_window: self.on_new_window,
                event_rx: self.primary_event_rx,
                primary_opened_tx,
                hotkey_rx: self.hotkey_rx,
                hotkey_router,
                deferred_hotkey_inline: self.deferred_hotkey_inline,
                deferred_secrets: self.deferred_secrets,
                rss_atomic: self.rss_atomic,
                integrity_store: self.integrity_store,
                integrity_db_path: self.integrity_db_path,
                shutdown: self.shutdown,
            },
        );
    }
}
