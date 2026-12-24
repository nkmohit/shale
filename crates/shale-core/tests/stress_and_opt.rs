//! Stress, performance, and property tests for `shale-core` optimizations:
//! - 10,000-depth linear tree stack-safety & sub-5ms Find-in-Chat
//! - 50-branch bushy tree invariants across 500 pseudo-random mutations
//! - Incremental Markdown block splitter & char-by-char streaming monotonicity
//! - Token/context budget estimator accuracy & pricing prefix precedence
//! - Built-in & community theme palette WCAG contrast and validity checks

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::json;
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, ConversationTree, MarkdownBlock,
    MarkdownBlockKind, Message, MessageId, MessageStatus, ModelPricing, ProviderKind,
    ShaleThemeTokens, ThemeAppearance, TokenUsage, ToolCallRecord, builtin_community_themes,
    default_model_pricing, estimate_context_usage, estimate_cost_for_model,
    estimate_message_tokens, estimate_tokens, split_frozen_and_tail, split_markdown_blocks,
};

struct XorShift64(u64);

impl XorShift64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn assert_tree_invariants(tree: &ConversationTree) {
    let active_leaf = tree
        .conversation()
        .active_leaf
        .expect("non-empty tree must have an active_leaf");
    assert!(
        tree.get(active_leaf).is_some(),
        "active_leaf must exist in tree"
    );

    let path = tree.current_active_path();
    assert!(!path.is_empty(), "active path must be non-empty");
    assert_eq!(path[0].parent_id, None, "active path must start at a root");
    assert_eq!(
        path.last().map(|m| m.id),
        Some(active_leaf),
        "active path must end at active_leaf"
    );
    for pair in path.windows(2) {
        assert_eq!(
            pair[1].parent_id,
            Some(pair[0].id),
            "every path step must link directly to its parent"
        );
    }

    let active_ids: HashSet<MessageId> = path.iter().map(|m| m.id).collect();
    let map = tree.subtree_map();
    assert_eq!(
        map.len(),
        tree.len(),
        "subtree_map must visit every message exactly once"
    );

    let mut seen = HashSet::with_capacity(map.len());
    let mut leaf_flags = 0usize;
    for node in &map {
        assert!(
            seen.insert(node.message_id),
            "duplicate message in subtree_map"
        );
        let msg = tree.get(node.message_id).expect("node exists in tree");
        assert_eq!(node.parent_id, msg.parent_id);
        assert_eq!(
            node.is_on_active_path,
            active_ids.contains(&node.message_id)
        );
        assert_eq!(node.is_active_leaf, node.message_id == active_leaf);
        if node.is_active_leaf {
            leaf_flags += 1;
        }
        assert!(node.sibling_index < node.sibling_count);
        let (sib_idx, sib_total, sib_slice) = tree.sibling_slice(node.message_id);
        assert_eq!(sib_idx, node.sibling_index);
        assert_eq!(sib_total, node.sibling_count);
        assert_eq!(sib_slice[sib_idx], node.message_id);
        assert_eq!(node.children, tree.children_of(Some(node.message_id)));
    }
    assert_eq!(leaf_flags, 1, "exactly one node must be the active leaf");
}

/// Runs `work` five times and returns its last result with the shortest time.
///
/// Other programs on a busy CI machine can only make a run slower, so the
/// fastest run is the one that shows what the code itself needs.
fn fastest_of_five<T>(mut work: impl FnMut() -> T) -> (T, Duration) {
    let mut timed_run = || {
        let started_at = Instant::now();
        let result = work();
        (result, started_at.elapsed())
    };
    let (mut result, mut shortest) = timed_run();
    for _ in 0..4 {
        let (next_result, elapsed) = timed_run();
        result = next_result;
        shortest = shortest.min(elapsed);
    }
    (result, shortest)
}

