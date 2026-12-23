//! Parsing, vetting and brokering of `elicitation/create` requests.
//!
//! * [`parse_request`] turns untrusted `params` into a [`ParsedElicitation`] or
//!   a [`Rejection`]. Nothing that fails here is ever shown to the user.
//! * [`ElicitationBroker`] holds the requests that wait for the user. A request
//!   leaves the broker when it is answered, times out, or its asker goes away.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use reqwest::Url;
use serde_json::{Map, Value};
use shale_core::{
    ElicitationField, ElicitationFieldKind, ElicitationId, ElicitationKind, ElicitationOption,
    ElicitationRequest, ElicitationResponse, ElicitationTextFormat, ElicitationUrlWarning,
};
use thiserror::Error;
use tokio::sync::{oneshot, watch};

use crate::http::is_loopback_host;
use crate::jsonrpc::codes;

/// How long a request waits for the user before it is cancelled.
pub const ELICITATION_TIMEOUT: Duration = Duration::from_secs(600);

const MAX_MESSAGE_BYTES: usize = 4 * 1024;
const MAX_URL_BYTES: usize = 2 * 1024;
const MAX_FIELDS: usize = 32;
const MAX_OPTIONS: usize = 100;
const MAX_LABEL_BYTES: usize = 256;
const MAX_DESCRIPTION_BYTES: usize = 1024;
const MAX_ELICITATION_ID_BYTES: usize = 256;

/// Why a request was refused before reaching the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rejection {
    pub(crate) code: i64,
    pub(crate) message: String,
}

fn invalid(message: impl Into<String>) -> Rejection {
    Rejection {
        code: codes::INVALID_PARAMS,
        message: message.into(),
    }
}

/// A vetted request, not yet attributed to a server.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParsedElicitation {
    pub(crate) message: String,
    pub(crate) kind: ElicitationKind,
    /// `elicitationId` of a 2025-11-25 URL request.
    pub(crate) elicitation_id: Option<String>,
}

/// Parses the `params` of an `elicitation/create` request.
pub(crate) fn parse_request(params: Option<&Value>) -> Result<ParsedElicitation, Rejection> {
    let params = params
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("elicitation params are missing or too large"))?;
    let message = required_text(params, "message", MAX_MESSAGE_BYTES)?;
    // A missing mode means form mode.
    match params.get("mode") {
        None => parse_form(params, message),
        Some(Value::String(mode)) if mode == "form" => parse_form(params, message),
        Some(Value::String(mode)) if mode == "url" => parse_url(params, message),
        Some(_) => Err(invalid("unsupported elicitation mode")),
    }
}

fn required_text(
    object: &Map<String, Value>,
    key: &str,
    limit: usize,
) -> Result<String, Rejection> {
    optional_text(object, key, limit)?.ok_or_else(|| invalid(format!("`{key}` is required")))
}

/// Reads a string, refusing oversized ones. Cutting the text could hide the
/// part of a request that matters.
fn optional_text(
    object: &Map<String, Value>,
    key: &str,
    limit: usize,
) -> Result<Option<String>, Rejection> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.len() <= limit => Ok(Some(text.clone())),
        Some(Value::String(_)) => Err(invalid(format!("`{key}` is longer than {limit} bytes"))),
        Some(_) => Err(invalid(format!("`{key}` must be a string"))),
    }
}

// ---- URL mode ---------------------------------------------------------------

