//! Shows each toast of the engine in the window where it belongs.
//!
//! Engine events reach every window, so a toast shown on every event would appear once per
//! window. The engine therefore also sends its [`Notice`]s on a channel of their own. One
//! loop reads it and picks the windows, and it keeps running when a window closes.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{AnyWindowHandle, App, AsyncApp, Entity, WindowId};
use shale_app::cli::adjust_event_for_secret_status;
use shale_core::{CoreEvent, Notice, NoticeScope, NotificationLevel};
use shale_store::secrets::DeferredSecretStore;
use shale_ui::ShaleRootView;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::hotkey_router::HotkeyWindowRouter;

/// A notice that only one window shows, so that it would be lost with that window.
struct ShownOnce {
    window: WindowId,
    toast_id: u64,
    notice: Notice,
}

/// Cloning shares the same state. It is only touched on the GPUI main thread.
#[derive(Clone)]
pub(crate) struct NoticeRouter {
    windows: HotkeyWindowRouter,
    secrets: Arc<DeferredSecretStore>,
    shown_once: Rc<RefCell<Vec<ShownOnce>>>,
}

impl NoticeRouter {
    /// Creates the router for `windows` and starts watching for closed ones.
    pub(crate) fn new(
        windows: HotkeyWindowRouter,
        secrets: Arc<DeferredSecretStore>,
        cx: &mut App,
    ) -> Self {
        let router = Self {
            windows,
            secrets,
            shown_once: Rc::default(),
        };
        let on_closed = router.clone();
        cx.on_window_closed(move |cx, window| on_closed.hand_over_from(window, cx))
            .detach();
        router
    }

    /// Shows `notice` in every window it belongs to, or else in exactly one: the focused
    /// window, or the one that was active last.
    pub(crate) fn show(&self, notice: Notice, cx: &mut App) {
        let open = self.windows.open_windows(cx);
        let belongs: Vec<_> = if notice.only_when_hidden {
            if let NoticeScope::Conversation(id) = notice.scope {
                let visible: Vec<_> = open
                    .iter()
                    .filter(|(_, view)| view.read(cx).state().is_conversation_visible(id))
                    .collect();
                if !visible.is_empty() {
                    if notice.level == NotificationLevel::Error
                        && let Some((handle, view)) = visible.first()
                    {
                        let spoken = format!("{}: {}", notice.title, notice.message);
                        let _ = handle.update(cx, |_, _, cx| {
                            view.update(cx, |view, cx| {
                                view.state_mut().announce_error(spoken);
                                cx.notify();
                            });
                        });
                    }
                    return;
                }
                Vec::new()
            } else {
                let matched: Vec<_> = open
                    .iter()
                    .filter(|(_, view)| view.read(cx).state().notice_belongs_here(&notice))
                    .collect();
                if !matched.is_empty() {
                    return;
                }
                Vec::new()
            }
        } else {
            open.iter()
                .filter(|(_, view)| view.read(cx).state().notice_belongs_here(&notice))
                .collect()
        };
        let mut shown = Vec::new();
        for window in belongs {
            // A screen reader reads it once, from the window that comes first.
            shown.extend(self.show_in(window, &notice, !shown.is_empty(), cx));
        }
        match shown.as_slice() {
            [] => {
                for window in &open {
                    let named = name_conversation(&notice, window.1.read(cx).state());
                    if let Some((window_id, toast_id)) = self.show_in(window, &named, false, cx) {
                        if let NoticeScope::Conversation(id) = notice.scope
                            && notice.level == NotificationLevel::Error
                        {
                            window.1.update(cx, |view, _| {
                                view.state_mut().link_notice(toast_id, id);
                            });
                        }
                        self.remember(window_id, toast_id, notice);
                        return;
                    }
                }
                tracing::info!(title = %notice.title, "no open window to show a notice");
            }
            [(window, toast_id)] => self.remember(*window, *toast_id, notice),
            _ => {}
        }
    }