#[test]
fn linear_10k_tree_traversal_subtree_map_search_and_branch_switch() {
    let conv = Conversation::new("10k Stress Chain");
    let conv_id = conv.id;

    let mut messages = Vec::with_capacity(10_000);
    let mut parent = None;
    let mut pivot_id = None;
    let mut expected_marker_ids = Vec::new();
    let mut expected_unicode_ids = Vec::new();

    for i in 0..10_000usize {
        let content = if i % 1_000 == 0 {
            format!("turn {i}: benchmark Needle_Token and second needle_token here")
        } else if i == 4_242 {
            "turn 4242: café au lait with Ωmega and 🦀".to_owned()
        } else {
            format!("turn {i}: ordinary prose message payload for linear stress test")
        };
        let msg = Message::user(conv_id, parent, content);
        if i == 5_000 {
            pivot_id = Some(msg.id);
        }
        if i % 1_000 == 0 {
            expected_marker_ids.push((i, msg.id));
        }
        if i == 4_242 {
            expected_unicode_ids.push(msg.id);
        }
        parent = Some(msg.id);
        messages.push(msg);
    }
    let original_leaf = parent.expect("chain has leaf");
    let pivot = pivot_id.expect("chain has pivot");

    let mut tree = ConversationTree::from_messages(conv, messages).expect("load 10k chain");
    assert_eq!(tree.len(), 10_000);
    assert_eq!(tree.conversation().active_leaf, Some(original_leaf));

    // Verify active_path on 10,000 depth.
    let active = tree.active_path(original_leaf);
    assert_eq!(active.len(), 10_000);
    assert_eq!(active[0].parent_id, None);
    assert_eq!(active[9_999].id, original_leaf);

    // Run subtree_map() on a constrained 512 KiB stack to guarantee zero recursion.
    let tree_clone = tree.clone();
    let subtree = std::thread::Builder::new()
        .name("subtree-10k-stack-check".into())
        .stack_size(512 * 1024)
        .spawn(move || tree_clone.subtree_map())
        .expect("spawn stack-checked thread")
        .join()
        .expect("subtree_map must not overflow a 512 KiB stack");

    assert_eq!(subtree.len(), 10_000);
    for (idx, node) in subtree.iter().enumerate() {
        assert_eq!(node.depth, idx);
        assert!(node.is_on_active_path);
        assert_eq!(node.is_active_leaf, idx == 9_999);
        assert_eq!(node.sibling_index, 0);
        assert_eq!(node.sibling_count, 1);
    }

    // Fast case-insensitive ASCII Find-in-Chat over 10,000 messages (< 5 ms).
    let (hits, search_elapsed) = fastest_of_five(|| tree.find_in_active_path("NEEDLE_TOKEN"));
    assert_eq!(hits.len(), expected_marker_ids.len());
    for (hit, (expected_idx, expected_id)) in hits.iter().zip(&expected_marker_ids) {
        assert_eq!(hit.message_id, *expected_id);
        assert_eq!(hit.path_index, *expected_idx);
        assert_eq!(hit.match_count, 2);
        assert_eq!(hit.byte_offsets.len(), 2);
        let content = &tree.get(hit.message_id).expect("msg").content;
        for &offset in &hit.byte_offsets {
            assert!(content.is_char_boundary(offset));
            assert!(
                content[offset..]
                    .to_ascii_lowercase()
                    .starts_with("needle_token")
            );
        }
    }
    assert!(
        search_elapsed.as_millis() < 5,
        "find_in_active_path(10_000) took {search_elapsed:?} (budget < 5 ms)"
    );

    // Unicode case-insensitive search (CAFÉ, ωmega, emoji) and empty query.
    let cafe_hits = tree.find_in_active_path("CAFÉ");
    assert_eq!(cafe_hits.len(), 1);
    assert_eq!(cafe_hits[0].message_id, expected_unicode_ids[0]);
    assert_eq!(cafe_hits[0].match_count, 1);
    let omega_hits = tree.find_in_active_path("ωMEGA");
    assert_eq!(omega_hits.len(), 1);
    assert_eq!(omega_hits[0].message_id, expected_unicode_ids[0]);
    let crab_hits = tree.find_in_active_path("🦀");
    assert_eq!(crab_hits.len(), 1);
    assert!(tree.find_in_active_path("").is_empty());

    // Branch at depth 5,000 and verify fast switch_sibling back and forth.
    let alt_branch = tree
        .edit_and_branch(pivot, "alternative turn 5000".into(), Vec::new())
        .expect("edit_and_branch");
    let alt_leaf = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(alt_branch),
            ProviderKind::Anthropic,
            "claude-sonnet-4-5",
            "alternative reply",
            MessageStatus::Complete,
        ))
        .expect("insert alt reply");

    let ((back_to_orig, switch_to_alt), switch_elapsed) = fastest_of_five(|| {
        let back_to_orig = tree.switch_sibling(alt_branch, -1).expect("switch back");
        let switch_to_alt = tree.switch_sibling(pivot, 1).expect("switch forward");
        (back_to_orig, switch_to_alt)
    });
    assert_eq!(back_to_orig, original_leaf);
    assert_eq!(switch_to_alt, alt_leaf);
    assert!(
        switch_elapsed.as_millis() < 50,
        "10k-depth switch_sibling round-trip took {switch_elapsed:?} (budget < 50 ms)"
    );
}

