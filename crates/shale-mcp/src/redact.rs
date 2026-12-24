//! Removal of configured credentials from text bound for logs, errors, or UI.

use serde_json::Value;
use shale_core::mcp::REDACTED_PLACEHOLDER;

use crate::output::floor_char_boundary;

/// Shorter values are not scrubbed: they match too much unrelated text.
const MIN_SECRET_LEN: usize = 4;

/// Replaces a server's configured credentials with [`REDACTED_PLACEHOLDER`].
#[derive(Default)]
pub(crate) struct SecretScrubber {
    /// Longest first, so a compound value is replaced before its parts.
    secrets: Vec<String>,
}

impl SecretScrubber {
    pub(crate) fn new(values: impl IntoIterator<Item = String>) -> Self {
        let mut secrets = Vec::new();
        for value in values {
            let value = value.trim();
            let token = ["Bearer ", "bearer ", "Basic ", "basic "]
                .iter()
                .find_map(|scheme| value.strip_prefix(scheme))
                .map(str::trim);
            for secret in std::iter::once(value).chain(token) {
                if secret.len() >= MIN_SECRET_LEN {
                    secrets.push(secret.to_owned());
                }
            }
        }
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        Self { secrets }
    }

    pub(crate) fn scrub(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for secret in &self.secrets {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), REDACTED_PLACEHOLDER);
            }
        }
        out
    }
}

/// Scrubs `text` and then cuts it to at most `max_bytes`. The order matters:
/// a secret split by the cut would no longer match and its prefix would leak.
pub(crate) fn scrubbed_preview(
    text: &str,
    max_bytes: usize,
    scrub: impl Fn(&str) -> String,
) -> String {
    let mut out = scrub(text);
    if out.len() > max_bytes {
        out.truncate(floor_char_boundary(&out, max_bytes));
        out.push_str("...");
    }
    out
}

/// Renders `value` as compact JSON for a log line, scrubbed and bounded.
///
/// Strings are scrubbed before serialization because JSON escaping would hide a
/// secret containing quotes or backslashes from a plain text match.
pub(crate) fn scrubbed_json_preview(
    value: &Value,
    max_bytes: usize,
    scrub: impl Fn(&str) -> String,
) -> String {
    let text = scrub_strings(value, &scrub).to_string();
    scrubbed_preview(&text, max_bytes, scrub)
}

pub(crate) fn scrub_strings(value: &Value, scrub: &impl Fn(&str) -> String) -> Value {
    match value {
        Value::String(text) => Value::String(scrub(text)),
        Value::Array(items) => items.iter().map(|v| scrub_strings(v, scrub)).collect(),
        Value::Object(map) => map
            .iter()
            .map(|(key, v)| (scrub(key), scrub_strings(v, scrub)))
            .collect(),
        Value::Number(number) => {
            let text = number.to_string();
            let scrubbed = scrub(&text);
            if scrubbed == text {
                value.clone()
            } else {
                Value::String(scrubbed)
            }
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preview_scrubs_a_secret_that_crosses_the_cut() {
        let scrubber = SecretScrubber::new(["fake-secret-value".to_owned()]);
        let text = format!("{}fake-secret-value tail", "x".repeat(110));
        let preview = scrubbed_preview(&text, 120, |t| scrubber.scrub(t));
        assert!(!preview.contains("fake"), "{preview}");
        assert!(preview.len() <= 123);
        let _ = scrubbed_preview(&"é".repeat(100), 121, |t| scrubber.scrub(t));
    }

    #[test]
    fn json_preview_scrubs_escaped_secrets_keys_and_numbers() {
        let scrubber = SecretScrubber::new(
            ["fake\\\"quoted", "fake-key", "1234567", "Bearer fake-token"].map(str::to_owned),
        );
        let value = json!({
            "fake-key": ["fake\\\"quoted", 1_234_567],
            "nested": {"data": "auth=fake-token"},
        });
        let preview = scrubbed_json_preview(&value, 1024, |t| scrubber.scrub(t));
        for secret in ["fake", "1234567"] {
            assert!(!preview.contains(secret), "{preview}");
        }
        assert!(preview.contains("nested"));
    }
}
