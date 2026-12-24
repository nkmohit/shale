//! Splits a JSON export into parts that stay text until they are needed.
//!
//! A parsed [`Value`] takes several times the memory of its text. The importers therefore
//! check the syntax of a file once, keep borrowed slices of its entries, and build a
//! `Value` for one entry at a time.

use std::collections::HashMap;
use std::fmt;

use serde::Deserialize;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::Value;
use serde_json::value::RawValue;

use crate::error::{StoreError, StoreResult};

use super::types::ImportSourceFormat;

/// Checks the syntax of a whole export without building anything for its content.
pub(super) fn parse_root(text: &str, format: ImportSourceFormat) -> StoreResult<&RawValue> {
    serde_json::from_str(text)
        .map_err(|e| StoreError::Import(format!("invalid {format} export JSON: {e}")))
}

/// Builds the value of one part of an export.
pub(super) fn parse_part(raw: &RawValue, format: ImportSourceFormat) -> StoreResult<Value> {
    parse(raw, format)
}

/// Returns the items of a list, or `None` for any other kind of value.
pub(super) fn list_items(
    raw: &RawValue,
    format: ImportSourceFormat,
) -> StoreResult<Option<Vec<&RawValue>>> {
    if !raw.get().starts_with('[') {
        return Ok(None);
    }
    parse(raw, format).map(Some)
}

/// Returns the fields of an object, or `None` for any other kind of value.
pub(super) fn object_fields(
    raw: &RawValue,
    format: ImportSourceFormat,
) -> StoreResult<Option<RawFields<'_>>> {
    if !raw.get().starts_with('{') {
        return Ok(None);
    }
    parse(raw, format).map(Some)
}

/// The syntax is known to be valid here, so this only fails for content that cannot be
/// represented, such as half of a surrogate pair or a number out of range.
fn parse<'a, T: Deserialize<'a>>(raw: &'a RawValue, format: ImportSourceFormat) -> StoreResult<T> {
    serde_json::from_str(raw.get()).map_err(|e| {
        StoreError::Import(format!(
            "invalid {format} export JSON, counted from the start of one entry: {e}"
        ))
    })
}

/// The fields of one object in the order of the file. Like in [`Value`], the last one wins
/// when a key is repeated.
pub(super) struct RawFields<'a> {
    fields: Vec<(String, &'a RawValue)>,
    positions: HashMap<String, usize>,
}

impl<'a> RawFields<'a> {
    pub(super) fn get(&self, key: &str) -> Option<&'a RawValue> {
        self.positions.get(key).map(|&index| self.fields[index].1)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &'a RawValue)> {
        self.fields.iter().map(|(key, raw)| (key.as_str(), *raw))
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &str> {
        self.fields.iter().map(|(key, _)| key.as_str())
    }
}

impl<'de: 'a, 'a> Deserialize<'de> for RawFields<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldsVisitor;

        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = RawFields<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut fields: Vec<(String, &'de RawValue)> = Vec::new();
                let mut positions: HashMap<String, usize> = HashMap::new();
                while let Some((key, raw)) = map.next_entry::<String, &'de RawValue>()? {
                    if let Some(&index) = positions.get(&key) {
                        fields[index].1 = raw;
                    } else {
                        positions.insert(key.clone(), fields.len());
                        fields.push((key, raw));
                    }
                }
                Ok(RawFields { fields, positions })
            }
        }

        deserializer.deserialize_map(FieldsVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_keep_the_file_order_and_the_last_repeated_value() {
        let format = ImportSourceFormat::Chatbox;
        let root = parse_root(r#" {"b": 1, "a": [2, {}], "b": "x"} "#, format).unwrap();
        let fields = object_fields(root, format).unwrap().unwrap();
        let pairs: Vec<_> = fields.iter().map(|(key, raw)| (key, raw.get())).collect();
        assert_eq!(pairs, [("b", "\"x\""), ("a", "[2, {}]")]);
        assert_eq!(fields.get("b").map(RawValue::get), Some("\"x\""));

        let items = list_items(fields.get("a").unwrap(), format)
            .unwrap()
            .unwrap();
        assert_eq!(items.len(), 2);
        assert!(list_items(root, format).unwrap().is_none());
        assert!(object_fields(items[0], format).unwrap().is_none());
        assert!(parse_root(r#"{"a": [1, 2}"#, format).is_err());
        assert!(parse_root("[] []", format).is_err());
    }
}
