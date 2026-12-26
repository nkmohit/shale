//! Window that asks what to do when not all of the chat history of a damaged
//! database could be recovered, and continues into the normal application if the
//! user agrees.

use std::cell::RefCell;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Entity, WindowBounds, WindowOptions, px, size,
};
use shale_app::cli::DamagedDatabaseError;
use shale_app::diagnostics::Diagnostics;
use shale_app::startup::{
    UnreadableHistory, prepare_startup_without_history, report_startup_error,
};
use shale_app::system_appearance::StartupAppearance;
use shale_app::{CliConfig, ResolvedOpenTarget, RunningInstance, StartupTracer};
use shale_core::SecretStore;
use shale_store::PreparedDatabase;
use shale_store::secrets::DeferredSecretStore;
use shale_ui::{DamagedDatabaseAction, DamagedDatabaseView, DamagedHistory};
use tokio::sync::mpsc;

use crate::app_lifecycle::ShutdownCoordinator;
use crate::session::SessionRecorder;
use crate::startup_error_window::{WindowStartupErrorPresenter, display_available};
use crate::window_bridge::with_app_id;
use crate::{PreparedApp, run_event_loop};

/// Everything needed to start the application after the user agreed.
struct PendingStart {
    config: CliConfig,
    open_targets: RefCell<Vec<ResolvedOpenTarget>>,
    open_urls_rx: RefCell<Option<mpsc::Receiver<String>>>,
    /// Released when this window closes, after the database is open.
    prepared: Arc<PreparedDatabase>,
    instance: Arc<RunningInstance>,
    deferred_secrets: Arc<DeferredSecretStore>,
    diagnostics: Diagnostics,
    /// Set once the application runs, so that `run` can wait for its shutdown.
    shutdown: Rc<RefCell<Option<Arc<ShutdownCoordinator>>>>,
    /// Set at the same time, so that `run` can keep the saved chat after a crash.
    session: Rc<RefCell<Option<Arc<SessionRecorder>>>>,
}