#[test]
fn bushy_50_branch_tree_invariants_across_500_random_ops() {
    let conv = Conversation::new("Bushy 50-Branch Tree");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let mut rng = XorShift64::new(0x5A1E_C0DE_1234_5678);

    let root = tree
        .insert_message(Message::user(conv_id, None, "Root prompt"))
        .expect("root");
    let mut all_ids = vec![root];

    // Seed 50 distinct branches under the root with 2-level sub-chains.
    for b in 0..50usize {
        let reply = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(root),
                ProviderKind::OpenAi,
                "gpt-4.1",
                format!("Branch {b} reply"),
                MessageStatus::Complete,
            ))
            .expect("branch reply");
        let follow_up = tree
            .insert_message(Message::user(
                conv_id,
                Some(reply),
                format!("Branch {b} follow-up"),
            ))
            .expect("follow-up");
        all_ids.push(reply);
        all_ids.push(follow_up);
    }
    assert_eq!(tree.children_of(Some(root)).len(), 50);
    assert_tree_invariants(&tree);

    let mut fork_checks = 0usize;
    for step in 0..500usize {
        let op = rng.gen_range(10);
        let picked = all_ids[rng.gen_range(all_ids.len())];
        match op {
            0..=3 => {
                // Append child message under a random existing node.
                let id = tree
                    .insert_message(Message::user(
                        conv_id,
                        Some(picked),
                        format!("step {step} child"),
                    ))
                    .expect("insert child");
                all_ids.push(id);
            }
            4..=6 => {
                // Non-destructive edit-and-branch on a random node.
                let id = tree
                    .edit_and_branch(picked, format!("step {step} edited"), Vec::new())
                    .expect("edit_and_branch");
                all_ids.push(id);
            }
            7..=8 => {
                // Switch sibling in a valid direction if multiple siblings exist.
                let (idx, total, _) = tree.sibling_slice(picked);
                if total > 1 {
                    let delta = if idx == 0 {
                        1
                    } else if idx + 1 == total || rng.gen_range(2) == 0 {
                        -1
                    } else {
                        1
                    };
                    let leaf = tree.switch_sibling(picked, delta).expect("switch_sibling");
                    assert_eq!(tree.conversation().active_leaf, Some(leaf));
                } else {
                    let leaf = tree.switch_to_branch(picked).expect("switch_to_branch");
                    assert_eq!(tree.conversation().active_leaf, Some(leaf));
                }
            }
            _ => {
                // Fork conversation at picked node and verify forked tree invariants.
                let forked = tree
                    .fork_from(picked, format!("Fork at step {step}"))
                    .expect("fork_from");
                let orig_path = tree.active_path(picked);
                let forked_path = forked.current_active_path();
                assert_eq!(forked.len(), orig_path.len());
                assert_eq!(forked_path.len(), orig_path.len());
                for (orig, copy) in orig_path.iter().zip(forked_path.iter()) {
                    assert_eq!(orig.content, copy.content);
                    assert_ne!(orig.id, copy.id);
                    assert_eq!(copy.conversation_id, forked.conversation().id);
                }
                assert_tree_invariants(&forked);
                fork_checks += 1;
            }
        }

        if step % 25 == 0 || step == 499 {
            assert_tree_invariants(&tree);
        }
    }

    assert!(
        fork_checks > 0,
        "expected at least one fork invariant check"
    );
}

