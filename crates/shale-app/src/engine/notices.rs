//! Routes the engine's toasts to the app, together with what each one is about.
//!
//! [`CoreEvent`]s reach every window, but a toast should appear only where it belongs.
//! [`EngineState::emit`] therefore also puts every [`shale_core::Notice`] on a channel of its own, which
//! the app reads once for all windows.

use std::future::Future;

use shale_core::{ConversationId, CoreEvent, NoticeScope, NotificationLevel};

use super::EngineState;

tokio::task_local! {
    /// What the current task works on, for notices that do not say it themselves.
    static NOTICE_SCOPE: NoticeScope;
}

/// Runs `work` so that its notices are about `scope`.
///
/// Tasks that `work` spawns do not inherit the scope and need their own.
pub(super) fn with_notice_scope<F: Future>(
    scope: NoticeScope,
    work: F,
) -> impl Future<Output = F::Output> {
    NOTICE_SCOPE.scope(scope, work)
}

impl EngineState {
    /// Queues work on the replies of `conversation_id`, whose notices belong to that chat.
    pub(super) fn enqueue_reply_task<F>(&self, conversation_id: ConversationId, work: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.enqueue_conversation_task(
            conversation_id,
            with_notice_scope(NoticeScope::Conversation(conversation_id), work),
        );
    }

    /// Like [`EngineState::notify`], for a notice about the whole app that comes up while
    /// working on something else.
    pub(super) fn notify_app(
        &self,
        level: NotificationLevel,
        title: impl Into<String>,
        message: impl Into<String>,
    ) {
        NOTICE_SCOPE.sync_scope(NoticeScope::App, || self.notify(level, title, message));
    }

    /// Passes on the notice that `event` asks for, if any.
    pub(super) fn forward_notice(&self, event: &CoreEvent) {
        let Some(mut notice) = event.notice() else {
            return;
        };
        if notice.scope == NoticeScope::App
            && let Ok(scope) = NOTICE_SCOPE.try_with(|scope| *scope)
        {
            notice.scope = scope;
        }
        // Fails only when nobody listens any more, as in tests that dropped the engine handle.
        let _ = self.notice_tx.send(notice);
    }
}

#[cfg(test)]
mod tests {
    use shale_core::WindowId;

    use super::super::tests::test_engine_state_with_notices;
    use super::*;

    #[tokio::test]
    async fn notices_carry_the_scope_of_the_work_that_caused_them() {
        let (state, _events, mut notices) = test_engine_state_with_notices();
        let conversation = NoticeScope::Conversation(ConversationId::new());
        let window = NoticeScope::Window(WindowId::new());

        state.notify(NotificationLevel::Info, "A", "");
        with_notice_scope(conversation, async {
            tokio::task::yield_now().await;
            state.report_persistence_error("B", "disk full");
            state.notify_app(NotificationLevel::Warning, "Budget", "");
        })
        .await;
        with_notice_scope(window, async {
            // An event that names its conversation keeps it.
            let NoticeScope::Conversation(conversation_id) = conversation else {
                unreachable!()
            };
            state.emit(CoreEvent::StreamError {
                conversation_id,
                message_id: shale_core::MessageId::new(),
                error: "429".into(),
            });
            state.notify(NotificationLevel::Info, "D", "");
        })
        .await;

        let scopes: Vec<_> = std::iter::from_fn(|| notices.try_recv().ok())
            .map(|notice| notice.scope)
            .collect();
        assert_eq!(
            scopes,
            [
                NoticeScope::App,
                conversation,
                NoticeScope::App,
                conversation,
                window
            ]
        );
    }
}
