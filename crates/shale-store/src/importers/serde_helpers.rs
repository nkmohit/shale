//! Lenient typed deserialization primitives for streaming JSON importers
//! without constructing full-file `serde_json::Value` DOM trees.

use std::fmt;
use std::marker::PhantomData;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use super::common::{first_trimmed_non_empty, parse_timestamp_str, parse_unix_number};

/// Deserializes a JSON object into `Some(T)`, or consumes and discards any
/// non-object JSON value (`null`, scalar, array) into `None` without failing
/// the parent stream.
pub(super) struct OptionObject<T>(pub(super) Option<T>);

impl<T> Default for OptionObject<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for OptionObject<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OptionObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for OptionObjectVisitor<T> {
            type Value = OptionObject<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object or ignored non-object value")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(map))
                    .map(|v| OptionObject(Some(v)))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptionObject(None))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }

        deserializer.deserialize_any(OptionObjectVisitor(PhantomData))
    }
}

/// Deserializes a JSON string into `Some(String)` and discards any non-string
/// value (`null`, number, bool, array, object) without allocating.
#[derive(Default)]
pub(super) struct LenientOptString(pub(super) Option<String>);

impl<'de> Deserialize<'de> for LenientOptString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrVisitor;

        impl<'de> Visitor<'de> for StrVisitor {
            type Value = LenientOptString;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an optional string")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(LenientOptString(Some(v.to_owned())))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(LenientOptString(Some(v)))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LenientOptString(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LenientOptString(None))
            }
        }

        deserializer.deserialize_any(StrVisitor)
    }
}

pub(super) fn de_lenient_opt_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    LenientOptString::deserialize(deserializer).map(|v| v.0)
}

#[derive(Default)]
pub(super) struct LenientOptU64(pub(super) Option<u64>);

impl<'de> Deserialize<'de> for LenientOptU64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct U64Visitor;

        impl<'de> Visitor<'de> for U64Visitor {
            type Value = LenientOptU64;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an optional unsigned integer")
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(LenientOptU64(Some(v)))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(LenientOptU64(u64::try_from(v).ok()))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientOptU64(None))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientOptU64(None))
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(LenientOptU64(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientOptU64(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientOptU64(None))
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LenientOptU64(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LenientOptU64(None))
            }
        }

        deserializer.deserialize_any(U64Visitor)
    }
}

pub(super) fn de_lenient_opt_u64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    LenientOptU64::deserialize(deserializer).map(|v| v.0)
}

pub(super) fn de_lenient_opt_vec<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct OptVecVisitor<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for OptVecVisitor<T> {
        type Value = Option<Vec<T>>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an optional JSON array")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(elem) = seq.next_element::<T>()? {
                out.push(elem);
            }
            Ok(Some(out))
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_any(self)
        }
    }

    deserializer.deserialize_any(OptVecVisitor(PhantomData))
}

pub(super) fn de_lenient_opt_string_vec<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    let raw: Option<Vec<LenientOptString>> = de_lenient_opt_vec(deserializer)?;
    Ok(raw.map(|items| items.into_iter().filter_map(|s| s.0).collect()))
}

/// Deserializes ISO-8601 / RFC 3339 / numeric Unix timestamps directly without
/// constructing an intermediate `serde_json::Value`.
#[derive(Default)]
pub(super) struct RawTimestamp(pub(super) Option<DateTime<Utc>>);

impl<'de> Deserialize<'de> for RawTimestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TsVisitor;

        impl<'de> Visitor<'de> for TsVisitor {
            type Value = RawTimestamp;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a timestamp string or Unix number")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RawTimestamp(parse_timestamp_str(v)))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(RawTimestamp(parse_unix_number(v as f64)))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(RawTimestamp(parse_unix_number(v as f64)))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(RawTimestamp(parse_unix_number(v)))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawTimestamp(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawTimestamp(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawTimestamp(None))
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawTimestamp(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(RawTimestamp(None))
            }
        }

        deserializer.deserialize_any(TsVisitor)
    }
}

/// Deserializes a model identifier from either a plain string or an object
/// carrying `id` / `model` / `name` / `slug`.
#[derive(Default)]
pub(super) struct RawModelName(pub(super) Option<String>);

impl<'de> Deserialize<'de> for RawModelName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ModelVisitor;

        impl<'de> Visitor<'de> for ModelVisitor {
            type Value = RawModelName;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a model name string or object")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                let trimmed = v.trim();
                Ok(RawModelName(
                    (!trimmed.is_empty()).then(|| trimmed.to_owned()),
                ))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut id: Option<String> = None;
                let mut model: Option<String> = None;
                let mut name: Option<String> = None;
                let mut slug: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => id = map.next_value::<LenientOptString>()?.0,
                        "model" => model = map.next_value::<LenientOptString>()?.0,
                        "name" => name = map.next_value::<LenientOptString>()?.0,
                        "slug" => slug = map.next_value::<LenientOptString>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(RawModelName(first_trimmed_non_empty([
                    id.as_deref(),
                    model.as_deref(),
                    name.as_deref(),
                    slug.as_deref(),
                ])))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawModelName(None))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawModelName(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawModelName(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawModelName(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawModelName(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawModelName(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawModelName(None))
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }

        deserializer.deserialize_any(ModelVisitor)
    }
}

/// Typed structured content block (`text`, `main_text`, `thinking`, `reasoning`,
/// `image`, etc.), also reused for Cherry Studio `message_blocks`.
#[derive(Deserialize, Default)]
pub(super) struct RawContentBlock {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    pub(super) id: Option<String>,
    #[serde(
        default,
        rename = "messageId",
        deserialize_with = "de_lenient_opt_string"
    )]
    pub(super) message_id_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    pub(super) message_id: Option<String>,
    #[serde(default, rename = "type", deserialize_with = "de_lenient_opt_string")]
    pub(super) block_type: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    pub(super) thinking: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    pub(super) text: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    pub(super) content: Option<String>,
}