    /// Returns the window and the id of the toast, or `None` when the window is gone.
    fn show_in(
        &self,
        (handle, view): &(AnyWindowHandle, Entity<ShaleRootView>),
        notice: &Notice,
        announced_elsewhere: bool,
        cx: &mut App,
    ) -> Option<(WindowId, u64)> {
        let event = CoreEvent::Notification {
            level: notice.level,
            title: notice.title.clone(),
            message: notice.message.clone(),
        };
        let event = adjust_event_for_secret_status(event, self.secrets.try_status().as_ref());
        let toast_id = handle
            .update(cx, |_, window, cx| {
                view.update(cx, |view, cx| {
                    view.state_mut().toasts_announced_elsewhere = announced_elsewhere;
                    view.apply_core_event(event, window, cx);
                    view.state_mut().toasts_announced_elsewhere = false;
                    // A new, repeated or resolved toast always moves to the end.
                    view.state().notifications.last().map(|toast| toast.id)
                })
            })
            .ok()??;
        Some((handle.window_id(), toast_id))
    }

    fn remember(&self, window: WindowId, toast_id: u64, notice: Notice) {
        // A window shows at most a few toasts, so older entries are long gone from it.
        const KEPT: usize = 16;
        let mut shown_once = self.shown_once.borrow_mut();
        shown_once.retain(|shown| (shown.window, shown.toast_id) != (window, toast_id));
        if shown_once.len() >= KEPT {
            shown_once.remove(0);
        }
        shown_once.push(ShownOnce {
            window,
            toast_id,
            notice,
        });
    }

    /// Moves the notices that only the closed `window` still showed to another window.
    fn hand_over_from(&self, window: WindowId, cx: &mut App) {
        let mut lost = Vec::new();
        self.shown_once.borrow_mut().retain(|shown| {
            if shown.window != window {
                return true;
            }
            lost.push((shown.toast_id, shown.notice.clone()));
            false
        });
        if lost.is_empty() {
            return;
        }
        // GPUI drops the window, and with it the view, only after this callback, so its toasts
        // can still be read. If not, showing a notice twice is better than losing it.
        if let Some(view) = self.windows.view_of(window) {
            let toasts = &view.read(cx).state().notifications;
            lost.retain(|(id, _)| toasts.iter().any(|toast| toast.id == *id));
        }
        let router = self.clone();
        // Other windows cannot be updated until this one is completely closed.
        cx.defer(move |cx| {
            for (_, notice) in lost {
                router.show(notice, cx);
            }
        });
    }
}

/// Names the conversation in a notice for a window that shows another one.
fn name_conversation(notice: &Notice, state: &shale_ui::ShaleUiState) -> Notice {
    let mut notice = notice.clone();
    if let NoticeScope::Conversation(id) = notice.scope
        && let Some(conversation) = state.conversations.iter().find(|c| c.id == id)
    {
        notice.message = format!("In \"{}\": {}", conversation.title, notice.message);
    }
    notice
}

