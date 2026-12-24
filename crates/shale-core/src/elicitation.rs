//! MCP elicitation: input that a server asks the user for while a tool runs.
//!
//! These types carry a request that `shale-mcp` has already parsed and vetted to
//! the UI, and the user's answer back. Validation lives here so the UI can
//! explain a problem next to the field and the MCP layer can enforce the same
//! rules before anything is sent.

use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value, json};

use crate::ids::{ConversationId, ElicitationId};
use crate::mcp::{REDACTED_PLACEHOLDER, redact_url};

/// `format` keywords the elicitation schema subset allows on strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ElicitationTextFormat {
    Email,
    Uri,
    Date,
    DateTime,
}

impl ElicitationTextFormat {
    /// Short description of the expected input, used in hints and errors.
    #[must_use]
    pub const fn hint(self) -> &'static str {
        match self {
            Self::Email => "an email address",
            Self::Uri => "a full URL, such as https://example.com",
            Self::Date => "a date like 2026-01-31",
            Self::DateTime => "a date and time like 2026-01-31T09:30:00Z",
        }
    }

    fn accepts(self, text: &str) -> bool {
        match self {
            // Deliberately loose: the server is the authority on real addresses.
            Self::Email => text.split_once('@').is_some_and(|(local, domain)| {
                !local.is_empty()
                    && !domain.is_empty()
                    && !domain.contains('@')
                    && !text.chars().any(char::is_whitespace)
            }),
            Self::Uri => text.split_once(':').is_some_and(|(scheme, rest)| {
                scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                    && scheme
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
                    && !rest.is_empty()
                    && !text.chars().any(char::is_whitespace)
            }),
            Self::Date => NaiveDate::parse_from_str(text, "%Y-%m-%d").is_ok(),
            Self::DateTime => DateTime::parse_from_rfc3339(text).is_ok(),
        }
    }
}

/// One selectable value of an enum field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElicitationOption {
    /// Value sent to the server.
    pub value: String,
    /// Label shown to the user. Equal to `value` for untitled enums.
    pub title: String,
}

/// Primitive type and constraints of a form field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ElicitationFieldKind {
    Text {
        min_length: Option<u64>,
        max_length: Option<u64>,
        /// ECMAScript pattern. Shown as a hint and left to the server to
        /// enforce, because Rust regex syntax is not the same language.
        pattern: Option<String>,
        format: Option<ElicitationTextFormat>,
    },
    Number {
        integer: bool,
        minimum: Option<f64>,
        maximum: Option<f64>,
    },
    Boolean,
    Choice {
        options: Vec<ElicitationOption>,
    },
    MultiChoice {
        options: Vec<ElicitationOption>,
        min_items: Option<u64>,
        max_items: Option<u64>,
    },
}

/// One property of a form-mode `requestedSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationField {
    /// Property name in the response object.
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub required: bool,
    /// Default supplied by the server, already checked against `kind`.
    pub default: Option<Value>,
    pub kind: ElicitationFieldKind,
}