#[test]
fn markdown_unclosed_and_nested_code_fences() {
    // 1. Unclosed code fence remains classified as CodeFence without freezing.
    let unclosed = "# Intro\n\n```rust\nfn stream() {\n    let x = 1;";
    let blocks = split_markdown_blocks(unclosed);
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].kind, MarkdownBlockKind::Heading { level: 1 });
    assert_eq!(
        blocks[1].kind,
        MarkdownBlockKind::CodeFence {
            language: Some("rust".into()),
            fence_char: '`',
            fence_len: 3,
            closed: false,
        }
    );
    assert_eq!(
        blocks[1].as_str(unclosed),
        "```rust\nfn stream() {\n    let x = 1;"
    );

    let (frozen, tail) = split_frozen_and_tail(unclosed);
    assert_eq!(&unclosed[..frozen], "# Intro\n\n");
    assert_eq!(tail, "```rust\nfn stream() {\n    let x = 1;");

    // 2. Nested 4-backtick fence wrapping a 3-backtick inner code block.
    let nested = "````markdown\nHere is Rust:\n```rust\nfn main() {}\n```\nDone.\n````\n";
    let nested_blocks = split_markdown_blocks(nested);
    assert_eq!(nested_blocks.len(), 1);
    assert_eq!(
        nested_blocks[0].kind,
        MarkdownBlockKind::CodeFence {
            language: Some("markdown".into()),
            fence_char: '`',
            fence_len: 4,
            closed: true,
        }
    );
    assert_eq!(nested_blocks[0].as_str(nested), nested);
    let (nested_frozen, nested_tail) = split_frozen_and_tail(nested);
    assert_eq!(nested_frozen, nested.len());
    assert!(nested_tail.is_empty());

    // 3. Tilde fence with backticks inside.
    let tilde = "~~~python\nprint('```')\n~~~\n";
    let tilde_blocks = split_markdown_blocks(tilde);
    assert_eq!(tilde_blocks.len(), 1);
    assert_eq!(
        tilde_blocks[0].kind,
        MarkdownBlockKind::CodeFence {
            language: Some("python".into()),
            fence_char: '~',
            fence_len: 3,
            closed: true,
        }
    );

    // 4. CommonMark rule: backtick info strings cannot contain backticks.
    let inline_ticks = "```foo`bar\nnot a fence\n";
    let inline_blocks = split_markdown_blocks(inline_ticks);
    assert_eq!(inline_blocks.len(), 1);
    assert_eq!(inline_blocks[0].kind, MarkdownBlockKind::Paragraph);
}

#[test]
fn markdown_gfm_tables_headings_blockquotes_lists_and_breaks() {
    let doc = "\
## Architecture Summary

Shale separates pure domain logic from GPU rendering.

| Crate | Purpose | Zero I/O |
| :--- | :---: | ---: |
| `shale-core` | Tree \\| Tokens | Yes |
| `shale-ui` | GPUI views | Yes |

> All storage and HTTP work runs off the UI thread.
> Frame pacing stays below 8.3 ms.

- Fast startup
- Virtualized timeline
  with continuation line

1. Parse blocks
2. Cache frozen prefix

---

Final paragraph.
";

    let blocks = split_markdown_blocks(doc);
    let kinds: Vec<&MarkdownBlockKind> = blocks.iter().map(|b| &b.kind).collect();
    assert_eq!(
        kinds,
        vec![
            &MarkdownBlockKind::Heading { level: 2 },
            &MarkdownBlockKind::Paragraph,
            &MarkdownBlockKind::Table {
                column_count: 3,
                row_count: 2,
            },
            &MarkdownBlockKind::Blockquote,
            &MarkdownBlockKind::List { ordered: false },
            &MarkdownBlockKind::List { ordered: true },
            &MarkdownBlockKind::ThematicBreak,
            &MarkdownBlockKind::Paragraph,
        ]
    );
    assert!(
        blocks[2]
            .as_str(doc)
            .starts_with("| Crate | Purpose | Zero I/O |")
    );
    assert!(blocks[2].as_str(doc).contains("`shale-ui`"));
}

