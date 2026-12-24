//! Writes a corpus as portable JSON and as a ChatGPT export.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;
use shale_core::MessageId;

use super::corpus::{for_each_seeded_conversation, generate_corpus};
use super::{SeedConfig, SeededConversation};

/// Writes the portable Shale JSON corpus to `out_path` via buffered streaming I/O.
pub fn export_portable_json(config: SeedConfig, out_path: &Path) -> Result<(usize, usize)> {
    let corpus = generate_corpus(config)?;
    let conv_count = corpus.total_conversations;
    let msg_count = corpus.total_messages;
    let file = File::create(out_path)
        .with_context(|| format!("failed to create portable JSON at {}", out_path.display()))?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, &corpus)
        .context("failed to serialize portable seed corpus")?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok((conv_count, msg_count))
}

#[derive(Debug, Serialize)]
struct ChatGptExportConversation {
    pub(super) id: String,
    conversation_id: String,
    pub(super) title: String,
    create_time: f64,
    update_time: f64,
    current_node: Option<String>,
    default_model_slug: String,
    is_archived: bool,
    mapping: BTreeMap<String, ChatGptExportNode>,
}

#[derive(Debug, Serialize)]
struct ChatGptExportNode {
    pub(super) id: String,
    parent: Option<String>,
    children: Vec<String>,
    message: Option<ChatGptExportMessage>,
}

#[derive(Debug, Serialize)]
struct ChatGptExportMessage {
    pub(super) id: String,
    author: ChatGptExportAuthor,
    create_time: f64,
    status: &'static str,
    end_turn: bool,
    recipient: &'static str,
    pub(super) content: ChatGptExportContent,
    metadata: ChatGptExportMetadata,
}

#[derive(Debug, Serialize)]
struct ChatGptExportAuthor {
    role: String,
    pub(super) name: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct ChatGptExportContent {
    content_type: &'static str,
    parts: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ChatGptExportMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    model_slug: Option<String>,
}

/// Streams a ChatGPT-format `conversations.json` archive preserving every branch node,
/// sibling order, and `current_node` so identical datasets can be imported into
/// Shale (`ImportChatGpt`), Cherry Studio, and Chatbox.
pub fn export_chatgpt_json(config: SeedConfig, out_path: &Path) -> Result<(usize, usize)> {
    let file = File::create(out_path)
        .with_context(|| format!("failed to create ChatGPT JSON at {}", out_path.display()))?;
    let mut writer = BufWriter::new(file);
    writer.write_all(b"[\n")?;

    let mut total_convs = 0usize;
    let mut total_msgs = 0usize;

    for_each_seeded_conversation(config, |seeded| {
        if total_convs > 0 {
            writer.write_all(b",\n")?;
        }
        let doc = to_chatgpt_conversation(&seeded);
        serde_json::to_writer(&mut writer, &doc)
            .context("failed to write ChatGPT conversation record")?;
        total_convs += 1;
        total_msgs += seeded.messages.len();
        Ok(())
    })?;

    writer.write_all(b"\n]\n")?;
    writer.flush()?;
    Ok((total_convs, total_msgs))
}

fn to_chatgpt_conversation(seeded: &SeededConversation) -> ChatGptExportConversation {
    let root_id = format!("client-created-root-{}", seeded.conversation.id);
    let mut children_by_parent: BTreeMap<Option<MessageId>, Vec<MessageId>> = BTreeMap::new();
    for msg in &seeded.messages {
        children_by_parent
            .entry(msg.parent_id)
            .or_default()
            .push(msg.id);
    }

    let mut mapping = BTreeMap::new();
    let root_children: Vec<String> = children_by_parent
        .get(&None)
        .map(|ids| ids.iter().map(ToString::to_string).collect())
        .unwrap_or_default();

    mapping.insert(
        root_id.clone(),
        ChatGptExportNode {
            id: root_id.clone(),
            parent: None,
            children: root_children,
            message: None,
        },
    );

    for msg in &seeded.messages {
        let id_str = msg.id.to_string();
        let parent_str = msg
            .parent_id
            .map_or_else(|| root_id.clone(), |pid| pid.to_string());
        let kids: Vec<String> = children_by_parent
            .get(&Some(msg.id))
            .map(|ids| ids.iter().map(ToString::to_string).collect())
            .unwrap_or_default();

        mapping.insert(
            id_str.clone(),
            ChatGptExportNode {
                id: id_str.clone(),
                parent: Some(parent_str),
                children: kids,
                message: Some(ChatGptExportMessage {
                    id: id_str,
                    author: ChatGptExportAuthor {
                        role: msg.role.to_string(),
                        name: None,
                    },
                    create_time: datetime_to_f64(msg.created_at),
                    status: "finished_successfully",
                    end_turn: true,
                    recipient: "all",
                    content: ChatGptExportContent {
                        content_type: "text",
                        parts: vec![msg.content.clone()],
                    },
                    metadata: ChatGptExportMetadata {
                        model_slug: msg.model_id.clone(),
                    },
                }),
            },
        );
    }

    let conv_id_str = seeded.conversation.id.to_string();
    ChatGptExportConversation {
        id: conv_id_str.clone(),
        conversation_id: conv_id_str,
        title: seeded.conversation.title.clone(),
        create_time: datetime_to_f64(seeded.conversation.created_at),
        update_time: datetime_to_f64(seeded.conversation.updated_at),
        current_node: seeded.conversation.active_leaf.map(|id| id.to_string()),
        default_model_slug: "gpt-4.1".to_owned(),
        is_archived: false,
        mapping,
    }
}

fn datetime_to_f64(dt: DateTime<Utc>) -> f64 {
    (dt.timestamp() as f64) + (f64::from(dt.timestamp_subsec_micros()) / 1_000_000.0)
}