/// Asks the user and runs the application. Quitting instead ends the process with
/// a failure status, because the requested database was not opened.
pub(crate) fn run(
    history: UnreadableHistory,
    config: CliConfig,
    open_targets: Vec<ResolvedOpenTarget>,
    deferred_secrets: Arc<DeferredSecretStore>,
    diagnostics: &Diagnostics,
) -> ExitCode {
    let UnreadableHistory {
        damaged,
        prepared,
        instance,
    } = history;
    let message = damaged.to_string();
    if !display_available() {
        drop((prepared, instance));
        report_startup_error(
            &message,
            &damaged.path,
            diagnostics,
            &WindowStartupErrorPresenter,
        );
        return ExitCode::FAILURE;
    }
    diagnostics.record_startup_error(&message);
    let shutdown = Rc::new(RefCell::new(None));
    let session = Rc::new(RefCell::new(None));
    let pending = Rc::new(PendingStart {
        config,
        open_targets: RefCell::new(open_targets),
        open_urls_rx: RefCell::new(None),
        prepared: Arc::new(prepared),
        instance: Arc::clone(&instance),
        deferred_secrets,
        diagnostics: diagnostics.clone(),
        shutdown: Rc::clone(&shutdown),
        session: Rc::clone(&session),
    });
    let ui_result = run_event_loop(StartupTracer::disabled(), move |cx, open_urls_rx| {
        *pending.open_urls_rx.borrow_mut() = Some(open_urls_rx);
        open_question_window(&damaged, pending, cx);
        cx.activate(true);
    });
    let crashed_session: Option<Arc<SessionRecorder>> = session.borrow_mut().take();
    if let Some(session) = crashed_session.filter(|_| ui_result.is_err()) {
        // The open chat may be what crashed, so shutdown must not save it as a good one.
        session.keep_as_saved();
    }
    let started = shutdown.borrow_mut().take();
    if let Some(shutdown) = started {
        shutdown.shutdown_and_wait();
    }
    // Release the database only now that the engine and the WAL are settled.
    drop(instance);
    if ui_result.is_err() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

pub(crate) fn window_options(cx: &App) -> WindowOptions {
    with_app_id(WindowOptions {
        window_bounds: Some(WindowBounds::centered(None, size(px(560.), px(320.)), cx)),
        window_min_size: Some(size(px(420.), px(240.))),
        ..Default::default()
    })
}

fn open_question_window(damaged: &DamagedDatabaseError, pending: Rc<PendingStart>, cx: &mut App) {
    let message = damaged.to_string();
    let history = if damaged.readable_part().is_some() {
        DamagedHistory::PartlyReadable
    } else {
        DamagedHistory::Unreadable
    };
    let app_started = Rc::clone(&pending.shutdown);
    cx.on_window_closed(move |cx, _window_id| {
        if cx.windows().is_empty() && app_started.borrow().is_none() {
            exit_with_failure();
        }
    })
    .detach();

    let window = gpui_kit::open_window(window_options(cx), cx, move |window, cx| {
        window.set_window_title("Shale");
        let this_window = window.window_handle();
        let view_slot: Rc<RefCell<Option<Entity<DamagedDatabaseView>>>> = Rc::default();
        let start: DamagedDatabaseAction = Rc::new({
            let view_slot = Rc::clone(&view_slot);
            move |_, cx| {
                if let Some(view) = view_slot.borrow().clone() {
                    start_without_history(Rc::clone(&pending), view, this_window, cx);
                }
            }
        });
        let quit: DamagedDatabaseAction = Rc::new(|_, _| exit_with_failure());
        let view = cx.new(|_| DamagedDatabaseView::new(message, history, start, quit));
        *view_slot.borrow_mut() = Some(view.clone());
        // Closing the window ends the process, which must wait for file moves.
        let closing_view = view.clone();
        window.on_window_should_close(cx, move |_, cx| !closing_view.read(cx).is_working());
        view
    });
    cx.spawn(async move |_| {
        if let Err(err) = window.await {
            tracing::error!(error = %err, "failed to open the damaged database window");
            exit_with_failure();
        }
    })
    .detach();
}

fn start_without_history(
    pending: Rc<PendingStart>,
    view: Entity<DamagedDatabaseView>,
    question_window: AnyWindowHandle,
    cx: &mut App,
) {
    let config = pending.config.clone();
    let prepared = Arc::clone(&pending.prepared);
    let secrets: Arc<dyn SecretStore> = Arc::clone(&pending.deferred_secrets) as _;
    // Asked early, so that the answer is usually there when the first window opens.
    let startup_appearance = StartupAppearance::request();
    let instance = Arc::clone(&pending.instance);
    instance.set_starting();
    let resources = cx.background_executor().spawn(async move {
        prepare_startup_without_history(&config, &prepared, instance, secrets)
    });
    cx.spawn(async move |cx| {
        let open_targets = std::mem::take(&mut *pending.open_targets.borrow_mut());
        let started = resources.await.and_then(|resources| {
            PreparedApp::new(
                &pending.config,
                open_targets,
                resources,
                Arc::clone(&pending.deferred_secrets),
                startup_appearance,
                // The start waited for an answer, so its timing would say nothing.
                StartupTracer::disabled(),
            )
        });
        let app = match started {
            Ok(app) => app,
            Err(err) => {
                let message = format!("{err:#}");
                pending.diagnostics.record_startup_error(&message);
                pending.instance.set_asking_user();
                view.update(cx, |view, cx| view.show_failure(message, cx));
                return;
            }
        };
        let open_urls_rx = pending
            .open_urls_rx
            .borrow_mut()
            .take()
            .unwrap_or_else(|| mpsc::channel(1).1);
        *pending.shutdown.borrow_mut() = Some(Arc::clone(&app.shutdown));
        *pending.session.borrow_mut() = Some(Arc::clone(&app.session));
        cx.update(|cx| app.open_windows(cx, open_urls_rx));
        // The application quits when no window is left, so the main window has to
        // exist before this one closes.
        while cx.update(|cx| cx.windows().len()) < 2 {
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        }
        let _ = question_window.update(cx, |_, window, _| window.remove_window());
    })
    .detach();
}

/// Exits immediately. Nothing needs cleanup: no store or engine is running.
fn exit_with_failure() -> ! {
    std::process::exit(1)
}
