//! Bounded YAML parsing for untrusted external configuration files.
//!
//! YAML aliases let a file of a few hundred bytes describe gigabytes of data,
//! so a limit on the input size alone is not enough. Every limit below also
//! counts the nodes and text that alias expansion produces.

use std::fmt;

use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use serde_saphyr::options::{DuplicateKeyPolicy, NonFiniteFloatPolicy};
use serde_saphyr::{Error as YamlError, Options};

use crate::config_import::MAX_CONFIG_IMPORT_BYTES;
use crate::error::ProviderError;

/// Maximum nesting of sequences and mappings, including nesting through aliases.
const MAX_YAML_DEPTH: usize = 32;
/// Maximum number of nodes in the document after alias expansion.
const MAX_YAML_NODES: usize = 20_000;
/// Maximum number of nodes produced by alias expansion alone.
const MAX_YAML_ALIAS_EXPANSION: usize = 10_000;

fn bounded_options() -> Options {
    serde_saphyr::options! {
        budget: serde_saphyr::budget! {
            max_depth: MAX_YAML_DEPTH,
            max_nodes: MAX_YAML_NODES,
            // Replayed alias text counts towards this total, so the parsed value
            // can never hold more text than the largest file accepted.
            max_total_scalar_bytes: MAX_CONFIG_IMPORT_BYTES,
            max_documents: 1,
        },
        alias_limits: serde_saphyr::alias_limits! {
            max_total_replayed_events: MAX_YAML_ALIAS_EXPANSION,
            max_replay_stack_depth: MAX_YAML_DEPTH,
        },
        duplicate_keys: DuplicateKeyPolicy::Error,
        // YAML 1.2 rules: `on`, `yes`, `0755` and `123_456` are text, so environment
        // variables keep the spelling used in the file.
        strict_booleans: true,
        leading_zero_numbers_as_strings: true,
        allow_numeric_underscores: false,
        // JSON has no infinity, and one such value must not reject the whole file.
        non_finite_float_policy: NonFiniteFloatPolicy::AsString,
        // Snippets quote the source, which can contain API keys.
        with_snippet: false,
    }
}

/// A JSON value read from YAML. Unlike [`Value`], it accepts integers above 64 bits, such as
/// an unquoted 21-digit client ID, and keeps their digits as text.
struct YamlValue(Value);

impl<'de> Deserialize<'de> for YamlValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(YamlValueVisitor).map(Self)
    }
}

struct YamlValueVisitor;

impl<'de> Visitor<'de> for YamlValueVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a YAML value")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i128<E>(self, value: i128) -> Result<Value, E> {
        Ok(value.to_string().into())
    }

    fn visit_u128<E>(self, value: u128) -> Result<Value, E> {
        Ok(value.to_string().into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(YamlValue(item)) = items.next_element()? {
            out.push(item);
        }
        Ok(out.into())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some((key, YamlValue(value))) = entries.next_entry::<String, YamlValue>()? {
            // Two spellings of one key, such as `1` and `"1"`, can pass the parser's check.
            if out.insert(key, value).is_some() {
                return Err(A::Error::custom("duplicate key"));
            }
        }
        Ok(out.into())
    }
}

/// Parses `raw` as one YAML document whose root is a mapping.
///
/// Error messages carry only a position, never text from the document, because
/// configuration files commonly hold plaintext credentials.
pub(crate) fn parse_yaml_mapping(
    label: &str,
    raw: &str,
) -> Result<Map<String, Value>, ProviderError> {
    if raw.len() > MAX_CONFIG_IMPORT_BYTES {
        return Err(ProviderError::InvalidConfig(format!(
            "{label}: config exceeds maximum allowed size of {MAX_CONFIG_IMPORT_BYTES} bytes"
        )));
    }
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let YamlValue(parsed) = serde_saphyr::from_str_with_options(text, bounded_options())
        .map_err(|err| ProviderError::InvalidConfig(describe_yaml_error(label, &err)))?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(ProviderError::InvalidConfig(format!(
            "{label}: root YAML value must be a mapping"
        ))),
    }
}

