//! Idempotent showcase data seeder for `--demo-seed`.

use shale_core::{
    Conversation, ConversationTree, Folder, Message, MessageStatus, ProviderKind, ResponseLatency,
    TokenUsage,
};
use shale_store::{Store, StoreResult};

const FLAGSHIP_ASSISTANT_RESPONSE: &str = r#"### Architecture Overview

Split TCP chunks can bisect multi-byte UTF-8 sequences (such as emojis or CJK glyphs), so the parser must buffer raw bytes until a line delimiter (`\n`, `\r\n`, or `\r`) is observed:

- **Byte-level framing**: accumulate into `Vec<u8>` and decode UTF-8 only on complete lines.
- **8 ms coalescing**: flush buffered text/reasoning deltas at most once per 120 Hz vsync frame, while flushing immediately on `ToolCall`, `Usage`, or `Finish`.
- **Zero UI-thread I/O**: stream on Tokio and deliver compact `CoreEvent::StreamDelta` batches.

```rust
pub struct FrameBatcher {
    pending_text: String,
    window: std::time::Duration,
}

impl FrameBatcher {
    pub fn push(&mut self, delta: &str) {
        self.pending_text.push_str(delta);
    }
}
```

| Stage | Budget | Allocation Profile |
| --- | ---: | --- |
| SSE byte framing | < 0.05 ms | Reused line buffer |
| 8 ms coalescer flush | < 0.20 ms | `std::mem::take` |
| GPUI `TextView` append | < 1.50 ms | Incremental rope push |
"#;

