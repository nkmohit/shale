//! Streaming parser for Cherry Studio `indexedDB` backups and flat `topics`/`conversations` exports.

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use shale_core::Role;

use crate::error::{StoreError, StoreResult};

use super::common::{
    ParsedBody, ParsedConversation, ParsedMessage, first_trimmed_non_empty, infer_provider,
    parse_role,
};
use super::persist::TxPersister;
use super::serde_helpers::{
    OptionObject, RawContent, RawContentBlock, RawModelName, RawTimestamp, de_lenient_opt_string,
    de_lenient_opt_vec, extract_blocks_content_and_reasoning,
};
use super::types::ImportReport;

enum RawCherryBlockRef {
    Id(String),
    Inline(RawContentBlock),
    Ignored,
}

impl<'de> Deserialize<'de> for RawCherryBlockRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RefVisitor;
        impl<'de> Visitor<'de> for RefVisitor {
            type Value = RawCherryBlockRef;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a block id string or inline block object")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Id(v.to_owned()))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Id(v))
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                RawContentBlock::deserialize(de::value::MapAccessDeserializer::new(map))
                    .map(RawCherryBlockRef::Inline)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }
        deserializer.deserialize_any(RefVisitor)
    }
}

#[derive(Deserialize, Default)]
struct RawCherryMessage {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(
        default,
        rename = "topicId",
        deserialize_with = "de_lenient_opt_string"
    )]
    topic_id_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    topic_id: Option<String>,
    #[serde(
        default,
        rename = "conversationId",
        deserialize_with = "de_lenient_opt_string"
    )]
    conversation_id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    role: Option<String>,
    #[serde(default)]
    content: Option<RawContent>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning_content: Option<String>,
    #[serde(
        default,
        rename = "reasoningContent",
        deserialize_with = "de_lenient_opt_string"
    )]
    reasoning_content_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    blocks: Option<Vec<RawCherryBlockRef>>,
    #[serde(default)]
    model: RawModelName,
    #[serde(
        default,
        rename = "modelId",
        deserialize_with = "de_lenient_opt_string"
    )]
    model_id_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    model_id: Option<String>,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default)]
    timestamp: RawTimestamp,
}

#[derive(Deserialize, Default)]
struct RawCherryTopic {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(
        default,
        rename = "topicId",
        deserialize_with = "de_lenient_opt_string"
    )]
    topic_id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default, rename = "updatedAt")]
    updated_at_camel: RawTimestamp,
    #[serde(default)]
    updated_at: RawTimestamp,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    messages: Option<Vec<OptionObject<RawCherryMessage>>>,
}

#[derive(Default)]
struct CherryBlockIndex {
    blocks: Vec<RawContentBlock>,
    by_id: HashMap<String, usize>,
    by_msg: HashMap<String, Vec<usize>>,
}

impl CherryBlockIndex {
    fn insert(&mut self, map_key: Option<String>, block: RawContentBlock) {
        let idx = self.blocks.len();
        let id = map_key.or_else(|| first_trimmed_non_empty([block.id.as_deref()]));
        let msg_id = first_trimmed_non_empty([
            block.message_id_camel.as_deref(),
            block.message_id.as_deref(),
        ]);
        self.blocks.push(block);
        if let Some(id) = id {
            self.by_id.insert(id, idx);
        }
        if let Some(mid) = msg_id {
            self.by_msg.entry(mid).or_default().push(idx);
        }
    }
}

impl<'de> Deserialize<'de> for CherryBlockIndex {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BlocksVisitor;
        impl<'de> Visitor<'de> for BlocksVisitor {
            type Value = CherryBlockIndex;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Cherry Studio message_blocks array or map")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut index = CherryBlockIndex::default();
                while let Some(item) = seq.next_element::<OptionObject<RawContentBlock>>()? {
                    if let Some(block) = item.0 {
                        index.insert(None, block);
                    }
                }
                Ok(index)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut index = CherryBlockIndex::default();
                while let Some((k, item)) =
                    map.next_entry::<String, OptionObject<RawContentBlock>>()?
                {
                    if let Some(block) = item.0 {
                        index.insert(Some(k), block);
                    }
                }
                Ok(index)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }
        deserializer.deserialize_any(BlocksVisitor)
    }
}

