//! Entry point for the Shale desktop application.

// Release builds are GUI-subsystem executables on Windows. A console-subsystem
// build opens a console window next to the app, and closing that window kills
// the process before `ShutdownCoordinator` can persist streams and checkpoint
// the WAL. Debug builds keep the console so `cargo run` shows logs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

mod app_lifecycle;
mod cursor_display;
mod damaged_database_window;
mod hotkey_router;
#[cfg(target_os = "macos")]
mod key_repeat;
mod notice_router;
mod session;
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

use shale_app::cli::{
    DatabaseLocationNotice, RestoreNotice, StartupNotice, database_location_notices,
    shared_folder_warning,
};
use shale_app::diagnostics::{self, Diagnostics};
use shale_app::engine::InitialConversation;
use shale_app::startup::{
    StartupFailed, StartupResources, claim_startup_database, prepare_startup, report_startup_error,
};
use shale_app::system_activity::hold_system_activity_while;
use shale_app::system_appearance::StartupAppearance;
use shale_app::windows_console::attach_parent_console;
use shale_app::{
    APP_ID, APP_NAME, CliAction, CliConfig, CoreEventReceiver, DEFAULT_CLAIM_TIMEOUT,
    DeferredHotkeyDaemon, EngineConfig, ForwardedLaunch, HotkeyEvent, HotkeyRequest,
    HotkeyRequestSender, LaunchRequest, LazyEventBroadcaster, QuickAskShortcutConfig,
    RefusedCommands, ResolvedOpenTarget, RssSnapshot, RunningInstance, ShaleEngine, StartupTracer,
    audit_attachments_summary, backup_summary, compact_db_summary, execute_audit_attachments,
    execute_backup_db, execute_compact_db, execute_gc_attachments, execute_restore_db,
    forward_to_running, gc_attachments_summary, help_text, parse_args,
    persisted_quick_ask_shortcut, persisted_startup_preferences, resolve_cli_open_targets,
    restore_summary, version_text,
};
use shale_core::{AppCommand, AppPreferences, ConversationId, SecretStore, WindowId};
use shale_store::secrets::DeferredSecretStore;
use shale_store::{IntegrityCheckCancel, Store};
use shale_ui::{
    CommandCallback, NativeLatencyBenchConfig, NewWindowCallback, PromoteQuickAskCallback,
    apply_shale_dark, register_keybindings,
};
use tokio::sync::{mpsc, oneshot, watch};

#[cfg(unix)]
use crate::app_lifecycle::quit_on_termination_signal;
use crate::app_lifecycle::{
    SHALE_BENCH_READY_FILE_ENV, ShutdownCoordinator, bench_ready_file_path, install_quit_hooks,
    quit_on_upgrade_request,
};
use crate::hotkey_router::HotkeyWindowRouter;
use crate::session::SessionRecorder;
use crate::startup_error_window::WindowStartupErrorPresenter;
use crate::window_bridge::{
    PrimaryWindowBridgeConfig, RssWindowCoordinator, SecondaryWindowBridgeConfig, WindowRequest,
    spawn_hotkey_request_loop, spawn_primary_window_bridge, spawn_rss_fanout_task,
    spawn_secondary_window_loop,
};

/// New windows that can wait to be opened while the UI thread is busy.
const NEW_WINDOW_CAPACITY: usize = 32;

/// Launches of other processes that can wait while the UI thread is busy.
const LAUNCH_CAPACITY: usize = 8;

/// Platform `on_open_urls` deliveries that can wait while startup finishes.
const OPEN_URL_CAPACITY: usize = 32;

fn launch_requests_for_run(
    config: &CliConfig,
    open_targets: &[ResolvedOpenTarget],
) -> Vec<LaunchRequest> {
    if open_targets.is_empty() {
        return vec![LaunchRequest::from_environment(config.quick_ask)];
    }
    let first_token = LaunchRequest::activation_token_from_environment();
    open_targets
        .iter()
        .enumerate()
        .map(|(idx, target)| {
            let token = (idx == 0).then(|| first_token.clone()).flatten();
            match target {
                ResolvedOpenTarget::Url(url) => LaunchRequest::open_url(url.clone(), token),
                ResolvedOpenTarget::File(path) => LaunchRequest::import_file(path.clone(), token),
            }
        })
        .collect()
}

