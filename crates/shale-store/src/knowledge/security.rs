//! Sensitive-file denylist and pre-indexing PEM/token secret redaction.

use super::{
    REDACTED_PRIVATE_KEY_PLACEHOLDER, REDACTED_SECRET_PLACEHOLDER, REDACTED_TOKEN_PLACEHOLDER,
};

// ---------------------------------------------------------------------------
// Sensitive file denylist & .gitignore / .shaleignore rule engine
// ---------------------------------------------------------------------------

/// Returns `true` if `file_name` matches a known secret, key, vault, or
/// credential filename pattern that must never be indexed.
#[must_use]
pub fn is_sensitive_file_name(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();

    if matches!(
        lower.as_str(),
        ".env"
            | ".npmrc"
            | ".netrc"
            | ".pypirc"
            | ".pgpass"
            | ".htpasswd"
            | ".dockercfg"
            | ".git-credentials"
            | "local.settings.json"
            | "env.sh"
            | "env.json"
            | "env.yaml"
            | "env.yml"
            | "env.toml"
            | "env.txt"
            | "htpasswd"
            | "netrc"
            | "npmrc"
            | "pypirc"
            | "pgpass"
            | "shadow"
            | "authorized_keys"
    ) {
        return true;
    }

    // Compound environment/tfvars/secret extensions.
    if lower.starts_with(".env.")
        || lower.ends_with(".env")
        || lower.contains(".env.")
        || lower.ends_with(".tfvars")
        || lower.contains(".tfvars.")
        || lower.contains(".secret.")
        || lower.contains(".secrets.")
    {
        return true;
    }

    // Unconditionally sensitive key/keystore/vault extensions.
    if let Some((_, ext)) = lower.rsplit_once('.')
        && matches!(
            ext,
            "pem"
                | "key"
                | "p12"
                | "pfx"
                | "kdbx"
                | "jks"
                | "keystore"
                | "pkcs12"
                | "der"
                | "ppk"
                | "ovpn"
                | "env"
                | "tfvars"
                | "secret"
                | "secrets"
                | "age"
                | "gpg"
                | "asc"
                | "netrc"
                | "npmrc"
                | "pypirc"
                | "pgpass"
                | "htpasswd"
        )
    {
        return true;
    }

    // SSH private key naming conventions.
    for ssh_prefix in ["id_rsa", "id_ed25519", "id_ecdsa", "id_dsa"] {
        if let Some(rest) = lower.strip_prefix(ssh_prefix)
            && (rest.is_empty()
                || rest.starts_with('.')
                || rest.starts_with('_')
                || rest.starts_with('-'))
        {
            return true;
        }
    }

    // High-confidence sensitive filename substrings.
    if lower.contains("credential")
        || lower.contains("secret")
        || lower.contains("service-account")
        || lower.contains("service_account")
        || lower.contains("serviceaccount")
        || lower.contains("kubeconfig")
        || lower.contains("privkey")
        || (lower.contains("private") && lower.contains("key"))
    {
        return true;
    }

    // Token credential files (`token`, `token.json`, `token_prod.txt`, `tokens.yaml`, etc.),
    // while avoiding false positives on source files like `tokenizer.rs` or `tokenize.py`.
    if let Some(rest) = lower.strip_prefix("token") {
        let after_plural = rest.strip_prefix('s').unwrap_or(rest);
        if after_plural.is_empty()
            || after_plural
                .starts_with(|c: char| matches!(c, '.' | '_' | '-') || c.is_ascii_digit())
        {
            return true;
        }
    }

    false
}

// ---------------------------------------------------------------------------
// Content-level secret redaction (pre-chunking / pre-embedding)
// ---------------------------------------------------------------------------

/// Redacts high-confidence secrets (PEM private keys, API keys, GitHub tokens,
/// AWS access keys, and `Bearer` authorization tokens) from document text
/// before chunking, embedding, or storing in SQLite.
#[must_use]
pub fn redact_secrets(text: &str) -> String {
    let pem_scrubbed = redact_pem_private_keys(text);
    redact_inline_tokens(&pem_scrubbed)
}

