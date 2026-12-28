//! Example states for screenshots, benchmarks and tests.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::{Duration, Utc};
use serde_json::json;
use shale_core::usage_by_day::{UsageByDay, UsageTotals};
use shale_core::{
    ArenaColumn, ArenaSession, Attachment, AttachmentKind, Conversation, ConversationId,
    ConversationSummary, ConversationTree, CostPeriod, CostSummary, DEFAULT_MODEL_ID, Folder,
    FolderId, KnowledgeFileStatus, KnowledgeIndexState, McpServerConfig, McpServerStatus,
    McpToolSpec, McpTransport, Message, MessageId, MessageStatus, ModelCostBreakdown, ModelParams,
    ProviderKind, ReasoningEffort, ResponseLatency, Role, SearchHit, TokenMeasurement, TokenUsage,
    ToolCallRecord, builtin_model_catalog, builtin_presets, estimate_cost_for_model,
    estimate_tool_schema_tokens,
};

use crate::context_gauge::ContextGauge;

use super::ShaleUiState;
use super::knowledge::{KnowledgeCitation, KnowledgeFolder};
use super::perf::PerfMetrics;
use super::quick_ask::QuickAskState;
use super::types::{AppMode, SettingsTab};

impl ShaleUiState {
    /// A window in which the stored providers, presets and preferences have arrived.
    #[cfg(test)]
    pub(crate) fn loaded() -> Self {
        Self {
            providers_loaded: true,
            presets_loaded: true,
            preferences_hydrated: true,
            ..Self::default()
        }
    }
}

/// Spreads the demo spend over the last 30 days, so the chart adds up to the demo total.
fn demo_usage_by_day(summary: &CostSummary) -> UsageByDay {
    const DAYS: u64 = 30;
    let today = Utc::now().date_naive();
    let mut by_day = UsageByDay::from_rows(&[], Some(today - Duration::days(29)), today);
    for model in &summary.by_model {
        let count = model.request_count;
        let usage = TokenUsage {
            input_tokens: model.usage.input_tokens / count,
            output_tokens: model.usage.output_tokens / count,
            ..TokenUsage::default()
        };
        for request in 0..count {
            // Squares spread unevenly over the days, as real usage does.
            let days_ago = (request * request + count) % DAYS;
            by_day.add(
                today - Duration::days(days_ago as i64),
                model.provider_kind,
                &UsageTotals::of_requests(1, usage, Some(model.cost_usd / count as f64)),
            );
        }
    }
    by_day
}

