//! Materializes parsed linear and graph conversations into [`ConversationTree`]s.

use std::collections::{HashMap, HashSet, VecDeque};

use chrono::{DateTime, Utc};
use shale_core::{Conversation, ConversationTree, Message, MessageId, MessageStatus};

use super::common::{
    ParsedBody, ParsedConversation, ParsedGraphNode, ParsedMessage, compute_fingerprint,
    derive_title, derive_uuid, micros_to_dt, resolve_conversation_id, resolve_message_id,
};
use super::types::{ImportReport, ImportSourceFormat};

struct GraphConversationInput {
    source_id: Option<String>,
    title: Option<String>,
    created_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
    nodes: Vec<ParsedGraphNode>,
    active_leaf_source_id: Option<String>,
}

pub(super) fn materialize_conversation(
    format: ImportSourceFormat,
    parsed: ParsedConversation,
    exported_name: &str,
    report: &mut ImportReport,
) -> Option<ConversationTree> {
    let keep_blank = matches!(parsed.body, ParsedBody::DelimitedLinear(_));
    match parsed.body {
        ParsedBody::NativeTree(tree) => {
            if tree.is_empty() {
                report.push_warning("skipped empty Shale JSON conversation");
                return None;
            }
            Some(*tree)
        }
        ParsedBody::Linear(raw_msgs) | ParsedBody::DelimitedLinear(raw_msgs) => {
            let visible: Vec<ParsedMessage> = raw_msgs
                .into_iter()
                .filter(|m| keep_blank || !m.content.trim().is_empty())
                .collect();
            if visible.is_empty() {
                report.push_warning(no_visible_messages(format, exported_name));
                return None;
            }

            let fp = compute_fingerprint(parsed.title.as_deref(), &visible);
            let conv_id = resolve_conversation_id(format, parsed.source_id.as_deref(), &fp);

            let base_micros = parsed
                .created_at
                .map(|dt| dt.timestamp_micros())
                .or_else(|| {
                    visible
                        .iter()
                        .filter_map(|m| m.created_at.map(|dt| dt.timestamp_micros()))
                        .min()
                })
                .or_else(|| parsed.updated_at.map(|dt| dt.timestamp_micros()))
                .unwrap_or_else(|| Utc::now().timestamp_micros());

            let mut seen_ids: HashSet<MessageId> = HashSet::with_capacity(visible.len());
            let mut messages: Vec<Message> = Vec::with_capacity(visible.len());
            let mut prev_id: Option<MessageId> = None;
            let mut prev_micros: Option<i64> = None;

            for (idx, pm) in visible.into_iter().enumerate() {
                let mut msg_id =
                    resolve_message_id(format, conv_id, pm.source_id.as_deref(), idx, false);
                if !seen_ids.insert(msg_id) {
                    msg_id = resolve_message_id(format, conv_id, None, idx, true);
                    let mut salt = idx;
                    while !seen_ids.insert(msg_id) {
                        salt = salt.saturating_add(1);
                        msg_id = MessageId::from_uuid(derive_uuid(
                            "dedup-message",
                            &conv_id.to_string(),
                            &salt.to_string(),
                        ));
                    }
                }

                let own_micros = pm.created_at.map(|dt| dt.timestamp_micros());
                let t = match prev_micros {
                    Some(prev) => own_micros
                        .unwrap_or(prev.saturating_add(1))
                        .max(prev.saturating_add(1)),
                    None => own_micros.unwrap_or(base_micros),
                };
                prev_micros = Some(t);

                messages.push(Message {
                    id: msg_id,
                    conversation_id: conv_id,
                    parent_id: prev_id,
                    role: pm.role,
                    content: pm.content,
                    reasoning: pm.reasoning,
                    reasoning_origin: None,
                    model_id: pm.model_id,
                    provider_id: pm.provider_id,
                    attachments: pm.attachments,
                    tool_calls: Vec::new(),
                    citations: Vec::new(),
                    usage: None,
                    latency: None,
                    pricing: None,
                    created_at: micros_to_dt(t),
                    status: MessageStatus::Complete,
                    error_kind: None,
                    fallback_from_model: None,
                    outside_origins: None,
                });
                prev_id = Some(msg_id);
            }

            let title = derive_title(parsed.title.as_deref(), &messages);
            let min_time = messages.first().map_or_else(Utc::now, |m| m.created_at);
            let max_time = messages.last().map_or(min_time, |m| m.created_at);

            let conversation = Conversation {
                id: conv_id,
                title,
                folder_id: None,
                folder_context: None,
                pinned: false,
                archived: false,
                tags: Vec::new(),
                preset_id: None,
                model_binding: None,
                model_params: None,
                created_at: parsed.created_at.unwrap_or(min_time),
                updated_at: parsed.updated_at.unwrap_or(max_time),
                active_leaf: prev_id,
            };

            match ConversationTree::from_messages(conversation, messages) {
                Ok(tree) => Some(tree),
                Err(err) => {
                    report.push_warning(format!("skipped invalid conversation tree: {err}"));
                    None
                }
            }
        }
        ParsedBody::Graph {
            nodes,
            active_leaf_source_id,
        } => materialize_graph_conversation(
            format,
            GraphConversationInput {
                source_id: parsed.source_id,
                title: parsed.title,
                created_at: parsed.created_at,
                updated_at: parsed.updated_at,
                nodes,
                active_leaf_source_id,
            },
            exported_name,
            report,
        ),
    }
}

