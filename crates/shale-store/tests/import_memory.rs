//! Measures how much memory an import of each supported format needs at its peak.
//!
//! A counting allocator replaces the global one, so this file is a test binary of its own
//! with a single test. It counts Rust allocations only: SQLite allocates through C, and its
//! memory depends on the database, not on how the file is parsed. There are no time limits.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Map, Value, json};
use shale_core::{Conversation, ConversationTree, Message};
use shale_store::{
    ImportOptions, ImportSourceFormat, MemorySecretStore, Store, export_conversation_json,
};

struct CountingAllocator;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

fn add_live(bytes: usize) {
    let live = LIVE_BYTES.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every call is passed on to `System` unchanged; the counters never affect it.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        add_live(layout.size());
        // SAFETY: the caller upholds the contract of `alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller upholds the contract of `dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        add_live(new_size);
        // SAFETY: the caller upholds the contract of `realloc`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Runs `work` and returns its result with the most memory it held at any moment.
fn measure_peak<T>(work: impl FnOnce() -> T) -> (T, usize) {
    let before = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(before, Ordering::Relaxed);
    let result = work();
    let peak = PEAK_BYTES.load(Ordering::Relaxed);
    (result, peak.saturating_sub(before))
}

const CONVERSATIONS: usize = 120;
const MESSAGES_PER_CONVERSATION: usize = 8;
const MESSAGES: usize = CONVERSATIONS * MESSAGES_PER_CONVERSATION;

fn text(conversation: usize, message: usize) -> String {
    format!("chat {conversation} message {message}: ") + &"some words to import ".repeat(90)
}

/// Data next to a message that Shale does not read. As a `Value` it takes many times the
/// memory of its text, which is what makes parsing a whole export expensive.
fn unread() -> Value {
    json!(vec![7; 600])
}

fn chats(build: impl Fn(usize) -> Value) -> Vec<Value> {
    (0..CONVERSATIONS).map(build).collect()
}

fn messages(build: impl Fn(usize) -> Value) -> Vec<Value> {
    (0..MESSAGES_PER_CONVERSATION).map(build).collect()
}

fn role(message: usize) -> &'static str {
    if message.is_multiple_of(2) {
        "user"
    } else {
        "assistant"
    }
}

fn chatgpt_export() -> Value {
    json!(chats(|c| {
        let mut mapping = Map::new();
        for m in 0..MESSAGES_PER_CONVERSATION {
            mapping.insert(
                format!("n{c}-{m}"),
                json!({
                    "id": format!("n{c}-{m}"),
                    "parent": m.checked_sub(1).map(|p| format!("n{c}-{p}")),
                    "children": [],
                    "message": {
                        "id": format!("n{c}-{m}"),
                        "author": { "role": role(m) },
                        "create_time": 1_700_000_000 + m,
                        "content": { "content_type": "text", "parts": [text(c, m)] },
                        "metadata": { "unread": unread() }
                    }
                }),
            );
        }
        json!({
            "id": format!("chat-{c}"),
            "title": format!("Chat {c}"),
            "create_time": 1_700_000_000,
            "current_node": format!("n{c}-{}", MESSAGES_PER_CONVERSATION - 1),
            "mapping": mapping
        })
    }))
}

fn claude_export() -> Value {
    json!(chats(|c| json!({
        "uuid": format!("chat-{c}"),
        "name": format!("Chat {c}"),
        "chat_messages": messages(|m| json!({
            "uuid": format!("m{c}-{m}"),
            "sender": if role(m) == "user" { "human" } else { "assistant" },
            "content": [{ "type": "text", "text": text(c, m), "citations": unread() }]
        }))
    })))
}

/// Chats, texts and an unrelated table, linked by ID as in a real backup.
fn cherry_studio_backup() -> Value {
    let blocks: Vec<Value> = (0..MESSAGES)
        .map(|index| {
            let (c, m) = (
                index / MESSAGES_PER_CONVERSATION,
                index % MESSAGES_PER_CONVERSATION,
            );
            json!({
                "id": format!("b{c}-{m}"),
                "messageId": format!("m{c}-{m}"),
                "type": "main_text",
                "content": text(c, m),
                "unread": unread()
            })
        })
        .collect();
    json!({
        "indexedDB": {
            "files": unread(),
            "topics": chats(|c| json!({
                "id": format!("chat-{c}"),
                "name": format!("Chat {c}"),
                "messages": messages(|m| json!({
                    "id": format!("m{c}-{m}"),
                    "role": role(m),
                    "blocks": [format!("b{c}-{m}")]
                }))
            })),
            "message_blocks": blocks
        }
    })
}

fn chatbox_export() -> Value {
    let mut root = Map::new();
    root.insert("settings".to_owned(), json!({ "unread": unread() }));
    root.insert(
        "chat-sessions-list".to_owned(),
        json!(chats(
            |c| json!({ "id": format!("chat-{c}"), "name": format!("Chat {c}") })
        )),
    );
    for c in 0..CONVERSATIONS {
        root.insert(
            format!("session:chat-{c}"),
            json!({
                "id": format!("chat-{c}"),
                "name": format!("Chat {c}"),
                "messages": messages(|m| json!({
                    "id": format!("m{c}-{m}"),
                    "role": role(m),
                    "contentParts": [{ "type": "text", "text": text(c, m) }],
                    "unread": unread()
                }))
            }),
        );
    }
    Value::Object(root)
}

