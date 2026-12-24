//! Window that asks what to do when not all of the chat history of a damaged
//! database could be recovered, and continues into the normal application if the user agrees.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Entity, WindowBounds, WindowOptions, px, size,
};
use shale_app::CliConfig;
use shale_app::cli::{DamagedDatabaseError, open_store_accepting_history_loss};
use shale_core::SecretStore;
use shale_store::secrets::DeferredSecretStore;
use shale_ui::{DamagedDatabaseAction, DamagedDatabaseView, DamagedHistory};

use crate::app_lifecycle::ShutdownCoordinator;
use crate::window_bridge::with_app_id;
use crate::{PreparedApp, init_ui};

/// Everything needed to start the application after the user agreed.
struct PendingStart {
    config: CliConfig,
    db_path: PathBuf,
    deferred_secrets: Arc<DeferredSecretStore>,
    /// Set once the application runs, so that `run` can wait for its shutdown.
    shutdown: Rc<RefCell<Option<Arc<ShutdownCoordinator>>>>,
}

/// Asks the user and runs the application. Quitting instead ends the process with
/// a failure status, because the requested database was not opened.
pub(crate) fn run(
    damaged: DamagedDatabaseError,
    config: CliConfig,
    db_path: PathBuf,
    deferred_secrets: Arc<DeferredSecretStore>,
) -> anyhow::Result<()> {
    if !display_available() {
        return Err(damaged.into());
    }
    let shutdown = Rc::new(RefCell::new(None));
    let pending = Rc::new(PendingStart {
        config,
        db_path,
        deferred_secrets,
        shutdown: Rc::clone(&shutdown),
    });
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            init_ui(cx);
            open_question_window(&damaged, pending, cx);
            cx.activate(true);
        });
    let started = shutdown.borrow_mut().take();
    if let Some(shutdown) = started {
        shutdown.shutdown_and_wait();
    }
    Ok(())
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
    let db_path = pending.db_path.clone();
    let secrets: Arc<dyn SecretStore> = Arc::clone(&pending.deferred_secrets) as _;
    let open_store = cx
        .background_executor()
        .spawn(async move { open_store_accepting_history_loss(&db_path, secrets) });
    cx.spawn(async move |cx| {
        let started = open_store.await.and_then(|opened| {
            PreparedApp::new(
                &pending.config,
                pending.db_path.clone(),
                opened,
                Arc::clone(&pending.deferred_secrets),
            )
        });
        let app = match started {
            Ok(app) => app,
            Err(err) => {
                tracing::error!(error = %err, "could not start with a new database");
                view.update(cx, |view, cx| view.show_failure(err.to_string(), cx));
                return;
            }
        };
        *pending.shutdown.borrow_mut() = Some(Arc::clone(&app.shutdown));
        cx.update(|cx| app.open_windows(cx));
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

/// Without a display server GPUI runs headless on Linux, where the question would
/// be invisible and the process would wait forever.
fn display_available() -> bool {
    if cfg!(target_os = "linux") {
        ["WAYLAND_DISPLAY", "DISPLAY"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
    } else {
        true
    }
}