pub(super) fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub(super) fn redact_pem_private_keys(input: &str) -> String {
    const BEGIN_MARKER: &str = "-----BEGIN ";
    const END_MARKER: &str = "-----END ";
    const DASHES: &str = "-----";

    if !input.contains(BEGIN_MARKER) {
        return input.to_owned();
    }

    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;

    while let Some(rel_begin) = input[cursor..].find(BEGIN_MARKER) {
        let begin_pos = cursor + rel_begin;
        let label_start = begin_pos + BEGIN_MARKER.len();

        // Find the closing `-----` of the BEGIN header on the same line (bounded length).
        let search_limit = floor_char_boundary(input, label_start.saturating_add(512));
        let header_slice = &input[label_start..search_limit];
        let header_line = header_slice.split('\n').next().unwrap_or("");
        let Some(rel_dash) = header_line.find(DASHES) else {
            out.push_str(&input[cursor..label_start]);
            cursor = label_start;
            continue;
        };

        let label = &header_line[..rel_dash];
        let is_private_key = label.to_ascii_uppercase().contains("PRIVATE KEY");
        let header_end = label_start + rel_dash + DASHES.len();

        if !is_private_key {
            out.push_str(&input[cursor..header_end]);
            cursor = header_end;
            continue;
        }

        out.push_str(&input[cursor..begin_pos]);
        out.push_str(REDACTED_PRIVATE_KEY_PLACEHOLDER);

        // Search forward for a matching `-----END ... PRIVATE KEY...-----` footer.
        let mut matched_end = None;
        let mut end_search = header_end;
        while let Some(rel_end) = input[end_search..].find(END_MARKER) {
            let end_marker_pos = end_search + rel_end;
            let end_label_start = end_marker_pos + END_MARKER.len();
            let end_limit = floor_char_boundary(input, end_label_start.saturating_add(512));
            let end_slice = &input[end_label_start..end_limit];
            let end_line = end_slice.split('\n').next().unwrap_or("");
            if let Some(end_dash) = end_line.find(DASHES) {
                let end_label = &end_line[..end_dash];
                if end_label.to_ascii_uppercase().contains("PRIVATE KEY") {
                    matched_end = Some(end_label_start + end_dash + DASHES.len());
                    break;
                }
            }
            end_search = end_label_start;
        }

        if let Some(block_end) = matched_end {
            let newlines = input[begin_pos..block_end]
                .bytes()
                .filter(|&b| b == b'\n')
                .count();
            for _ in 0..newlines {
                out.push('\n');
            }
            cursor = block_end;
            continue;
        }

        // Unclosed PEM private key block: scrub the rest of the header line
        // and any contiguous PEM metadata or base64 payload lines.
        let mut scan = header_end;
        // Handle single-line JSON-escaped PEM keys ending at a quote.
        if let Some(nl_rel) = input[scan..].find('\n') {
            let line_rest = &input[scan..scan + nl_rel];
            if let Some(quote_rel) = line_rest.find('"') {
                cursor = scan + quote_rel;
                continue;
            }
            out.push('\n');
            scan = scan + nl_rel + 1;
        } else {
            cursor = input.len();
            break;
        }

        while scan < input.len() {
            let next_nl = input[scan..].find('\n');
            let line_end = next_nl.map_or(input.len(), |rel| scan + rel);
            let line = input[scan..line_end].trim();
            if is_pem_body_or_header_line(line) {
                if next_nl.is_some() {
                    out.push('\n');
                    scan = line_end + 1;
                } else {
                    scan = input.len();
                }
            } else {
                break;
            }
        }
        cursor = scan;
    }

    out.push_str(&input[cursor..]);
    out
}

pub(super) fn is_pem_body_or_header_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper.starts_with("PROC-TYPE:")
        || upper.starts_with("DEK-INFO:")
        || upper.starts_with("VERSION:")
        || upper.starts_with("COMMENT:")
    {
        return true;
    }
    trimmed.len() >= 16
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
}

pub(super) fn redact_inline_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut last_emitted = 0usize;
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        // Only ASCII trigger bytes can begin any token pattern; non-ASCII bytes are skipped.
        if !b.is_ascii() {
            i += 1;
            continue;
        }

        if let Some((replace_start, match_end, placeholder)) = match_secret_at(bytes, i) {
            out.push_str(&input[last_emitted..replace_start]);
            out.push_str(placeholder);
            last_emitted = match_end;
            i = match_end;
        } else {
            i += 1;
        }
    }

    if last_emitted == 0 {
        return input.to_owned();
    }
    out.push_str(&input[last_emitted..]);
    out
}

pub(super) fn is_token_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_')
}

pub(super) fn is_secret_body_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

pub(super) fn is_bearer_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

