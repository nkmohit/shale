//! MCP prompts, resources, and resource templates surfaced in the composer.
//!
//! Every field here is server-supplied and therefore untrusted. `shale-mcp`
//! bounds and sanitizes values before they reach these types.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// One argument accepted by an MCP prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptArgument {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub required: bool,
}

/// Prompt template advertised by an MCP server through `prompts/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptSpec {
    pub server_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub arguments: Vec<McpPromptArgument>,
}

/// Concrete resource advertised by an MCP server through `resources/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceSpec {
    pub server_id: String,
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// Parameterized resource advertised through `resources/templates/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceTemplateSpec {
    pub server_id: String,
    /// RFC 6570 URI template.
    pub uri_template: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// A prompt or resource list that a connected server failed to deliver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpListFailure {
    pub server_id: String,
    /// What is missing: `prompts`, `resources`, or `resource templates`.
    pub list: String,
    /// Secret-free reason, short enough for one status line.
    pub error: String,
}

/// Prompts and resources of every connected MCP server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpCatalog {
    pub prompts: Vec<McpPromptSpec>,
    pub resources: Vec<McpResourceSpec>,
    pub resource_templates: Vec<McpResourceTemplateSpec>,
    /// Servers that advertise the `completions` capability.
    pub completion_server_ids: Vec<String>,
    /// Lists whose latest request failed. Entries of an earlier successful
    /// request stay in the catalog.
    pub list_failures: Vec<McpListFailure>,
}

impl McpCatalog {
    /// Whether any server offers something the `@mcp` mention can attach.
    #[must_use]
    pub fn has_resources(&self) -> bool {
        !self.resources.is_empty() || !self.resource_templates.is_empty()
    }
}

/// What an argument being completed belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpCompletionRef {
    Prompt { name: String },
    ResourceTemplate { uri_template: String },
}

/// Variable of a URI template, in order of first appearance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UriTemplateVariable {
    pub name: String,
    /// `false` for query (`{?a}`, `{&a}`) and fragment (`{#a}`) variables,
    /// which leave a usable URI behind when omitted.
    pub required: bool,
}

struct VarSpec<'a> {
    name: &'a str,
    max_chars: Option<usize>,
}

enum TemplatePart<'a> {
    Literal(&'a str),
    Expression {
        operator: Option<char>,
        vars: Vec<VarSpec<'a>>,
    },
}

fn is_valid_variable_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '%' | '-'))
}

/// Splits an RFC 6570 template, or returns `None` when it is malformed.
fn parse_uri_template(template: &str) -> Option<Vec<TemplatePart<'_>>> {
    let mut parts = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let (literal, tail) = rest.split_at(open);
        if literal.contains('}') {
            return None;
        }
        if !literal.is_empty() {
            parts.push(TemplatePart::Literal(literal));
        }
        let (body, after) = tail.strip_prefix('{')?.split_once('}')?;
        let operator = body
            .chars()
            .next()
            .filter(|c| matches!(c, '+' | '#' | '.' | '/' | ';' | '?' | '&'));
        // Every operator is a single ASCII byte.
        let list = if operator.is_some() { &body[1..] } else { body };
        let mut vars = Vec::new();
        for raw in list.split(',') {
            // Values are plain strings, for which explode (`*`) is a no-op.
            let raw = raw.strip_suffix('*').unwrap_or(raw);
            let (name, max_chars) = match raw.split_once(':') {
                Some((name, len)) => (name, Some(len.parse::<usize>().ok()?)),
                None => (raw, None),
            };
            if !is_valid_variable_name(name) {
                return None;
            }
            vars.push(VarSpec { name, max_chars });
        }
        parts.push(TemplatePart::Expression { operator, vars });
        rest = after;
    }
    if rest.contains('}') {
        return None;
    }
    if !rest.is_empty() {
        parts.push(TemplatePart::Literal(rest));
    }
    Some(parts)
}

fn percent_encode_into(out: &mut String, value: &str, allow_reserved: bool) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = value.as_bytes();
    for (idx, &byte) in bytes.iter().enumerate() {
        let unreserved = byte.is_ascii_alphanumeric() || b"-._~".contains(&byte);
        let reserved = b":/?#[]@!$&'()*+,;=".contains(&byte);
        // Reserved expansion keeps triplets that are already encoded.
        let encoded_triplet = byte == b'%'
            && bytes
                .get(idx + 1..idx + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit));
        if unreserved || (allow_reserved && (reserved || encoded_triplet)) {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
}

