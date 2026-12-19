//! Streaming parser for Shale native JSON exports (`export_conversation_json` round-trip).

use std::fmt;

use serde::de::{self, Deserialize, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use shale_core::ConversationTree;

use crate::error::{StoreError, StoreResult};
use crate::export::{JsonExportOwned, parse_conversation_json};

use super::common::{ParsedBody, ParsedConversation};
use super::persist::TxPersister;

fn native_tree_to_parsed(tree: ConversationTree) -> ParsedConversation {
    ParsedConversation {
        source_id: Some(tree.conversation().id.to_string()),
        title: Some(tree.conversation().title.clone()),
        created_at: Some(tree.conversation().created_at),
        updated_at: Some(tree.conversation().updated_at),
        body: ParsedBody::NativeTree(tree),
    }
}

/// Streams either a single Shale native JSON export object or a bulk JSON array
/// of export entries.
///
/// For bulk arrays, each element is buffered individually as a syntax-validated
/// [`RawValue`] and decoded in isolation via [`parse_conversation_json`], so a
/// schema or type error in one entry skips only that entry while retaining its
/// valid neighbors, whereas invalid JSON syntax still fails the entire import.
pub(super) fn stream_shale_json<'de, R: serde_json::de::Read<'de>>(
    de: &mut serde_json::Deserializer<R>,
    persister: &mut TxPersister<'_, '_>,
) -> StoreResult<()> {
    struct ShaleRootSeed<'a, 'tx, 'conn> {
        persister: &'a mut TxPersister<'tx, 'conn>,
        is_array: &'a mut bool,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for ShaleRootSeed<'_, '_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct RootVisitor<'a, 'tx, 'conn> {
                persister: &'a mut TxPersister<'tx, 'conn>,
                is_array: &'a mut bool,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for RootVisitor<'_, '_, '_> {
                type Value = ();

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a Shale JSON export object or array")
                }

                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                    *self.is_array = true;
                    while let Some(raw_entry) = seq.next_element::<Box<RawValue>>()? {
                        match parse_conversation_json(raw_entry.get()) {
                            Ok(tree) => {
                                if let Err(e) =
                                    self.persister.push_parsed(native_tree_to_parsed(tree))
                                {
                                    *self.error = Some(e);
                                    return Err(de::Error::custom("import aborted"));
                                }
                            }
                            Err(err) => {
                                self.persister.record_skipped(Some(format!(
                                    "skipped invalid Shale JSON entry: {err}"
                                )));
                            }
                        }
                    }
                    Ok(())
                }

                fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<(), A::Error> {
                    let export =
                        JsonExportOwned::deserialize(de::value::MapAccessDeserializer::new(map))?;
                    match export.into_tree() {
                        Ok(tree) => {
                            if let Err(e) = self.persister.push_parsed(native_tree_to_parsed(tree))
                            {
                                *self.error = Some(e);
                                return Err(de::Error::custom("import aborted"));
                            }
                            Ok(())
                        }
                        Err(e) => {
                            *self.error = Some(e);
                            Err(de::Error::custom("invalid shale export"))
                        }
                    }
                }
            }

            deserializer.deserialize_any(RootVisitor {
                persister: self.persister,
                is_array: self.is_array,
                error: self.error,
            })
        }
    }

    let mut is_array = false;
    let mut error: Option<StoreError> = None;
    let res = ShaleRootSeed {
        persister,
        is_array: &mut is_array,
        error: &mut error,
    }
    .deserialize(&mut *de);
    if let Some(err) = error {
        return Err(err);
    }
    let label = if is_array {
        "invalid Shale JSON array"
    } else {
        "invalid Shale JSON export"
    };
    res.map_err(|e| StoreError::Import(format!("{label}: {e}")))?;
    de.end()
        .map_err(|e| StoreError::Import(format!("{label}: {e}")))?;
    Ok(())
}