fn describe_yaml_error(label: &str, err: &YamlError) -> String {
    let problem = match err.original_error() {
        YamlError::Budget { .. }
        | YamlError::AliasReplayCounterOverflow { .. }
        | YamlError::AliasReplayLimitExceeded { .. }
        | YamlError::AliasExpansionLimitExceeded { .. }
        | YamlError::AliasReplayStackDepthExceeded { .. } => {
            "YAML exceeds the limits on size, nesting or alias expansion"
        }
        YamlError::DuplicateMappingKey { .. } => "invalid YAML, duplicate key",
        _ => "invalid YAML",
    };
    match err.location() {
        Some(at) => format!(
            "{label}: {problem} (line {} column {})",
            at.line(),
            at.column()
        ),
        None => format!("{label}: {problem}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejection(raw: &str) -> String {
        match parse_yaml_mapping("test config", raw) {
            Err(ProviderError::InvalidConfig(message)) => message,
            other => panic!("expected InvalidConfig, got {other:?}"),
        }
    }

    #[test]
    fn ordinary_anchors_and_merge_keys_are_resolved() {
        let root = parse_yaml_mapping(
            "test config",
            "base: &base\n  provider: openai\nmodel:\n  <<: *base\n  name: main\n",
        )
        .expect("anchors within limits");
        assert_eq!(root["model"]["provider"], "openai");
        assert_eq!(root["model"]["name"], "main");
    }

    #[test]
    fn scalars_follow_yaml_1_2_rules() {
        let root = parse_yaml_mapping("test config", "a: on\nb: true\nc: 0755\nd: 8080\n")
            .expect("valid scalars");
        assert_eq!(root["a"], "on");
        assert_eq!(root["b"], true);
        assert_eq!(root["c"], "0755");
        assert_eq!(root["d"], 8080);
    }

    #[test]
    fn numbers_that_json_cannot_hold_keep_their_spelling() {
        let root = parse_yaml_mapping(
            "test config",
            "a: 123_456\nb: 123456789012345678901\nc: -123456789012345678901\nd: .inf\ne: 1.5\n",
        )
        .expect("valid scalars");
        assert_eq!(root["a"], "123_456");
        assert_eq!(root["b"], "123456789012345678901");
        assert_eq!(root["c"], "-123456789012345678901");
        assert_eq!(root["d"], ".inf");
        assert_eq!(root["e"], 1.5);
    }

    #[test]
    fn nested_alias_bomb_is_rejected() {
        let mut bomb = String::from("l0: &l0 [x, x, x, x, x, x, x, x, x, x]\n");
        for level in 1..10 {
            let refs = vec![format!("*l{}", level - 1); 10].join(", ");
            bomb.push_str(&format!("l{level}: &l{level} [{refs}]\n"));
        }
        assert!(bomb.len() < 1024);
        assert!(rejection(&bomb).contains("alias expansion"));
    }

    #[test]
    fn repeated_alias_to_one_large_scalar_is_rejected() {
        // Few nodes, but each one copies 1 MiB of text.
        let bomb = format!(
            "big: &big \"{}\"\nall: [{}]\n",
            "x".repeat(1024 * 1024),
            vec!["*big"; 1000].join(", ")
        );
        assert!(rejection(&bomb).contains("alias expansion"));
    }

    #[test]
    fn merge_key_bomb_is_rejected() {
        let mut bomb = String::from("m0: &m0 {a: 1, b: 2, c: 3, d: 4}\n");
        for level in 1..12 {
            let refs = vec![format!("*m{}", level - 1); 10].join(", ");
            bomb.push_str(&format!("m{level}: &m{level} {{<<: [{refs}]}}\n"));
        }
        assert!(rejection(&bomb).contains("alias expansion"));
    }

    #[test]
    fn deep_nesting_and_oversized_input_are_rejected() {
        let nested = format!("a: {}{}", "[".repeat(5000), "]".repeat(5000));
        rejection(&nested);
        // Block style, one level per line, just over the limit.
        let block: String = (0..=MAX_YAML_DEPTH)
            .map(|level| format!("{}a:\n", " ".repeat(level)))
            .collect();
        assert!(rejection(&block).contains("limits on size, nesting"));
        let wide = format!("a:\n{}", "- x\n".repeat(MAX_YAML_NODES));
        assert!(rejection(&wide).contains("limits on size, nesting"));
        let oversized = format!("a: {}", "x".repeat(MAX_CONFIG_IMPORT_BYTES));
        assert!(rejection(&oversized).contains("maximum allowed size"));
    }

    #[test]
    fn errors_never_quote_the_document() {
        for raw in [
            "apiKey: sk-leak-123: sk-leak-123\n",
            "apiKey: \"sk-leak-123\n",
            "sk-leak-123: 1\nsk-leak-123: 2\n",
            "apiKey: *sk-leak-123\n",
            "- sk-leak-123\n",
            "sk-leak-123",
            "a: 1\n---\nb: sk-leak-123\n",
        ] {
            let message = rejection(raw);
            assert!(!message.contains("sk-leak"), "leaked in: {message}");
        }
    }
}