/// Shows the engine's notices until shutdown, which begins when the last window closes.
pub(crate) async fn run_notice_loop(
    router: NoticeRouter,
    mut notices: mpsc::Receiver<Notice>,
    ui_stop: CancellationToken,
    cx: &mut AsyncApp,
) {
    loop {
        let notice = tokio::select! {
            biased;
            () = ui_stop.cancelled() => break,
            notice = notices.recv() => match notice {
                Some(notice) => notice,
                None => break,
            },
        };
        cx.update(|cx| router.show(notice, cx));
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::{AppContext as _, TestAppContext, WindowOptions};
    use shale_core::{
        Conversation, ConversationId, ConversationTree, NotificationLevel, SecretStore,
    };
    use shale_store::secrets::MemorySecretStore;
    use shale_ui::ShaleUiState;

    use super::*;

    type OpenWindow = (AnyWindowHandle, Entity<ShaleRootView>);

    struct Harness {
        windows: HotkeyWindowRouter,
        router: NoticeRouter,
    }

    impl Harness {
        fn new(cx: &mut TestAppContext) -> Self {
            let secrets = DeferredSecretStore::from_probe_fn(Duration::from_secs(5), || {
                Ok(Arc::new(MemorySecretStore::new()) as Arc<dyn SecretStore>)
            });
            let windows = HotkeyWindowRouter::default();
            let router = cx.update(|cx| {
                gpui_kit::init(cx);
                NoticeRouter::new(windows.clone(), secrets, cx)
            });
            Self { windows, router }
        }

        /// Opens a window that shows `conversation`, set up like the app's own windows.
        fn open(&self, conversation: Option<&Conversation>, cx: &mut TestAppContext) -> OpenWindow {
            let mut state = ShaleUiState::default();
            state.multi_window_scoped = true;
            state.notices_shown_by_app = true;
            state.active_tree = conversation.cloned().map(ConversationTree::new);
            let before = cx.update(|cx| cx.windows());
            let windows = self.windows.clone();
            let task = cx.update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
                    let view =
                        cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
                    windows.register(&view, window, cx);
                    view
                })
            });
            task.detach();
            cx.run_until_parked();
            cx.update(|cx| self.windows.open_windows(cx))
                .into_iter()
                .find(|(handle, _)| !before.contains(handle))
                .expect("a new window")
        }

        fn show(&self, scope: NoticeScope, title: &str, cx: &mut TestAppContext) {
            let notice = Notice {
                scope,
                level: NotificationLevel::Error,
                title: title.into(),
                message: "429 rate limited".into(),
                only_when_hidden: false,
            };
            cx.update(|cx| self.router.show(notice, cx));
            cx.run_until_parked();
        }
    }

    fn toasts(window: &OpenWindow, cx: &mut TestAppContext) -> Vec<(String, String)> {
        cx.update(|cx| {
            let toasts = &window.1.read(cx).state().notifications;
            toasts
                .iter()
                .map(|t| (t.title.clone(), t.message.clone()))
                .collect()
        })
    }

    fn titles(window: &OpenWindow, cx: &mut TestAppContext) -> Vec<String> {
        toasts(window, cx).into_iter().map(|(t, _)| t).collect()
    }

    fn close(window: &OpenWindow, cx: &mut TestAppContext) {
        cx.update_window(window.0, |_, window, _| window.remove_window())
            .expect("window is open");
        cx.run_until_parked();
    }

    #[gpui::test]
    fn conversation_notice_goes_to_the_windows_that_show_it(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
        let trip = Conversation::new("Trip");
        let first = harness.open(Some(&trip), cx);
        let second = harness.open(Some(&trip), cx);
        let other = harness.open(Some(&Conversation::new("Other")), cx);

        harness.show(NoticeScope::Conversation(trip.id), "Stream error", cx);
        assert_eq!(titles(&first, cx), ["Stream error"]);
        assert_eq!(titles(&second, cx), ["Stream error"]);
        assert!(titles(&other, cx).is_empty());
    }

    #[gpui::test]
    fn notice_that_belongs_to_no_window_is_shown_once(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
        let closed_chat = ConversationId::new();
        let first = harness.open(None, cx);
        let second = harness.open(None, cx);
        for window in [&first, &second] {
            cx.update(|cx| {
                window.1.update(cx, |view, _| {
                    let mut chat = Conversation::new("Trip");
                    chat.id = closed_chat;
                    view.state_mut()
                        .conversations
                        .push(shale_core::ConversationSummary {
                            id: chat.id,
                            title: chat.title,
                            folder_id: None,
                            pinned: false,
                            archived: false,
                            tags: Vec::new(),
                            preset_id: None,
                            created_at: chat.created_at,
                            updated_at: chat.updated_at,
                            message_count: 0,
                            preview: None,
                        });
                });
            });
        }

        harness.show(NoticeScope::App, "Import Complete", cx);
        harness.show(NoticeScope::Conversation(closed_chat), "Stream error", cx);
        let mut shown = toasts(&first, cx);
        shown.extend(toasts(&second, cx));
        assert_eq!(
            shown,
            [
                ("Import Complete".into(), "429 rate limited".into()),
                (
                    "Stream error".into(),
                    "In \"Trip\": 429 rate limited".into()
                ),
            ]
        );
    }

    #[gpui::test]
    fn window_notice_goes_to_that_window_or_to_another_once_it_is_closed(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
        let first = harness.open(None, cx);
        let second = harness.open(None, cx);
        let first_id = cx.update(|cx| first.1.read(cx).state().window_id);

        harness.show(NoticeScope::Window(first_id), "Arena Error", cx);
        assert_eq!(titles(&first, cx), ["Arena Error"]);
        assert!(titles(&second, cx).is_empty());

        // Dismissed there, so it must not come back elsewhere.
        cx.update(|cx| {
            first.1.update(cx, |view, _| {
                let id = view.state().notifications[0].id;
                let _ = view.state_mut().dismiss_notification(id);
            });
        });
        harness.show(NoticeScope::Window(first_id), "Still visible", cx);
        close(&first, cx);
        assert_eq!(titles(&second, cx), ["Still visible"]);

        harness.show(NoticeScope::Window(first_id), "Too late", cx);
        assert_eq!(titles(&second, cx), ["Still visible", "Too late"]);
    }

    fn show_only_when_hidden(harness: &Harness, id: ConversationId, cx: &mut TestAppContext) {
        let notice = Notice {
            scope: NoticeScope::Conversation(id),
            level: NotificationLevel::Error,
            title: "Stream error".into(),
            message: "429 rate limited".into(),
            only_when_hidden: true,
        };
        cx.update(|cx| harness.router.show(notice, cx));
        cx.run_until_parked();
    }

    fn push_conversation_summary(
        window: &OpenWindow,
        chat: &Conversation,
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            window.1.update(cx, |view, _| {
                view.state_mut()
                    .conversations
                    .push(shale_core::ConversationSummary {
                        id: chat.id,
                        title: chat.title.clone(),
                        folder_id: None,
                        pinned: false,
                        archived: false,
                        tags: Vec::new(),
                        preset_id: None,
                        created_at: chat.created_at,
                        updated_at: chat.updated_at,
                        message_count: 0,
                        preview: None,
                    });
            });
        });
    }

    #[gpui::test]
    fn only_when_hidden_conversation_notice_respects_window_mode(cx: &mut TestAppContext) {
        let harness = Harness::new(cx);
        let trip = Conversation::new("Trip");
        let window = harness.open(Some(&trip), cx);
        push_conversation_summary(&window, &trip, cx);

        // Visible in Chat: inline banner shows the error, so suppress the toast.
        show_only_when_hidden(&harness, trip.id, cx);
        assert!(titles(&window, cx).is_empty());

        // Hidden behind Arena or Settings: deliver toast naming the conversation.
        for mode in [shale_ui::AppMode::Arena, shale_ui::AppMode::Settings] {
            cx.update(|cx| {
                window.1.update(cx, |view, _| {
                    view.state_mut().mode = mode;
                    view.state_mut().notifications.clear();
                });
            });
            show_only_when_hidden(&harness, trip.id, cx);
            assert_eq!(
                toasts(&window, cx),
                [(
                    "Stream error".into(),
                    "In \"Trip\": 429 rate limited".into()
                )],
                "mode {mode:?} must deliver toast when active conversation is hidden"
            );
        }

        // Multi-window: one window shows Chat for Trip while another is in Settings -> suppress.
        let chat_window = harness.open(Some(&trip), cx);
        cx.update(|cx| {
            window.1.update(cx, |view, _| {
                view.state_mut().mode = shale_ui::AppMode::Settings;
                view.state_mut().notifications.clear();
            });
        });
        show_only_when_hidden(&harness, trip.id, cx);
        assert!(titles(&chat_window, cx).is_empty());
        assert!(titles(&window, cx).is_empty());
    }
}
