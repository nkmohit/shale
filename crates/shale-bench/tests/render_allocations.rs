//! Counts heap allocations made while drawing one frame (issue #291).
//!
//! The counters cover only the thread that draws, and the assertions compare two
//! workloads that show the same pixels. The result therefore does not depend on how
//! busy the computer is, unlike a time limit. Run with `-- --nocapture` for the numbers.
//!
//! This is a test binary of its own because a counting global allocator would slow
//! down the timing gates of `shale-bench ci`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

use gpui_kit::base::Root;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext, WindowHandle, px, size};
use serde_json::json;
use shale_core::{
    Conversation, ConversationSummary, ConversationTree, Message, MessageStatus, ModelInfo,
    ProviderConfig, ProviderKind, ToolApprovalState, ToolCallOutput, ToolCallRecord,
};
use shale_ui::{
    CommandCallback, KnowledgeCitation, ShaleRootView, ShaleUiState, register_keybindings,
};

/// Forwards to the system allocator and counts what the current thread asks for.
struct CountingAllocator;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AllocationCount {
    calls: u64,
    bytes: u64,
}

thread_local! {
    // `const` and without a destructor, so reading it never allocates.
    static ALLOCATED: Cell<AllocationCount> =
        const { Cell::new(AllocationCount { calls: 0, bytes: 0 }) };
}

fn count_allocation(bytes: usize) {
    let _ = ALLOCATED.try_with(|allocated| {
        let count = allocated.get();
        allocated.set(AllocationCount {
            calls: count.calls + 1,
            bytes: count.bytes + bytes as u64,
        });
    });
}