#[test]
fn markdown_streaming_char_by_char_monotonicity_and_additive_composition() {
    let doc = "\n\n# Streaming Rust & 日本語 🦀\n\n\
First paragraph with café and *emphasis*.\n\
| Col A | Col B |\n\
| :--- | ---: |\n\
| 1 | 2 |\n\
| 3 | 4 |\n\n\
````markdown\n\
Inside outer fence:\n\
```rust\n\
fn hello() { println!(\"🦀\"); }\n\
```\n\
````\n\
> Quoted line 1\n\
> Quoted line 2\n\
   \n\
- alpha\n\
- beta\n\
1. one\n\
2. two\n\
---\n\
Trailing paragraph without interrupting blank\n\
   indented continuation line\n\n";

    let mut prev_frozen = 0usize;
    let mut prev_frozen_blocks: Vec<MarkdownBlock> = Vec::new();

    let boundaries: Vec<usize> = doc
        .char_indices()
        .map(|(idx, _)| idx)
        .chain(std::iter::once(doc.len()))
        .collect();

    for end in boundaries {
        let prefix = &doc[..end];
        let (frozen_offset, tail) = split_frozen_and_tail(prefix);

        assert!(
            prefix.is_char_boundary(frozen_offset),
            "frozen offset {frozen_offset} is not a UTF-8 char boundary at prefix len {end}"
        );
        assert_eq!(tail, &prefix[frozen_offset..]);
        assert!(
            frozen_offset >= prev_frozen,
            "frozen offset shrank from {prev_frozen} to {frozen_offset} at prefix:\n{prefix:?}"
        );

        // Frozen blocks previously emitted must remain byte-for-byte identical.
        let re_parsed_prev = split_markdown_blocks(&prefix[..prev_frozen]);
        assert_eq!(
            re_parsed_prev, prev_frozen_blocks,
            "previously frozen blocks mutated at prefix len {end}"
        );

        // Additive composition: blocks(prefix) == blocks(frozen) ++ shifted(blocks(tail)).
        let full_blocks = split_markdown_blocks(prefix);
        let frozen_blocks = split_markdown_blocks(&prefix[..frozen_offset]);
        let mut combined = frozen_blocks.clone();
        for mut b in split_markdown_blocks(tail) {
            b.start += frozen_offset;
            b.end += frozen_offset;
            combined.push(b);
        }
        assert_eq!(
            full_blocks, combined,
            "additive composition violated at prefix len {end} (frozen={frozen_offset})"
        );

        prev_frozen = frozen_offset;
        prev_frozen_blocks = frozen_blocks;
    }

    assert_eq!(prev_frozen, doc.len());
}