fn no_visible_messages(format: ImportSourceFormat, exported_name: &str) -> String {
    format!("skipped {format} conversation {exported_name}: it has no visible messages")
}

fn materialize_graph_conversation(
    format: ImportSourceFormat,
    input: GraphConversationInput,
    exported_name: &str,
    report: &mut ImportReport,
) -> Option<ConversationTree> {
    let GraphConversationInput {
        source_id,
        title,
        created_at,
        updated_at,
        nodes,
        active_leaf_source_id,
    } = input;

    if nodes.is_empty() {
        report.push_warning("skipped conversation with empty message graph");
        return None;
    }

    let mut node_map: HashMap<String, ParsedGraphNode> = HashMap::with_capacity(nodes.len());
    let mut insertion_order: Vec<String> = Vec::with_capacity(nodes.len());
    for node in nodes {
        if !node_map.contains_key(&node.source_id) {
            insertion_order.push(node.source_id.clone());
        }
        node_map.insert(node.source_id.clone(), node);
    }

    let kept_keys: HashSet<String> = node_map
        .iter()
        .filter_map(|(k, n)| {
            n.message
                .as_ref()
                .filter(|m| !m.content.trim().is_empty())
                .map(|_| k.clone())
        })
        .collect();

    if kept_keys.is_empty() {
        report.push_warning(no_visible_messages(format, exported_name));
        return None;
    }

    // Build pre-order traversal index for deterministic sibling ordering.
    let mut roots: Vec<String> = insertion_order
        .iter()
        .filter(|k| {
            node_map
                .get(*k)
                .and_then(|n| n.parent_source_id.as_deref())
                .is_none_or(|p| !node_map.contains_key(p))
        })
        .cloned()
        .collect();
    let mut visit_index: HashMap<String, usize> = HashMap::with_capacity(node_map.len());
    let starts: Vec<String> = roots
        .drain(..)
        .chain(insertion_order.iter().cloned())
        .collect();
    for start in starts {
        if visit_index.contains_key(&start) {
            continue;
        }
        let mut stack = vec![start];
        while let Some(key) = stack.pop() {
            if visit_index.contains_key(&key) {
                continue;
            }
            let idx = visit_index.len();
            visit_index.insert(key.clone(), idx);
            if let Some(node) = node_map.get(&key) {
                for child in node.children_order.iter().rev() {
                    if node_map.contains_key(child) {
                        stack.push(child.clone());
                    }
                }
            }
        }
    }

    // Resolve each kept node's nearest kept ancestor, walking through dropped nodes safely.
    // The dropped nodes on the way are remembered, because a crafted file can hang very
    // many messages below one long chain of them.
    let mut ancestor_of_dropped: HashMap<&str, Option<&str>> = HashMap::new();
    let mut resolve_ancestor = |start: Option<&str>| -> Option<String> {
        let mut passed: Vec<&str> = Vec::new();
        let mut visited: HashSet<&str> = HashSet::new();
        let mut cursor = start;
        let found = loop {
            let Some((key, node)) = cursor.and_then(|key| node_map.get_key_value(key)) else {
                break None;
            };
            if kept_keys.contains(key) {
                break Some(key.as_str());
            }
            if let Some(&known) = ancestor_of_dropped.get(key.as_str()) {
                break known;
            }
            if !visited.insert(key) {
                break None;
            }
            passed.push(key);
            cursor = node.parent_source_id.as_deref();
        };
        for key in passed {
            ancestor_of_dropped.insert(key, found);
        }
        found.map(str::to_owned)
    };

    let mut kept_parent: HashMap<String, Option<String>> = HashMap::with_capacity(kept_keys.len());
    for key in &kept_keys {
        let raw_parent = node_map
            .get(key)
            .and_then(|n| n.parent_source_id.as_deref());
        let resolved = resolve_ancestor(raw_parent);
        if resolved.as_deref() == Some(key.as_str()) {
            report.push_warning("skipped conversation with self-referencing message node");
            return None;
        }
        kept_parent.insert(key.clone(), resolved);
    }

    // Build adjacency list and sort siblings by traversal order then timestamp.
    let mut children: HashMap<Option<String>, Vec<String>> = HashMap::new();
    for (key, parent) in &kept_parent {
        children
            .entry(parent.clone())
            .or_default()
            .push(key.clone());
    }
    for list in children.values_mut() {
        list.sort_by(|a, b| {
            let va = visit_index.get(a).copied().unwrap_or(usize::MAX);
            let vb = visit_index.get(b).copied().unwrap_or(usize::MAX);
            va.cmp(&vb).then_with(|| a.cmp(b))
        });
    }

    // Assign strictly increasing timestamps via BFS so sibling order is preserved.
    let min_msg_micros = kept_keys
        .iter()
        .filter_map(|k| {
            node_map
                .get(k)
                .and_then(|n| n.message.as_ref())
                .and_then(|m| m.created_at)
                .map(|dt| dt.timestamp_micros())
        })
        .min();
    let base_root = created_at
        .map(|dt| dt.timestamp_micros())
        .or(min_msg_micros)
        .or_else(|| updated_at.map(|dt| dt.timestamp_micros()))
        .unwrap_or_else(|| Utc::now().timestamp_micros());

    let mut times: HashMap<String, i64> = HashMap::with_capacity(kept_keys.len());
    let mut queue: VecDeque<Option<String>> = VecDeque::new();
    queue.push_back(None);
    while let Some(parent) = queue.pop_front() {
        let parent_time = parent.as_ref().and_then(|p| times.get(p).copied());
        let mut last_sibling: Option<i64> = None;
        if let Some(child_keys) = children.get(&parent) {
            for key in child_keys {
                let own = node_map
                    .get(key)
                    .and_then(|n| n.message.as_ref())
                    .and_then(|m| m.created_at)
                    .map(|dt| dt.timestamp_micros());
                let mut t = match parent_time {
                    Some(pt) => own
                        .unwrap_or(pt.saturating_add(1))
                        .max(pt.saturating_add(1)),
                    None => own.unwrap_or(base_root),
                };
                if let Some(prev) = last_sibling {
                    t = t.max(prev.saturating_add(1));
                }
                last_sibling = Some(t);
                times.insert(key.clone(), t);
                queue.push_back(Some(key.clone()));
            }
        }
    }

    if times.len() != kept_keys.len() {
        report.push_warning("skipped conversation with cyclic parent references");
        return None;
    }

    let fp = format!("{}:{}", title.as_deref().unwrap_or(""), kept_keys.len());
    let conv_id = resolve_conversation_id(format, source_id.as_deref(), &fp);

    let mut sorted_keys: Vec<String> = kept_keys.iter().cloned().collect();
    sorted_keys.sort_by(|a, b| {
        let ta = times.get(a).copied().unwrap_or(0);
        let tb = times.get(b).copied().unwrap_or(0);
        let va = visit_index.get(a).copied().unwrap_or(usize::MAX);
        let vb = visit_index.get(b).copied().unwrap_or(usize::MAX);
        ta.cmp(&tb).then(va.cmp(&vb)).then_with(|| a.cmp(b))
    });

    let mut id_map: HashMap<String, MessageId> = HashMap::with_capacity(sorted_keys.len());
    let mut used_ids: HashSet<MessageId> = HashSet::with_capacity(sorted_keys.len());
    for (idx, key) in sorted_keys.iter().enumerate() {
        let mut mid = resolve_message_id(format, conv_id, Some(key), idx, false);
        if !used_ids.insert(mid) {
            mid = resolve_message_id(format, conv_id, Some(key), idx, true);
            used_ids.insert(mid);
        }
        id_map.insert(key.clone(), mid);
    }

    let mut messages: Vec<Message> = Vec::with_capacity(sorted_keys.len());
    for key in &sorted_keys {
        let Some(node) = node_map.get(key) else {
            continue;
        };
        let Some(pm) = node.message.as_ref() else {
            continue;
        };
        let Some(&msg_id) = id_map.get(key) else {
            continue;
        };
        let parent_id = kept_parent
            .get(key)
            .and_then(Option::as_ref)
            .and_then(|pk| id_map.get(pk).copied());
        let t = times.get(key).copied().unwrap_or(base_root);
        messages.push(Message {
            id: msg_id,
            conversation_id: conv_id,
            parent_id,
            role: pm.role,
            content: pm.content.clone(),
            reasoning: pm.reasoning.clone(),
            reasoning_origin: None,
            model_id: pm.model_id.clone(),
            provider_id: pm.provider_id,
            attachments: pm.attachments.clone(),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at: micros_to_dt(t),
            status: MessageStatus::Complete,
            error_kind: None,
            fallback_from_model: None,
            outside_origins: None,
        });
    }

    let resolved_active_leaf = active_leaf_source_id.as_deref().and_then(|cur| {
        if kept_keys.contains(cur) {
            id_map.get(cur).copied()
        } else {
            resolve_ancestor(Some(cur)).and_then(|anc| id_map.get(&anc).copied())
        }
    });

    let min_time = times.values().copied().min().unwrap_or(base_root);
    let max_time = times.values().copied().max().unwrap_or(min_time);
    let final_title = derive_title(title.as_deref(), &messages);

    let conversation = Conversation {
        id: conv_id,
        title: final_title,
        folder_id: None,
        folder_context: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        model_binding: None,
        model_params: None,
        created_at: created_at.unwrap_or_else(|| micros_to_dt(min_time)),
        updated_at: updated_at.unwrap_or_else(|| micros_to_dt(max_time)),
        active_leaf: resolved_active_leaf,
    };

    match ConversationTree::from_messages(conversation, messages) {
        Ok(tree) => Some(tree),
        Err(err) => {
            report.push_warning(format!("skipped invalid graph conversation: {err}"));
            None
        }
    }
}