impl ElicitationField {
    /// Label for the field: its title, or the property name.
    #[must_use]
    pub fn label(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.name)
    }

    /// Converts typed text into a JSON value for a text or number field.
    ///
    /// Returns `Ok(None)` for an empty optional field, which is omitted from
    /// the response instead of being sent as an empty string.
    pub fn parse_text(&self, raw: &str) -> Result<Option<Value>, String> {
        if raw.trim().is_empty() {
            return if self.required {
                Err("This field is required.".to_owned())
            } else {
                Ok(None)
            };
        }
        let value = match &self.kind {
            ElicitationFieldKind::Number { integer, .. } => {
                let trimmed = raw.trim();
                let number = if let Ok(whole) = trimmed.parse::<i64>() {
                    Some(Number::from(whole))
                } else if *integer {
                    None
                } else {
                    trimmed.parse::<f64>().ok().and_then(Number::from_f64)
                };
                Value::Number(number.ok_or_else(|| {
                    if *integer {
                        "Enter a whole number.".to_owned()
                    } else {
                        "Enter a number.".to_owned()
                    }
                })?)
            }
            _ => Value::String(raw.to_owned()),
        };
        self.validate(&value)?;
        Ok(Some(value))
    }

    /// Checks `value` against this field's type and constraints.
    pub fn validate(&self, value: &Value) -> Result<(), String> {
        match &self.kind {
            ElicitationFieldKind::Text {
                min_length,
                max_length,
                format,
                ..
            } => {
                let text = value.as_str().ok_or("Enter text.")?;
                let length = text.chars().count() as u64;
                if let Some(min) = min_length.filter(|min| length < *min) {
                    return Err(format!("Enter at least {min} characters."));
                }
                if let Some(max) = max_length.filter(|max| length > *max) {
                    return Err(format!("Enter at most {max} characters."));
                }
                if let Some(format) = format.filter(|format| !format.accepts(text)) {
                    return Err(format!("Enter {}.", format.hint()));
                }
            }
            ElicitationFieldKind::Number {
                integer,
                minimum,
                maximum,
            } => {
                let number = value.as_f64().ok_or("Enter a number.")?;
                if *integer && number.fract() != 0.0 {
                    return Err("Enter a whole number.".to_owned());
                }
                if let Some(min) = minimum.filter(|min| number < *min) {
                    return Err(format!("Enter {min} or more."));
                }
                if let Some(max) = maximum.filter(|max| number > *max) {
                    return Err(format!("Enter {max} or less."));
                }
            }
            ElicitationFieldKind::Boolean => {
                value.as_bool().ok_or("Choose yes or no.")?;
            }
            ElicitationFieldKind::Choice { options } => {
                let choice = value.as_str().ok_or("Choose one option.")?;
                if !options.iter().any(|option| option.value == choice) {
                    return Err("Choose one of the listed options.".to_owned());
                }
            }
            ElicitationFieldKind::MultiChoice {
                options,
                min_items,
                max_items,
            } => {
                let chosen = value.as_array().ok_or("Choose from the list.")?;
                for (index, item) in chosen.iter().enumerate() {
                    let known = item
                        .as_str()
                        .is_some_and(|item| options.iter().any(|option| option.value == item));
                    if !known || chosen[..index].contains(item) {
                        return Err("Choose from the listed options.".to_owned());
                    }
                }
                let count = chosen.len() as u64;
                if let Some(min) = min_items.filter(|min| count < *min) {
                    return Err(format!("Choose at least {min}."));
                }
                if let Some(max) = max_items.filter(|max| count > *max) {
                    return Err(format!("Choose at most {max}."));
                }
            }
        }
        Ok(())
    }
}

/// Something about a server-supplied link that the user should notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElicitationUrlWarning {
    /// The host has a Punycode label and may imitate another domain.
    Punycode,
    /// The page is not served over HTTPS.
    NotEncrypted,
    /// The host is a bare IP address instead of a domain name.
    IpAddress,
    /// The link reaches a program on the user's own computer.
    ThisComputer,
    /// The link reaches a device on the user's own network.
    LocalNetwork,
}

impl ElicitationUrlWarning {
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Punycode => {
                "This domain uses non-Latin characters (shown here as xn--) and may imitate another site."
            }
            Self::NotEncrypted => {
                "This page is not encrypted (http). Others on the network may see what you enter."
            }
            Self::IpAddress => "This link goes to a numeric address instead of a named site.",
            Self::ThisComputer => {
                "This link opens something on your own computer, not a website. Continue only if you expect that."
            }
            Self::LocalNetwork => {
                "This link opens something on your own network, not a public website. Continue only if you expect that."
            }
        }
    }
}

/// What the server wants from the user.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ElicitationKind {
    /// Fill in a flat form. No fields means a plain confirmation.
    Form { fields: Vec<ElicitationField> },
    /// Open a page in the browser. Never opened without a click.
    Url {
        /// Complete address, exactly as it will be opened.
        url: String,
        host: String,
        warnings: Vec<ElicitationUrlWarning>,
    },
    /// The page was opened. The tool call is retried once the user is done.
    UrlFollowUp { url: String, host: String },
}

// Elicitation links often carry one-time state in the query string, so keep it
// out of anything that prints an event or command.
impl fmt::Debug for ElicitationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Form { fields } => f.debug_struct("Form").field("fields", fields).finish(),
            Self::Url { url, warnings, .. } => f
                .debug_struct("Url")
                .field("url", &redact_url(url))
                .field("warnings", warnings)
                .finish(),
            Self::UrlFollowUp { url, .. } => f
                .debug_struct("UrlFollowUp")
                .field("url", &redact_url(url))
                .finish(),
        }
    }
}