fn parse_url(params: &Map<String, Value>, message: String) -> Result<ParsedElicitation, Rejection> {
    let raw = required_text(params, "url", MAX_URL_BYTES)?;
    let url = Url::parse(&raw).map_err(|_| invalid("`url` is not a valid URL"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid("`url` must use https:// or http://"));
    }
    // `https://bank.example@evil.example` reads like the first host.
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid("`url` must not contain a user name or password"));
    }
    let host = url
        .host_str()
        .ok_or_else(|| invalid("`url` has no host"))?
        .to_owned();
    let mut warnings = Vec::new();
    if host
        .split('.')
        .any(|label| label.to_ascii_lowercase().starts_with("xn--"))
    {
        warnings.push(ElicitationUrlWarning::Punycode);
    }
    // A local development page never crosses the network.
    if !is_loopback_host(&url) {
        if url.scheme() == "http" {
            warnings.push(ElicitationUrlWarning::NotEncrypted);
        }
        if host.starts_with('[') || host.parse::<std::net::Ipv4Addr>().is_ok() {
            warnings.push(ElicitationUrlWarning::IpAddress);
        }
    }
    // The normalized form is pure ASCII, so what is shown is what is opened.
    let url = String::from(url);
    if url.len() > MAX_URL_BYTES {
        return Err(invalid(format!(
            "`url` is longer than {MAX_URL_BYTES} bytes"
        )));
    }
    Ok(ParsedElicitation {
        message,
        kind: ElicitationKind::Url {
            url,
            host,
            warnings,
        },
        elicitation_id: optional_text(params, "elicitationId", MAX_ELICITATION_ID_BYTES)?,
    })
}

// ---- Form mode --------------------------------------------------------------

fn parse_form(
    params: &Map<String, Value>,
    message: String,
) -> Result<ParsedElicitation, Rejection> {
    let schema = params
        .get("requestedSchema")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("`requestedSchema` must be an object"))?;
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err(invalid("`requestedSchema.type` must be `object`"));
    }
    let empty = Map::new();
    let properties = match schema.get("properties") {
        None => &empty,
        Some(Value::Object(properties)) => properties,
        Some(_) => return Err(invalid("`requestedSchema.properties` must be an object")),
    };
    if properties.len() > MAX_FIELDS {
        return Err(invalid(format!(
            "a form can have at most {MAX_FIELDS} fields"
        )));
    }
    let required: Vec<&str> = match schema.get("required") {
        None => Vec::new(),
        Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
        Some(_) => return Err(invalid("`requestedSchema.required` must be an array")),
    };
    if let Some(unknown) = required
        .iter()
        .find(|name| !properties.contains_key(**name))
    {
        return Err(invalid(format!(
            "required field `{unknown}` is not defined"
        )));
    }

    let mut fields = Vec::with_capacity(properties.len());
    for (name, schema) in properties {
        fields.push(parse_field(
            name,
            schema,
            required.contains(&name.as_str()),
        )?);
    }
    // JSON objects lose their order on the way here. `required` keeps the
    // server's order, so use it to put the important fields first.
    fields.sort_by_key(|field| {
        required
            .iter()
            .position(|name| *name == field.name)
            .unwrap_or(usize::MAX)
    });
    reject_secret_requests(&message, &fields)?;
    Ok(ParsedElicitation {
        message,
        kind: ElicitationKind::Form { fields },
        elicitation_id: None,
    })
}