#[test]
fn token_estimator_accuracy_code_prose_unicode_and_context_budget() {
    assert_eq!(estimate_tokens(""), 0);

    // Classic English pangram: 10 BPE tokens in cl100k_base / o200k_base.
    let pangram = "The quick brown fox jumps over the lazy dog.";
    let pangram_est = estimate_tokens(pangram);
    assert!(
        (9..=12).contains(&pangram_est),
        "expected ~10 tokens for pangram, got {pangram_est}"
    );

    // Longer prose (~80 BPE tokens in cl100k_base).
    let prose = "Shale is a GPU-native, local-first AI desktop client written in Rust. \
        It keeps every conversation stored locally in SQLite with full-text search, \
        supports non-destructive branching so you can explore alternate prompts without \
        losing history, and streams responses smoothly at 120 frames per second across \
        OpenAI, Anthropic, Google Gemini, OpenRouter, and local Ollama models.";
    let prose_est = estimate_tokens(prose);
    assert!(
        (65..=92).contains(&prose_est),
        "expected ~78 tokens for prose paragraph, got {prose_est}"
    );

    // Source code snippet (~30-40 BPE tokens).
    let code = "pub fn add(a: usize, b: usize) -> usize {\n    let sum = a.saturating_add(b);\n    sum\n}\n";
    let code_est = estimate_tokens(code);
    assert!(
        (24..=42).contains(&code_est),
        "expected ~32 tokens for Rust snippet, got {code_est}"
    );

    // Digits, CJK, and emoji.
    assert_eq!(estimate_tokens("1234567890"), 4);
    assert!(estimate_tokens("你好世界") >= 4);
    assert!(estimate_tokens("🚀🎉") >= 4);

    // Sub-millisecond throughput on 10 KiB text.
    let big_text = prose.repeat(30);
    let (big_tokens, elapsed) = fastest_of_five(|| estimate_tokens(&big_text));
    assert!(big_tokens > 1_500);
    assert!(
        elapsed.as_millis() < 5,
        "estimate_tokens on 10 KiB took {elapsed:?}"
    );

    // Message & context budget estimation (including reasoning, tool calls, attachments).
    let conv_id = shale_core::ConversationId::new();
    let mut m1 = Message::user(conv_id, None, prose);
    m1.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "diagram.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 120_000,
        path: Some("diagram.png".into()),
        data_base64: None,
    });
    let mut m2 = Message::assistant(
        conv_id,
        Some(m1.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-5",
        code,
        MessageStatus::Complete,
    );
    m2.reasoning = Some("Let us analyze the saturating addition carefully.".into());
    m2.tool_calls.push(ToolCallRecord::pending(
        "filesystem",
        "read_file",
        json!({"path": "crates/shale-core/src/tokens.rs", "limit": 200}),
    ));

    let t1 = estimate_message_tokens(&m1);
    let t2 = estimate_message_tokens(&m2);
    assert!(t1 > prose_est + 256);
    assert!(t2 > code_est + 10);

    let budget = estimate_context_usage(&[&m1, &m2], 1_000);
    assert_eq!(budget.used_tokens, t1 + t2);
    assert_eq!(budget.remaining_tokens, 1_000usize.saturating_sub(t1 + t2));
    assert!((budget.utilization_ratio - (t1 + t2) as f64 / 1_000.0).abs() < 1e-12);
    assert!(!budget.is_over_budget());

    // Over-budget & zero-window edge cases.
    let tight = estimate_context_usage(&[&m1, &m2], 100);
    assert!(tight.is_over_budget());
    assert_eq!(tight.remaining_tokens, 0);
    assert!(tight.is_near_limit(0.9));

    let zero_window = estimate_context_usage(&[&m1], 0);
    assert_eq!(zero_window.remaining_tokens, 0);
    assert_eq!(zero_window.utilization_ratio, 0.0);
}