fn forward_remaining_targets(db_path: &std::path::Path, requests: &[LaunchRequest]) {
    for req in requests {
        if let Err(err) = forward_to_running(db_path, req, DEFAULT_CLAIM_TIMEOUT) {
            attach_parent_console();
            eprintln!("error: could not hand over open request to running Shale: {err:#}");
            break;
        }
    }
}

/// Runs `work` while watching Ctrl-C (and `SIGTERM` on Unix) so the user can
/// cancel a long-running CLI `--compact-db` cleanly without corrupting the database.
fn run_cancellable_cli_command<T>(work: impl FnOnce(&IntegrityCheckCancel) -> T) -> T {
    let cancel = IntegrityCheckCancel::new();
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let watcher_cancel = cancel.clone();
    let watcher = std::thread::Builder::new()
        .name("shale-cli-cancel".to_owned())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                #[cfg(unix)]
                {
                    let mut sigterm =
                        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                            .ok();
                    tokio::select! {
                        biased;
                        _ = done_rx => {}
                        _ = tokio::signal::ctrl_c() => {
                            watcher_cancel.cancel();
                        }
                        _ = async {
                            match sigterm.as_mut() {
                                Some(sig) => {
                                    let _ = sig.recv().await;
                                }
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            watcher_cancel.cancel();
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    tokio::select! {
                        biased;
                        _ = done_rx => {}
                        _ = tokio::signal::ctrl_c() => {
                            watcher_cancel.cancel();
                        }
                    }
                }
            });
        })
        .ok();

    let output = work(&cancel);
    let _ = done_tx.send(());
    if let Some(handle) = watcher {
        let _ = handle.join();
    }
    output
}