// SAFETY: every method passes its arguments unchanged to `System`, which upholds the
// `GlobalAlloc` contract. Counting touches only a thread-local `Cell` and never allocates.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_allocation(layout.size());
        // SAFETY: the caller upholds the contract of `alloc` for `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_allocation(layout.size());
        // SAFETY: the caller upholds the contract of `alloc_zeroed` for `layout`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_allocation(new_size);
        // SAFETY: `ptr` came from `System` with this `layout`, and the caller upholds the rest.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` with this `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn mount(
    cx: &mut TestAppContext,
    state: ShaleUiState,
) -> (WindowHandle<Root>, Entity<ShaleRootView>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let on_command: CommandCallback = Arc::new(|_| {});
    let mut content = None;
    let handle = cx.open_window(size(px(1440.), px(900.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, on_command, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    (handle, content.expect("root view"))
}

/// Allocations of one steady frame. Text and layout caches fill during the first frames,
/// and the smallest of several frames leaves out a buffer that happens to grow in one.
fn steady_frame(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) -> AllocationCount {
    for _ in 0..4 {
        window.render_frame(cx);
    }
    (0..5)
        .map(|_| {
            let before = ALLOCATED.get();
            window.render_frame(cx);
            let after = ALLOCATED.get();
            AllocationCount {
                calls: after.calls - before.calls,
                bytes: after.bytes - before.bytes,
            }
        })
        .min_by_key(|count| count.bytes)
        .expect("measured frames")
}

const TOOL_CALLS: usize = 4;
const CITATIONS: usize = 4;

/// One answer with collapsed tool calls and a closed sources drawer. The hidden tool
/// outputs and excerpts have `hidden_bytes` bytes each.
fn thread_frame(hidden_bytes: usize) -> AllocationCount {
    let conversation = Conversation::new("Tool outputs");
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let question = tree
        .insert_message(Message::user(conversation_id, None, "Read the logs."))
        .expect("insert question");
    let mut answer = Message::assistant(
        conversation_id,
        Some(question),
        ProviderKind::Anthropic,
        "bench-model",
        "Done.",
        MessageStatus::Complete,
    );
    answer.tool_calls = (0..TOOL_CALLS)
        .map(|_| {
            let mut call = ToolCallRecord::pending("files", "read_file", json!({"path": "log"}));
            call.approval = ToolApprovalState::Approved;
            call.finished_at = Some(call.started_at);
            call.output = Some(ToolCallOutput {
                content: "x".repeat(hidden_bytes),
                is_error: false,
                structured_content: None,
                parts: Vec::new(),
            });
            call
        })
        .collect();
    let answer_id = tree.insert_message(answer).expect("insert answer");

    let mut state = ShaleUiState::default();
    state.active_tree = Some(tree);
    state.message_citations.insert(
        answer_id,
        (1..=CITATIONS)
            .map(|index| KnowledgeCitation {
                index,
                folder_id: "notes".into(),
                folder_name: "notes".into(),
                path: "log.md".into(),
                start_line: 1,
                end_line: 2,
                excerpt: "x".repeat(hidden_bytes),
                url: None,
                file_status: Default::default(),
            })
            .collect(),
    );

    let mut cx = TestAppContext::single();
    let (handle, _view) = mount(&mut cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let count = steady_frame(window, cx);
        // The answer is row 1, and card IDs are `row * 16 + call`.
        assert!(
            window.try_find(("mcp-out-toggle", 16usize)).is_some(),
            "the tool cards must be drawn"
        );
        assert!(
            window.try_find("sources-drawer-toggle").is_some(),
            "the sources row must be drawn"
        );
        count
    })
    .expect("draw thread")
}

#[test]
fn hidden_tool_outputs_and_excerpts_are_not_copied_per_frame() {
    const LARGE: usize = 256 * 1024;
    let small = thread_frame(16);
    let large = thread_frame(LARGE);
    println!(
        "thread frame, {TOOL_CALLS} collapsed tool outputs and {CITATIONS} hidden excerpts: \
         {small:?} at 16 B each, {large:?} at {LARGE} B each"
    );

    // Copying even one of the hidden texts would add `LARGE` bytes.
    let added = large.bytes.saturating_sub(small.bytes);
    assert!(
        added < LARGE as u64 / 2,
        "a frame allocated {added} more bytes for text that is not shown"
    );
}

const MATCHING_MODELS: usize = 5;

/// The open palette with a typed query that matches the first five of `model_count` models.
fn palette_frame(model_count: usize) -> AllocationCount {
    let models: Vec<ModelInfo> = (0..model_count)
        .map(|index| {
            let name = if index < MATCHING_MODELS {
                format!("Wyvern {index}")
            } else {
                format!("Catalog {index}")
            };
            ModelInfo {
                id: format!("vendor/{}", name.to_lowercase().replace(' ', "-")),
                display_name: name,
                ..template_model()
            }
        })
        .collect();
    let provider = ProviderConfig::for_kind(ProviderKind::OpenRouter);
    let mut state = ShaleUiState::default();
    state.models_by_provider_id = [(provider.id, models.clone())].into();
    state.providers = vec![provider];
    state.models = models;

    let mut cx = TestAppContext::single();
    let (handle, view) = mount(&mut cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |view, cx| view.open_command_palette(window, cx));
        let input = view.read(cx).palette_input().clone();
        input.update(cx, |input, cx| input.set_value("wyvern", window, cx));
        let count = steady_frame(window, cx);
        // Both catalogs must draw the same rows, so that only the hidden models differ.
        let drawn_rows = (0..=MATCHING_MODELS)
            .filter(|row| window.try_find(format!("palette-row-{row}")).is_some())
            .count();
        assert_eq!(drawn_rows, MATCHING_MODELS, "rows drawn for the query");
        count
    })
    .expect("draw palette")
}

fn template_model() -> ModelInfo {
    shale_core::builtin_model_catalog()
        .into_iter()
        .find(|model| model.provider_kind == ProviderKind::OpenRouter)
        .expect("a built-in OpenRouter model")
}

#[test]
fn palette_frame_does_not_allocate_per_model() {
    const FEW: usize = 10;
    const MANY: usize = 1_000;
    let few = palette_frame(FEW);
    let many = palette_frame(MANY);
    println!("palette frame, typed query: {few:?} with {FEW} models, {many:?} with {MANY} models");

    // One allocation for each added model would already exceed this.
    let added = many.calls.saturating_sub(few.calls);
    assert!(
        added < (MANY - FEW) as u64 / 2,
        "a frame made {added} more allocations for models that do not match"
    );
}

const MATCHING_CONVERSATIONS: usize = 5;