/// A server's request for user input, waiting for an answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationRequest {
    pub id: ElicitationId,
    /// Configured id of the requesting server.
    pub server_id: String,
    /// Name the user gave the server. Never the name the server reports for
    /// itself, which it could choose to look like something else.
    pub server_name: String,
    /// Tool that was running, when it can be determined.
    pub tool_name: Option<String>,
    /// Conversation that tool call belongs to, when it can be determined.
    pub conversation_id: Option<ConversationId>,
    /// Server-written explanation. Untrusted plain text.
    pub message: String,
    pub kind: ElicitationKind,
}

impl ElicitationRequest {
    /// Checks an answer against the request. Declining and cancelling are
    /// always valid.
    pub fn validate(&self, response: &ElicitationResponse) -> Result<(), String> {
        let ElicitationResponse::Accept { content } = response else {
            return Ok(());
        };
        let ElicitationKind::Form { fields } = &self.kind else {
            return if content.is_empty() {
                Ok(())
            } else {
                Err("a link request takes no form values".to_owned())
            };
        };
        if let Some(unknown) = content
            .keys()
            .find(|name| !fields.iter().any(|field| field.name == **name))
        {
            return Err(format!("`{unknown}` is not part of this form"));
        }
        for field in fields {
            match content.get(&field.name) {
                Some(value) => field
                    .validate(value)
                    .map_err(|problem| format!("{}: {problem}", field.label()))?,
                None if field.required => {
                    return Err(format!("{}: This field is required.", field.label()));
                }
                None => {}
            }
        }
        Ok(())
    }
}

/// The user's answer to an [`ElicitationRequest`].
#[derive(Clone, PartialEq)]
pub enum ElicitationResponse {
    /// Submit the form, or agree to open the link (`content` is then empty).
    Accept { content: BTreeMap<String, Value> },
    /// Explicitly refuse.
    Decline,
    /// Dismiss without choosing.
    Cancel,
}

impl ElicitationResponse {
    /// Accepts a request that has no form values.
    #[must_use]
    pub const fn accept_empty() -> Self {
        Self::Accept {
            content: BTreeMap::new(),
        }
    }

    /// Builds the MCP `ElicitResult` object for a request of type `kind`.
    #[must_use]
    pub fn to_result(&self, kind: &ElicitationKind) -> Value {
        match self {
            // `content` belongs to accepted form requests only.
            Self::Accept { content } if matches!(kind, ElicitationKind::Form { .. }) => {
                json!({"action": "accept", "content": content})
            }
            Self::Accept { .. } => json!({"action": "accept"}),
            Self::Decline => json!({"action": "decline"}),
            Self::Cancel => json!({"action": "cancel"}),
        }
    }
}

