use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use shale_ui::{StartupErrorAction, StartupErrorView};

use super::*;

fn counting_action(counter: &Arc<AtomicUsize>) -> StartupErrorAction {
    let counter = Arc::clone(counter);
    Rc::new(move |_, _| {
        counter.fetch_add(1, Ordering::SeqCst);
    })
}

fn mount(
    cx: &mut TestAppContext,
    log_path: Option<&Path>,
    open_folder: Option<StartupErrorAction>,
    quit: StartupErrorAction,
) -> WindowHandle<Root> {
    cx.update(gpui_kit::init);
    cx.open_window(size(px(560.), px(320.)), |window, cx| {
        let view = cx
            .new(|_| StartupErrorView::new("database uses schema v9", log_path, open_folder, quit));
        Root::new(view, window, cx)
    })
}

#[gpui_kit::test]
fn startup_error_window_explains_the_error_and_runs_its_actions(cx: &mut TestAppContext) {
    let opened = Arc::new(AtomicUsize::new(0));
    let quit = Arc::new(AtomicUsize::new(0));
    let handle = mount(
        cx,
        Some(Path::new("shale.log")),
        Some(counting_action(&opened)),
        counting_action(&quit),
    );

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let label = |window: &mut gpui_kit::Window, id: &'static str| {
            window
                .find(id)
                .label()
                .expect("text is accessible")
                .to_string()
        };
        assert_eq!(
            label(window, "startup-error-message"),
            "database uses schema v9"
        );
        assert!(label(window, "startup-error-log-path").contains("shale.log"));

        window.click("startup-error-open-folder", cx);
        assert_eq!(opened.load(Ordering::SeqCst), 1);
        assert_eq!(
            quit.load(Ordering::SeqCst),
            0,
            "opening the folder keeps the window"
        );
        window.click("startup-error-quit", cx);
        assert_eq!(quit.load(Ordering::SeqCst), 1);
    })
    .unwrap();
}

#[gpui_kit::test]
fn startup_error_window_hides_actions_it_cannot_offer(cx: &mut TestAppContext) {
    let quit = Arc::new(AtomicUsize::new(0));
    let handle = mount(cx, None, None, counting_action(&quit));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("startup-error-open-folder").is_none());
        assert!(window.try_find("startup-error-log-path").is_none());
        assert!(window.try_find("startup-error-quit").is_some());
    })
    .unwrap();
}