fn main() -> ExitCode {
    let startup_trace = StartupTracer::from_env();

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
        CliAction::AuditAttachments { db_path } => {
            let result = execute_audit_attachments(db_path.as_deref());
            return report_command(
                "audit-attachments",
                result.map(|report| audit_attachments_summary(&report)),
            );
        }
        CliAction::GcAttachments { db_path } => {
            let result = execute_gc_attachments(db_path.as_deref());
            return report_command(
                "gc-attachments",
                result.map(|report| gc_attachments_summary(&report)),
            );
        }
        CliAction::CompactDb { db_path } => {
            let result = run_cancellable_cli_command(|cancel| {
                execute_compact_db(db_path.as_deref(), cancel)
            });
            return report_command(
                "compact-db",
                result.map(|report| compact_db_summary(&report)),
            );
        }
        CliAction::Run(cfg) => cfg,
    };

    let open_targets = match resolve_cli_open_targets(&config.open_targets) {
        Ok(targets) => targets,
        Err(err) => {
            attach_parent_console();
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };
    let launch_requests = launch_requests_for_run(&config, &open_targets);
    let primary_launch = &launch_requests[0];

    // Before `diagnostics::init`: a shortcut bound to `shale --quick-ask` can start this
    // often, and each start would otherwise write to the running instance's log.
    let db_path = config.resolved_db_path();
    let handed_over = forward_to_running(&db_path, primary_launch, DEFAULT_CLAIM_TIMEOUT);
    if matches!(handed_over, Ok(true)) {
        forward_remaining_targets(&db_path, &launch_requests[1..]);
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

    // Before any HTTP client exists: apps started from Finder, the Dock, or the
    // Start menu get no proxy variables, only the OS network settings.
    shale_app::os_proxy::install();

    startup_trace.mark("cli_and_tracing");
    run_app(
        config,
        &launch_requests,
        open_targets,
        &diagnostics,
        startup_trace,
    )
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

/// Ends this process after the running instance has shown a window for it.
fn finish_forwarded_launch(config: &CliConfig) -> ExitCode {
    if config.demo_seed {
        attach_parent_console();
        eprintln!("shale: --demo-seed was ignored because Shale is already running");
    }
    ExitCode::SUCCESS
}

fn run_app(
    config: CliConfig,
    launch_requests: &[LaunchRequest],
    open_targets: Vec<ResolvedOpenTarget>,
    diagnostics: &Diagnostics,
    startup_trace: StartupTracer,
) -> ExitCode {
    let launch = &launch_requests[0];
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
        Err(StartupFailed::Forwarded) => {
            forward_remaining_targets(&config.resolved_db_path(), &launch_requests[1..]);
            return finish_forwarded_launch(&config);
        }
        Err(_) => return ExitCode::FAILURE,
    };

    // Launch OS keychain availability probe off the UI/startup thread so a
    // locked keychain prompt or slow Secret Service daemon never stalls startup.
    let deferred_secrets = DeferredSecretStore::spawn_probe();
    let secrets: Arc<dyn SecretStore> = Arc::clone(&deferred_secrets) as Arc<dyn SecretStore>;
    startup_trace.mark("secret_probe_spawn");

    // Asked early, so that the answer is usually there when the first window opens.
    let startup_appearance = StartupAppearance::request();

    let resources = match prepare_startup(
        &config,
        claimed,
        secrets,
        diagnostics,
        &WindowStartupErrorPresenter,
    ) {
        Ok(resources) => resources,
        Err(StartupFailed::Forwarded) => {
            forward_remaining_targets(&config.resolved_db_path(), &launch_requests[1..]);
            return finish_forwarded_launch(&config);
        }
        Err(StartupFailed::Presented) => return ExitCode::FAILURE,
        // Starting without the user's history needs their consent first.
        Err(StartupFailed::HistoryUnreadable(history)) => {
            return damaged_database_window::run(
                *history,
                config,
                open_targets,
                deferred_secrets,
                diagnostics,
            );
        }
    };
    startup_trace.mark("store_open_and_runtime");
    let db_path = resources.database.path.clone();
    let app = match PreparedApp::new(
        &config,
        open_targets,
        resources,
        deferred_secrets,
        startup_appearance,
        startup_trace.clone(),
    ) {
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
    let crashed_session = Arc::clone(&app.session);
    startup_trace.mark("engine_spawn");
    let ui_result = run_event_loop(startup_trace, move |cx, open_urls_rx| {
        app.open_windows(cx, open_urls_rx);
    });
    if ui_result.is_err() {
        // The open chat may be what crashed, so shutdown must not save it as a good one.
        crashed_session.keep_as_saved();
    }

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
fn run_event_loop(
    startup_trace: StartupTracer,
    open_windows: impl FnOnce(&mut gpui::App, mpsc::Receiver<String>) + 'static,
) -> std::thread::Result<()> {
    catch_unwind(AssertUnwindSafe(move || {
        let (open_urls_tx, open_urls_rx) = mpsc::channel::<String>(OPEN_URL_CAPACITY);
        let app = gpui_kit::application().with_assets(gpui_kit::assets::Assets);
        app.on_open_urls(move |urls| {
            for url in urls {
                if open_urls_tx.try_send(url).is_err() {
                    tracing::warn!("dropped incoming open-url request because queue is full");
                }
            }
        });
        app.run(move |cx| {
            startup_trace.mark("gpui_app_enter");
            init_ui(cx);
            startup_trace.mark("gpui_kit_and_theme");
            open_windows(cx, open_urls_rx);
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
    shale_ui::register_system_notification_responses(cx);
    register_keybindings(cx);
    #[cfg(target_os = "macos")]
    shale_ui::set_key_repeat_probe(cx, key_repeat::current_key_press_is_repeat);
    apply_shale_dark(cx);
}

/// The running engine and everything the first window needs.
struct PreparedApp {
    session: Arc<SessionRecorder>,
    initial_conversation: InitialConversation,
    quick_ask: bool,
    startup_notices: Vec<StartupNotice>,
    restore_notice: Option<RestoreNotice>,
    location_notices: Vec<DatabaseLocationNotice>,
    folder_warning: Option<String>,
    startup_preferences: AppPreferences,
    file_keybindings: Vec<shale_core::shortcut::KeymapOverrideBlock>,
    keymap_warning: Option<String>,
    startup_appearance: StartupAppearance,
    bench_ready_file: Option<PathBuf>,
    bench_latency: Option<(PathBuf, NativeLatencyBenchConfig)>,
    startup_trace: StartupTracer,
    event_broadcaster: LazyEventBroadcaster,
    primary_event_rx: CoreEventReceiver,
    notice_rx: Option<mpsc::Receiver<shale_core::Notice>>,
    new_window_rx: mpsc::Receiver<WindowRequest>,
    /// Keeps other launches away from the database while the windows are open.
    instance: Arc<RunningInstance>,
    launch_rx: mpsc::Receiver<ForwardedLaunch>,
    initial_open_targets: Vec<ResolvedOpenTarget>,
    on_command: CommandCallback,
    on_window_command: Arc<dyn Fn(WindowId, AppCommand) + Send + Sync>,
    refused_commands: watch::Receiver<RefusedCommands>,
    on_new_window: NewWindowCallback,
    on_open_quick_ask: Arc<dyn Fn() + Send + Sync>,
    on_promote_to_chat: PromoteQuickAskCallback,
    rss_atomic: Arc<AtomicU64>,
    rss_coordinator: Arc<RssWindowCoordinator>,
    rss_update_rx: watch::Receiver<RssSnapshot>,
    hotkey_rx: mpsc::Receiver<HotkeyEvent>,
    hotkey_request_rx: mpsc::Receiver<HotkeyRequest>,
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
        initial_open_targets: Vec<ResolvedOpenTarget>,
        resources: StartupResources,
        deferred_secrets: Arc<DeferredSecretStore>,
        startup_appearance: StartupAppearance,
        startup_trace: StartupTracer,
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
        let restore_notice = opened.restore_notice;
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

        let startup_preferences = persisted_startup_preferences(&store);
        let loaded_keymap = shale_app::keymap_file::keymap_path_for_db(&database.path)
            .map(|path| shale_app::keymap_file::load_keymap_file(&path))
            .unwrap_or_default();
        let file_keybindings = loaded_keymap.blocks;
        let keymap_warning = loaded_keymap.warning;
        let merged_keybindings = shale_core::shortcut::merge_keymap_overrides(
            &file_keybindings,
            &startup_preferences.keybindings,
        );

        // The UI owns the only global hotkey daemon; the engine reaches it through
        // this channel, drained by `spawn_hotkey_request_loop`.
        let quick_ask_shortcut = QuickAskShortcutConfig {
            shortcut: persisted_quick_ask_shortcut(&store),
            in_app_shortcuts: shale_ui::in_app_shortcuts_with_overrides(&merged_keybindings),
        };
        let (hotkey_requests, hotkey_request_rx) = HotkeyRequestSender::channel();

        let bench_latency = if let Some(out_path) = shale_app::resolve_bench_latency_out(
            config.bench_latency_out.as_deref(),
            std::env::var_os(shale_app::BENCH_LATENCY_OUT_ENV),
        ) {
            let raw_cfg = std::env::var(shale_app::BENCH_LATENCY_CONFIG_ENV).ok();
            let latency_cfg = shale_app::parse_bench_latency_config(raw_cfg.as_deref())
                .map_err(|msg| anyhow::anyhow!("{msg}"))?;
            Some((out_path, latency_cfg))
        } else {
            None
        };

        let session = SessionRecorder::load(&store);
        // Quick Ask opens no chat, so it leaves the mark of an interrupted start alone. A
        // latency run always starts with the same empty window.
        let initial_conversation = if config.quick_ask || bench_latency.is_some() {
            InitialConversation::NewChat
        } else {
            session.initial_conversation()
        };

        let engine_cfg = EngineConfig {
            quick_ask_mode: config.quick_ask,
            initial_conversation,
            chat_restore_mark: Some(session.chat_restore_mark()),
            hotkey_requests: Some(hotkey_requests),
            instance_lock: instance.lock(),
            ..EngineConfig::default()
        };
        let (mut engine_handle, primary_event_rx) =
            ShaleEngine::spawn_on(runtime.handle(), Arc::clone(&store), secrets, engine_cfg);
        runtime.spawn(hold_system_activity_while(
            engine_handle.running_work().subscribe(),
        ));
        // Reload credentials if the keychain probe answers after its timeout.
        engine_handle.follow_secret_store(&deferred_secrets);

        let notice_rx = engine_handle.take_notices();
        let event_broadcaster = engine_handle.event_broadcaster();
        let command_sender = engine_handle.command_sender();
        let refused_commands = engine_handle.refused_commands();
        let primary_sender = command_sender.clone();
        let on_command: CommandCallback = Arc::new(move |cmd: AppCommand| {
            // The engine reports a refused command to the user and to the window itself.
            if let Err(err) = primary_sender.send(cmd) {
                tracing::warn!(error = %err, "engine did not take a command");
            }
        });
        let on_window_command = Arc::new(move |window_id: WindowId, cmd: AppCommand| {
            if let Err(err) = command_sender.send_from_window(window_id, cmd) {
                tracing::warn!(error = %err, "engine did not take a command");
            }
        });

        let (new_window_tx, new_window_rx) = mpsc::channel::<WindowRequest>(NEW_WINDOW_CAPACITY);
        let ws_tx = new_window_tx.clone();
        let on_new_window: NewWindowCallback = Arc::new(move |conv_id: Option<ConversationId>| {
            if let Err(err) = ws_tx.try_send(WindowRequest::Workspace(conv_id)) {
                tracing::warn!(error = %err, "could not open another window");
            }
        });
        let qa_tx = new_window_tx.clone();
        let on_open_quick_ask: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Err(err) = qa_tx.try_send(WindowRequest::OpenQuickAsk) {
                tracing::warn!(error = %err, "could not open Quick Ask panel");
            }
        });
        let promote_tx = new_window_tx;
        let on_promote_to_chat: PromoteQuickAskCallback =
            Arc::new(move |from_window, conversation_id| {
                if let Err(err) = promote_tx.try_send(WindowRequest::PromoteQuickAsk {
                    from_window,
                    conversation_id,
                }) {
                    tracing::warn!(error = %err, "could not open promoted chat window");
                }
            });

        let rss_atomic = engine_handle.rss_bytes_atomic();
        let rss_coordinator = RssWindowCoordinator::new(engine_handle.rss_telemetry_control());
        let rss_update_rx = engine_handle.subscribe_rss();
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
            DeferredHotkeyDaemon::pending_with_shortcut(quick_ask_shortcut);
        #[cfg(not(target_os = "macos"))]
        let (deferred_hotkey, hotkey_rx) =
            DeferredHotkeyDaemon::spawn_default_with_shortcut(quick_ask_shortcut);

        #[cfg(target_os = "macos")]
        let deferred_hotkey_inline = Some(Arc::clone(&deferred_hotkey));
        #[cfg(not(target_os = "macos"))]
        let deferred_hotkey_inline = None;

        let request_hotkey = Arc::clone(&deferred_hotkey);
        let shutdown = ShutdownCoordinator::new(engine_handle, deferred_hotkey, runtime, store);
        shutdown.save_on_shutdown(Arc::clone(&session));

        let (launch_tx, launch_rx) = mpsc::channel(LAUNCH_CAPACITY);
        instance.serve(launch_tx, shutdown.ui_stop_token());

        Ok(Self {
            session,
            initial_conversation,
            quick_ask,
            startup_notices,
            restore_notice,
            location_notices,
            folder_warning,
            startup_preferences,
            file_keybindings,
            keymap_warning,
            startup_appearance,
            bench_ready_file,
            bench_latency,
            startup_trace,
            event_broadcaster,
            primary_event_rx,
            notice_rx,
            new_window_rx,
            instance,
            launch_rx,
            initial_open_targets,
            on_command,
            on_window_command,
            refused_commands,
            on_new_window,
            on_open_quick_ask,
            on_promote_to_chat,
            rss_atomic,
            rss_coordinator,
            rss_update_rx,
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
    fn open_windows(self, cx: &mut gpui::App, open_urls_rx: mpsc::Receiver<String>) {
        let merged_keybindings = shale_core::shortcut::merge_keymap_overrides(
            &self.file_keybindings,
            &self.startup_preferences.keybindings,
        );
        shale_ui::set_file_keymap_overrides(cx, self.file_keybindings.clone());
        let startup_keymap_issues = shale_ui::apply_keybindings(cx, &merged_keybindings);

        // Only macOS has a system menu bar; it reads the keymap set above.
        #[cfg(target_os = "macos")]
        shale_ui::register_app_menus(cx);

        let hotkey_for_callback = Arc::clone(&self.request_hotkey);
        let on_in_app_shortcuts_changed: shale_ui::views::InAppShortcutsCallback =
            Arc::new(move |shortcuts| {
                hotkey_for_callback.set_in_app_shortcuts(shortcuts);
            });

        let hotkey_router = HotkeyWindowRouter::default();
        let (primary_opened_tx, primary_opened_rx) = oneshot::channel();

        install_quit_hooks(cx, &self.shutdown, &hotkey_router);
        #[cfg(unix)]
        quit_on_termination_signal(cx, &self.shutdown, &hotkey_router, self.termination_signal);
        quit_on_upgrade_request(
            cx,
            &self.shutdown,
            &hotkey_router,
            self.instance.quit_requested(),
        );

        // Open the primary window before queueing the other tasks, so that they never delay
        // the first rendered frame.
        spawn_primary_window_bridge(
            cx,
            PrimaryWindowBridgeConfig {
                quick_ask: self.quick_ask,
                startup_notices: self.startup_notices,
                restore_notice: self.restore_notice,
                location_notices: self.location_notices,
                folder_warning: self.folder_warning,
                keymap_warning: self.keymap_warning,
                startup_keymap_issues,
                file_keybindings: self.file_keybindings,
                startup_preferences: self.startup_preferences,
                startup_appearance: self.startup_appearance,
                bench_ready_file: self.bench_ready_file,
                bench_latency: self.bench_latency,
                startup_trace: self.startup_trace,
                on_command: self.on_command,
                refused_commands: self.refused_commands.clone(),
                on_new_window: Arc::clone(&self.on_new_window),
                on_open_quick_ask: self.on_open_quick_ask,
                on_promote_to_chat: Arc::clone(&self.on_promote_to_chat),
                on_in_app_shortcuts_changed: Arc::clone(&on_in_app_shortcuts_changed),
                event_rx: self.primary_event_rx,
                primary_opened_tx,
                notice_rx: self.notice_rx,
                hotkey_rx: self.hotkey_rx,
                hotkey_router: hotkey_router.clone(),
                session: Arc::clone(&self.session),
                initial_conversation: self.initial_conversation,
                deferred_hotkey_inline: self.deferred_hotkey_inline,
                deferred_secrets: Arc::clone(&self.deferred_secrets),
                rss_atomic: Arc::clone(&self.rss_atomic),
                rss_coordinator: Arc::clone(&self.rss_coordinator),
                integrity_store: self.integrity_store,
                integrity_db_path: self.integrity_db_path,
                shutdown: Arc::clone(&self.shutdown),
            },
        );

        spawn_hotkey_request_loop(
            cx,
            self.hotkey_request_rx,
            self.request_hotkey,
            self.shutdown.ui_stop_token(),
        );

        spawn_rss_fanout_task(
            cx,
            Arc::clone(&self.rss_coordinator),
            self.rss_update_rx,
            self.shutdown.ui_stop_token(),
        );

        spawn_secondary_window_loop(
            cx,
            SecondaryWindowBridgeConfig {
                event_broadcaster: self.event_broadcaster,
                new_window_rx: self.new_window_rx,
                launch_rx: self.launch_rx,
                open_urls_rx,
                initial_open_targets: self.initial_open_targets,
                primary_opened_rx,
                restore_first_workspace: self.quick_ask,
                on_window_command: self.on_window_command,
                refused_commands: self.refused_commands,
                on_new_window: self.on_new_window,
                on_promote_to_chat: self.on_promote_to_chat,
                on_in_app_shortcuts_changed,
                rss_atomic: self.rss_atomic,
                rss_coordinator: self.rss_coordinator,
                deferred_secrets: self.deferred_secrets,
                hotkey_router,
                session: self.session,
                ui_stop: self.shutdown.ui_stop_token(),
            },
        );
    }
}
