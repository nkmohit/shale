//! Measures the heap that waiting [`CoreEvent`]s take while a window reads nothing.
//!
//! This file holds a single test because it counts every allocation of the process.
//! Run it with `--nocapture` to see the numbers.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use shale_app::event_channel::{CORE_EVENT_QUEUE_CAPACITY, core_event_channel};
use shale_core::{ArenaSessionId, ConversationId, CoreEvent, MessageId, NotificationLevel};
use tokio::sync::mpsc;

struct CountingAllocator;

static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is passed to the system allocator unchanged.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller keeps the contract of `alloc`, which is the same here.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        ALLOCATED.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` came from `System.alloc` with this layout, as the caller promises.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Heap bytes that are still held after `send_all` has queued its events.
fn held_by(send_all: impl FnOnce()) -> usize {
    let before = ALLOCATED.load(Ordering::Relaxed);
    send_all();
    ALLOCATED.load(Ordering::Relaxed).saturating_sub(before)
}

/// Ten minutes of one chat and four Arena columns, each at 80 tokens per second.
fn ten_minutes_of_text(mut send: impl FnMut(CoreEvent)) -> usize {
    const TOKEN: &str = " token";
    let (conversation_id, message_id) = (ConversationId::new(), MessageId::new());
    let session_id = ArenaSessionId::new();
    let tokens = 10 * 60 * 80;
    for _ in 0..tokens {
        send(CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta: TOKEN.into(),
            reasoning_delta: None,
        });
        for column_index in 0..4 {
            send(CoreEvent::ArenaDelta {
                session_id,
                column_index,
                text_delta: TOKEN.into(),
                reasoning_delta: None,
            });
        }
    }
    tokens * 5 * TOKEN.len()
}

fn progress_messages(count: usize, mut send: impl FnMut(CoreEvent)) {
    for i in 0..count {
        send(CoreEvent::Notification {
            level: NotificationLevel::Info,
            title: "Importing".into(),
            message: format!("{i:0>100}"),
        });
    }
}

#[test]
fn waiting_events_take_bounded_memory() {
    let mib = |bytes: usize| bytes as f64 / (1024.0 * 1024.0);

    // What Shale used before issue #292: one queue entry for every event.
    let (old_tx, old_rx) = mpsc::unbounded_channel();
    let mut text_bytes = 0;
    let old = held_by(|| {
        text_bytes = ten_minutes_of_text(|event| old_tx.send(event).expect("receiver lives"));
    });
    drop(old_rx);

    let (tx, rx) = core_event_channel();
    let new = held_by(|| {
        ten_minutes_of_text(|event| assert!(tx.send(event)));
    });
    assert_eq!(rx.len(), 5, "one entry for each reply");
    drop(rx);

    let (tx, rx) = core_event_channel();
    let full = held_by(|| {
        progress_messages(CORE_EVENT_QUEUE_CAPACITY, |event| assert!(tx.send(event)));
    });
    let flooded = full
        + held_by(|| {
            progress_messages(50 * CORE_EVENT_QUEUE_CAPACITY, |event| {
                assert!(tx.send(event));
            });
        });
    assert_eq!(rx.len(), CORE_EVENT_QUEUE_CAPACITY);

    println!(
        "size of an event: {} bytes; 10 minutes of text ({:.2} MiB): old {:.1} MiB, new {:.2} MiB; \
         full queue {:.2} MiB, after 50 times as many events {:.2} MiB",
        size_of::<CoreEvent>(),
        mib(text_bytes),
        mib(old),
        mib(new),
        mib(full),
        mib(flooded),
    );
    // A growing string reserves up to twice its length.
    assert!(new <= 2 * text_bytes + 64 * 1024, "{new} bytes");
    assert!(old > 20 * new, "old {old} bytes, new {new} bytes");
    assert!(flooded <= full + full / 10, "{full} then {flooded} bytes");
}