// What the user typed must not reach logs through a printed command.
impl fmt::Debug for ElicitationResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Accept { content } => {
                let redacted: BTreeMap<&str, &str> = content
                    .keys()
                    .map(|name| (name.as_str(), REDACTED_PLACEHOLDER))
                    .collect();
                f.debug_struct("Accept")
                    .field("content", &redacted)
                    .finish()
            }
            Self::Decline => f.write_str("Decline"),
            Self::Cancel => f.write_str("Cancel"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(name: &str, required: bool, kind: ElicitationFieldKind) -> ElicitationField {
        ElicitationField {
            name: name.to_owned(),
            title: None,
            description: None,
            required,
            default: None,
            kind,
        }
    }

    fn text(format: Option<ElicitationTextFormat>) -> ElicitationFieldKind {
        ElicitationFieldKind::Text {
            min_length: Some(2),
            max_length: Some(30),
            pattern: None,
            format,
        }
    }

    fn options(values: &[&str]) -> Vec<ElicitationOption> {
        values
            .iter()
            .map(|value| ElicitationOption {
                value: (*value).to_owned(),
                title: value.to_uppercase(),
            })
            .collect()
    }

    fn request(kind: ElicitationKind) -> ElicitationRequest {
        ElicitationRequest {
            id: ElicitationId::new(),
            server_id: "files".into(),
            server_name: "Files".into(),
            tool_name: None,
            conversation_id: None,
            message: "Continue?".into(),
            kind,
        }
    }

    #[test]
    fn text_fields_enforce_length_format_and_required() {
        let name = field("name", true, text(None));
        assert_eq!(name.parse_text("Ada").unwrap(), Some(json!("Ada")));
        // Length counts characters, not bytes.
        assert!(name.parse_text("é").is_err());
        assert!(name.parse_text("éé").is_ok());
        assert!(name.parse_text(&"x".repeat(31)).is_err());
        assert!(name.parse_text("  ").is_err());
        assert_eq!(
            field("name", false, text(None)).parse_text("").unwrap(),
            None
        );

        for (format, good, bad) in [
            (ElicitationTextFormat::Email, "a@b.co", "a.b.co"),
            (ElicitationTextFormat::Uri, "https://a.co/x", "not a uri"),
            (ElicitationTextFormat::Date, "2026-01-31", "2026-02-31"),
            (
                ElicitationTextFormat::DateTime,
                "2026-01-31T09:30:00Z",
                "2026-01-31",
            ),
        ] {
            let field = field("value", true, text(Some(format)));
            assert!(field.parse_text(good).is_ok(), "{format:?} {good}");
            assert!(field.parse_text(bad).is_err(), "{format:?} {bad}");
        }
    }

    #[test]
    fn numbers_keep_their_json_type_and_range() {
        let kind = |integer| ElicitationFieldKind::Number {
            integer,
            minimum: Some(1.0),
            maximum: Some(10.0),
        };
        let whole = field("count", true, kind(true));
        assert_eq!(whole.parse_text(" 7 ").unwrap(), Some(json!(7)));
        assert!(whole.parse_text("7.5").is_err());
        assert!(whole.parse_text("0").is_err());
        assert!(whole.parse_text("11").is_err());
        let real = field("ratio", true, kind(false));
        assert_eq!(real.parse_text("7.5").unwrap(), Some(json!(7.5)));
        assert!(real.parse_text("NaN").is_err());
        assert!(real.parse_text("many").is_err());
    }

    #[test]
    fn choices_accept_only_listed_distinct_values() {
        let one = field(
            "color",
            true,
            ElicitationFieldKind::Choice {
                options: options(&["red", "blue"]),
            },
        );
        assert!(one.validate(&json!("red")).is_ok());
        assert!(
            one.validate(&json!("RED")).is_err(),
            "titles are not values"
        );
        let many = field(
            "colors",
            true,
            ElicitationFieldKind::MultiChoice {
                options: options(&["red", "blue", "green"]),
                min_items: Some(1),
                max_items: Some(2),
            },
        );
        assert!(many.validate(&json!(["red", "blue"])).is_ok());
        assert!(many.validate(&json!([])).is_err());
        assert!(many.validate(&json!(["red", "red"])).is_err());
        assert!(many.validate(&json!(["red", "blue", "green"])).is_err());
    }

    #[test]
    fn accepted_forms_must_be_complete_and_known() {
        let form = request(ElicitationKind::Form {
            fields: vec![
                field("name", true, text(None)),
                field("ok", false, ElicitationFieldKind::Boolean),
            ],
        });
        let accept = |content: Value| ElicitationResponse::Accept {
            content: serde_json::from_value(content).unwrap(),
        };
        assert!(form.validate(&accept(json!({"name": "Ada"}))).is_ok());
        assert!(form.validate(&accept(json!({"ok": true}))).is_err());
        assert!(
            form.validate(&accept(json!({"name": "Ada", "extra": 1})))
                .is_err()
        );
        assert!(form.validate(&ElicitationResponse::Decline).is_ok());
        assert!(form.validate(&ElicitationResponse::Cancel).is_ok());
    }

    #[test]
    fn results_match_the_protocol_shape() {
        let form = ElicitationKind::Form { fields: Vec::new() };
        let url = ElicitationKind::Url {
            url: "https://example.com/connect?state=one-time".into(),
            host: "example.com".into(),
            warnings: Vec::new(),
        };
        let accept = ElicitationResponse::accept_empty();
        assert_eq!(
            accept.to_result(&form),
            json!({"action": "accept", "content": {}})
        );
        assert_eq!(accept.to_result(&url), json!({"action": "accept"}));
        assert_eq!(
            ElicitationResponse::Decline.to_result(&form),
            json!({"action": "decline"})
        );
        assert_eq!(
            ElicitationResponse::Cancel.to_result(&url),
            json!({"action": "cancel"})
        );
    }

    #[test]
    fn debug_output_hides_answers_and_link_queries() {
        let response = ElicitationResponse::Accept {
            content: BTreeMap::from([("name".to_owned(), json!("typed-value"))]),
        };
        let printed = format!("{response:?}");
        assert!(printed.contains("name") && !printed.contains("typed-value"));
        let printed = format!(
            "{:?}",
            request(ElicitationKind::Url {
                url: "https://example.com/connect?state=one-time".into(),
                host: "example.com".into(),
                warnings: Vec::new(),
            })
        );
        assert!(printed.contains("example.com") && !printed.contains("one-time"));
    }
}