#[derive(Default)]
struct CherryMessagesByTopic {
    by_topic: HashMap<String, Vec<OptionObject<RawCherryMessage>>>,
    topic_order: Vec<String>,
}

impl<'de> Deserialize<'de> for CherryMessagesByTopic {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MsgsVisitor;
        impl<'de> Visitor<'de> for MsgsVisitor {
            type Value = CherryMessagesByTopic;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Cherry Studio indexedDB.messages array or map")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = CherryMessagesByTopic::default();
                while let Some(item) = seq.next_element::<OptionObject<RawCherryMessage>>()? {
                    if let Some(m) = item.0 {
                        let tid = first_trimmed_non_empty([
                            m.topic_id_camel.as_deref(),
                            m.topic_id.as_deref(),
                            m.conversation_id.as_deref(),
                        ])
                        .unwrap_or_else(|| "default-topic".to_owned());
                        if !out.by_topic.contains_key(&tid) {
                            out.topic_order.push(tid.clone());
                        }
                        out.by_topic
                            .entry(tid)
                            .or_default()
                            .push(OptionObject(Some(m)));
                    }
                }
                Ok(out)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                #[derive(Deserialize)]
                struct OptMsgArr(
                    #[serde(deserialize_with = "de_lenient_opt_vec")]
                    Option<Vec<OptionObject<RawCherryMessage>>>,
                );
                let mut out = CherryMessagesByTopic::default();
                while let Some((tid, arr)) = map.next_entry::<String, OptMsgArr>()? {
                    if let Some(msgs) = arr.0 {
                        if !out.by_topic.contains_key(&tid) {
                            out.topic_order.push(tid.clone());
                        }
                        out.by_topic.entry(tid).or_default().extend(msgs);
                    }
                }
                Ok(out)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }
        deserializer.deserialize_any(MsgsVisitor)
    }
}

#[derive(Default)]
struct CherryTopicsList(Vec<OptionObject<RawCherryTopic>>);

impl<'de> Deserialize<'de> for CherryTopicsList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TopicsVisitor;
        impl<'de> Visitor<'de> for TopicsVisitor {
            type Value = CherryTopicsList;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Cherry Studio indexedDB.topics array or map")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(item) = seq.next_element::<OptionObject<RawCherryTopic>>()? {
                    out.push(item);
                }
                Ok(CherryTopicsList(out))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some((_, item)) =
                    map.next_entry::<IgnoredAny, OptionObject<RawCherryTopic>>()?
                {
                    out.push(item);
                }
                Ok(CherryTopicsList(out))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }
        deserializer.deserialize_any(TopicsVisitor)
    }
}

#[derive(Deserialize, Default)]
struct RawCherryIndexedDb {
    #[serde(default)]
    message_blocks: CherryBlockIndex,
    #[serde(default)]
    messages: CherryMessagesByTopic,
    #[serde(default)]
    topics: CherryTopicsList,
}

#[derive(Deserialize, Default)]
struct RawCherryLocalStorage {
    #[serde(
        default,
        rename = "persist:cherry-studio",
        deserialize_with = "de_lenient_opt_string"
    )]
    persist_cherry_studio: Option<String>,
}

#[derive(Deserialize, Default)]
struct RawCherryPersist {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    assistants: Option<String>,
}

#[derive(Deserialize, Default)]
struct RawCherryAssistantsState {
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    assistants: Option<Vec<OptionObject<RawCherryAssistant>>>,
}

#[derive(Deserialize, Default)]
struct RawCherryAssistant {
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    topics: Option<Vec<OptionObject<RawCherryLocalTopic>>>,
}

#[derive(Deserialize, Default)]
struct RawCherryLocalTopic {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
}