/// Lists the distinct variables of an RFC 6570 URI template.
///
/// Returns `None` when the template is malformed.
#[must_use]
pub fn uri_template_variables(template: &str) -> Option<Vec<UriTemplateVariable>> {
    let mut variables: Vec<UriTemplateVariable> = Vec::new();
    for part in parse_uri_template(template)? {
        let TemplatePart::Expression { operator, vars } = part else {
            continue;
        };
        let required = !matches!(operator, Some('?' | '&' | '#'));
        for var in vars {
            match variables.iter_mut().find(|known| known.name == var.name) {
                Some(known) => known.required |= required,
                None => variables.push(UriTemplateVariable {
                    name: var.name.to_owned(),
                    required,
                }),
            }
        }
    }
    Some(variables)
}

/// Expands an RFC 6570 URI template with string values, percent-encoding them
/// as each operator requires. Missing and empty values count as undefined.
///
/// Returns `None` when the template is malformed.
#[must_use]
pub fn expand_uri_template(template: &str, values: &BTreeMap<String, String>) -> Option<String> {
    let mut out = String::with_capacity(template.len());
    for part in parse_uri_template(template)? {
        let (operator, vars) = match part {
            TemplatePart::Literal(literal) => {
                out.push_str(literal);
                continue;
            }
            TemplatePart::Expression { operator, vars } => (operator, vars),
        };
        let separator = match operator {
            Some(op @ ('.' | '/' | ';')) => op,
            Some('?' | '&') => '&',
            _ => ',',
        };
        let named = matches!(operator, Some(';' | '?' | '&'));
        let allow_reserved = matches!(operator, Some('+' | '#'));
        let mut first = true;
        for var in vars {
            let Some(value) = values.get(var.name).filter(|v| !v.is_empty()) else {
                continue;
            };
            if first {
                if let Some(prefix) = operator.filter(|op| *op != '+') {
                    out.push(prefix);
                }
                first = false;
            } else {
                out.push(separator);
            }
            if named {
                out.push_str(var.name);
                out.push('=');
            }
            match var.max_chars {
                Some(max) => {
                    let prefix: String = value.chars().take(max).collect();
                    percent_encode_into(&mut out, &prefix, allow_reserved);
                }
                None => percent_encode_into(&mut out, value, allow_reserved),
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn expands_rfc6570_operators() {
        let vals = values(&[
            ("var", "value"),
            ("hello", "Hello World!"),
            ("path", "/foo/bar"),
            ("x", "1024"),
            ("y", "768"),
        ]);
        for (template, expected) in [
            ("{var}", "value"),
            ("{hello}", "Hello%20World%21"),
            ("{+hello}", "Hello%20World!"),
            ("{+path}/here", "/foo/bar/here"),
            ("{path}", "%2Ffoo%2Fbar"),
            ("{#x,hello,y}", "#1024,Hello%20World!,768"),
            ("X{.x,y}", "X.1024.768"),
            ("{/var,x}/here", "/value/1024/here"),
            ("{;x,y}", ";x=1024;y=768"),
            ("{?x,y,undef}", "?x=1024&y=768"),
            ("?fixed=yes{&x}", "?fixed=yes&x=1024"),
            ("{var:3}", "val"),
            ("{/path*}", "/%2Ffoo%2Fbar"),
            ("db://{undef}/t", "db:///t"),
        ] {
            assert_eq!(
                expand_uri_template(template, &vals).as_deref(),
                Some(expected),
                "{template}"
            );
        }
    }

    #[test]
    fn encodes_multibyte_and_keeps_existing_triplets_only_when_reserved() {
        let vals = values(&[("v", "é%20%zz")]);
        assert_eq!(
            expand_uri_template("{v}", &vals).as_deref(),
            Some("%C3%A9%2520%25zz")
        );
        assert_eq!(
            expand_uri_template("{+v}", &vals).as_deref(),
            Some("%C3%A9%20%25zz")
        );
    }

    #[test]
    fn lists_distinct_variables_and_marks_query_optional() {
        let vars = uri_template_variables("db://{schema}/{table}{?limit,schema}").unwrap();
        let summary: Vec<(&str, bool)> =
            vars.iter().map(|v| (v.name.as_str(), v.required)).collect();
        assert_eq!(
            summary,
            [("schema", true), ("table", true), ("limit", false)]
        );
        assert_eq!(uri_template_variables("file:///a"), Some(Vec::new()));
    }

    #[test]
    fn rejects_malformed_templates() {
        for bad in [
            "{", "a}b", "{}", "{a", "{a b}", "{a:x}", "{é}", "{{a}}", "{?}",
        ] {
            assert_eq!(uri_template_variables(bad), None, "{bad}");
            assert_eq!(expand_uri_template(bad, &BTreeMap::new()), None, "{bad}");
        }
    }
}
