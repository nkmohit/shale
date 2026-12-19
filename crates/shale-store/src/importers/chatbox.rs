//! Streaming parser for Chatbox `chat-sessions` JSON exports (`settings` is never read).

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
    OptionObject, RawContent, RawModelName, RawTimestamp, de_lenient_opt_string, de_lenient_opt_vec,
};

#[derive(Deserialize, Default)]
struct RawChatboxSession {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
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
    messages: Option<Vec<OptionObject<RawChatboxMessage>>>,
}

#[derive(Deserialize, Default)]
struct RawChatboxMessage {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    role: Option<String>,
    #[serde(default, rename = "contentParts")]
    content_parts: Option<RawContent>,
    #[serde(default)]
    content: Option<RawContent>,
    #[serde(
        default,
        rename = "reasoningContent",
        deserialize_with = "de_lenient_opt_string"
    )]
    reasoning_content_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning: Option<String>,
    #[serde(default)]
    model: RawModelName,
    #[serde(default)]
    timestamp: RawTimestamp,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
    #[serde(default)]
    created_at: RawTimestamp,
}

fn process_chatbox_session(
    session: RawChatboxSession,
    persister: &mut TxPersister<'_, '_>,
) -> StoreResult<()> {
    let source_id = first_trimmed_non_empty([session.id.as_deref(), session.uuid.as_deref()]);
    let title = first_trimmed_non_empty([session.name.as_deref(), session.title.as_deref()]);
    let created_at = session.created_at_camel.0.or(session.created_at.0);
    let updated_at = session.updated_at_camel.0.or(session.updated_at.0);

    let Some(raw_msgs) = session.messages else {
        persister.record_skipped(Some(
            "skipped Chatbox session missing messages array".to_owned(),
        ));
        return Ok(());
    };

    let mut parsed_msgs = Vec::with_capacity(raw_msgs.len());
    for rm in raw_msgs {
        let Some(m) = rm.0 else {
            persister.push_warning("skipped malformed message in Chatbox session");
            continue;
        };
        let role_raw = m.role.as_deref().unwrap_or("");
        let Some(role) = parse_role(role_raw) else {
            persister.push_warning(format!(
                "skipped Chatbox message with unknown role {role_raw:?}"
            ));
            continue;
        };

        let (mut content, mut reasoning) = if let Some(parts) = m.content_parts {
            let (mut c, r) = parts.into_content_and_reasoning();
            if c.trim().is_empty()
                && let Some(plain) = m.content.and_then(RawContent::into_plain_string)
            {
                c = plain;
            }
            (c, r)
        } else if let Some(raw_content) = m.content {
            raw_content.into_content_and_reasoning()
        } else {
            (String::new(), None)
        };

        if content.trim().is_empty() {
            // Preserve empty content so `materialize_conversation` filters it out consistently.
            content.clear();
        }
        if reasoning.is_none() {
            reasoning = first_trimmed_non_empty([
                m.reasoning_content_camel.as_deref(),
                m.reasoning_content.as_deref(),
                m.reasoning.as_deref(),
            ]);
        }

        let model_id = if role == Role::Assistant {
            m.model.0
        } else {
            None
        };
        let provider_id = infer_provider(role, model_id.as_deref(), None);
        let msg_time = m.timestamp.0.or(m.created_at_camel.0).or(m.created_at.0);

        parsed_msgs.push(ParsedMessage {
            source_id: first_trimmed_non_empty([m.id.as_deref(), m.uuid.as_deref()]),
            role,
            content,
            reasoning,
            model_id,
            provider_id,
            created_at: msg_time,
            attachments: Vec::new(),
        });
    }

    persister.push_parsed(ParsedConversation {
        source_id,
        title,
        created_at,
        updated_at,
        body: ParsedBody::Linear(parsed_msgs),
    })
}

fn stream_chatbox_sessions<'de, A: SeqAccess<'de>>(
    mut seq: A,
    persister: &mut TxPersister<'_, '_>,
    error: &mut Option<StoreError>,
) -> Result<(), A::Error> {
    while let Some(item) = seq.next_element::<OptionObject<RawChatboxSession>>()? {
        match item.0 {
            Some(session) => {
                if let Err(e) = process_chatbox_session(session, persister) {
                    *error = Some(e);
                    return Err(de::Error::custom("import aborted"));
                }
            }
            None => {
                persister
                    .record_skipped(Some("skipped malformed Chatbox session entry".to_owned()));
            }
        }
    }
    Ok(())
}

pub(super) fn stream_chatbox<'de, R: serde_json::de::Read<'de>>(
    de: &mut serde_json::Deserializer<R>,
    persister: &mut TxPersister<'_, '_>,
) -> StoreResult<()> {
    struct SessionsArraySeed<'a, 'tx, 'conn> {
        persister: &'a mut TxPersister<'tx, 'conn>,
        streamed: &'a mut bool,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for SessionsArraySeed<'_, '_, '_> {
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
                    f.write_str("a Chatbox chat-sessions array")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<(), A::Error> {
                    *self.streamed = true;
                    stream_chatbox_sessions(seq, self.persister, self.error)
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

    struct ChatboxRootSeed<'a, 'tx, 'conn> {
        persister: &'a mut TxPersister<'tx, 'conn>,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for ChatboxRootSeed<'_, '_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct RootVisitor<'a, 'tx, 'conn> {
                persister: &'a mut TxPersister<'tx, 'conn>,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for RootVisitor<'_, '_, '_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a Chatbox JSON object or array")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<(), A::Error> {
                    stream_chatbox_sessions(seq, self.persister, self.error)
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                    // Intentionally skip any `settings` section via `IgnoredAny` so API keys
                    // are never allocated or read.
                    let mut streamed = false;
                    while let Some(key) = map.next_key::<String>()? {
                        if !streamed && (key == "chat-sessions" || key == "chatSessions") {
                            map.next_value_seed(SessionsArraySeed {
                                persister: self.persister,
                                streamed: &mut streamed,
                                error: self.error,
                            })?;
                        } else {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                    if !streamed {
                        *self.error = Some(StoreError::Import(
                            "Chatbox export missing `chat-sessions` array".to_owned(),
                        ));
                        return Err(de::Error::custom("missing chat-sessions"));
                    }
                    Ok(())
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_none<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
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
    let res = ChatboxRootSeed {
        persister,
        error: &mut error,
    }
    .deserialize(&mut *de);
    if let Some(err) = error {
        return Err(err);
    }
    res.map_err(|e| StoreError::Import(format!("invalid Chatbox export JSON: {e}")))?;
    de.end()
        .map_err(|e| StoreError::Import(format!("invalid Chatbox export JSON: {e}")))?;
    Ok(())
}