fn extract_cherry_localstorage_topic_names(ls: &RawCherryLocalStorage) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Some(persist_raw) = ls.persist_cherry_studio.as_deref() else {
        return names;
    };
    let Ok(OptionObject(Some(persist))) =
        serde_json::from_str::<OptionObject<RawCherryPersist>>(persist_raw)
    else {
        return names;
    };
    let Some(assistants_raw) = persist.assistants.as_deref() else {
        return names;
    };
    let Ok(OptionObject(Some(assistants_obj))) =
        serde_json::from_str::<OptionObject<RawCherryAssistantsState>>(assistants_raw)
    else {
        return names;
    };
    if let Some(assistants) = assistants_obj.assistants {
        for assistant in assistants {
            if let Some(asst) = assistant.0
                && let Some(topics) = asst.topics
            {
                for topic in topics {
                    if let Some(t) = topic.0
                        && let (Some(id), Some(name)) = (
                            first_trimmed_non_empty([t.id.as_deref()]),
                            first_trimmed_non_empty([t.name.as_deref(), t.title.as_deref()]),
                        )
                    {
                        names.insert(id, name);
                    }
                }
            }
        }
    }
    names
}

fn convert_cherry_messages(
    raw_msgs: Vec<OptionObject<RawCherryMessage>>,
    block_index: &CherryBlockIndex,
    report: &mut ImportReport,
) -> Vec<ParsedMessage> {
    let mut out = Vec::with_capacity(raw_msgs.len());
    for rm in raw_msgs {
        let Some(m) = rm.0 else {
            report.push_warning("skipped malformed Cherry Studio message");
            continue;
        };
        let role_raw = m.role.as_deref().unwrap_or("");
        let Some(role) = parse_role(role_raw) else {
            report.push_warning(format!(
                "skipped Cherry Studio message with unknown role {role_raw:?}"
            ));
            continue;
        };

        let msg_id = first_trimmed_non_empty([m.id.as_deref(), m.uuid.as_deref()]);
        let (mut content, mut reasoning) = m.content.map_or_else(
            || (String::new(), None),
            RawContent::into_content_and_reasoning,
        );

        if reasoning.is_none() {
            reasoning = first_trimmed_non_empty([
                m.reasoning_content.as_deref(),
                m.reasoning_content_camel.as_deref(),
                m.reasoning.as_deref(),
            ]);
        }

        // Resolve Cherry Studio v1.2+ message blocks if content is empty or blocks are linked.
        if content.trim().is_empty() {
            let mut resolved_blocks: Vec<&RawContentBlock> = Vec::new();
            if let Some(ref block_refs) = m.blocks {
                for br in block_refs {
                    match br {
                        RawCherryBlockRef::Id(bid) => {
                            if let Some(&idx) = block_index.by_id.get(bid)
                                && let Some(block) = block_index.blocks.get(idx)
                            {
                                resolved_blocks.push(block);
                            }
                        }
                        RawCherryBlockRef::Inline(block) => resolved_blocks.push(block),
                        RawCherryBlockRef::Ignored => {}
                    }
                }
            }
            if resolved_blocks.is_empty()
                && let Some(mid) = msg_id.as_deref()
                && let Some(indices) = block_index.by_msg.get(mid)
            {
                for &idx in indices {
                    if let Some(block) = block_index.blocks.get(idx) {
                        resolved_blocks.push(block);
                    }
                }
            }
            if !resolved_blocks.is_empty() {
                let (b_text, b_reasoning) = extract_blocks_content_and_reasoning(resolved_blocks);
                if !b_text.trim().is_empty() {
                    content = b_text;
                }
                if reasoning.is_none() {
                    reasoning = b_reasoning;
                }
            }
        }

        let model_id = if role == Role::Assistant {
            m.model.0.or_else(|| {
                first_trimmed_non_empty([m.model_id_camel.as_deref(), m.model_id.as_deref()])
            })
        } else {
            None
        };
        let provider_id = infer_provider(role, model_id.as_deref(), None);
        let created_at = m.created_at_camel.0.or(m.created_at.0).or(m.timestamp.0);

        out.push(ParsedMessage {
            source_id: msg_id,
            role,
            content,
            reasoning,
            model_id,
            provider_id,
            created_at,
            attachments: Vec::new(),
        });
    }
    out
}

