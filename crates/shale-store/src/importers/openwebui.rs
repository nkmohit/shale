//! Streaming parser for Open WebUI chat JSON exports (with branching `chat.history.messages`).

use std::fmt;

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use shale_core::Role;

use crate::error::{StoreError, StoreResult};

use super::common::{
    ParsedBody, ParsedConversation, ParsedGraphNode, ParsedMessage, first_trimmed_non_empty,
    infer_provider, parse_role,
};
use super::persist::TxPersister;
use super::serde_helpers::{
    OptionObject, RawContent, RawModelName, RawTimestamp, de_lenient_opt_string,
    de_lenient_opt_string_vec, de_lenient_opt_vec,
};
use super::types::ImportReport;

#[derive(Deserialize, Default)]
struct RawOpenWebUiEntry {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default)]
    updated_at: RawTimestamp,
    #[serde(default)]
    timestamp: RawTimestamp,
    #[serde(default)]
    chat: OptionObject<RawOpenWebUiChat>,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    models: Option<Vec<RawModelName>>,
    #[serde(default)]
    history: OptionObject<RawOpenWebUiHistory>,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    messages: Option<Vec<OptionObject<RawOpenWebUiMessage>>>,
}

#[derive(Deserialize, Default)]
struct RawOpenWebUiChat {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
    #[serde(default)]
    timestamp: RawTimestamp,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default)]
    updated_at: RawTimestamp,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    models: Option<Vec<RawModelName>>,
    #[serde(default)]
    history: OptionObject<RawOpenWebUiHistory>,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    messages: Option<Vec<OptionObject<RawOpenWebUiMessage>>>,
}

#[derive(Default)]
struct OpenWebUiHistoryMap(Option<Vec<(String, OptionObject<RawOpenWebUiMessage>)>>);

impl<'de> Deserialize<'de> for OpenWebUiHistoryMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor;
        impl<'de> Visitor<'de> for MapVisitor {
            type Value = OpenWebUiHistoryMap;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an optional Open WebUI history.messages map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some((k, v)) =
                    map.next_entry::<String, OptionObject<RawOpenWebUiMessage>>()?
                {
                    entries.push((k, v));
                }
                Ok(OpenWebUiHistoryMap(Some(entries)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }
        deserializer.deserialize_any(MapVisitor)
    }
}

#[derive(Deserialize, Default)]
struct RawOpenWebUiHistory {
    #[serde(
        default,
        rename = "currentId",
        deserialize_with = "de_lenient_opt_string"
    )]
    current_id_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    current_id: Option<String>,
    #[serde(default)]
    messages: OpenWebUiHistoryMap,
}

#[derive(Deserialize, Default)]
struct RawOpenWebUiMessage {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(
        default,
        rename = "parentId",
        deserialize_with = "de_lenient_opt_string"
    )]
    parent_id_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    parent_id: Option<String>,
    #[serde(
        default,
        rename = "childrenIds",
        deserialize_with = "de_lenient_opt_string_vec"
    )]
    children_ids_camel: Option<Vec<String>>,
    #[serde(default, deserialize_with = "de_lenient_opt_string_vec")]
    children_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    role: Option<String>,
    #[serde(default)]
    content: Option<RawContent>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    thinking: Option<String>,
    #[serde(default)]
    model: RawModelName,
    #[serde(
        default,
        rename = "modelName",
        deserialize_with = "de_lenient_opt_string"
    )]
    model_name_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    model_name: Option<String>,
    #[serde(default)]
    timestamp: RawTimestamp,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
}

fn convert_open_webui_message(
    m: RawOpenWebUiMessage,
    default_model: Option<&str>,
    report: &mut ImportReport,
) -> Option<ParsedMessage> {
    let role_raw = m.role.as_deref().unwrap_or("");
    let Some(role) = parse_role(role_raw) else {
        report.push_warning(format!(
            "skipped Open WebUI message with unknown role {role_raw:?}"
        ));
        return None;
    };

    let (content, mut reasoning) = m.content.map_or_else(
        || (String::new(), None),
        RawContent::into_content_and_reasoning,
    );
    if reasoning.is_none() {
        reasoning = first_trimmed_non_empty([
            m.reasoning.as_deref(),
            m.reasoning_content.as_deref(),
            m.thinking.as_deref(),
        ]);
    }

    let model_id = if role == Role::Assistant {
        m.model
            .0
            .or_else(|| {
                first_trimmed_non_empty([m.model_name_camel.as_deref(), m.model_name.as_deref()])
            })
            .or_else(|| default_model.map(str::to_owned))
    } else {
        None
    };
    let provider_id = infer_provider(role, model_id.as_deref(), None);
    let created_at = m.timestamp.0.or(m.created_at.0).or(m.created_at_camel.0);

    Some(ParsedMessage {
        source_id: first_trimmed_non_empty([m.id.as_deref()]),
        role,
        content,
        reasoning,
        model_id,
        provider_id,
        created_at,
        attachments: Vec::new(),
    })
}

