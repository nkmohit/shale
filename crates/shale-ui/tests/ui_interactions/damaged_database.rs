use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use shale_ui::{DamagedDatabaseAction, DamagedDatabaseView, DamagedHistory};

use super::*;

fn counting_action(counter: &Arc<AtomicUsize>) -> DamagedDatabaseAction {
    let counter = Arc::clone(counter);
    Rc::new(move |_, _| {
        counter.fetch_add(1, Ordering::SeqCst);
    })
}

#[gpui_kit::test]
fn damaged_database_window_starts_without_history_only_when_asked(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let started = Arc::new(AtomicUsize::new(0));
    let quit = Arc::new(AtomicUsize::new(0));
    let mut content = None;
    let handle = cx.open_window(size(px(560.), px(320.)), |window, cx| {
        let view = cx.new(|_| {
            DamagedDatabaseView::new(
                "database is damaged",
                DamagedHistory::PartlyReadable,
                counting_action(&started),
                counting_action(&quit),
            )
        });
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("view was built");

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let message = |window: &mut gpui_kit::Window| {
            window
                .find("damaged-database-message")
                .label()
                .expect("text is accessible")
                .to_string()
        };
        assert_eq!(message(window), "database is damaged");
        assert_eq!(
            window.find("damaged-database-start").label().as_deref(),
            Some("Continue with recovered chats")
        );
        assert_eq!(started.load(Ordering::SeqCst), 0);

        window.click("damaged-database-quit", cx);
        assert_eq!(quit.load(Ordering::SeqCst), 1);
        assert_eq!(started.load(Ordering::SeqCst), 0);

        window.click("damaged-database-start", cx);
        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert!(view.read(cx).is_working());

        view.update(cx, |view, cx| view.show_failure("disk is full", cx));
        window.render_frame(cx);
        assert_eq!(message(window), "disk is full");
        window.click("damaged-database-start", cx);
        assert_eq!(started.load(Ordering::SeqCst), 2, "the user can try again");
    })
    .unwrap();
}
