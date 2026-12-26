//! Conversations and branching trees made from the generated text.

use std::fmt::Write as _;

use anyhow::Result;
use chrono::{DateTime, TimeZone, Utc};
use shale_core::{
    Conversation, ConversationId, Folder, FolderId, Message, MessageId, MessageStatus,
    ProviderKind, ResponseLatency, Role, TokenUsage,
};

use crate::corpus::rare_reference;

use super::text::{TOPICS, generate_assistant_reply, generate_user_prompt};
use super::{
    BASE_EPOCH_SECS, BranchingTreeFixture, DeterministicRng, PortableSeedCorpus, SeedConfig,
    SeededConversation,
};

const FOLDER_NAMES: &[&str] = &[
    "Systems & Rust",
    "Database & SQLite",
    "Frontend & TypeScript",
    "Distributed & Inference",
];

const MODEL_ROTATION: &[(ProviderKind, &str)] = &[
    (ProviderKind::Anthropic, "claude-sonnet-4-20250514"),
    (ProviderKind::OpenAi, "gpt-4.1"),
    (ProviderKind::Google, "gemini-2.5-pro"),
    (ProviderKind::Ollama, "qwen2.5-coder:14b"),
    (ProviderKind::OpenAi, "o4-mini"),
    (ProviderKind::Google, "gemini-2.5-flash"),
];

/// Deterministically generates folders for a corpus seed.
#[must_use]
pub fn generate_folders(seed: u64) -> Vec<Folder> {
    let mut rng = DeterministicRng::new(seed ^ 0xF01D_E200);
    FOLDER_NAMES
        .iter()
        .enumerate()
        .map(|(idx, &name)| Folder {
            id: FolderId::from_uuid(rng.next_uuid()),
            name: name.to_owned(),
            sort_order: idx as i32,
            parent_id: None,
            instructions: None,
            default_preset_id: None,
        })
        .collect()
}

/// Streams deterministically generated conversations one at a time without holding
/// the entire corpus in memory simultaneously.
pub fn for_each_seeded_conversation<F>(
    config: SeedConfig,
    mut on_conv: F,
) -> Result<(Vec<Folder>, usize)>
where
    F: FnMut(SeededConversation) -> Result<()>,
{
    let folders = generate_folders(config.seed);
    let mut rng = DeterministicRng::new(config.seed);
    let mut remaining = config.total_messages;
    let mut conv_index = 0usize;

    while remaining > 0 {
        let target_len = remaining.min(config.messages_per_conversation.max(1));
        let has_branches = target_len >= 8 && rng.chance_pct(config.branch_conversation_pct);
        let seeded =
            build_one_conversation(&mut rng, conv_index, target_len, has_branches, &folders);
        remaining = remaining.saturating_sub(seeded.messages.len());
        on_conv(seeded)?;
        conv_index += 1;
    }

    Ok((folders, conv_index))
}

/// Generates a full [`PortableSeedCorpus`] in memory.
pub fn generate_corpus(config: SeedConfig) -> Result<PortableSeedCorpus> {
    let estimated_convs = config
        .total_messages
        .div_ceil(config.messages_per_conversation.max(1));
    let mut conversations = Vec::with_capacity(estimated_convs);
    let mut actual_messages = 0usize;

    let (folders, _) = for_each_seeded_conversation(config, |conv| {
        actual_messages += conv.messages.len();
        conversations.push(conv);
        Ok(())
    })?;

    Ok(PortableSeedCorpus {
        generator: "shale-bench".to_owned(),
        schema_version: 1,
        seed: config.seed,
        total_conversations: conversations.len(),
        total_messages: actual_messages,
        folders,
        conversations,
    })
}