/// Builds a rich, realistic showcase state for demo previews and offscreen visual tests.
///
/// Includes 12 threads (2 pinned, `"Shale / Rust"` folder), an active branched thread
/// (`< 2/3 >`) with Rust syntax-highlighted code, a 4-column Markdown table, an inline
/// pending MCP `filesystem/read_file` approval card, a streaming reply with live tok/s
/// sparkline, a 4-column Arena session comparing Claude/GPT/Gemini/Llama with a starred
/// winner, populated Usage & Cost analytics, and configured Providers & MCP servers.
#[must_use]
pub fn demo_showcase_state() -> ShaleUiState {
    let now = Utc::now();
    let rust_folder = Folder::new("Shale / Rust", 0);
    let rust_folder_id = rust_folder.id;

    let presets = builtin_presets();
    let rust_preset_id = presets
        .iter()
        .find(|p| p.name.contains("Rust"))
        .map(|p| p.id);

    // Active conversation with 3 sibling branches so `< 2/3 >` and Inspector Branch Map light up.
    let mut active_conv = Conversation::new("GPUI Virtualized Scroll & MCP Tools");
    active_conv.pinned = true;
    active_conv.folder_id = Some(rust_folder_id);
    active_conv.preset_id = rust_preset_id;
    active_conv.created_at = now - Duration::minutes(42);
    active_conv.updated_at = now - Duration::seconds(18);
    let active_conv_id = active_conv.id;

    let mut tree = ConversationTree::new(active_conv);

    let mut u1 = Message::user(
        active_conv_id,
        None,
        "How should we structure variable-height message virtualization in GPUI so a 10,000-message transcript scrolls at 120 FPS without layout jitter during streaming?",
    );
    u1.created_at = now - Duration::minutes(41);
    let u1_id = tree.insert_message(u1).unwrap_or_else(|_| MessageId::new());

    // Branch 1 of 3 (earlier alternative answer)
    let mut a1_alt1 = Message::assistant(
        active_conv_id,
        Some(u1_id),
        ProviderKind::OpenAi,
        "gpt-6.2-sol",
        "You can render rows with `uniform_list`, but variable-height Markdown blocks will clip unless heights are precomputed.",
        MessageStatus::Complete,
    );
    a1_alt1.created_at = now - Duration::minutes(40);
    a1_alt1.usage = Some(TokenUsage {
        input_tokens: 410,
        output_tokens: 185,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    a1_alt1.latency = Some(ResponseLatency::from_metrics(290, 2100, 88));
    let _ = tree.insert_message(a1_alt1);

    // Branch 2 of 3 (active main branch with table + syntax-highlighted Rust code block)
    let rich_markdown = r#"### Variable-Height Virtualization on GPUI `SumTree`

> Keep row measurement lazy inside `ListState` and coalesce streaming deltas on an `8 ms` tick so 10,000-message threads stay locked at 120 FPS.

| Primitive | Layout Cost | Variable Height | Tail Follow |
| --- | --- | --- | --- |
| `MessageScroller` | O(log N) SumTree | Native | Built-in |
| `v_virtual_list` | O(log N) prefix | Pre-measured | Manual |

```rust
pub fn apply_stream_chunk(scroller: &Entity<MessageScrollerState>, ix: usize, cx: &mut App) {
    scroller.update(cx, |s, cx| s.remeasure_items(ix..ix + 1, cx));
}
```"#;

    let mut a1_main = Message::assistant(
        active_conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        rich_markdown,
        MessageStatus::Complete,
    );
    a1_main.created_at = now - Duration::minutes(38);
    a1_main.reasoning = Some(
        "Comparing GPUI ListState SumTree measurement against VirtualListScrollHandle prefix sums. ListState handles dynamic Markdown reflow and FollowMode::Tail natively without pre-computing every off-screen block height.".into(),
    );
    a1_main.usage = Some(TokenUsage {
        input_tokens: 1_840,
        output_tokens: 612,
        reasoning_tokens: 190,
        cached_tokens: 1_200,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    a1_main.latency = Some(ResponseLatency::from_metrics(142, 7_280, 612));
    let a1_main_id = tree
        .insert_message(a1_main)
        .unwrap_or_else(|_| MessageId::new());

    // Branch 3 of 3 (third sibling so `< 2/3 >` shows 3 siblings with branch 2 active)
    let mut a1_alt3 = Message::assistant(
        active_conv_id,
        Some(u1_id),
        ProviderKind::Google,
        "gemini-4-hydrogen",
        "Another option is pre-rendering Markdown paragraphs into cached text runs on a background worker and indexing block heights in a B-tree.",
        MessageStatus::Complete,
    );
    a1_alt3.created_at = now - Duration::minutes(36);
    a1_alt3.usage = Some(TokenUsage {
        input_tokens: 420,
        output_tokens: 210,
        reasoning_tokens: 95,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    let _ = tree.insert_message(a1_alt3);

    // Follow-up user turn under branch 2 (`a1_main_id`)
    let mut u2 = Message::user(
        active_conv_id,
        Some(a1_main_id),
        "Check `crates/shale-core/Cargo.toml` via MCP so we can verify zero network or disk dependencies leaked into the core crate.",
    );
    u2.created_at = now - Duration::minutes(4);
    let u2_id = tree.insert_message(u2).unwrap_or_else(|_| MessageId::new());

    // Assistant turn with a Pending MCP tool approval card + streaming text
    let mut pending_call = ToolCallRecord::pending(
        "filesystem",
        "read_file",
        json!({
            "path": "crates/shale-core/Cargo.toml",
            "max_lines": 120
        }),
    );
    pending_call.provider_call_id = Some("toolu_01ShaleReadCargo".into());
    pending_call.started_at = now - Duration::seconds(14);

    let mut a2 = Message::assistant(
        active_conv_id,
        Some(u2_id),
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        "Waiting for approval on `filesystem/read_file` to inspect `crates/shale-core/Cargo.toml` and verify zero network or disk I/O.",
        MessageStatus::Streaming,
    );
    a2.created_at = now - Duration::seconds(18);
    a2.reasoning = Some(
        "The user wants to audit `shale-core` dependencies. Requesting explicit read approval on `crates/shale-core/Cargo.toml` before summarizing.".into(),
    );
    a2.tool_calls = vec![pending_call];
    a2.usage = Some(TokenUsage {
        input_tokens: 2_640,
        output_tokens: 348,
        reasoning_tokens: 112,
        cached_tokens: 1_840,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    a2.latency = Some(ResponseLatency::from_metrics(138, 4_120, 348));
    let _ = tree.insert_message(a2);

    // Sidebar conversations (12 realistic threads: 2 pinned, folder items, and dated threads)
    let make_summary = |id: ConversationId,
                        title: &str,
                        folder_id: Option<FolderId>,
                        pinned: bool,
                        ago: Duration,
                        count: usize,
                        preview: &str| ConversationSummary {
        id,
        title: title.into(),
        folder_id,
        pinned,
        archived: false,
        tags: Vec::new(),
        preset_id: rust_preset_id,
        created_at: now - ago - Duration::minutes(10),
        updated_at: now - ago,
        message_count: count,
        preview: Some(preview.into()),
    };

    let conversations = vec![
        make_summary(
            active_conv_id,
            "GPUI Virtualized Scroll & MCP Tools",
            Some(rust_folder_id),
            true,
            Duration::seconds(18),
            6,
            "Variable-height virtualization on GPUI SumTree...",
        ),
        make_summary(
            ConversationId::new(),
            "SQLite FTS5 BM25 Ranking & Snippets",
            Some(rust_folder_id),
            true,
            Duration::minutes(35),
            14,
            "Using porter unicode61 tokenizer with safe quoting...",
        ),
        make_summary(
            ConversationId::new(),
            "SSE Parser Split UTF-8 Chunk Edge Cases",
            Some(rust_folder_id),
            false,
            Duration::hours(2),
            8,
            "Buffer incomplete multi-byte sequences across frames...",
        ),
        make_summary(
            ConversationId::new(),
            "Anthropic Prompt Caching Cost Audit",
            None,
            false,
            Duration::hours(3),
            10,
            "Cache read tokens billed at 10% of base input rate...",
        ),
        make_summary(
            ConversationId::new(),
            "Zero-Allocation Branch Tree Traversal",
            Some(rust_folder_id),
            false,
            Duration::hours(5),
            6,
            "3-state DFS detects cycles in O(N) time...",
        ),
        make_summary(
            ConversationId::new(),
            "macOS Keychain & SecretKey Zeroize",
            None,
            false,
            Duration::hours(7),
            9,
            "Volatile write across buffer capacity on Drop...",
        ),
        make_summary(
            ConversationId::new(),
            "Ollama Qwen 4 Quantization Bench",
            None,
            false,
            Duration::hours(26),
            12,
            "Q4_K_M sustains 54 tok/s on M3 Max...",
        ),
        make_summary(
            ConversationId::new(),
            "Zed Theme JSON Palette Importer",
            None,
            false,
            Duration::hours(30),
            5,
            "Mapping Zed style tokens to GPUI ThemeColor...",
        ),
        make_summary(
            ConversationId::new(),
            "MCP Stdio Transport Environment Sandbox",
            None,
            false,
            Duration::days(3),
            11,
            "Clear inherited API keys before spawning child...",
        ),
        make_summary(
            ConversationId::new(),
            "ChatGPT conversations.json Tree Import",
            None,
            false,
            Duration::days(4),
            7,
            "Re-parent children through dropped tool nodes...",
        ),
        make_summary(
            ConversationId::new(),
            "WGPU Offscreen Screenshot Harness",
            None,
            false,
            Duration::days(6),
            4,
            "HeadlessAppContext renders deterministic 1440x900 PNGs...",
        ),
        make_summary(
            ConversationId::new(),
            "Keyboard-First Command Palette Spec",
            None,
            false,
            Duration::days(9),
            8,
            "Grouped actions, fuzzy matching, and live theme preview...",
        ),
    ];

    // 4-Column Arena Session comparing Claude, GPT, Gemini, and local Llama
    let mut arena_cols = vec![
        ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-5-5",
            ModelParams::default(),
        ),
        ArenaColumn::new(ProviderKind::OpenAi, "gpt-6.2-sol", ModelParams::default()),
        ArenaColumn::new(
            ProviderKind::Google,
            "gemini-4-hydrogen",
            ModelParams::default(),
        ),
        ArenaColumn::new(
            ProviderKind::Ollama,
            "qwen4:35b-a3b",
            ModelParams::default(),
        ),
    ];

    arena_cols[0].content = "Use a single `mpsc` channel from GPUI to Tokio, coalescing SSE deltas on an **8 ms** tick:\n\n```rust\nwhile let Some(c) = rx.next() {\n    buf.push_str(&c);\n    if elapsed >= frame_8ms {\n        emit(take(&mut buf));\n    }\n}\n```\n\nThis bounds UI redraws to 120 Hz and avoids per-token layout thrash.".into();
    arena_cols[0].status = MessageStatus::Complete;
    arena_cols[0].usage = Some(TokenUsage {
        input_tokens: 420,
        output_tokens: 312,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    arena_cols[0].latency = Some(ResponseLatency::from_metrics(184, 3_620, 312));
    arena_cols[0].cost_usd = estimate_cost_for_model(
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        &arena_cols[0].usage.unwrap_or_default(),
    );

    arena_cols[1].content = "Keep the GPUI main thread completely non-blocking by batching stream chunks inside a ring buffer:\n\n```rust\npub struct StreamBatcher {\n    pending: String,\n    interval: Duration,\n}\n```\n\nFlush once per animation frame (`~8.3 ms`) and update only the active `TextViewState` via `push_str`.".into();
    arena_cols[1].status = MessageStatus::Complete;
    arena_cols[1].usage = Some(TokenUsage {
        input_tokens: 420,
        output_tokens: 288,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    arena_cols[1].latency = Some(ResponseLatency::from_metrics(246, 3_110, 288));
    arena_cols[1].cost_usd = estimate_cost_for_model(
        ProviderKind::OpenAi,
        "gpt-6.2-sol",
        &arena_cols[1].usage.unwrap_or_default(),
    );

    arena_cols[2].content = "Separate transport parsing from frame scheduling:\n\n1. Parse SSE lines incrementally on a Tokio task.\n2. Accumulate UTF-8 deltas into a reusable `String`.\n3. Notify GPUI on an `8 ms` cadence so 4 parallel Arena columns never exceed `2 ms` of UI CPU work per frame.".into();
    arena_cols[2].status = MessageStatus::Complete;
    arena_cols[2].usage = Some(TokenUsage {
        input_tokens: 420,
        output_tokens: 355,
        reasoning_tokens: 140,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    arena_cols[2].latency = Some(ResponseLatency::from_metrics(312, 4_290, 355));
    arena_cols[2].cost_usd = estimate_cost_for_model(
        ProviderKind::Google,
        "gemini-4-hydrogen",
        &arena_cols[2].usage.unwrap_or_default(),
    );

    arena_cols[3].content = "Running locally via Ollama eliminates network RTT:\n\n- Spawn one stream task per column.\n- Coalesce tokens every `8 ms`.\n- Zero API cost and full offline privacy while sustaining smooth 120 FPS scrolling.".into();
    arena_cols[3].status = MessageStatus::Streaming;
    arena_cols[3].usage = Some(TokenUsage {
        input_tokens: 420,
        output_tokens: 194,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    arena_cols[3].latency = Some(ResponseLatency::from_metrics(118, 2_890, 194));
    arena_cols[3].cost_usd = Some(0.0);

    let mut arena_session = ArenaSession::new(
        "Design an 8ms frame-coalesced token streaming pipeline in Rust + GPUI for 4 parallel LLM streams",
        arena_cols,
    )
    .ok();
    if let Some(session) = &mut arena_session {
        let _ = session.pick_winner(0);
    }

    // Populated Usage & Cost Summary
    let cost_summary = CostSummary::from_breakdowns(vec![
        ModelCostBreakdown {
            provider_kind: ProviderKind::Anthropic,
            model_id: "claude-sonnet-5-5".into(),
            request_count: 68,
            unpriced_requests: 0,
            usage: TokenUsage {
                input_tokens: 412_000,
                output_tokens: 108_400,
                reasoning_tokens: 24_000,
                cached_tokens: 196_000,
                cache_creation_tokens: 0,
                provider_cost_usd: None,
            },
            cost_usd: 2.41,
        },
        ModelCostBreakdown {
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-6.2-sol".into(),
            request_count: 52,
            unpriced_requests: 0,
            usage: TokenUsage {
                input_tokens: 328_000,
                output_tokens: 89_200,
                reasoning_tokens: 0,
                cached_tokens: 84_000,
                cache_creation_tokens: 0,
                provider_cost_usd: None,
            },
            cost_usd: 1.37,
        },
        ModelCostBreakdown {
            provider_kind: ProviderKind::Google,
            model_id: "gemini-4-hydrogen".into(),
            request_count: 29,
            unpriced_requests: 0,
            usage: TokenUsage {
                input_tokens: 264_000,
                output_tokens: 58_600,
                reasoning_tokens: 19_200,
                cached_tokens: 60_000,
                cache_creation_tokens: 0,
                provider_cost_usd: None,
            },
            cost_usd: 0.78,
        },
        ModelCostBreakdown {
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-6-luna".into(),
            request_count: 19,
            unpriced_requests: 0,
            usage: TokenUsage {
                input_tokens: 112_000,
                output_tokens: 31_500,
                reasoning_tokens: 14_800,
                cached_tokens: 18_000,
                cache_creation_tokens: 0,
                provider_cost_usd: None,
            },
            cost_usd: 0.26,
        },
        ModelCostBreakdown {
            provider_kind: ProviderKind::Ollama,
            model_id: "qwen4:35b-a3b".into(),
            request_count: 41,
            unpriced_requests: 0,
            usage: TokenUsage {
                input_tokens: 294_000,
                output_tokens: 96_000,
                reasoning_tokens: 0,
                cached_tokens: 0,
                cache_creation_tokens: 0,
                provider_cost_usd: None,
            },
            cost_usd: 0.0,
        },
    ]);
    let usage_chart = demo_usage_by_day(&cost_summary).chart();

    // MCP Servers & Tools
    let mcp_servers = vec![
        (
            McpServerConfig {
                id: "filesystem".into(),
                name: "filesystem".into(),
                transport: McpTransport::Stdio {
                    command: "npx".into(),
                    args: vec![
                        "-y".into(),
                        "@modelcontextprotocol/server-filesystem".into(),
                        "./workspace".into(),
                    ],
                    env: BTreeMap::new(),
                },
                enabled: true,
                tool_timeout_secs: None,
            },
            McpServerStatus::Connected { tool_count: 7 },
        ),
        (
            McpServerConfig {
                id: "github".into(),
                name: "github".into(),
                transport: McpTransport::Http {
                    url: "https://api.githubcopilot.com/mcp".into(),
                    headers: BTreeMap::new(),
                },
                enabled: true,
                tool_timeout_secs: None,
            },
            McpServerStatus::Connected { tool_count: 12 },
        ),
        (
            McpServerConfig {
                id: "postgres".into(),
                name: "postgres-readonly".into(),
                transport: McpTransport::Stdio {
                    command: "uvx".into(),
                    args: vec!["mcp-server-postgres".into()],
                    env: BTreeMap::new(),
                },
                enabled: false,
                tool_timeout_secs: None,
            },
            McpServerStatus::Disconnected,
        ),
    ];

    let mcp_tools = vec![
        McpToolSpec {
            server_id: "filesystem".into(),
            name: "read_file".into(),
            description: "Read UTF-8 contents of a file inside the allowed workspace.".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            ..McpToolSpec::default()
        },
        McpToolSpec {
            server_id: "filesystem".into(),
            name: "list_directory".into(),
            description: "List entries in a directory.".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            ..McpToolSpec::default()
        },
        McpToolSpec {
            server_id: "github".into(),
            name: "get_pull_request".into(),
            description: "Fetch metadata and diff summary for a GitHub PR.".into(),
            input_schema: json!({"type": "object", "properties": {"number": {"type": "integer"}}}),
            ..McpToolSpec::default()
        },
    ];

    let mut context_gauge = ContextGauge::default();
    context_gauge.apply(TokenMeasurement::ToolSchemas {
        tokens: estimate_tool_schema_tokens(&mcp_tools),
    });

    let composer_attachments = vec![Attachment {
        id: shale_core::AttachmentId::new(),
        name: "shale_architecture.md".into(),
        mime_type: "text/markdown".into(),
        kind: AttachmentKind::File,
        size_bytes: 14_540,
        path: Some("docs/shale_architecture.md".into()),
        data_base64: None,
        blob_sha256: None,
    }];

    let quick_ask = QuickAskState {
        prompt: "Fastest Rust link and release size flags on Linux?".into(),
        answered_prompt: Some("Fastest Rust link and release size flags on Linux?".into()),
        answered_by: None,
        response: "Use `mold` with `clang` in `.cargo/config.toml` for sub-second incremental dev links, and combine `lto = \"thin\"`, `strip = true`, `codegen-units = 1`, and `opt-level = \"z\"` in `[profile.release]` to keep a full GPUI desktop binary well under **30 MB**.\n\n```toml\n[profile.release]\nlto = \"thin\"\nstrip = true\ncodegen-units = 1\nopt-level = \"z\"\n```".into(),
        reasoning: None,
        reasoning_expanded: None,
        provider_id: None,
        provider: ProviderKind::OpenAi,
        model_id: "gpt-6-luna".into(),
        model_picker_open: false,
        custom_model_selected: false,
        is_streaming: false,
        latency: Some(ResponseLatency::from_metrics(114, 1_420, 126)),
        usage: None,
        pricing: None,
        response_status: Some(MessageStatus::Complete),
        active_request_id: None,
        stopped_request_id: None,
        next_request_id: 1,
        error: None,
        pending_over_budget_confirm: None,
        ..QuickAskState::default()
    };

    let demo_citations = vec![
        KnowledgeCitation {
            index: 1,
            folder_id: "demo-shale".into(),
            folder_name: "shale".into(),
            path: "crates/shale-ui/src/views/thread.rs".into(),
            start_line: 44,
            end_line: 78,
            excerpt: "MessageScroller::new(\"shale-message-scroller\", self.scroller.clone(), ...) with native SumTree variable-height measurement.".into(),
            url: None,
            file_status: KnowledgeFileStatus::Unknown,
        },
        KnowledgeCitation {
            index: 2,
            folder_id: "demo-docs".into(),
            folder_name: "docs".into(),
            path: "architecture.md".into(),
            start_line: 112,
            end_line: 126,
            excerpt: "Coalesce streaming deltas every 8 ms and call remeasure_items(ix..ix+1) so 10,000-message threads hold 120 FPS.".into(),
            url: None,
            file_status: KnowledgeFileStatus::Unknown,
        },
    ];

    let knowledge_folders = vec![KnowledgeFolder {
        id: "demo-docs".into(),
        name: "docs".into(),
        path: "./docs".into(),
        indexed_files: 24,
        chunk_count: 148,
        semantic_chunk_count: None,
        enabled: true,
        index_report: None,
        index_state: KnowledgeIndexState::Ready,
        last_indexed_at: None,
        storage_bytes: None,
    }];

    let search_hits = vec![
        SearchHit {
            conversation_id: active_conv_id,
            conversation_title: "GPUI Virtualized Scroll & MCP Tools".into(),
            message_id: Some(a1_main_id),
            snippet: "Use `MessageScroller` backed by GPUI's `ListState` (`FollowMode::Tail`) for 10,000-message \u{E000}virtualized\u{E001} scrolling at 120 FPS...".into(),
            role: Role::Assistant,
            created_at: now - Duration::minutes(38),
            has_code: true,
            source: shale_core::SearchHitSource::Content,
            more_in_conversation: 0,
            archived: false,
            folder_id: None,
            tags: Vec::new(),
        },
        SearchHit {
            conversation_id: active_conv_id,
            conversation_title: "GPUI Virtualized Scroll & MCP Tools".into(),
            message_id: Some(u1_id),
            snippet: "How should we structure variable-height \u{E000}virtualized\u{E001} message rendering in GPUI without layout jitter during streaming?".into(),
            role: Role::User,
            created_at: now - Duration::minutes(41),
            has_code: false,
            source: shale_core::SearchHitSource::Content,
            more_in_conversation: 0,
            archived: false,
            folder_id: None,
            tags: Vec::new(),
        },
        SearchHit {
            conversation_id: conversations[1].id,
            conversation_title: "Full-Text Ranking & Snippets".into(),
            message_id: Some(MessageId::new()),
            snippet: "```sql\nSELECT message_id, bm25(messages_fts) FROM messages_fts WHERE messages_fts MATCH '\u{E000}virtualized\u{E001}' LIMIT 50;\n```".into(),
            role: Role::Assistant,
            created_at: now - Duration::minutes(35),
            has_code: true,
            source: shale_core::SearchHitSource::Content,
            more_in_conversation: 0,
            archived: false,
            folder_id: None,
            tags: Vec::new(),
        },
        SearchHit {
            conversation_id: conversations[2].id,
            conversation_title: "Arena 4-Column Synced Scroll".into(),
            message_id: Some(MessageId::new()),
            snippet: "Can we proportionally sync scroll offsets across all four \u{E000}virtualized\u{E001} Arena columns without feedback loops?".into(),
            role: Role::User,
            created_at: now - Duration::hours(2),
            has_code: false,
            source: shale_core::SearchHitSource::Content,
            more_in_conversation: 0,
            archived: false,
            folder_id: None,
            tags: Vec::new(),
        },
    ];

    let mut state = ShaleUiState {
        mode: AppMode::Chat,
        settings_tab: SettingsTab::UsageCost,
        sidebar_collapsed: false,
        inspector_collapsed: true,
        show_perf_chip: false,
        conversations,
        folders: vec![rust_folder],
        active_tree: Some(tree),
        active_provider: ProviderKind::Anthropic,
        active_model_id: DEFAULT_MODEL_ID.into(),
        model_params: ModelParams {
            temperature: Some(0.4),
            top_p: Some(0.95),
            max_tokens: Some(8192),
            reasoning_effort: Some(ReasoningEffort::Medium),
            system_prompt: Some(
                "You are a senior Rust and systems engineer. Prefer zero-copy, idiomatic, benchmark-backed answers."
                    .into(),
            ),
            tools_enabled: true,
            local_only: false,
        },
        configured_keys: vec![
            ProviderKind::Anthropic,
            ProviderKind::OpenAi,
            ProviderKind::Google,
        ],
        providers_loaded: true,
        presets_loaded: true,
        preferences_hydrated: true,
        presets,
        active_preset_id: rust_preset_id,
        mcp_servers,
        elicitations: Vec::new(),
        mcp_tools,
        context_gauge,
        mcp_paused_servers: Vec::new(),
        knowledge_folders,
        composer_attachments,
        arena_session,
        quick_ask,
        monthly_cost_summary: cost_summary.clone(),
        usage_charts: HashMap::from([(CostPeriod::Last30Days, Arc::new(usage_chart))]),
        cost_summaries: HashMap::from([(CostPeriod::Last30Days, cost_summary.clone())]),
        cost_summary,
        search_query: "virtualized".into(),
        search_hits,
        search_elapsed_ms: 4,
        local_ollama_detected: true,
        perf: PerfMetrics {
            rss_mb: 38.4,
            ..PerfMetrics::default()
        },
        token_rate_samples: vec![
            42., 48., 56., 61., 68., 72., 70., 76., 79., 82., 85., 81., 84., 88., 86., 83., 87.,
            90., 85., 84., 86., 89., 87., 84.,
        ],
        ..Default::default()
    };
    state.insert_message_citations(active_conv_id, a1_main_id, demo_citations);
    state.models = builtin_model_catalog();
    let arena_params = state.inherited_arena_params();
    if let Some(session) = &mut state.arena_session {
        for col in &mut session.columns {
            col.params = arena_params.clone();
        }
    }
    state.arena_slots = state.resolved_arena_targets();
    state
}

/// Builds a 10,000-message variable-height conversation state for virtualization tests.
///
/// Alternates short 1-line prompts, multi-paragraph technical explanations, 30–50 line
/// fenced code blocks, and Markdown tables so `MessageScroller` exercises true variable
/// row heights across 10,000 items.
#[must_use]
pub fn benchmark_10k_state() -> ShaleUiState {
    let mut conv = Conversation::new("10,000-Message Virtualization Stress Test");
    let conv_id = conv.id;
    let base_time = Utc::now() - Duration::hours(12);
    conv.created_at = base_time;

    let mut tree = ConversationTree::new(conv);
    let mut parent = None;

    for i in 0..10_000usize {
        let mut msg = if i % 2 == 0 {
            Message::user(
                conv_id,
                parent,
                format!("Turn #{i}: Summarize memory ownership and zero-copy parsing trade-offs."),
            )
        } else {
            let content = match (i / 2) % 4 {
                0 => format!(
                    "Short reply #{i}: Keep buffers borrowed across frames and reuse allocations."
                ),
                1 => format!(
                    "### Multi-paragraph analysis #{i}\n\nParagraph one explains how `SumTree` indexes variable-height list items in `O(log N)` time without measuring off-screen blocks.\n\nParagraph two covers coalescing streaming chunks every `8 ms` so frame times stay below `8.3 ms` at 120 Hz."
                ),
                2 => {
                    let mut code = format!(
                        "Code sample #{i}:\n\n```rust\npub fn bench_step_{i}() -> usize {{\n"
                    );
                    for line in 0..32 {
                        code.push_str(&format!(
                            "    let v{line} = {line}usize.wrapping_mul({i});\n"
                        ));
                    }
                    code.push_str("    v0\n}\n```");
                    code
                }
                _ => format!(
                    "Metrics table #{i}:\n\n| Metric | Value | Budget | Status |\n| --- | --- | --- | --- |\n| Frame p50 | 2.1 ms | 8.3 ms | Pass |\n| RSS | 39 MB | 50 MB | Pass |\n| Row | #{i} | 10,000 | Active |"
                ),
            };
            Message::assistant(
                conv_id,
                parent,
                ProviderKind::Anthropic,
                "claude-sonnet-5-5",
                content,
                MessageStatus::Complete,
            )
        };
        msg.created_at = base_time + Duration::milliseconds((i as i64) * 50);
        if let Ok(id) = tree.insert_message(msg) {
            parent = Some(id);
        }
    }

    let summary = ConversationSummary {
        id: conv_id,
        title: tree.conversation().title.clone(),
        folder_id: None,
        pinned: true,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: base_time,
        updated_at: Utc::now(),
        message_count: 10_000,
        preview: Some("10,000 variable-height messages".into()),
    };

    ShaleUiState {
        conversations: vec![summary],
        active_tree: Some(tree),
        ..Default::default()
    }
}

/// Builds a rich conversation fixture showcasing native GPUI LaTeX display math cards
/// and native GPUI Mermaid vector diagrams (`flowchart TD` and `sequenceDiagram`).
#[must_use]
pub fn demo_math_mermaid_state() -> ShaleUiState {
    let mut state = demo_showcase_state();
    let now = Utc::now();

    let mut conv = Conversation::new("Scaled Dot-Product Attention & Pipeline");
    conv.pinned = true;
    conv.created_at = now - Duration::minutes(12);
    conv.updated_at = now - Duration::seconds(10);
    let conv_id = conv.id;

    let mut tree = ConversationTree::new(conv);

    let mut u1 = Message::user(
        conv_id,
        None,
        "Show the scaled dot-product attention equation and a Mermaid architecture flowchart for Shale's hybrid local RAG retrieval pipeline.",
    );
    u1.created_at = now - Duration::minutes(11);
    let u1_id = tree.insert_message(u1).unwrap_or_else(|_| MessageId::new());

    let rich_reply = r#"Here is the scaled dot-product attention formulation with key dimension $d_k$ and softmax normalization:

$$
\text{Attention}(Q, K, V) = \text{softmax}\left(\frac{Q K^T}{\sqrt{d_k}}\right) V
$$

For hybrid local RAG retrieval, reciprocal rank fusion combines BM25 rank $r_1$ and cosine rank $r_2$:

$$
\text{RRF}(d) = \sum_{i=1}^{n} \frac{1}{k + r_i(d)}
$$

End-to-end local retrieval runs entirely off the UI thread:

```mermaid
flowchart LR
    Prompt([User Prompt]) --> Hybrid{Hybrid Search}
    Hybrid -->|BM25| FTS[SQLite FTS5]
    Hybrid -->|Cosine| Vec[Chunk Vectors]
    FTS --> RRF[RRF Ranker]
    Vec --> RRF
    RRF --> Cite([Cited Context])
```"#;

    let mut a1 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        rich_reply,
        MessageStatus::Complete,
    );
    a1.created_at = now - Duration::minutes(10);
    a1.usage = Some(TokenUsage {
        input_tokens: 920,
        output_tokens: 410,
        reasoning_tokens: 0,
        cached_tokens: 480,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    a1.latency = Some(ResponseLatency::from_metrics(152, 4_180, 410));
    let _ = tree.insert_message(a1);

    let summary = ConversationSummary {
        id: conv_id,
        title: "Scaled Dot-Product Attention & Pipeline".into(),
        folder_id: None,
        pinned: true,
        archived: false,
        tags: Vec::new(),
        preset_id: state.active_preset_id,
        created_at: now - Duration::minutes(12),
        updated_at: now - Duration::seconds(10),
        message_count: 2,
        preview: Some("Attention(Q,K,V) equation + Hybrid RAG Mermaid flowchart".into()),
    };
    state.conversations.insert(0, summary);
    state.active_tree = Some(tree);
    state.composer_attachments.clear();
    state
}
