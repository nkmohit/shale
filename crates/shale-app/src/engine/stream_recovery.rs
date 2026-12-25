//! Settling an assistant message after its stream task panicked.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use shale_core::{CoreEvent, Message, MessageStatus};
use tokio::sync::Mutex as AsyncMutex;

use super::*;

/// Gives the message of a panicked stream task a final state.
///
/// The panic can hit at any point, including after the reply was saved and even
/// after it was announced as finished. `was_live` says whether the stream was still
/// registered, which means that no final event was sent for it yet. In that case
/// `message` holds the text received so far; otherwise it is the outdated copy from
/// the start of the stream.
///
/// A reply that already has a final status is never changed. That is decided by
/// [`Store::settle_interrupted_message`] in the same write, and the saved row, not
/// `message`, is then what the cache and the windows get.
pub(super) async fn recover_panicked_stream(
    state: &Arc<EngineState>,
    message: &mut Message,
    was_live: bool,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) {
    let conversation_id = message.conversation_id;
    let message_id = message.id;
    // The final state was already announced. If saving it failed, the retained
    // snapshot still has the whole reply and the next command writes it again.
    if !was_live
        && state
            .terminal_message(conversation_id, message_id)
            .is_some()
    {
        return;
    }

    // Held until the stream is finalized, so that a periodic flush cannot append
    // text to the row that this write already contains.
    let _persist_guard = persist_lock.lock().await;
    let is_discarded =
        || suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id);
    if is_discarded() {
        return;
    }

    message.status = MessageStatus::Error(STREAM_PANIC_ERROR.to_owned());
    let store = Arc::clone(&state.store);
    let interrupted = message.clone();
    let saved = tokio::task::spawn_blocking(move || {
        let settled_now = store.settle_interrupted_message(&interrupted)?;
        let row = store.get_message(interrupted.id)?;
        Ok::<_, shale_store::StoreError>((settled_now, row))
    })
    .await;
    let has_new_state = match saved {
        Ok(Ok((settled_now, row))) => {
            *message = row;
            settled_now || was_live
        }
        Ok(Err(shale_store::StoreError::NotFound { .. })) if is_discarded() => return,
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to persist interrupted message", err);
            was_live
        }
        Err(err) => {
            state.report_persistence_error("Interrupted message persistence task failed", err);
            was_live
        }
    };
    if !has_new_state {
        return;
    }
    let event = match &message.status {
        MessageStatus::Error(error) => CoreEvent::StreamError {
            conversation_id,
            message_id,
            error: error.clone(),
            error_kind: message.error_kind.clone(),
            usage: message.usage,
        },
        status => CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            usage: message.usage,
            latency: message.latency,
            pricing: message.pricing,
            status: status.clone(),
        },
    };
    state.finalize_stream_and_emit(conversation_id, message_id, suppress_events, message, event);
}