/// Builds a single branching conversation tree with `total_messages` nodes and a
/// guaranteed sibling fork at `required_pivot_depth` (clamped when `total_messages` is small).
///
/// Designed for Gate 1 (`ConversationTree` 10,000-node load + `switch_sibling` at depth 1,000).
pub fn generate_single_branching_tree(
    seed: u64,
    total_messages: usize,
    required_pivot_depth: usize,
) -> Result<BranchingTreeFixture> {
    let count = total_messages.max(4);
    // Ensure main trunk reaches past `required_pivot_depth` while keeping realistic branch fan-out.
    let pivot_depth = required_pivot_depth.min(count.saturating_sub(3)).max(1);
    let trunk_len = (pivot_depth + 200)
        .min(count.saturating_sub(1))
        .max(pivot_depth + 1);

    let mut rng = DeterministicRng::new(seed ^ 0x72EE_10AD);
    let conv_id = ConversationId::from_uuid(rng.next_uuid());
    let mut tick_us: i64 = 0;
    let created_at = timestamp_from_offset_us(tick_us);

    let mut messages: Vec<Message> = Vec::with_capacity(count);
    let mut trunk_ids: Vec<MessageId> = Vec::with_capacity(trunk_len);

    // 1. Construct main trunk (`0..trunk_len`).
    let mut parent: Option<MessageId> = None;
    for depth in 0..trunk_len {
        tick_us += 1_000_000;
        let ts = timestamp_from_offset_us(tick_us);
        let msg = make_message(&mut rng, conv_id, parent, depth, ts, true);
        let id = msg.id;
        trunk_ids.push(id);
        messages.push(msg);
        parent = Some(id);
    }

    let pivot_primary_id = trunk_ids[pivot_depth];
    let pivot_parent_id = trunk_ids.get(pivot_depth.wrapping_sub(1)).copied();

    // 2. Construct guaranteed sibling branch at `pivot_depth` with its own descendant chain.
    let pivot_branch_budget = count.saturating_sub(messages.len());
    let pivot_chain_len = pivot_branch_budget.clamp(1, 32);
    let mut pivot_alt_sibling_id = pivot_primary_id;
    let mut branch_parent = pivot_parent_id;

    for step in 0..pivot_chain_len {
        tick_us += 1_000_000;
        let ts = timestamp_from_offset_us(tick_us);
        let msg = make_message(
            &mut rng,
            conv_id,
            branch_parent,
            pivot_depth + step,
            ts,
            true,
        );
        if step == 0 {
            pivot_alt_sibling_id = msg.id;
        }
        branch_parent = Some(msg.id);
        messages.push(msg);
    }

    // 3. Distribute remaining nodes across realistic side branches along the trunk.
    let mut anchor_cursor = 12usize;
    while messages.len() < count {
        let anchor_depth = anchor_cursor % trunk_len;
        anchor_cursor = anchor_cursor.wrapping_add(19);
        let anchor_parent = if anchor_depth == 0 {
            None
        } else {
            Some(trunk_ids[anchor_depth - 1])
        };
        let remaining = count - messages.len();
        let side_len = rng.next_range(4, 28).min(remaining);
        let mut side_parent = anchor_parent;
        for step in 0..side_len {
            tick_us += 1_000_000;
            let ts = timestamp_from_offset_us(tick_us);
            // Keep side-branch payloads concise after rich samples so 10k fixture builds instantaneously.
            let compact = messages.len() > 2_000 && !rng.chance_pct(15);
            let msg = make_message(
                &mut rng,
                conv_id,
                side_parent,
                anchor_depth + step,
                ts,
                compact,
            );
            side_parent = Some(msg.id);
            messages.push(msg);
        }
    }

    let active_leaf = trunk_ids.last().copied();
    let updated_at = timestamp_from_offset_us(tick_us);
    let conversation = Conversation {
        id: conv_id,
        title: format!("Branching Architecture Session ({count} msgs)"),
        folder_id: None,
        folder_context: None,
        pinned: true,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        model_binding: None,
        model_params: None,
        created_at,
        updated_at,
        active_leaf,
    };

    Ok(BranchingTreeFixture {
        conversation,
        messages,
        pivot_primary_id,
        pivot_alt_sibling_id,
        pivot_depth,
    })
}

