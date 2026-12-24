//! What is left of a reply or an Arena column when its task panics.

use std::sync::atomic::AtomicBool;

use shale_core::{Conversation, Message, MessageId, MessageStatus, ModelParams, TokenUsage};
use tokio::sync::{Mutex as AsyncMutex, watch};

use super::streaming::{ActiveStreamGuard, StreamRun};
use super::tests::test_engine_state;
use super::*;

const FULL_REPLY: &str = "The whole answer.";
const REPLY_START: &str = "The whole";

/// A registered stream whose task the test drives up to the point where it panics.
struct StreamUnderTest {
    state: Arc<EngineState>,
    events: CoreEventReceiver,
    conversation_id: ConversationId,
    message_id: MessageId,
    run: StreamRun,
    initial_message: Message,
    done_tx: watch::Sender<bool>,
    suppress_events: Arc<AtomicBool>,
    persist_lock: Arc<AsyncMutex<()>>,
}

impl StreamUnderTest {
    fn start() -> Self {
        let (state, events) = test_engine_state();
        let conversation = Conversation::new("Stream panic");
        let conversation_id = conversation.id;
        state
            .store
            .create_conversation(&conversation)
            .expect("create conversation");
        let initial_message = Message::assistant(
            conversation_id,
            None,
            ProviderKind::OpenAiCompatible,
            "mock-model",
            "",
            MessageStatus::Streaming,
        );
        let message_id = initial_message.id;
        state
            .store
            .insert_message(&initial_message)
            .expect("insert assistant message");
        // Use the stored form, whose timestamp has the precision of the database.
        let initial_message = state.store.get_message(message_id).expect("load message");
        state.cache_tree(state.store.load_tree(conversation_id).expect("load tree"));

        let (done_tx, _) = watch::channel(false);
        let suppress_events = Arc::new(AtomicBool::new(false));
        let persist_lock = Arc::new(AsyncMutex::new(()));
        let run = state.register_conversation_stream(
            conversation_id,
            &initial_message,
            CancellationToken::new(),
            done_tx.clone(),
            Arc::clone(&suppress_events),
            Arc::clone(&persist_lock),
        );
        Self {
            state,
            events,
            conversation_id,
            message_id,
            run,
            initial_message,
            done_tx,
            suppress_events,
            persist_lock,
        }
    }

    fn receive(&self, text: &str) {
        assert!(self.state.record_stream_delta_and_emit(
            self.conversation_id,
            self.message_id,
            text.to_owned(),
            None,
        ));
    }

    /// Writes the text received so far to SQLite, as the periodic flush does.
    async fn checkpoint(&self) {
        self.state.flush_dirty_active_streams().await;
    }

    fn finished_message(&self) -> Message {
        let mut message = self.initial_message.clone();
        message.content = FULL_REPLY.to_owned();
        message.reasoning = Some("Some reasoning.".to_owned());
        message.usage = Some(TokenUsage {
            input_tokens: 7,
            output_tokens: 5,
            ..TokenUsage::default()
        });
        message.status = MessageStatus::Complete;
        message
    }

    fn save(&self, message: &Message) {
        self.state
            .store
            .update_message(message)
            .expect("final save");
    }

    fn announce_finished(&self, message: &Message) {
        assert!(self.state.finalize_stream_and_emit(
            self.conversation_id,
            self.message_id,
            &self.suppress_events,
            message,
            CoreEvent::StreamFinished {
                conversation_id: self.conversation_id,
                message_id: self.message_id,
                usage: message.usage,
                latency: message.latency,
                pricing: message.pricing,
                status: message.status.clone(),
            },
        ));
    }

