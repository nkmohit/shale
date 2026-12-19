//! Streaming parser for Anthropic Claude `conversations.json` exports.

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use shale_core::{Attachment, AttachmentId, AttachmentKind, ProviderKind, Role};

use crate::error::{StoreError, StoreResult};

use super::common::{
    ParsedBody, ParsedConversation, ParsedGraphNode, ParsedMessage, derive_uuid,
    first_trimmed_non_empty, infer_provider, parse_role,
};
use super::persist::TxPersister;
use super::serde_helpers::{
    LenientOptString, OptionObject, RawContent, RawModelName, RawTimestamp, de_lenient_opt_string,
    de_lenient_opt_u64, de_lenient_opt_vec,
};

#[derive(Deserialize, Default)]
struct RawClaudeConversation {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default)]
    updated_at: RawTimestamp,
    #[serde(default)]
    model: RawModelName,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    current_leaf_message_uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    chat_messages: Option<Vec<OptionObject<RawClaudeMessage>>>,
}

#[derive(Deserialize, Default)]
struct RawClaudeMessage {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    parent_message_uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    parent_id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    sender: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    role: Option<String>,
    #[serde(default)]
    content: Option<RawContent>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    text: Option<String>,
    #[serde(default)]
    model: RawModelName,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default)]
    updated_at: RawTimestamp,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    attachments: Option<Vec<OptionObject<RawClaudeAttachment>>>,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    files: Option<Vec<OptionObject<RawClaudeFile>>>,
}

#[derive(Deserialize, Default)]
struct RawClaudeAttachment {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    file_name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    file_type: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    mime_type: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_u64")]
    file_size: Option<u64>,
    #[serde(default, deserialize_with = "de_lenient_opt_u64")]
    size: Option<u64>,
}

#[derive(Deserialize, Default)]
struct RawClaudeFile {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    file_name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    file_type: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    mime_type: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_u64")]
    file_size: Option<u64>,
}

fn process_claude_conversation(
    raw: RawClaudeConversation,
    persister: &mut TxPersister<'_, '_>,
) -> StoreResult<()> {
    let source_id = first_trimmed_non_empty([raw.uuid.as_deref(), raw.id.as_deref()]);
    let title = first_trimmed_non_empty([raw.name.as_deref(), raw.title.as_deref()]);
    let created_at = raw.created_at.0;
    let updated_at = raw.updated_at.0;
    let conv_model = raw.model.0;
    let active_leaf = first_trimmed_non_empty([raw.current_leaf_message_uuid.as_deref()]);

    let Some(raw_msgs) = raw.chat_messages else {
        persister.record_skipped(Some(
            "skipped Claude conversation missing chat_messages array".to_owned(),
        ));
        return Ok(());
    };

    // Detect whether this Claude conversation carries valid parent_message_uuid links.
    let mut msg_ids: HashSet<String> = HashSet::new();
    for rm in &raw_msgs {
        if let Some(ref m) = rm.0
            && let Some(id) = first_trimmed_non_empty([m.uuid.as_deref(), m.id.as_deref()])
        {
            msg_ids.insert(id);
        }
    }
    let has_tree_links = raw_msgs.iter().any(|rm| {
        rm.0.as_ref()
            .and_then(|m| {
                first_trimmed_non_empty([m.parent_message_uuid.as_deref(), m.parent_id.as_deref()])
            })
            .is_some_and(|p| msg_ids.contains(&p))
    });

    let mut parsed_linear: Vec<ParsedMessage> = Vec::new();
    let mut parsed_nodes: Vec<ParsedGraphNode> = Vec::new();
    let mut children_map: HashMap<String, Vec<String>> = HashMap::new();

    for (idx, rm) in raw_msgs.into_iter().enumerate() {
        let Some(m) = rm.0 else {
            persister.push_warning("skipped malformed message in Claude conversation");
            continue;
        };
        let role_raw = m.sender.as_deref().or(m.role.as_deref()).unwrap_or("");
        let Some(role) = parse_role(role_raw) else {
            persister.push_warning(format!(
                "skipped Claude message with unknown sender {role_raw:?}"
            ));
            continue;
        };

        let (content_from_blocks, reasoning) = m.content.map_or_else(
            || (String::new(), None),
            RawContent::into_content_and_reasoning,
        );
        let fallback_text = m.text.unwrap_or_default();
        let content = if !content_from_blocks.trim().is_empty() {
            content_from_blocks
        } else {
            fallback_text
        };

        let msg_source_id = first_trimmed_non_empty([m.uuid.as_deref(), m.id.as_deref()]);
        let model_id = if role == Role::Assistant {
            m.model.0.or_else(|| conv_model.clone())
        } else {
            None
        };
        let provider_id = infer_provider(role, model_id.as_deref(), Some(ProviderKind::Anthropic));
        let msg_time = m.created_at.0.or(m.updated_at.0);
        let attachments = parse_claude_attachments(
            m.attachments.as_deref(),
            m.files.as_deref(),
            msg_source_id.as_deref(),
            idx,
        );
        let parent_id_raw =
            first_trimmed_non_empty([m.parent_message_uuid.as_deref(), m.parent_id.as_deref()]);

        let pm = ParsedMessage {
            source_id: msg_source_id.clone(),
            role,
            content,
            reasoning,
            model_id,
            provider_id,
            created_at: msg_time,
            attachments,
        };

        if has_tree_links {
            let node_id = msg_source_id.unwrap_or_else(|| format!("claude-node-{idx}"));
            let parent_id = parent_id_raw.filter(|p| msg_ids.contains(p));
            if let Some(ref pid) = parent_id {
                children_map
                    .entry(pid.clone())
                    .or_default()
                    .push(node_id.clone());
            }
            parsed_nodes.push(ParsedGraphNode {
                source_id: node_id,
                parent_source_id: parent_id,
                children_order: Vec::new(),
                message: Some(pm),
            });
        } else {
            parsed_linear.push(pm);
        }
    }

    let conv = if has_tree_links {
        for node in &mut parsed_nodes {
            if let Some(kids) = children_map.remove(&node.source_id) {
                node.children_order = kids;
            }
        }
        ParsedConversation {
            source_id,
            title,
            created_at,
            updated_at,
            body: ParsedBody::Graph {
                nodes: parsed_nodes,
                active_leaf_source_id: active_leaf,
            },
        }
    } else {
        ParsedConversation {
            source_id,
            title,
            created_at,
            updated_at,
            body: ParsedBody::Linear(parsed_linear),
        }
    };

    persister.push_parsed(conv)
}