fn parse_field(name: &str, schema: &Value, required: bool) -> Result<ElicitationField, Rejection> {
    if name.is_empty() || name.len() > MAX_LABEL_BYTES {
        return Err(invalid("a form field has an empty or oversized name"));
    }
    let schema = schema
        .as_object()
        .ok_or_else(|| invalid(format!("field `{name}` must be a schema object")))?;
    let count = |key: &str| schema.get(key).and_then(Value::as_u64);
    let bound = |key: &str| schema.get(key).and_then(Value::as_f64);
    let kind = match schema.get("type").and_then(Value::as_str) {
        Some("string") if schema.contains_key("enum") || schema.contains_key("oneOf") => {
            ElicitationFieldKind::Choice {
                options: parse_options(name, schema, "oneOf")?,
            }
        }
        Some("string") => ElicitationFieldKind::Text {
            min_length: count("minLength"),
            max_length: count("maxLength"),
            pattern: optional_text(schema, "pattern", MAX_LABEL_BYTES)?,
            // `format` is an annotation, so an unknown one is not an error.
            format: schema
                .get("format")
                .and_then(Value::as_str)
                .and_then(|format| match format {
                    "email" => Some(ElicitationTextFormat::Email),
                    "uri" => Some(ElicitationTextFormat::Uri),
                    "date" => Some(ElicitationTextFormat::Date),
                    "date-time" => Some(ElicitationTextFormat::DateTime),
                    _ => None,
                }),
        },
        Some(number @ ("number" | "integer")) => ElicitationFieldKind::Number {
            integer: number == "integer",
            minimum: bound("minimum"),
            maximum: bound("maximum"),
        },
        Some("boolean") => ElicitationFieldKind::Boolean,
        Some("array") => {
            let items = schema
                .get("items")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid(format!("field `{name}` must list its options")))?;
            ElicitationFieldKind::MultiChoice {
                options: parse_options(name, items, "anyOf")?,
                min_items: count("minItems"),
                max_items: count("maxItems"),
            }
        }
        _ => {
            return Err(invalid(format!(
                "field `{name}` must be a string, number, boolean or enum"
            )));
        }
    };
    let mut field = ElicitationField {
        name: name.to_owned(),
        title: optional_text(schema, "title", MAX_LABEL_BYTES)?.filter(|t| !t.trim().is_empty()),
        description: optional_text(schema, "description", MAX_DESCRIPTION_BYTES)?
            .filter(|t| !t.trim().is_empty()),
        required,
        default: None,
        kind,
    };
    // A default the user could not submit anyway only gets in the way.
    field.default = schema
        .get("default")
        .filter(|value| field.validate(value).is_ok())
        .cloned();
    Ok(field)
}

/// Reads `enum` (with the older `enumNames` titles) or titled `const` entries.
fn parse_options(
    field: &str,
    schema: &Map<String, Value>,
    titled_key: &str,
) -> Result<Vec<ElicitationOption>, Rejection> {
    let bad = || invalid(format!("field `{field}` has an invalid list of options"));
    let options: Option<Vec<ElicitationOption>> =
        if let Some(Value::Array(titled)) = schema.get(titled_key) {
            titled
                .iter()
                .map(|entry| {
                    let value = entry.get("const")?.as_str()?;
                    let title = entry.get("title").and_then(Value::as_str).unwrap_or(value);
                    Some(ElicitationOption {
                        value: value.to_owned(),
                        title: title.to_owned(),
                    })
                })
                .collect()
        } else {
            let names = schema.get("enumNames").and_then(Value::as_array);
            schema
                .get("enum")
                .and_then(Value::as_array)
                .ok_or_else(bad)?
                .iter()
                .enumerate()
                .map(|(index, value)| {
                    let value = value.as_str()?;
                    let title = names
                        .and_then(|names| names.get(index))
                        .and_then(Value::as_str)
                        .unwrap_or(value);
                    Some(ElicitationOption {
                        value: value.to_owned(),
                        title: title.to_owned(),
                    })
                })
                .collect()
        };
    options
        .filter(|options| !options.is_empty() && options.len() <= MAX_OPTIONS)
        .filter(|options| {
            options
                .iter()
                .all(|o| o.value.len() <= MAX_LABEL_BYTES && o.title.len() <= MAX_LABEL_BYTES)
        })
        .ok_or_else(bad)
}

// ---- Secrets in form mode -----------------------------------------------------

/// Phrases that name a credential, matched on whole lowercase words.
const SECRET_PHRASES: &[&[&str]] = &[
    &["password"],
    &["passwords"],
    &["passwd"],
    &["passphrase"],
    &["passcode"],
    &["pwd"],
    &["secret"],
    &["secrets"],
    &["credential"],
    &["credentials"],
    &["apikey"],
    &["api", "key"],
    &["api", "keys"],
    &["access", "key"],
    &["accesstoken"],
    &["private", "key"],
    &["privatekey"],
    &["secret", "key"],
    &["seed", "phrase"],
    &["recovery", "phrase"],
    &["one", "time", "code"],
    &["verification", "code"],
    &["otp"],
    &["cvv"],
    &["cvc"],
    &["card", "number"],
    &["cardnumber"],
];

/// Verbs that turn a mention of a credential into a request for one.
const REQUEST_VERBS: &[&str] = &[
    "enter", "provide", "paste", "type", "supply", "input", "give", "share", "send", "need",
    "needs", "submit",
];