/// Attempts to match a high-confidence secret starting at byte index `i`.
/// Returns `(replace_start, match_end, replacement_placeholder)`.
pub(super) fn match_secret_at(bytes: &[u8], i: usize) -> Option<(usize, usize, &'static str)> {
    let rest = &bytes[i..];

    // 1. Anthropic keys (`sk-ant-...`).
    if rest.starts_with(b"sk-ant-") && is_token_boundary_before(bytes, i) {
        let start = i + b"sk-ant-".len();
        let mut end = start;
        while end < bytes.len() && is_secret_body_char(bytes[end]) {
            end += 1;
        }
        if end - start >= 12 {
            return Some((i, end, REDACTED_SECRET_PLACEHOLDER));
        }
    }

    // 2. OpenAI / Stripe / generic `sk-...` keys.
    if rest.starts_with(b"sk-") && is_token_boundary_before(bytes, i) {
        let start = i + b"sk-".len();
        let mut end = start;
        let mut has_alnum = false;
        while end < bytes.len() && is_secret_body_char(bytes[end]) {
            if bytes[end].is_ascii_alphanumeric() {
                has_alnum = true;
            }
            end += 1;
        }
        if end - start >= 16 && has_alnum {
            return Some((i, end, REDACTED_SECRET_PLACEHOLDER));
        }
    }

    // 3. Google / Gemini API keys (`AIza...`).
    if rest.starts_with(b"AIza") && is_token_boundary_before(bytes, i) {
        let start = i + b"AIza".len();
        let mut end = start;
        while end < bytes.len() && is_secret_body_char(bytes[end]) {
            end += 1;
        }
        if end - start >= 16 {
            return Some((i, end, REDACTED_SECRET_PLACEHOLDER));
        }
    }

    // 4. GitHub fine-grained personal access tokens (`github_pat_...`).
    if rest.starts_with(b"github_pat_") && is_token_boundary_before(bytes, i) {
        let start = i + b"github_pat_".len();
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        if end - start >= 16 {
            return Some((i, end, REDACTED_SECRET_PLACEHOLDER));
        }
    }

    // 5. GitHub classic / OAuth / App tokens (`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`).
    for gh_prefix in [b"ghp_", b"gho_", b"ghu_", b"ghs_", b"ghr_"] {
        if rest.starts_with(gh_prefix) && is_token_boundary_before(bytes, i) {
            let start = i + gh_prefix.len();
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
                end += 1;
            }
            if end - start >= 16 {
                return Some((i, end, REDACTED_SECRET_PLACEHOLDER));
            }
        }
    }

    // 6. AWS access key IDs (`AKIA...`, `ASIA...`).
    if (rest.starts_with(b"AKIA") || rest.starts_with(b"ASIA"))
        && is_token_boundary_before(bytes, i)
    {
        let start = i + 4;
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_uppercase() || bytes[end].is_ascii_digit())
        {
            end += 1;
        }
        let trailing_ok =
            end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if end - start >= 16 && trailing_ok {
            return Some((i, end, REDACTED_SECRET_PLACEHOLDER));
        }
    }

    // 7. Slack (`xox*`), HuggingFace (`hf_`), and Groq (`gsk_`) keys.
    for prefix in [b"xoxb-".as_slice(), b"xoxp-", b"xoxa-", b"xoxr-"] {
        if rest.starts_with(prefix) && is_token_boundary_before(bytes, i) {
            let start = i + prefix.len();
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-') {
                end += 1;
            }
            if end - start >= 16 {
                return Some((i, end, REDACTED_SECRET_PLACEHOLDER));
            }
        }
    }
    for prefix in [b"hf_".as_slice(), b"gsk_"] {
        if rest.starts_with(prefix) && is_token_boundary_before(bytes, i) {
            let start = i + prefix.len();
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
                end += 1;
            }
            if end - start >= 20 {
                return Some((i, end, REDACTED_SECRET_PLACEHOLDER));
            }
        }
    }

    // 8. `Bearer <token>` authorization credentials (ASCII case-insensitive).
    if rest.len() > 7
        && rest[..6].eq_ignore_ascii_case(b"bearer")
        && matches!(rest[6], b' ' | b'\t')
        && is_token_boundary_before(bytes, i)
    {
        let mut token_start = i + 6;
        while token_start < bytes.len() && matches!(bytes[token_start], b' ' | b'\t') {
            token_start += 1;
        }
        let mut token_end = token_start;
        while token_end < bytes.len() && is_bearer_token_char(bytes[token_end]) {
            token_end += 1;
        }
        while token_end > token_start && bytes[token_end - 1] == b'.' {
            token_end -= 1;
        }
        let token = &bytes[token_start..token_end];
        if looks_like_bearer_secret(token) {
            return Some((token_start, token_end, REDACTED_TOKEN_PLACEHOLDER));
        }
    }

    None
}

pub(super) fn looks_like_bearer_secret(token: &[u8]) -> bool {
    if token.len() < 12 {
        return false;
    }
    if token.len() >= 20 {
        return true;
    }
    let mut has_digit = false;
    let mut has_punct = false;
    let mut has_upper = false;
    let mut has_lower = false;
    for &b in token {
        if b.is_ascii_digit() {
            has_digit = true;
        } else if b.is_ascii_uppercase() {
            has_upper = true;
        } else if b.is_ascii_lowercase() {
            has_lower = true;
        } else {
            has_punct = true;
        }
    }
    has_digit || has_punct || (has_upper && has_lower)
}