fn convert_cherry_topic(
    topic: RawCherryTopic,
    extra_msgs: Option<Vec<OptionObject<RawCherryMessage>>>,
    block_index: &CherryBlockIndex,
    ls_topic_names: &HashMap<String, String>,
    report: &mut ImportReport,
) -> ParsedConversation {
    let source_id = first_trimmed_non_empty([
        topic.id.as_deref(),
        topic.topic_id.as_deref(),
        topic.uuid.as_deref(),
    ]);
    let title =
        first_trimmed_non_empty([topic.name.as_deref(), topic.title.as_deref()]).or_else(|| {
            source_id
                .as_deref()
                .and_then(|id| ls_topic_names.get(id).cloned())
        });
    let created_at = topic.created_at_camel.0.or(topic.created_at.0);
    let updated_at = topic.updated_at_camel.0.or(topic.updated_at.0);

    let embedded = topic.messages.unwrap_or_default();
    let combined = if !embedded.is_empty() {
        embedded
    } else {
        extra_msgs.unwrap_or_default()
    };

    let parsed_msgs = convert_cherry_messages(combined, block_index, report);
    ParsedConversation {
        source_id,
        title,
        created_at,
        updated_at,
        body: ParsedBody::Linear(parsed_msgs),
    }
}

pub(super) fn stream_cherry_studio<'de, R: serde_json::de::Read<'de>>(
    de: &mut serde_json::Deserializer<R>,
    persister: &mut TxPersister<'_, '_>,
) -> StoreResult<()> {
    struct FlatTopicsSeed<'a, 'tx, 'conn> {
        persister: &'a mut TxPersister<'tx, 'conn>,
        ls_topic_names: &'a HashMap<String, String>,
        streamed: &'a mut bool,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for FlatTopicsSeed<'_, '_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct ArrVisitor<'a, 'tx, 'conn> {
                persister: &'a mut TxPersister<'tx, 'conn>,
                ls_topic_names: &'a HashMap<String, String>,
                streamed: &'a mut bool,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for ArrVisitor<'_, '_, '_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a Cherry Studio topics/conversations array")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                    *self.streamed = true;
                    let empty_blocks = CherryBlockIndex::default();
                    while let Some(item) = seq.next_element::<OptionObject<RawCherryTopic>>()? {
                        match item.0 {
                            Some(topic) => {
                                let conv = convert_cherry_topic(
                                    topic,
                                    None,
                                    &empty_blocks,
                                    self.ls_topic_names,
                                    self.persister.report_mut(),
                                );
                                if let Err(e) = self.persister.push_parsed(conv) {
                                    *self.error = Some(e);
                                    return Err(de::Error::custom("import aborted"));
                                }
                            }
                            None => {
                                self.persister.record_skipped(Some(
                                    "skipped malformed Cherry Studio topic entry".to_owned(),
                                ));
                            }
                        }
                    }
                    Ok(())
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
                ls_topic_names: self.ls_topic_names,
                streamed: self.streamed,
                error: self.error,
            })
        }
    }

    struct CherryRootSeed<'a, 'tx, 'conn> {
        persister: &'a mut TxPersister<'tx, 'conn>,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for CherryRootSeed<'_, '_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct RootVisitor<'a, 'tx, 'conn> {
                persister: &'a mut TxPersister<'tx, 'conn>,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for RootVisitor<'_, '_, '_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a Cherry Studio export JSON object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                    let mut ls_topic_names: HashMap<String, String> = HashMap::new();
                    let mut idb_primary: Option<RawCherryIndexedDb> = None;
                    let mut idb_fallback: Option<RawCherryIndexedDb> = None;
                    let mut streamed_flat = false;

                    while let Some(key) = map.next_key::<String>()? {
                        match key.as_str() {
                            "localStorage" => {
                                if let Some(ls) =
                                    map.next_value::<OptionObject<RawCherryLocalStorage>>()?.0
                                {
                                    ls_topic_names = extract_cherry_localstorage_topic_names(&ls);
                                }
                            }
                            "indexedDB" => {
                                if let Some(idb) =
                                    map.next_value::<OptionObject<RawCherryIndexedDb>>()?.0
                                {
                                    idb_primary = Some(idb);
                                }
                            }
                            "indexeddb" if idb_primary.is_none() => {
                                if let Some(idb) =
                                    map.next_value::<OptionObject<RawCherryIndexedDb>>()?.0
                                {
                                    idb_fallback = Some(idb);
                                }
                            }
                            "topics" | "conversations"
                                if idb_primary.is_none()
                                    && idb_fallback.is_none()
                                    && !streamed_flat =>
                            {
                                map.next_value_seed(FlatTopicsSeed {
                                    persister: self.persister,
                                    ls_topic_names: &ls_topic_names,
                                    streamed: &mut streamed_flat,
                                    error: self.error,
                                })?;
                            }
                            _ => {
                                let _ = map.next_value::<IgnoredAny>()?;
                            }
                        }
                    }

                    if let Some(mut idb) = idb_primary.or(idb_fallback) {
                        let mut handled_topics: HashSet<String> = HashSet::new();
                        for item in idb.topics.0 {
                            match item.0 {
                                Some(topic) => {
                                    let tid = first_trimmed_non_empty([
                                        topic.id.as_deref(),
                                        topic.topic_id.as_deref(),
                                    ]);
                                    let extra_msgs = tid
                                        .as_deref()
                                        .and_then(|id| idb.messages.by_topic.remove(id));
                                    if let Some(ref id) = tid {
                                        handled_topics.insert(id.clone());
                                    }
                                    let conv = convert_cherry_topic(
                                        topic,
                                        extra_msgs,
                                        &idb.message_blocks,
                                        &ls_topic_names,
                                        self.persister.report_mut(),
                                    );
                                    if let Err(e) = self.persister.push_parsed(conv) {
                                        *self.error = Some(e);
                                        return Err(de::Error::custom("import aborted"));
                                    }
                                }
                                None => {
                                    self.persister.record_skipped(Some(
                                        "skipped malformed Cherry Studio topic entry".to_owned(),
                                    ));
                                }
                            }
                        }

                        for tid in idb.messages.topic_order {
                            if handled_topics.contains(&tid) {
                                continue;
                            }
                            if let Some(msgs) = idb.messages.by_topic.remove(&tid) {
                                let parsed_msgs = convert_cherry_messages(
                                    msgs,
                                    &idb.message_blocks,
                                    self.persister.report_mut(),
                                );
                                let title = ls_topic_names.get(&tid).cloned();
                                let conv = ParsedConversation {
                                    source_id: Some(tid),
                                    title,
                                    created_at: None,
                                    updated_at: None,
                                    body: ParsedBody::Linear(parsed_msgs),
                                };
                                if let Err(e) = self.persister.push_parsed(conv) {
                                    *self.error = Some(e);
                                    return Err(de::Error::custom("import aborted"));
                                }
                            }
                        }
                        return Ok(());
                    }

                    if !streamed_flat {
                        *self.error = Some(StoreError::Import(
                            "Cherry Studio export missing `indexedDB`, `topics`, or `conversations`"
                                .to_owned(),
                        ));
                        return Err(de::Error::custom("missing cherry studio root keys"));
                    }
                    Ok(())
                }

                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_none<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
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
    let res = CherryRootSeed {
        persister,
        error: &mut error,
    }
    .deserialize(&mut *de);
    if let Some(err) = error {
        return Err(err);
    }
    res.map_err(|e| StoreError::Import(format!("invalid Cherry Studio export JSON: {e}")))?;
    de.end()
        .map_err(|e| StoreError::Import(format!("invalid Cherry Studio export JSON: {e}")))?;
    Ok(())
}