    /// Panics in a task that owns the stream guard and waits for the recovery.
    /// Returns the final events that the recovery itself sent.
    async fn panic_and_recover(&mut self) -> Vec<CoreEvent> {
        while self.events.try_recv().is_ok() {}
        let guard = ActiveStreamGuard {
            state: Arc::clone(&self.state),
            conversation_id: self.conversation_id,
            run: self.run,
            done_tx: self.done_tx.clone(),
            initial_message: self.initial_message.clone(),
            suppress_events: Arc::clone(&self.suppress_events),
            persist_lock: Arc::clone(&self.persist_lock),
        };
        let mut done_rx = self.done_tx.subscribe();
        let joined = tokio::spawn(async move {
            let _guard = guard;
            std::panic::resume_unwind(Box::new("parser bug"));
        })
        .await;
        assert!(joined.is_err_and(|err| err.is_panic()));
        tokio::time::timeout(Duration::from_secs(10), done_rx.wait_for(|done| *done))
            .await
            .expect("recovery finishes in time")
            .expect("waiting commands are released");
        assert!(
            self.state
                .streams
                .lock()
                .expect("lock streams")
                .active
                .is_empty()
        );

        let mut final_events = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            if matches!(
                event,
                CoreEvent::StreamError { .. } | CoreEvent::StreamFinished { .. }
            ) {
                final_events.push(event);
            }
        }
        final_events
    }

    /// The message in SQLite, after checking that the cached copy is the same.
    fn saved_message(&self) -> Message {
        let saved = self
            .state
            .store
            .get_message(self.message_id)
            .expect("message is stored");
        let cached = self
            .state
            .cached_tree_clone(self.conversation_id)
            .expect("tree is cached");
        assert_eq!(cached.get(self.message_id), Some(&saved));
        saved
    }

    fn assert_interrupted_with(&self, events: &[CoreEvent], content: &str) {
        assert!(
            matches!(
                events,
                [CoreEvent::StreamError { message_id, error, .. }]
                    if *message_id == self.message_id && error == STREAM_PANIC_ERROR
            ),
            "{events:?}"
        );
        let saved = self.saved_message();
        assert_eq!(saved.content, content);
        assert_eq!(
            saved.status,
            MessageStatus::Error(STREAM_PANIC_ERROR.to_owned())
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panic_before_the_first_token_ends_the_reply_with_an_error() {
    let mut stream = StreamUnderTest::start();
    let events = stream.panic_and_recover().await;
    stream.assert_interrupted_with(&events, "");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panic_in_the_middle_keeps_saved_and_unsaved_text() {
    let mut stream = StreamUnderTest::start();
    stream.receive("The ");
    stream.checkpoint().await;
    stream.receive("whole");
    let events = stream.panic_and_recover().await;
    stream.assert_interrupted_with(&events, REPLY_START);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panic_after_the_last_token_keeps_the_whole_text() {
    let mut stream = StreamUnderTest::start();
    stream.receive(REPLY_START);
    stream.checkpoint().await;
    stream.receive(" answer.");
    let events = stream.panic_and_recover().await;
    stream.assert_interrupted_with(&events, FULL_REPLY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panic_between_the_final_save_and_its_event_reports_the_finished_reply() {
    let mut stream = StreamUnderTest::start();
    stream.receive(FULL_REPLY);
    let finished = stream.finished_message();
    stream.save(&finished);

    let events = stream.panic_and_recover().await;
    assert!(
        matches!(
            events.as_slice(),
            [CoreEvent::StreamFinished { status: MessageStatus::Complete, usage, .. }]
                if *usage == finished.usage
        ),
        "{events:?}"
    );
    let saved = stream.saved_message();
    assert_eq!(saved.content, FULL_REPLY);
    assert_eq!(saved.reasoning, finished.reasoning);
    assert_eq!(saved.usage, finished.usage);
    assert_eq!(saved.status, MessageStatus::Complete);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panic_after_a_finished_or_cancelled_reply_changes_nothing() {
    for status in [MessageStatus::Complete, MessageStatus::Cancelled] {
        let mut stream = StreamUnderTest::start();
        stream.receive(FULL_REPLY);
        let mut finished = stream.finished_message();
        finished.status = status;
        stream.save(&finished);
        stream.announce_finished(&finished);
        let before = stream.saved_message();

        let events = stream.panic_and_recover().await;
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(stream.saved_message(), before);

        // The database check must hold on its own, because the in-memory record
        // of finished replies is limited and is cleared at shutdown.
        stream
            .state
            .streams
            .lock()
            .expect("lock streams")
            .last_terminal
            .clear();
        let events = stream.panic_and_recover().await;
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(stream.saved_message(), before);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panic_after_a_drain_timeout_keeps_the_text_already_saved() {
    let mut stream = StreamUnderTest::start();
    stream.receive(REPLY_START);
    stream.checkpoint().await;
    // A command that waited too long for this stream drops its registry entry.
    stream
        .state
        .remove_active_stream(stream.conversation_id, stream.run);
    let events = stream.panic_and_recover().await;
    stream.assert_interrupted_with(&events, REPLY_START);
}

/// Waits for the first event accepted by `matches`.
async fn next_event(
    events: &mut CoreEventReceiver,
    matches: impl Fn(&CoreEvent) -> bool,
) -> CoreEvent {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = events.recv().await.expect("event channel open");
            if matches(&event) {
                return event;
            }
        }
    })
    .await
    .expect("expected event before timeout")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panicking_arena_column_finishes_with_an_error() {
    let (state, mut event_rx) = test_engine_state();
    let session = shale_core::ArenaSession::new(
        "Compare",
        vec![shale_core::ArenaColumn::new(
            ProviderKind::OpenAiCompatible,
            "mock-model",
            ModelParams::default(),
        )],
    )
    .expect("arena session");
    let session_id = session.id;
    arena::register_test_run(&state, session);

    let task_state = Arc::clone(&state);
    let joined = tokio::spawn(async move {
        let _guard = arena::ArenaColumnGuard::new(task_state, session_id, 0);
        std::panic::resume_unwind(Box::new("parser bug"));
    })
    .await;
    assert!(joined.is_err_and(|err| err.is_panic()));

    let event = next_event(&mut event_rx, |e| {
        matches!(e, CoreEvent::ArenaColumnFinished { .. })
    })
    .await;
    assert!(matches!(
        event,
        CoreEvent::ArenaColumnFinished {
            column_index: 0,
            status: MessageStatus::Error(_),
            ..
        }
    ));
    assert!(state.active_arenas.lock().expect("lock arenas").is_empty());
}