fn build_one_conversation(
    rng: &mut DeterministicRng,
    conv_index: usize,
    target_len: usize,
    has_branches: bool,
    folders: &[Folder],
) -> SeededConversation {
    let conv_id = ConversationId::from_uuid(rng.next_uuid());
    let base_us = (conv_index as i64) * 600_000_000;
    let mut tick_us = base_us;
    let created_at = timestamp_from_offset_us(tick_us);

    let fallback_topic = &TOPICS[0];
    let &(topic_title, tag, symbol) = rng.pick(TOPICS, fallback_topic);
    let title = format!("{topic_title} #{conv_index:04} [{tag}/{symbol}]");
    let folder_id = if !folders.is_empty() && rng.chance_pct(75) {
        Some(folders[conv_index % folders.len()].id)
    } else {
        None
    };
    let pinned = conv_index < 6;

    let mut messages = Vec::with_capacity(target_len);
    let trunk_len = if has_branches {
        ((target_len * 3) / 4).max(4)
    } else {
        target_len
    };

    let mut trunk_ids = Vec::with_capacity(trunk_len);
    let mut parent: Option<MessageId> = None;

    for turn_idx in 0..trunk_len {
        tick_us += 1_000_000;
        let ts = timestamp_from_offset_us(tick_us);
        let msg = make_message(rng, conv_id, parent, turn_idx, ts, false);
        trunk_ids.push(msg.id);
        parent = Some(msg.id);
        messages.push(msg);
    }

    let active_leaf = trunk_ids.last().copied();

    // Add realistic sibling branches (edited user prompt + regenerated assistant response)
    // until `messages.len() == target_len`.
    while messages.len() < target_len {
        let branch_depth = rng.next_range(1, trunk_ids.len().saturating_sub(1).max(1));
        let branch_parent = if branch_depth == 0 {
            None
        } else {
            trunk_ids.get(branch_depth - 1).copied()
        };
        let remaining = target_len - messages.len();
        let branch_len = rng.next_range(2, 6).min(remaining);
        let mut cur_parent = branch_parent;
        for step in 0..branch_len {
            tick_us += 1_000_000;
            let ts = timestamp_from_offset_us(tick_us);
            let msg = make_message(rng, conv_id, cur_parent, branch_depth + step, ts, false);
            cur_parent = Some(msg.id);
            messages.push(msg);
        }
    }

    // One to five messages share a reference that no other conversation contains.
    for message in messages.iter_mut().take(1 + conv_index % 5) {
        let _ = write!(
            message.content,
            "\n\nReference: {}",
            rare_reference(conv_index)
        );
    }

    let updated_at = timestamp_from_offset_us(tick_us);
    let conversation = Conversation {
        id: conv_id,
        title,
        folder_id,
        folder_context: None,
        pinned,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        model_binding: None,
        model_params: None,
        created_at,
        updated_at,
        active_leaf,
    };

    SeededConversation {
        conversation,
        messages,
    }
}

fn make_message(
    rng: &mut DeterministicRng,
    conversation_id: ConversationId,
    parent_id: Option<MessageId>,
    depth: usize,
    created_at: DateTime<Utc>,
    compact_mode: bool,
) -> Message {
    let id = MessageId::from_uuid(rng.next_uuid());
    let is_user = depth.is_multiple_of(2);

    if is_user {
        let content = generate_user_prompt(rng, depth, compact_mode);
        Message {
            id,
            conversation_id,
            parent_id,
            role: Role::User,
            content,
            reasoning: None,
            reasoning_origin: None,
            model_id: None,
            provider_id: None,
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at,
            status: MessageStatus::Complete,
            error_kind: None,
            fallback_from_model: None,
            outside_origins: None,
        }
    } else {
        let fallback_model = &MODEL_ROTATION[0];
        let &(provider, model_id) = rng.pick(MODEL_ROTATION, fallback_model);
        let content = generate_assistant_reply(rng, depth, compact_mode);
        let reasoning = if !compact_mode && rng.chance_pct(25) {
            Some(format!(
                "Evaluating invariants at depth {depth}: checking memory alignment, tail latency p99 bounds, and cancellation safety."
            ))
        } else {
            None
        };
        let input_tokens = 120 + (rng.next_range(20, 600) as u64);
        let output_tokens = ((content.len() / 4).max(24)) as u64;
        let reasoning_tokens = reasoning.as_ref().map_or(0, |r| (r.len() / 4) as u64);
        let cached_tokens = if rng.chance_pct(40) {
            input_tokens / 2
        } else {
            0
        };
        let ttft_ms = rng.next_range(45, 240) as u64;
        let gen_ms = ((output_tokens * 1000) / (rng.next_range(55, 140) as u64)).max(10);
        let total_ms = ttft_ms + gen_ms;

        Message {
            id,
            conversation_id,
            parent_id,
            role: Role::Assistant,
            content,
            reasoning,
            reasoning_origin: None,
            model_id: Some(model_id.to_owned()),
            provider_id: Some(provider),
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: Some(TokenUsage {
                input_tokens,
                output_tokens,
                reasoning_tokens,
                cached_tokens,
                cache_creation_tokens: 0,
                provider_cost_usd: None,
            }),
            latency: Some(ResponseLatency::from_metrics(
                ttft_ms,
                total_ms,
                output_tokens,
            )),
            pricing: None,
            created_at,
            status: MessageStatus::Complete,
            error_kind: None,
            fallback_from_model: None,
            outside_origins: None,
        }
    }
}

fn timestamp_from_offset_us(offset_us: i64) -> DateTime<Utc> {
    let secs = BASE_EPOCH_SECS + offset_us.div_euclid(1_000_000);
    let micros = offset_us.rem_euclid(1_000_000) as u32;
    Utc.timestamp_opt(secs, micros * 1_000)
        .single()
        .unwrap_or_default()
}
