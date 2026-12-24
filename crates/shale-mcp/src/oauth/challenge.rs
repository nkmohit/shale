//! `WWW-Authenticate` parsing (RFC 9110 §11.6.1, RFC 6750 §3, RFC 9728 §5.1).

use reqwest::header::{HeaderMap, WWW_AUTHENTICATE};

/// Longest `WWW-Authenticate` value inspected. The server controls this header.
const MAX_CHALLENGE_BYTES: usize = 8 * 1024;
/// Largest number of scopes accepted from one server-provided list.
const MAX_SCOPES: usize = 100;

/// The parts of a `Bearer` challenge that drive the authorization flow.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BearerChallenge {
    pub(crate) resource_metadata: Option<String>,
    pub(crate) scopes: Vec<String>,
    pub(crate) error: Option<String>,
}

impl BearerChallenge {
    /// Extracts the `Bearer` challenge from a response, preferring one that
    /// names a protected-resource metadata document.
    pub(crate) fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let mut found: Option<Self> = None;
        for value in headers.get_all(WWW_AUTHENTICATE) {
            let Ok(text) = value.to_str() else { continue };
            if text.len() > MAX_CHALLENGE_BYTES {
                continue;
            }
            for challenge in parse_bearer_challenges(text) {
                if challenge.resource_metadata.is_some() {
                    return Some(challenge);
                }
                found.get_or_insert(challenge);
            }
        }
        found
    }

    pub(crate) fn is_insufficient_scope(&self) -> bool {
        self.error.as_deref() == Some("insufficient_scope")
    }
}

/// Splits a space-delimited scope list, dropping tokens outside the RFC 6749
/// `scope-token` alphabet and duplicates.
pub(crate) fn parse_scopes(raw: &str) -> Vec<String> {
    let mut scopes = Vec::new();
    merge_scopes(&mut scopes, raw.split(' ').map(str::to_owned));
    scopes
}

/// Appends every valid scope from `extra` that `scopes` does not contain yet.
pub(crate) fn merge_scopes(scopes: &mut Vec<String>, extra: impl IntoIterator<Item = String>) {
    for scope in extra {
        let valid = !scope.is_empty()
            && scope.len() <= 256
            && scope
                .bytes()
                .all(|b| matches!(b, 0x21 | 0x23..=0x5b | 0x5d..=0x7e));
        if valid && scopes.len() < MAX_SCOPES && !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~/:?".contains(&b)
}

fn parse_bearer_challenges(text: &str) -> Vec<BearerChallenge> {
    let bytes = text.as_bytes();
    let mut challenges = Vec::new();
    // `None` while inside a challenge for another scheme.
    let mut current: Option<BearerChallenge> = None;
    let mut pos = 0;
    while pos < bytes.len() {
        let start = pos;
        while pos < bytes.len() && is_token_byte(bytes[pos]) {
            pos += 1;
        }
        if pos == start {
            pos += 1;
            continue;
        }
        let name = &text[start..pos];
        let mut next = pos;
        while next < bytes.len() && matches!(bytes[next], b' ' | b'\t') {
            next += 1;
        }
        if bytes.get(next) != Some(&b'=') {
            // A token that is not followed by `=` starts a new challenge.
            challenges.extend(current.take());
            current = name
                .eq_ignore_ascii_case("bearer")
                .then(BearerChallenge::default);
            continue;
        }
        pos = next + 1;
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
        let value = read_value(text, &mut pos);
        if let Some(challenge) = current.as_mut() {
            match name.to_ascii_lowercase().as_str() {
                "resource_metadata" if challenge.resource_metadata.is_none() => {
                    challenge.resource_metadata = Some(value);
                }
                "scope" if challenge.scopes.is_empty() => challenge.scopes = parse_scopes(&value),
                "error" if challenge.error.is_none() => challenge.error = Some(value),
                _ => {}
            }
        }
    }
    challenges.extend(current);
    challenges
}

/// Reads a quoted string or bare token starting at `pos`.
fn read_value(text: &str, pos: &mut usize) -> String {
    let bytes = text.as_bytes();
    if bytes.get(*pos) != Some(&b'"') {
        let start = *pos;
        while *pos < bytes.len() && is_token_byte(bytes[*pos]) {
            *pos += 1;
        }
        return text[start..*pos].to_owned();
    }
    *pos += 1;
    let mut value = String::new();
    let mut escaped = false;
    for c in text[*pos..].chars() {
        *pos += c.len_utf8();
        if escaped {
            value.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            break;
        } else {
            value.push(c);
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    fn parse(values: &[&str]) -> Option<BearerChallenge> {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(WWW_AUTHENTICATE, HeaderValue::from_str(value).unwrap());
        }
        BearerChallenge::from_headers(&headers)
    }

    #[test]
    fn parses_quoted_bare_and_escaped_parameters() {
        let challenge = parse(&[
            r#"Bearer realm="a, \"b\" scope=x", resource_metadata="https://rs.example/meta", scope="files:read files:write", error=insufficient_scope"#,
        ])
        .unwrap();
        assert_eq!(
            challenge.resource_metadata.as_deref(),
            Some("https://rs.example/meta")
        );
        assert_eq!(challenge.scopes, ["files:read", "files:write"]);
        assert!(challenge.is_insufficient_scope());
    }

    #[test]
    fn ignores_other_schemes_and_prefers_resource_metadata() {
        let challenge = parse(&[
            r#"Negotiate abc==, Basic realm="x", scope="nope""#,
            r#"Bearer scope="first", bearer resource_metadata=https://rs.example/m"#,
        ])
        .unwrap();
        assert_eq!(
            challenge.resource_metadata.as_deref(),
            Some("https://rs.example/m")
        );
        assert_eq!(parse(&[r#"Basic resource_metadata="https://x""#]), None);
        assert_eq!(parse(&["Bearer"]), Some(BearerChallenge::default()));
        assert_eq!(parse(&[]), None);
    }

    #[test]
    fn malformed_values_never_panic_and_invalid_scopes_are_dropped() {
        for raw in ["Bearer scope=\"", "Bearer =", "=", "Bearer a=\"\\", ",,,"] {
            let _ = parse(&[raw]);
        }
        assert_eq!(parse_scopes("a  b a \"q\" c\\d"), ["a", "b"]);
    }
}