/// The open palette with a typed query matching the first five of `conversation_count` ASCII
/// conversations.
fn palette_conversations_frame(conversation_count: usize) -> AllocationCount {
    let conversations: Vec<ConversationSummary> = (0..conversation_count)
        .map(|index| {
            let title = if index < MATCHING_CONVERSATIONS {
                format!("Wyvern Discussion {index}")
            } else {
                format!("Archived Thread {index}")
            };
            let conversation = Conversation::new(title);
            ConversationSummary {
                id: conversation.id,
                title: conversation.title,
                folder_id: conversation.folder_id,
                pinned: conversation.pinned,
                archived: conversation.archived,
                tags: conversation.tags,
                preset_id: conversation.preset_id,
                created_at: conversation.created_at,
                updated_at: conversation.updated_at,
                message_count: 1,
                preview: None,
            }
        })
        .collect();
    let mut state = ShaleUiState::default();
    state.conversations = conversations;

    let mut cx = TestAppContext::single();
    let (handle, view) = mount(&mut cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |view, cx| view.open_command_palette(window, cx));
        let input = view.read(cx).palette_input().clone();
        input.update(cx, |input, cx| input.set_value("wyvern", window, cx));
        let count = steady_frame(window, cx);
        let drawn_rows = (0..=MATCHING_CONVERSATIONS)
            .filter(|row| window.try_find(format!("palette-row-{row}")).is_some())
            .count();
        assert_eq!(
            drawn_rows, MATCHING_CONVERSATIONS,
            "rows drawn for the query"
        );
        count
    })
    .expect("draw palette with conversations")
}

#[test]
fn palette_frame_does_not_allocate_per_conversation() {
    // Both lists must overflow the 900px sidebar so both frames draw the same visible rows.
    const FEW: usize = 40;
    const MANY: usize = 500;
    let few = palette_conversations_frame(FEW);
    let many = palette_conversations_frame(MANY);
    println!(
        "palette frame, typed query: {few:?} with {FEW} conversations, \
         {many:?} with {MANY} conversations"
    );

    // Lowercasing each non-matching conversation title and group used to allocate 2+ times per row.
    let added = many.calls.saturating_sub(few.calls);
    assert!(
        added < (MANY - FEW) as u64 / 4,
        "a frame made {added} more allocations for conversations that do not match"
    );
}

/// One answer with `TOOL_CALLS` collapsed approved tool calls whose JSON arguments carry a
/// `hidden_arg_bytes` string payload (plus numeric fields to exercise argument fingerprinting).
fn thread_frame_with_tool_args(hidden_arg_bytes: usize) -> AllocationCount {
    let conversation = Conversation::new("Tool args");
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let question = tree
        .insert_message(Message::user(conversation_id, None, "Run the tool."))
        .expect("insert question");
    let mut answer = Message::assistant(
        conversation_id,
        Some(question),
        ProviderKind::Anthropic,
        "bench-model",
        "Done.",
        MessageStatus::Complete,
    );
    let payload = "a".repeat(hidden_arg_bytes);
    answer.tool_calls = (0..TOOL_CALLS)
        .map(|i| {
            let mut call = ToolCallRecord::pending(
                "files",
                "write_file",
                json!({"path": "out.txt", "line": i + 1, "content": payload}),
            );
            call.approval = ToolApprovalState::Approved;
            call.finished_at = Some(call.started_at);
            call.output = Some(ToolCallOutput {
                content: "ok".into(),
                is_error: false,
                structured_content: None,
                parts: Vec::new(),
            });
            call
        })
        .collect();
    tree.insert_message(answer).expect("insert answer");

    let mut state = ShaleUiState::default();
    state.active_tree = Some(tree);

    let mut cx = TestAppContext::single();
    let (handle, _view) = mount(&mut cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let count = steady_frame(window, cx);
        assert!(
            window.try_find(("mcp-out-toggle", 16usize)).is_some(),
            "the tool cards must be drawn"
        );
        count
    })
    .expect("draw thread with tool args")
}

#[test]
fn cached_tool_arg_previews_do_not_copy_per_frame() {
    // Both payloads exceed the 1,440-char collapsed preview budget, so both frames paint the
    // exact same number of wrapped lines and differ only in the hidden middle bytes.
    const SMALL: usize = 4 * 1024;
    const LARGE: usize = 64 * 1024;
    let small = thread_frame_with_tool_args(SMALL);
    let large = thread_frame_with_tool_args(LARGE);
    println!(
        "thread frame, {TOOL_CALLS} collapsed tool arg payloads: \
         {small:?} at {SMALL} B each, {large:?} at {LARGE} B each"
    );

    // Deep-cloning cached previews (ArgLines + visible_text) or copying the hidden middle bytes
    // would exceed this budget.
    let added = large.bytes.saturating_sub(small.bytes);
    assert!(
        added < 2_048,
        "a frame allocated {added} more bytes for cached tool argument previews"
    );
}