fn stream_claude_array<'de, A: SeqAccess<'de>>(
    mut seq: A,
    persister: &mut TxPersister<'_, '_>,
    error: &mut Option<StoreError>,
) -> Result<(), A::Error> {
    while let Some(item) = seq.next_element::<OptionObject<RawClaudeConversation>>()? {
        match item.0 {
            Some(conv) => {
                if let Err(e) = process_claude_conversation(conv, persister) {
                    *error = Some(e);
                    return Err(de::Error::custom("import aborted"));
                }
            }
            None => {
                persister
                    .record_skipped(Some("skipped non-object entry in Claude export".to_owned()));
            }
        }
    }
    Ok(())
}

pub(super) fn stream_claude<'de, R: serde_json::de::Read<'de>>(
    de: &mut serde_json::Deserializer<R>,
    persister: &mut TxPersister<'_, '_>,
) -> StoreResult<()> {
    struct ClaudeConversationsSeed<'a, 'tx, 'conn> {
        persister: &'a mut TxPersister<'tx, 'conn>,
        streamed: &'a mut bool,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for ClaudeConversationsSeed<'_, '_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct ArrVisitor<'a, 'tx, 'conn> {
                persister: &'a mut TxPersister<'tx, 'conn>,
                streamed: &'a mut bool,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for ArrVisitor<'_, '_, '_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a JSON array of Claude conversations")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<(), A::Error> {
                    *self.streamed = true;
                    stream_claude_array(seq, self.persister, self.error)
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(())
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                    Ok(())
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                    Ok(())
                }
                fn visit_none<E: de::Error>(self) -> Result<(), E> {
                    Ok(())
                }
                fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                    Ok(())
                }
                fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<(), D2::Error> {
                    d.deserialize_any(self)
                }
            }
            deserializer.deserialize_any(ArrVisitor {
                persister: self.persister,
                streamed: self.streamed,
                error: self.error,
            })
        }
    }

    struct ClaudeRootSeed<'a, 'tx, 'conn> {
        persister: &'a mut TxPersister<'tx, 'conn>,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for ClaudeRootSeed<'_, '_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct RootVisitor<'a, 'tx, 'conn> {
                persister: &'a mut TxPersister<'tx, 'conn>,
                error: &'a mut Option<StoreError>,
            }

            impl<'de> Visitor<'de> for RootVisitor<'_, '_, '_> {
                type Value = ();

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a Claude JSON array or conversation object")
                }

                fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<(), A::Error> {
                    stream_claude_array(seq, self.persister, self.error)
                }

                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                    let mut streamed_array = false;
                    let mut single = RawClaudeConversation::default();

                    while let Some(key) = map.next_key::<String>()? {
                        if key == "conversations" && !streamed_array {
                            map.next_value_seed(ClaudeConversationsSeed {
                                persister: self.persister,
                                streamed: &mut streamed_array,
                                error: self.error,
                            })?;
                            continue;
                        }
                        if streamed_array {
                            let _ = map.next_value::<IgnoredAny>()?;
                            continue;
                        }
                        match key.as_str() {
                            "uuid" => single.uuid = map.next_value::<LenientOptString>()?.0,
                            "id" => single.id = map.next_value::<LenientOptString>()?.0,
                            "name" => single.name = map.next_value::<LenientOptString>()?.0,
                            "title" => single.title = map.next_value::<LenientOptString>()?.0,
                            "created_at" => single.created_at = map.next_value()?,
                            "updated_at" => single.updated_at = map.next_value()?,
                            "model" => single.model = map.next_value()?,
                            "current_leaf_message_uuid" => {
                                single.current_leaf_message_uuid =
                                    map.next_value::<LenientOptString>()?.0;
                            }
                            "chat_messages" => {
                                #[derive(Deserialize)]
                                struct Wrap(
                                    #[serde(deserialize_with = "de_lenient_opt_vec")]
                                    Option<Vec<OptionObject<RawClaudeMessage>>>,
                                );
                                single.chat_messages = map.next_value::<Wrap>()?.0;
                            }
                            _ => {
                                let _ = map.next_value::<IgnoredAny>()?;
                            }
                        }
                    }

                    if !streamed_array
                        && let Err(e) = process_claude_conversation(single, self.persister)
                    {
                        *self.error = Some(e);
                        return Err(de::Error::custom("import aborted"));
                    }
                    Ok(())
                }

                fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }

                fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }

                fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }

                fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }

                fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }

                fn visit_none<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }

                fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
            }

            deserializer.deserialize_any(RootVisitor {
                persister: self.persister,
                error: self.error,
            })
        }
    }

    let mut error: Option<StoreError> = None;
    let res = ClaudeRootSeed {
        persister,
        error: &mut error,
    }
    .deserialize(&mut *de);
    if let Some(err) = error {
        return Err(err);
    }
    res.map_err(|e| StoreError::Import(format!("invalid Claude export JSON: {e}")))?;
    de.end()
        .map_err(|e| StoreError::Import(format!("invalid Claude export JSON: {e}")))?;
    Ok(())
}