#[test]
fn expanded_pricing_table_prefix_ordering_cached_math_and_local_models() {
    // OpenAI specific-prefix precedence.
    let gpt5 = default_model_pricing("gpt-5").expect("gpt-5");
    let gpt5_mini = default_model_pricing("gpt-5-mini").expect("gpt-5-mini");
    assert!(gpt5_mini.input_per_million_usd < gpt5.input_per_million_usd);

    let gpt41 = default_model_pricing("gpt-4.1").expect("gpt-4.1");
    let gpt41_mini = default_model_pricing("gpt-4.1-mini").expect("gpt-4.1-mini");
    assert!(gpt41_mini.input_per_million_usd < gpt41.input_per_million_usd);

    let gpt4o = default_model_pricing("gpt-4o").expect("gpt-4o");
    let gpt4o_mini = default_model_pricing("gpt-4o-mini").expect("gpt-4o-mini");
    assert!(gpt4o_mini.input_per_million_usd < gpt4o.input_per_million_usd);

    let o3 = default_model_pricing("o3").expect("o3");
    let o3_mini = default_model_pricing("o3-mini").expect("o3-mini");
    assert!(o3_mini.input_per_million_usd < o3.input_per_million_usd);
    assert!(default_model_pricing("o4-mini").is_some());

    // Anthropic specific-prefix precedence (4-5 before 4).
    let opus45 = default_model_pricing("claude-opus-4-5-20251101").expect("opus-4-5");
    let opus4 = default_model_pricing("claude-opus-4-20250514").expect("opus-4");
    assert_eq!(opus45.input_per_million_usd, 5.00);
    assert_eq!(opus4.input_per_million_usd, 15.00);

    let sonnet45 = default_model_pricing("anthropic/claude-sonnet-4-5").expect("sonnet-4-5");
    let sonnet4 = default_model_pricing("claude-sonnet-4-20250514").expect("sonnet-4");
    assert_eq!(sonnet45.input_per_million_usd, 3.00);
    assert_eq!(sonnet4.input_per_million_usd, 3.00);

    let haiku45 = default_model_pricing("claude-haiku-4-5-20251001").expect("haiku-4-5");
    let haiku35 = default_model_pricing("claude-3-5-haiku-20241022").expect("3-5-haiku");
    assert_eq!(haiku45.input_per_million_usd, 1.00);
    assert_eq!(haiku35.input_per_million_usd, 0.80);

    // Google Gemini specific-prefix precedence (flash-lite before flash).
    let g_pro = default_model_pricing("gemini-2.5-pro").expect("gemini-2.5-pro");
    let g_flash = default_model_pricing("gemini-2.5-flash").expect("gemini-2.5-flash");
    let g_lite = default_model_pricing("gemini-2.5-flash-lite").expect("gemini-2.5-flash-lite");
    assert!(g_lite.input_per_million_usd < g_flash.input_per_million_usd);
    assert!(g_flash.input_per_million_usd < g_pro.input_per_million_usd);

    // DeepSeek & Mistral.
    let ds_r1 = default_model_pricing("deepseek/deepseek-r1").expect("deepseek-r1");
    let ds_v3 = default_model_pricing("deepseek-v3").expect("deepseek-v3");
    let ds_chat = default_model_pricing("deepseek-chat").expect("deepseek-chat");
    assert!(ds_v3.input_per_million_usd < ds_r1.input_per_million_usd);
    assert_eq!(ds_v3, ds_chat);

    let m_large = default_model_pricing("mistralai/mistral-large-latest").expect("mistral-large");
    let m_small = default_model_pricing("mistral-small-latest").expect("mistral-small");
    assert!(m_small.input_per_million_usd < m_large.input_per_million_usd);
    assert!(default_model_pricing("codestral-latest").is_some());

    // Cached token clamping when cached_tokens exceeds input_tokens.
    let clamped_usage = TokenUsage {
        input_tokens: 100_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 500_000,
        cache_creation_tokens: 0,
    };
    let clamped_cost = opus45.estimate_cost_usd(&clamped_usage);
    // Clamped to 100k cached tokens at $0.50/1M = $0.05.
    assert!((clamped_cost - 0.05).abs() < 1e-9, "got {clamped_cost}");

    // Explicit local runtime prefixes always resolve as free.
    for local_id in [
        "ollama/llama3.3:70b",
        "ollama/deepseek-r1:8b",
        "lmstudio/qwen2.5-coder:14b",
    ] {
        assert_eq!(
            default_model_pricing(local_id),
            Some(ModelPricing::free()),
            "expected free pricing for {local_id}"
        );
    }

    let sample_usage = TokenUsage {
        input_tokens: 50_000,
        output_tokens: 10_000,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
    };
    // Bare open-weight ids are free on local providers, and unpriced (None) on cloud providers.
    for bare_open_weight in ["llama3.2:3b", "qwen3:8b"] {
        assert_eq!(default_model_pricing(bare_open_weight), None);
        assert_eq!(
            estimate_cost_for_model(ProviderKind::Ollama, bare_open_weight, &sample_usage),
            Some(0.0)
        );
        assert_eq!(
            estimate_cost_for_model(
                ProviderKind::OpenAiCompatible,
                bare_open_weight,
                &sample_usage
            ),
            None
        );
    }
    assert_eq!(
        estimate_cost_for_model(ProviderKind::LmStudio, "custom-gguf", &sample_usage),
        Some(0.0)
    );
    assert_eq!(default_model_pricing("   "), None);
}