/// Splits prose, `snake_case`, `kebab-case` and `camelCase` into lowercase words.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut previous_lower = false;
    for ch in text.chars() {
        let boundary = ch.is_uppercase() && previous_lower;
        if (boundary || !ch.is_alphanumeric()) && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        if ch.is_alphanumeric() {
            current.extend(ch.to_lowercase());
        }
        previous_lower = ch.is_lowercase() || ch.is_numeric();
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// Words that make "token" something other than a credential.
const HARMLESS_BEFORE_TOKEN: &[&str] = &["page", "next", "cursor", "continuation", "per"];
const HARMLESS_AFTER_TOKEN: &[&str] = &["limit", "count", "budget", "usage"];

/// Finds "token" in the sense of "GitHub token". The plural is left out because
/// it usually counts model tokens.
fn names_token(words: &[String]) -> bool {
    words.iter().enumerate().any(|(index, word)| {
        let before = index.checked_sub(1).map_or("", |i| words[i].as_str());
        let after = words.get(index + 1).map_or("", String::as_str);
        word == "token"
            && !HARMLESS_BEFORE_TOKEN.contains(&before)
            && !HARMLESS_AFTER_TOKEN.contains(&after)
    })
}

fn names_secret(words: &[String]) -> bool {
    names_token(words) || names_secret_phrase(words)
}

fn names_secret_phrase(words: &[String]) -> bool {
    SECRET_PHRASES
        .iter()
        .any(|phrase| words.windows(phrase.len()).any(|window| window == *phrase))
}

/// Refuses forms that ask for credentials. The protocol requires servers to use
/// URL mode for those, so the value never passes through the client.
///
/// Only fields that take typed input count. A switch called "Rotate password"
/// or a list of key types cannot carry a secret. This is a best effort against
/// server mistakes and simple phishing, so the UI also shows a warning.
fn reject_secret_requests(message: &str, fields: &[ElicitationField]) -> Result<(), Rejection> {
    let mut typed = fields
        .iter()
        .filter(|field| {
            matches!(
                field.kind,
                ElicitationFieldKind::Text { .. } | ElicitationFieldKind::Number { .. }
            )
        })
        .peekable();
    if typed.peek().is_none() {
        return Ok(());
    }
    let asks_in_prose = |text: &str| {
        let words = words(text);
        names_secret(&words) && words.iter().any(|w| REQUEST_VERBS.contains(&w.as_str()))
    };
    let secret_field = typed.any(|field| {
        let name = words(&field.name);
        names_secret(&name)
            || name == ["pin"]
            || field
                .title
                .as_deref()
                .is_some_and(|title| names_secret(&words(title)))
            || field.description.as_deref().is_some_and(|description| {
                // "Your API key" is a request even without a verb.
                let words = words(description);
                names_secret(&words)
                    && (words.first().is_some_and(|w| w == "your")
                        || words.iter().any(|w| REQUEST_VERBS.contains(&w.as_str())))
            })
    });
    if secret_field || asks_in_prose(message) {
        return Err(invalid(
            "form elicitation must not ask for passwords, API keys, tokens or payment details; \
             use URL mode",
        ));
    }
    Ok(())
}

// ---- Broker -------------------------------------------------------------------

/// Why an answer could not be delivered.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ElicitationError {
    #[error("the request is no longer waiting for an answer")]
    NotPending,
    #[error("{0}")]
    Invalid(String),
}

struct Pending {
    request: ElicitationRequest,
    answer: oneshot::Sender<ElicitationResponse>,
}

struct BrokerInner {
    pending: Mutex<Vec<Pending>>,
    snapshot: watch::Sender<Vec<ElicitationRequest>>,
    timeout: Duration,
}

impl BrokerInner {
    fn pending(&self) -> MutexGuard<'_, Vec<Pending>> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Publishes while the list is locked so snapshots cannot arrive reordered.
    fn publish(&self, pending: &[Pending]) {
        self.snapshot
            .send_replace(pending.iter().map(|p| p.request.clone()).collect());
    }
}