fn parse_claude_attachments(
    raw_attachments: Option<&[OptionObject<RawClaudeAttachment>]>,
    raw_files: Option<&[OptionObject<RawClaudeFile>]>,
    msg_id: Option<&str>,
    msg_idx: usize,
) -> Vec<Attachment> {
    let mut attachments = Vec::new();
    let salt = msg_id.unwrap_or("msg");

    if let Some(arr) = raw_attachments {
        for (i, a) in arr.iter().enumerate() {
            if let Some(ref ao) = a.0 {
                let name = first_trimmed_non_empty([ao.file_name.as_deref(), ao.name.as_deref()])
                    .unwrap_or_else(|| "attachment".to_owned());
                let mime_type =
                    first_trimmed_non_empty([ao.file_type.as_deref(), ao.mime_type.as_deref()])
                        .unwrap_or_else(|| "application/octet-stream".to_owned());
                let size_bytes = ao.file_size.or(ao.size).unwrap_or(0);
                attachments.push(Attachment {
                    id: AttachmentId::from_uuid(derive_uuid(
                        "claude-attachment",
                        salt,
                        &format!("{msg_idx}:{i}:{name}"),
                    )),
                    name,
                    kind: if mime_type.starts_with("image/") {
                        AttachmentKind::Image
                    } else {
                        AttachmentKind::File
                    },
                    mime_type,
                    size_bytes,
                    path: None,
                    data_base64: None,
                });
            }
        }
    }

    if let Some(files) = raw_files {
        for (i, f) in files.iter().enumerate() {
            if let Some(ref fo) = f.0
                && let Some(name) =
                    first_trimmed_non_empty([fo.file_name.as_deref(), fo.name.as_deref()])
            {
                let mime_type =
                    first_trimmed_non_empty([fo.file_type.as_deref(), fo.mime_type.as_deref()])
                        .unwrap_or_else(|| guess_mime_from_name(&name).to_owned());
                attachments.push(Attachment {
                    id: AttachmentId::from_uuid(derive_uuid(
                        "claude-file",
                        salt,
                        &format!("{msg_idx}:{i}:{name}"),
                    )),
                    name,
                    kind: if mime_type.starts_with("image/") {
                        AttachmentKind::Image
                    } else {
                        AttachmentKind::File
                    },
                    mime_type,
                    size_bytes: fo.file_size.unwrap_or(0),
                    path: None,
                    data_base64: None,
                });
            }
        }
    }

    attachments
}

fn guess_mime_from_name(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else {
        "application/octet-stream"
    }
}