#[test]
fn builtin_themes_palette_validity_serde_and_wcag_contrast() {
    let community = builtin_community_themes();
    assert_eq!(community.len(), 4);

    let names: HashSet<&str> = community.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains("Catppuccin Mocha"));
    assert!(names.contains("Gruvbox Dark"));
    assert!(names.contains("Tokyo Night"));
    assert!(names.contains("Rosé Pine Dawn"));

    let all_themes = shale_core::builtin_themes();
    assert_eq!(all_themes.len(), 8);

    for theme in &all_themes {
        assert!(!theme.name.trim().is_empty());
        assert!(theme.typography.prose_size_px > 0.0);
        assert!(theme.typography.code_size_px > 0.0);
        assert!(theme.typography.line_height >= 1.0);
        assert!(theme.layout.grid_unit_px > 0.0);

        // Appearance matches actual background luminance.
        let bg_lum = theme.background.relative_luminance();
        match theme.appearance {
            ThemeAppearance::Dark => assert!(
                bg_lum < 0.1,
                "dark theme {} has unexpectedly bright background luminance {bg_lum}",
                theme.name
            ),
            ThemeAppearance::Light => assert!(
                bg_lum > 0.7,
                "light theme {} has unexpectedly dark background luminance {bg_lum}",
                theme.name
            ),
        }

        // WCAG 2.1 AA contrast checks (>= 4.5:1) for primary text, muted labels, syntax comments, and accent controls.
        for (surf_name, surf) in [
            ("background", theme.background),
            ("surface", theme.surface),
            ("elevated_surface", theme.elevated_surface),
        ] {
            let text_ratio = theme.text.contrast_ratio_over(surf);
            assert!(
                text_ratio >= 4.5,
                "theme {} text/{surf_name} contrast {text_ratio:.2} < 4.5",
                theme.name
            );
            let muted_ratio = theme.text_muted.contrast_ratio_over(surf);
            assert!(
                muted_ratio >= 4.5,
                "theme {} text_muted/{surf_name} contrast {muted_ratio:.2} < 4.5",
                theme.name
            );
            let comment_ratio = theme.syntax.comment.contrast_ratio_over(surf);
            assert!(
                comment_ratio >= 4.5,
                "theme {} syntax.comment/{surf_name} contrast {comment_ratio:.2} < 4.5",
                theme.name
            );
        }
        let accent_fg = theme.accent_foreground.contrast_ratio_over(theme.accent);
        assert!(
            accent_fg >= 4.5,
            "theme {} accent_foreground/accent contrast {accent_fg:.2} < 4.5",
            theme.name
        );

        // Clean JSON round-trip.
        let serialized = serde_json::to_string(theme).expect("serialize theme");
        let roundtrip: ShaleThemeTokens =
            serde_json::from_str(&serialized).expect("deserialize theme");
        assert_eq!(*theme, roundtrip);
    }
}

/// Restored branch choices steer later switches, but never override the current branch and
/// never point at messages that are gone.
#[test]
fn restored_branch_choices_yield_to_the_active_branch_and_skip_missing_messages() {
    let conversation = Conversation::new("Branch choices");
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let started_at = chrono::Utc::now();
    let mut add = |parent, text: &str| {
        let mut message = Message::user(conversation_id, parent, text);
        message.created_at = started_at + chrono::Duration::seconds(tree.len() as i64);
        tree.insert_message(message).expect("insert message")
    };
    let root = add(None, "root");
    let first = add(Some(root), "first");
    let older = add(Some(first), "older");
    let newest = add(Some(first), "newest");
    let second = add(Some(root), "second");
    let rebuild = |active_leaf| {
        let mut conversation = tree.conversation().clone();
        conversation.active_leaf = Some(active_leaf);
        let messages = tree.all_messages().cloned().collect();
        ConversationTree::from_messages(conversation, messages).expect("rebuild tree")
    };
    let choices = [(first, older), (first, MessageId::new()), (second, newest)];

    let mut elsewhere = rebuild(second);
    elsewhere.restore_branch_choices(&choices);
    assert_eq!(elsewhere.branch_choices(), [(first, older)]);
    assert_eq!(elsewhere.conversation().active_leaf, Some(second));
    assert_eq!(elsewhere.switch_to_branch(first).unwrap(), older);

    let mut on_newest = rebuild(newest);
    on_newest.restore_branch_choices(&choices);
    assert_eq!(on_newest.switch_to_branch(first).unwrap(), newest);
}