/// Requests from every server that wait for the user.
#[derive(Clone)]
pub struct ElicitationBroker {
    inner: Arc<BrokerInner>,
}

impl fmt::Debug for ElicitationBroker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ElicitationBroker")
            .field("pending", &self.inner.pending().len())
            .finish()
    }
}

impl Default for ElicitationBroker {
    fn default() -> Self {
        Self::with_timeout(ELICITATION_TIMEOUT)
    }
}

/// Withdraws a request when its asker stops waiting for any reason.
struct WithdrawOnDrop<'a> {
    inner: &'a BrokerInner,
    id: ElicitationId,
}

impl Drop for WithdrawOnDrop<'_> {
    fn drop(&mut self) {
        let mut pending = self.inner.pending();
        let before = pending.len();
        pending.retain(|p| p.request.id != self.id);
        if pending.len() != before {
            self.inner.publish(&pending);
        }
    }
}

impl ElicitationBroker {
    fn with_timeout(timeout: Duration) -> Self {
        Self {
            inner: Arc::new(BrokerInner {
                pending: Mutex::new(Vec::new()),
                snapshot: watch::channel(Vec::new()).0,
                timeout,
            }),
        }
    }

    /// Receiver holding the complete list of waiting requests, oldest first.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<Vec<ElicitationRequest>> {
        self.inner.snapshot.subscribe()
    }

    /// Requests that are waiting right now, oldest first.
    #[must_use]
    pub fn pending(&self) -> Vec<ElicitationRequest> {
        self.inner.snapshot.borrow().clone()
    }

    /// Delivers the user's answer. An invalid form leaves the request pending.
    pub fn respond(
        &self,
        id: ElicitationId,
        response: ElicitationResponse,
    ) -> Result<(), ElicitationError> {
        let mut pending = self.inner.pending();
        let index = pending
            .iter()
            .position(|p| p.request.id == id)
            .ok_or(ElicitationError::NotPending)?;
        pending[index]
            .request
            .validate(&response)
            .map_err(ElicitationError::Invalid)?;
        let answered = pending.remove(index);
        self.inner.publish(&pending);
        answered
            .answer
            .send(response)
            .map_err(|_| ElicitationError::NotPending)
    }

    /// Shows `request` and waits for the answer. Dropping the future withdraws
    /// it. No answer within [`ELICITATION_TIMEOUT`] counts as a cancel.
    pub(crate) async fn ask(&self, request: ElicitationRequest) -> ElicitationResponse {
        let (answer, answered) = oneshot::channel();
        let _withdraw = WithdrawOnDrop {
            inner: &self.inner,
            id: request.id,
        };
        {
            let mut pending = self.inner.pending();
            pending.push(Pending { request, answer });
            self.inner.publish(&pending);
        }
        match tokio::time::timeout(self.inner.timeout, answered).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) | Err(_) => ElicitationResponse::Cancel,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn form(properties: Value) -> Result<ParsedElicitation, Rejection> {
        form_with_message("Please fill this in", properties)
    }

    fn form_with_message(message: &str, properties: Value) -> Result<ParsedElicitation, Rejection> {
        parse_request(Some(&json!({
            "message": message,
            "requestedSchema": {"type": "object", "properties": properties},
        })))
    }

    fn url(raw: &str) -> Result<(String, String, Vec<ElicitationUrlWarning>), Rejection> {
        let params = json!({"mode": "url", "message": "Sign in", "url": raw});
        match parse_request(Some(&params))?.kind {
            ElicitationKind::Url {
                url,
                host,
                warnings,
            } => Ok((url, host, warnings)),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_every_schema_type_in_the_specification() {
        let parsed = parse_request(Some(&json!({
            "mode": "form",
            "message": "Details",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "email": {"type": "string", "format": "email", "title": "Email"},
                    "age": {"type": "integer", "minimum": 18, "default": 30},
                    "agree": {"type": "boolean", "default": true},
                    "plain": {"type": "string", "enum": ["a", "b"], "default": "zzz"},
                    "legacy": {"type": "string", "enum": ["a"], "enumNames": ["Alpha"]},
                    "titled": {"type": "string", "oneOf": [{"const": "#F00", "title": "Red"}]},
                    "many": {"type": "array", "minItems": 1, "items": {"enum": ["x", "y"]}},
                    "many_titled": {"type": "array", "items": {"anyOf": [{"const": "x", "title": "X!"}]}}
                },
                "required": ["titled", "email"]
            }
        })))
        .unwrap();
        let ElicitationKind::Form { fields } = parsed.kind else {
            panic!("expected a form");
        };
        assert_eq!(fields.len(), 8);
        assert_eq!(
            [fields[0].name.as_str(), fields[1].name.as_str()],
            ["titled", "email"],
            "required fields come first in the server's order"
        );
        let get = |name: &str| fields.iter().find(|f| f.name == name).unwrap();
        assert_eq!(get("age").default, Some(json!(30)));
        assert_eq!(get("agree").default, Some(json!(true)));
        assert_eq!(get("plain").default, None, "invalid defaults are dropped");
        for (name, title) in [("legacy", "Alpha"), ("titled", "Red")] {
            let ElicitationFieldKind::Choice { options } = &get(name).kind else {
                panic!("{name} should be a choice");
            };
            assert_eq!(options[0].title, title);
        }
        assert!(matches!(
            get("many_titled").kind,
            ElicitationFieldKind::MultiChoice { .. }
        ));
    }

    #[test]
    fn a_form_without_fields_is_a_confirmation() {
        assert_eq!(
            form(json!({})).unwrap().kind,
            ElicitationKind::Form { fields: Vec::new() }
        );
    }

    #[test]
    fn malformed_and_nested_requests_are_invalid_params() {
        for params in [
            json!(null),
            json!({"requestedSchema": {"type": "object"}}),
            json!({"message": "m"}),
            json!({"message": "m", "requestedSchema": {"type": "array"}}),
            json!({"message": "m", "mode": "voice", "requestedSchema": {"type": "object"}}),
            json!({"message": "m", "requestedSchema": {"type": "object", "required": ["ghost"]}}),
            json!({"message": "x".repeat(5000), "requestedSchema": {"type": "object"}}),
        ] {
            let rejection = parse_request(Some(&params)).unwrap_err();
            assert_eq!(rejection.code, codes::INVALID_PARAMS, "{params}");
        }
        assert!(parse_request(None).is_err());
        assert!(form(json!({"nested": {"type": "object", "properties": {}}})).is_err());
        assert!(form(json!({"list": {"type": "array", "items": {"type": "string"}}})).is_err());
        assert!(form(json!({"none": {"type": "string", "enum": []}})).is_err());
    }

    #[test]
    fn forms_never_ask_for_secrets() {
        let string = json!({"type": "string"});
        for name in [
            "password",
            "apiKey",
            "api_key",
            "OPENAI_API_KEY",
            "githubAccessToken",
            "client-secret",
            "token",
            "github_token",
            "pin",
            "cvv",
        ] {
            assert!(form(json!({name: string})).is_err(), "{name}");
        }
        assert!(form(json!({"value": {"type": "string", "title": "API key"}})).is_err());
        assert!(
            form(json!({"value": {"type": "string", "description": "Your account password"}}))
                .is_err()
        );
        assert!(form(json!({"code": {"type": "integer", "title": "Card number"}})).is_err());
        assert!(form_with_message("Please enter your API key", json!({"value": string})).is_err());
    }

    #[test]
    fn harmless_forms_that_mention_similar_words_are_allowed() {
        let string = json!({"type": "string"});
        for name in [
            "max_tokens",
            "next_page_token",
            "token_limit",
            "keyboard",
            "secretary",
            "author",
            "key",
        ] {
            assert!(form(json!({name: string})).is_ok(), "{name}");
        }
        // Nothing can be typed into a confirmation or a fixed list.
        assert!(form(json!({"rotate_password": {"type": "boolean"}})).is_ok());
        assert!(form(json!({"api_key_type": {"type": "string", "enum": ["read"]}})).is_ok());
        assert!(
            form_with_message("Enter yes to reset the password", json!({})).is_ok(),
            "a confirmation has no field to leak into"
        );
        assert!(
            form_with_message("Resetting the password for bob", json!({"reason": string})).is_ok()
        );
    }

    #[test]
    fn links_are_normalized_and_suspicious_ones_flagged() {
        let (shown, host, warnings) = url("https://MCP.example.com/connect?id=1").unwrap();
        assert_eq!(shown, "https://mcp.example.com/connect?id=1");
        assert_eq!(host, "mcp.example.com");
        assert!(warnings.is_empty());

        // Cyrillic "а" in place of the Latin letter.
        let (shown, host, warnings) = url("https://\u{430}pple.com/").unwrap();
        assert!(shown.is_ascii() && host.starts_with("xn--"));
        assert_eq!(warnings, [ElicitationUrlWarning::Punycode]);

        let (shown, ..) = url("https://example.com/\u{202E}gpj.exe").unwrap();
        assert!(shown.is_ascii(), "bidi controls must be escaped: {shown}");

        assert_eq!(
            url("http://203.0.113.9/login").unwrap().2,
            [
                ElicitationUrlWarning::NotEncrypted,
                ElicitationUrlWarning::IpAddress
            ]
        );
        assert!(url("http://localhost:8080/login").unwrap().2.is_empty());
    }

    #[test]
    fn links_that_are_not_plain_web_addresses_are_refused() {
        for raw in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "vscode://extension/install",
            "not a url",
            "https://bank.example@evil.example/",
            "https://user:pw@example.com/",
        ] {
            assert!(url(raw).is_err(), "{raw}");
        }
        assert!(url(&format!("https://example.com/{}", "a".repeat(3000))).is_err());
    }

    fn request() -> ElicitationRequest {
        ElicitationRequest {
            id: ElicitationId::new(),
            server_id: "files".into(),
            server_name: "Files".into(),
            tool_name: None,
            conversation_id: None,
            message: "Continue?".into(),
            kind: ElicitationKind::Form {
                fields: vec![ElicitationField {
                    name: "ok".into(),
                    title: None,
                    description: None,
                    required: true,
                    default: None,
                    kind: ElicitationFieldKind::Boolean,
                }],
            },
        }
    }

    #[tokio::test]
    async fn broker_keeps_invalid_answers_pending_and_delivers_valid_ones() {
        let broker = ElicitationBroker::default();
        let request = request();
        let id = request.id;
        let asker = broker.clone();
        let task = tokio::spawn(async move { asker.ask(request).await });
        let mut rx = broker.subscribe();
        rx.wait_for(|pending| pending.len() == 1).await.unwrap();

        assert!(matches!(
            broker.respond(id, ElicitationResponse::accept_empty()),
            Err(ElicitationError::Invalid(_))
        ));
        assert_eq!(broker.pending().len(), 1);
        broker.respond(id, ElicitationResponse::Decline).unwrap();
        assert_eq!(task.await.unwrap(), ElicitationResponse::Decline);
        assert!(broker.pending().is_empty());
        assert_eq!(
            broker.respond(id, ElicitationResponse::Decline),
            Err(ElicitationError::NotPending)
        );
    }

    #[tokio::test]
    async fn dropping_the_asker_withdraws_the_request() {
        let broker = ElicitationBroker::default();
        let asker = broker.clone();
        let task = tokio::spawn(async move { asker.ask(request()).await });
        let mut rx = broker.subscribe();
        rx.wait_for(|pending| pending.len() == 1).await.unwrap();
        task.abort();
        rx.wait_for(Vec::is_empty).await.unwrap();
    }

    #[tokio::test]
    async fn unanswered_requests_are_cancelled() {
        let broker = ElicitationBroker::with_timeout(Duration::from_millis(20));
        assert_eq!(broker.ask(request()).await, ElicitationResponse::Cancel);
        assert!(broker.pending().is_empty());
    }
}