/// Seeds showcase conversations, folders, branching turns, code blocks, and
/// telemetry into `store` if the database currently has no conversations.
///
/// Returns the number of newly inserted conversations (`0` if already populated).
pub fn seed_demo_data(store: &Store) -> StoreResult<usize> {
    if !store.list_conversations()?.is_empty() {
        return Ok(0);
    }

    let rust_folder = Folder::new("Shale / Rust", 0);
    store.create_folder(&rust_folder)?;

    // 1. Flagship pinned Rust/GPUI conversation with branching edits + code + table
    let mut flagship = Conversation::new("Zero-Allocation SSE Parser & GPUI Frame Coalescing");
    flagship.pinned = true;
    flagship.folder_id = Some(rust_folder.id);
    let conv_id = flagship.id;

    let mut tree = ConversationTree::new(flagship);
    let u1 = tree
        .insert_message(Message::user(
            conv_id,
            None,
            "Design a byte-safe SSE parser in Rust that handles split UTF-8 characters across chunks and batches deltas to an 8 ms frame window for 120 FPS rendering.",
        ))
        .map_err(shale_store::StoreError::from)?;

    let mut a1 = Message::assistant(
        conv_id,
        Some(u1),
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        FLAGSHIP_ASSISTANT_RESPONSE,
        MessageStatus::Complete,
    );
    a1.reasoning = Some(
        "Check UTF-8 chunk boundary edge cases first, then align coalescing window to 8.33 ms (120 Hz).".into(),
    );
    a1.usage = Some(TokenUsage {
        input_tokens: 412,
        output_tokens: 318,
        reasoning_tokens: 48,
        cached_tokens: 128,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    a1.latency = Some(ResponseLatency::from_metrics(142, 3_920, 318));
    let a1_id = tree
        .insert_message(a1)
        .map_err(shale_store::StoreError::from)?;

    let u2 = tree
        .insert_message(Message::user(
            conv_id,
            Some(a1_id),
            "How should we benchmark 4 concurrent Arena streams at 80 tok/s each?",
        ))
        .map_err(shale_store::StoreError::from)?;

    let mut a2 = Message::assistant(
        conv_id,
        Some(u2),
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        "Run a local `axum` loopback SSE server emitting deterministic chunks at `80 tok/s` per stream (`320 tok/s` aggregate) and assert zero dropped tokens with `< 2 ms` per-flush CPU overhead.",
        MessageStatus::Complete,
    );
    a2.usage = Some(TokenUsage {
        input_tokens: 780,
        output_tokens: 112,
        reasoning_tokens: 0,
        cached_tokens: 412,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    a2.latency = Some(ResponseLatency::from_metrics(118, 1_510, 112));
    tree.insert_message(a2)
        .map_err(shale_store::StoreError::from)?;

    // Create a sibling branch off u2 so `< 2/2 >` branch switching is visible immediately
    let u2_alt = tree
        .edit_and_branch(
            u2,
            "Compare SQLite WAL + FTS5 query latency at 100,000 messages instead.".into(),
            Vec::new(),
        )
        .map_err(shale_store::StoreError::from)?;

    let mut a2_alt = Message::assistant(
        conv_id,
        Some(u2_alt),
        ProviderKind::OpenAi,
        "gpt-6.2-sol",
        "With `PRAGMA journal_mode = WAL`, `porter unicode61` tokenization, and sanitized FTS5 queries ranked by `bm25()`, 100k-message search stays well under `50 ms` p50 while `INSERT`/`UPDATE`/`DELETE` triggers keep the index consistent.",
        MessageStatus::Complete,
    );
    a2_alt.usage = Some(TokenUsage {
        input_tokens: 792,
        output_tokens: 96,
        reasoning_tokens: 0,
        cached_tokens: 256,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    a2_alt.latency = Some(ResponseLatency::from_metrics(164, 1_240, 96));
    tree.insert_message(a2_alt)
        .map_err(shale_store::StoreError::from)?;
    let now = chrono::Utc::now();
    tree.conversation_mut().created_at = now - chrono::Duration::minutes(10);
    tree.conversation_mut().updated_at = now;
    store.save_tree(&tree)?;

    // 2. Second pinned local-model conversation (older updated_at so flagship opens first)
    let mut local_conv = Conversation::new("Local Ollama Quantization Tradeoffs");
    local_conv.pinned = true;
    let local_id = local_conv.id;
    let mut local_tree = ConversationTree::new(local_conv);
    let lu1 = local_tree
        .insert_message(Message::user(
            local_id,
            None,
            "Summarize Q4_K_M vs Q8_0 for Qwen 2.5 Coder 14B on 24 GB unified memory.",
        ))
        .map_err(shale_store::StoreError::from)?;
    let mut la1 = Message::assistant(
        local_id,
        Some(lu1),
        ProviderKind::Ollama,
        "qwen4:35b-a3b",
        "`Q4_K_M` uses ~9 GB VRAM and runs ~1.7x faster with minimal coding quality loss; `Q8_0` uses ~15.7 GB and preserves near-FP16 precision when context windows exceed 16k tokens.",
        MessageStatus::Complete,
    );
    la1.usage = Some(TokenUsage {
        input_tokens: 64,
        output_tokens: 82,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    la1.latency = Some(ResponseLatency::from_metrics(88, 1_120, 82));
    local_tree
        .insert_message(la1)
        .map_err(shale_store::StoreError::from)?;
    local_tree.conversation_mut().created_at = now - chrono::Duration::minutes(20);
    local_tree.conversation_mut().updated_at = now - chrono::Duration::minutes(5);
    store.save_tree(&local_tree)?;

    Ok(2)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use shale_store::MemorySecretStore;

    use super::*;

    fn extract_fenced_code_blocks(markdown: &str) -> Vec<Vec<&str>> {
        let mut blocks = Vec::new();
        let mut current: Option<Vec<&str>> = None;

        for line in markdown.lines() {
            if line.trim_start().starts_with("```") {
                if let Some(lines) = current.take() {
                    blocks.push(lines);
                } else {
                    current = Some(Vec::new());
                }
            } else if let Some(lines) = current.as_mut() {
                lines.push(line);
            }
        }

        assert!(
            current.is_none(),
            "unclosed fenced code block in demo seed markdown"
        );
        blocks
    }

    #[test]
    fn demo_seed_fenced_code_blocks_preserve_indentation() {
        let store = Store::open_in_memory(Arc::new(MemorySecretStore::new()))
            .expect("open in-memory store");
        let seeded = seed_demo_data(&store).expect("seed demo data");
        assert_eq!(seeded, 2);

        let conversations = store.list_conversations().expect("list conversations");
        let mut total_blocks = 0usize;
        let mut saw_frame_batcher = false;

        for conv in conversations {
            let tree = store.load_tree(conv.id).expect("load seeded tree");
            for msg in tree.all_messages() {
                let blocks = extract_fenced_code_blocks(&msg.content);
                for block in blocks {
                    total_blocks += 1;
                    assert!(
                        block.iter().any(|line| line.starts_with("  ")),
                        "expected multi-space indentation in demo seed code block:\n{}",
                        block.join("\n")
                    );

                    if block
                        .iter()
                        .any(|line| line.contains("pub struct FrameBatcher"))
                    {
                        saw_frame_batcher = true;
                        assert!(
                            block.contains(&"    pending_text: String,"),
                            "missing 4-space indent on struct field"
                        );
                        assert!(
                            block.contains(&"    window: std::time::Duration,"),
                            "missing 4-space indent on second struct field"
                        );
                        assert!(
                            block.contains(&"    pub fn push(&mut self, delta: &str) {"),
                            "missing 4-space indent on method signature"
                        );
                        assert!(
                            block.contains(&"        self.pending_text.push_str(delta);"),
                            "missing 8-space indent on method body"
                        );
                        assert!(
                            msg.content.contains(r"(`\n`, `\r\n`, or `\r`)"),
                            "expected literal line delimiter escapes in prose"
                        );
                    }
                }
            }
        }

        assert!(
            total_blocks > 0,
            "expected at least one fenced code block in demo seed"
        );
        assert!(
            saw_frame_batcher,
            "expected FrameBatcher Rust code block in demo seed"
        );
    }
}