fn process_open_webui_entry(
    entry: RawOpenWebUiEntry,
    persister: &mut TxPersister<'_, '_>,
) -> StoreResult<()> {
    let (source_id, title, created_at, updated_at, models, history, flat_messages) =
        if let Some(chat) = entry.chat.0 {
            (
                first_trimmed_non_empty([entry.id.as_deref(), chat.id.as_deref()]),
                first_trimmed_non_empty([entry.title.as_deref(), chat.title.as_deref()]),
                entry
                    .created_at
                    .0
                    .or(chat.timestamp.0)
                    .or(chat.created_at.0),
                entry.updated_at.0.or(chat.updated_at.0),
                chat.models,
                chat.history.0,
                chat.messages,
            )
        } else {
            (
                first_trimmed_non_empty([entry.id.as_deref()]),
                first_trimmed_non_empty([entry.title.as_deref()]),
                entry.created_at.0.or(entry.timestamp.0),
                entry.updated_at.0,
                entry.models,
                entry.history.0,
                entry.messages,
            )
        };

    let default_model = models
        .and_then(|arr| arr.into_iter().next())
        .and_then(|m| m.0);

    // Prefer `chat.history.messages` map so branching trees are preserved.
    if let Some(history) = history
        && let Some(msg_map) = history.messages.0
        && !msg_map.is_empty()
    {
        let active_leaf = first_trimmed_non_empty([
            history.current_id_camel.as_deref(),
            history.current_id.as_deref(),
        ]);
        let mut nodes = Vec::with_capacity(msg_map.len());
        for (map_key, mval) in msg_map {
            let Some(m) = mval.0 else {
                persister.push_warning("skipped malformed Open WebUI history node");
                continue;
            };
            let node_id = first_trimmed_non_empty([m.id.as_deref()]).unwrap_or(map_key);
            let parent_id =
                first_trimmed_non_empty([m.parent_id_camel.as_deref(), m.parent_id.as_deref()]);
            let children_order = m
                .children_ids_camel
                .clone()
                .or_else(|| m.children_ids.clone())
                .unwrap_or_default();

            let parsed_msg =
                convert_open_webui_message(m, default_model.as_deref(), persister.report_mut());
            nodes.push(ParsedGraphNode {
                source_id: node_id,
                parent_source_id: parent_id,
                children_order,
                message: parsed_msg,
            });
        }

        return persister.push_parsed(ParsedConversation {
            source_id,
            title,
            created_at,
            updated_at,
            body: ParsedBody::Graph {
                nodes,
                active_leaf_source_id: active_leaf,
            },
        });
    }

    // Fall back to flat `chat.messages` array.
    if let Some(raw_msgs) = flat_messages {
        let mut linear = Vec::with_capacity(raw_msgs.len());
        for rm in raw_msgs {
            let Some(m) = rm.0 else {
                persister.push_warning("skipped malformed Open WebUI message");
                continue;
            };
            if let Some(pm) =
                convert_open_webui_message(m, default_model.as_deref(), persister.report_mut())
            {
                linear.push(pm);
            }
        }
        return persister.push_parsed(ParsedConversation {
            source_id,
            title,
            created_at,
            updated_at,
            body: ParsedBody::Linear(linear),
        });
    }

    persister.record_skipped(Some(
        "skipped Open WebUI entry with neither history nor messages".to_owned(),
    ));
    Ok(())
}

pub(super) fn stream_open_webui<'de, R: serde_json::de::Read<'de>>(
    de: &mut serde_json::Deserializer<R>,
    persister: &mut TxPersister<'_, '_>,
) -> StoreResult<()> {
    struct OpenWebUiRootSeed<'a, 'tx, 'conn> {
        persister: &'a mut TxPersister<'tx, 'conn>,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for OpenWebUiRootSeed<'_, '_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct RootVisitor<'a, 'tx, 'conn> {
                persister: &'a mut TxPersister<'tx, 'conn>,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for RootVisitor<'_, '_, '_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("an Open WebUI JSON array or object")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                    while let Some(item) = seq.next_element::<OptionObject<RawOpenWebUiEntry>>()? {
                        match item.0 {
                            Some(entry) => {
                                if let Err(e) = process_open_webui_entry(entry, self.persister) {
                                    *self.error = Some(e);
                                    return Err(de::Error::custom("import aborted"));
                                }
                            }
                            None => {
                                self.persister.record_skipped(Some(
                                    "skipped non-object entry in Open WebUI export".to_owned(),
                                ));
                            }
                        }
                    }
                    Ok(())
                }
                fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<(), A::Error> {
                    let entry =
                        RawOpenWebUiEntry::deserialize(de::value::MapAccessDeserializer::new(map))?;
                    if let Err(e) = process_open_webui_entry(entry, self.persister) {
                        *self.error = Some(e);
                        return Err(de::Error::custom("import aborted"));
                    }
                    Ok(())
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_none<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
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
    let res = OpenWebUiRootSeed {
        persister,
        error: &mut error,
    }
    .deserialize(&mut *de);
    if let Some(err) = error {
        return Err(err);
    }
    res.map_err(|e| StoreError::Import(format!("invalid Open WebUI export JSON: {e}")))?;
    de.end()
        .map_err(|e| StoreError::Import(format!("invalid Open WebUI export JSON: {e}")))?;
    Ok(())
}
