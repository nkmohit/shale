//! GPUI window that presents a fatal startup error.

use std::rc::Rc;

use gpui_kit::{AppContext as _, WindowBounds, WindowOptions, px, size};
use shale_app::startup::{StartupErrorPresenter, StartupErrorReport};
use shale_app::{APP_ID, APP_NAME};
use shale_ui::{StartupErrorAction, StartupErrorView, apply_shale_dark};

use crate::window_bridge::with_app_id;

/// Presents startup errors in a small window with its own GPUI event loop.
///
/// Startup errors happen before the main GPUI application starts, so this can
/// own the event loop. On macOS that loop ends the process itself.
pub(crate) struct WindowStartupErrorPresenter;

impl StartupErrorPresenter for WindowStartupErrorPresenter {
    fn present(&self, report: &StartupErrorReport) {
        if !display_available() {
            return;
        }
        let report = report.clone();
        gpui_kit::application()
            .with_assets(gpui_kit::assets::Assets)
            .run(move |cx| {
                // GPUI requires the process identity to be set before any window opens.
                cx.set_app_identity(APP_ID, APP_NAME);
                gpui_kit::init(cx);
                apply_shale_dark(cx);
                // `App::quit` would end the process with status 0 on macOS, which
                // would hide the failure from scripts.
                cx.on_window_closed(|cx, _window_id| {
                    if cx.windows().is_empty() {
                        exit_with_failure();
                    }
                })
                .detach();

                let options = with_app_id(WindowOptions {
                    window_bounds: Some(WindowBounds::centered(None, size(px(560.), px(320.)), cx)),
                    window_min_size: Some(size(px(420.), px(240.))),
                    ..Default::default()
                });
                let window = gpui_kit::open_window(options, cx, move |window, cx| {
                    window.set_window_title("Shale");
                    let open_folder = report.data_folder.map(|folder| -> StartupErrorAction {
                        Rc::new(move |_, cx| cx.open_with_system(&folder))
                    });
                    let quit: StartupErrorAction = Rc::new(|_, _| exit_with_failure());
                    cx.new(|_| {
                        StartupErrorView::new(
                            report.message,
                            report.log_path.as_deref(),
                            open_folder,
                            quit,
                        )
                    })
                });
                cx.spawn(async move |_| {
                    if let Err(err) = window.await {
                        tracing::error!(error = %err, "failed to open the startup error window");
                        exit_with_failure();
                    }
                })
                .detach();
                cx.activate(true);
            });
    }
}

/// Exits immediately. Nothing needs cleanup: no store or engine is running and
/// log lines are written unbuffered.
fn exit_with_failure() -> ! {
    std::process::exit(1)
}

/// Without a display server GPUI runs headless on Linux, where the window would
/// be invisible and the process would wait forever.
pub(crate) fn display_available() -> bool {
    if cfg!(target_os = "linux") {
        ["WAYLAND_DISPLAY", "DISPLAY"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
    } else {
        true
    }
}