fn open_webui_export() -> Value {
    json!(chats(|c| {
        let mut history = Map::new();
        for m in 0..MESSAGES_PER_CONVERSATION {
            history.insert(
                format!("m{c}-{m}"),
                json!({
                    "id": format!("m{c}-{m}"),
                    "parentId": m.checked_sub(1).map(|p| format!("m{c}-{p}")),
                    "childrenIds": [],
                    "role": role(m),
                    "content": text(c, m),
                    "sources": unread()
                }),
            );
        }
        json!({
            "id": format!("chat-{c}"),
            "title": format!("Chat {c}"),
            "chat": {
                "history": {
                    "messages": history,
                    "currentId": format!("m{c}-{}", MESSAGES_PER_CONVERSATION - 1)
                }
            }
        })
    }))
}

fn shale_exports() -> Value {
    json!(chats(|c| {
        let conversation = Conversation::new(format!("Chat {c}"));
        let id = conversation.id;
        let mut tree = ConversationTree::new(conversation);
        let mut parent = None;
        for m in 0..MESSAGES_PER_CONVERSATION {
            let message = Message::user(id, parent, text(c, m));
            parent = Some(message.id);
            tree.insert_message(message).unwrap();
        }
        let json = export_conversation_json(&tree).unwrap();
        let mut export: Value = serde_json::from_str(&json).unwrap();
        export["unread"] = json!(vec![unread(); MESSAGES_PER_CONVERSATION]);
        export
    }))
}

fn jsonl_records() -> String {
    let lines = chats(|c| {
        json!({
            "id": format!("chat-{c}"),
            "messages": messages(|m| json!({
                "role": role(m), "content": text(c, m), "unread": unread()
            }))
        })
    });
    lines.iter().map(|line| format!("{line}\n")).collect()
}

fn markdown_transcript() -> String {
    let mut transcript = "# Long chat\n".to_owned();
    for index in 0..MESSAGES {
        let heading = if role(index) == "user" {
            "User"
        } else {
            "Assistant"
        };
        transcript += &format!("\n## {heading}\n\n{}\n", text(0, index).trim());
    }
    transcript
}

/// Imports `export` from a file and returns the file size and the peak.
fn import_peak(folder: &Path, format: ImportSourceFormat, export: &str) -> (usize, usize) {
    assert!(
        export.len() > 1024 * 1024,
        "{format}: the export is too small"
    );
    let path = folder.join("export");
    std::fs::write(&path, export).unwrap();
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();

    let (report, peak) = measure_peak(|| {
        store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap()
    });

    assert_eq!(report.format, format);
    assert_eq!(
        report.messages_imported, MESSAGES as u64,
        "{format}: {report:?}"
    );
    assert_eq!(report.skipped, 0, "{format}");
    (export.len(), peak)
}

#[test]
fn imports_never_hold_a_whole_export_as_parsed_json() {
    use ImportSourceFormat::{
        ChatGpt, Chatbox, CherryStudio, Claude, Jsonl, Markdown, OpenWebUi, ShaleJson,
    };
    let folder = tempfile::tempdir().unwrap();

    // Streamed from the file, so not even the text is held as a whole.
    let (size, peak) = import_peak(folder.path(), ChatGpt, &chatgpt_export().to_string());
    println!("{ChatGpt}: file {size}, peak {peak}");
    assert!(peak < size / 2, "{ChatGpt}: {peak} bytes for {size}");

    let exports = [
        (Claude, claude_export().to_string()),
        (CherryStudio, cherry_studio_backup().to_string()),
        (Chatbox, chatbox_export().to_string()),
        (OpenWebUi, open_webui_export().to_string()),
        (ShaleJson, shale_exports().to_string()),
        (Jsonl, jsonl_records()),
    ];
    for (format, export) in exports {
        let (size, peak) = import_peak(folder.path(), format, &export);
        // What the importers needed before on top of the file, measured the same way.
        let (whole, whole_peak) = measure_peak(|| {
            serde_json::Deserializer::from_str(&export)
                .into_iter::<Value>()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        });
        drop(whole);
        println!("{format}: file {size}, peak {peak}, whole file as values {whole_peak}");
        assert!(
            peak < size + whole_peak / 4,
            "{format}: {peak} bytes for a file of {size}; as values it takes {whole_peak}"
        );
        assert!(peak < 4 * size, "{format}: {peak} bytes for {size}");
    }

    let (size, peak) = import_peak(folder.path(), Markdown, &markdown_transcript());
    println!("{Markdown}: file {size}, peak {peak}");
    assert!(peak < 4 * size, "{Markdown}: {peak} bytes for {size}");
}