impl RawContentBlock {
    pub(super) fn extract_into(
        &self,
        text_parts: &mut Vec<String>,
        reasoning_parts: &mut Vec<String>,
    ) {
        let ptype = self
            .block_type
            .as_deref()
            .unwrap_or("text")
            .to_ascii_lowercase();
        match ptype.as_str() {
            "thinking" | "reasoning" | "thought" => {
                if let Some(t) = self
                    .thinking
                    .as_deref()
                    .or(self.text.as_deref())
                    .or(self.content.as_deref())
                    .filter(|s| !s.trim().is_empty())
                {
                    reasoning_parts.push(t.to_owned());
                }
            }
            "text" | "main_text" | "output_text" | "input_text" | "markdown" => {
                if let Some(t) = self
                    .text
                    .as_deref()
                    .or(self.content.as_deref())
                    .filter(|s| !s.is_empty())
                {
                    text_parts.push(t.to_owned());
                }
            }
            "image" | "image_url" => {
                text_parts.push("*[image omitted]*".to_owned());
            }
            _ => {}
        }
    }
}

pub(super) fn extract_blocks_content_and_reasoning<'a>(
    blocks: impl IntoIterator<Item = &'a RawContentBlock>,
) -> (String, Option<String>) {
    let mut text_parts: Vec<String> = Vec::new();
    let mut reasoning_parts: Vec<String> = Vec::new();
    for block in blocks {
        block.extract_into(&mut text_parts, &mut reasoning_parts);
    }
    let reasoning = if reasoning_parts.is_empty() {
        None
    } else {
        Some(reasoning_parts.join("\n\n"))
    };
    (text_parts.join("\n"), reasoning)
}

enum RawContentPart {
    Text(String),
    Block(RawContentBlock),
    Ignored,
}

impl<'de> Deserialize<'de> for RawContentPart {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PartVisitor;

        impl<'de> Visitor<'de> for PartVisitor {
            type Value = RawContentPart;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a content part string or object")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RawContentPart::Text(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(RawContentPart::Text(v))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                RawContentBlock::deserialize(de::value::MapAccessDeserializer::new(map))
                    .map(RawContentPart::Block)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawContentPart::Ignored)
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawContentPart::Ignored)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawContentPart::Ignored)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawContentPart::Ignored)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawContentPart::Ignored)
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawContentPart::Ignored)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawContentPart::Ignored)
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }

        deserializer.deserialize_any(PartVisitor)
    }
}

/// Deserializes message content from a plain string, an array of content
/// blocks, or a `{ text | content }` object directly into extracted text and
/// optional reasoning without allocating a `serde_json::Value` tree.
#[derive(Default)]
pub(super) enum RawContent {
    #[default]
    Empty,
    Str(String),
    Blocks {
        text: String,
        reasoning: Option<String>,
    },
    Obj(String),
}

impl RawContent {
    pub(super) fn into_content_and_reasoning(self) -> (String, Option<String>) {
        match self {
            Self::Empty => (String::new(), None),
            Self::Str(s) | Self::Obj(s) => (s, None),
            Self::Blocks { text, reasoning } => (text, reasoning),
        }
    }

    pub(super) fn into_plain_string(self) -> Option<String> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for RawContent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ContentVisitor;

        impl<'de> Visitor<'de> for ContentVisitor {
            type Value = RawContent;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("message content string, block array, or object")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RawContent::Str(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(RawContent::Str(v))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut text_parts: Vec<String> = Vec::new();
                let mut reasoning_parts: Vec<String> = Vec::new();
                while let Some(part) = seq.next_element::<RawContentPart>()? {
                    match part {
                        RawContentPart::Text(s) if !s.is_empty() => text_parts.push(s),
                        RawContentPart::Block(block) => {
                            block.extract_into(&mut text_parts, &mut reasoning_parts);
                        }
                        RawContentPart::Text(_) | RawContentPart::Ignored => {}
                    }
                }
                let reasoning = if reasoning_parts.is_empty() {
                    None
                } else {
                    Some(reasoning_parts.join("\n\n"))
                };
                Ok(RawContent::Blocks {
                    text: text_parts.join("\n"),
                    reasoning,
                })
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut text: Option<String> = None;
                let mut content: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "text" => text = map.next_value::<LenientOptString>()?.0,
                        "content" => content = map.next_value::<LenientOptString>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(RawContent::Obj(text.or(content).unwrap_or_default()))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawContent::Empty)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawContent::Empty)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawContent::Empty)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawContent::Empty)
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawContent::Empty)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawContent::Empty)
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }

        deserializer.deserialize_any(ContentVisitor)
    }
}
