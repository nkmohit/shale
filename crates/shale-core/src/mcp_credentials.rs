//! Detection and masking of credentials embedded in MCP stdio arguments and
//! HTTP endpoint paths.
//!
//! Environment and header *values* are always treated as secret. Arguments and
//! URL paths are different: most of them are ordinary configuration the user
//! needs to see, so credentials have to be recognised by shape. Detection is a
//! heuristic that prefers masking too much over too little. Masking is lossless
//! for the server because the original text is kept in the OS keychain.
//!
//! A masked argument carries [`arg_placeholder`], which names the argument it
//! came from. An edited configuration can therefore be matched to the stored
//! credentials even after arguments were added, removed, or reordered.

use std::collections::BTreeMap;
use std::ops::Range;

use url::Url;

use crate::mcp::{McpTransport, REDACTED_PLACEHOLDER, strip_redacted_query};

const ARG_PLACEHOLDER_PREFIX: &str = "[REDACTED:";

/// Shortest text accepted as a token on its vendor prefix alone, so names such
/// as `sk-learn` are not mistaken for credentials.
const MIN_PREFIXED_TOKEN_LEN: usize = 16;
/// Shortest URL path segment that can be classified as an opaque token.
const MIN_OPAQUE_SEGMENT_LEN: usize = 16;
/// How deep `name=name=...` and JSON inside JSON are followed. An imported file
/// is untrusted, and each level uses stack space.
const MAX_SCAN_DEPTH: usize = 16;

const TOKEN_PREFIXES: &[&str] = &[
    "sk-",
    "sk_live_",
    "sk_test_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "AIza",
    "hf_",
    "gsk_",
    "pplx-",
    "AKIA",
    "ASIA",
    "npm_",
    "glpat-",
    "eyJ",
];

/// Placeholder standing in for the credential in the argument at `index`.
#[must_use]
pub fn arg_placeholder(index: usize) -> String {
    format!("{ARG_PLACEHOLDER_PREFIX}{index}]")
}

/// Returns the argument index named by the first [`arg_placeholder`] in `arg`.
#[must_use]
pub fn placeholder_arg_index(arg: &str) -> Option<usize> {
    arg.match_indices(ARG_PLACEHOLDER_PREFIX)
        .find_map(|(start, prefix)| {
            let rest = &arg[start + prefix.len()..];
            rest[..rest.find(']')?].parse().ok()
        })
}

/// Returns `args` with every recognised credential replaced by its
/// [`arg_placeholder`]. Idempotent.
#[must_use]
pub fn mask_args(args: &[String]) -> Vec<String> {
    args.iter()
        .zip(credential_spans(args))
        .enumerate()
        .map(|(index, (arg, spans))| replace_spans(arg, &spans, &arg_placeholder(index)))
        .collect()
}

/// Credential strings found in `args`, for scrubbing logs and errors. Includes
/// the variants a server is likely to echo: a password without its user name,
/// a token without its auth scheme, and percent-decoded forms.
#[must_use]
pub fn arg_credentials(args: &[String]) -> Vec<String> {
    let mut found = Vec::new();
    for (arg, spans) in args.iter().zip(credential_spans(args)) {
        for span in spans {
            push_variants(&arg[span], &mut found);
        }
    }
    found
}

/// Returns the index of the first argument in `next` whose placeholder does not
/// refer to an unmodified masked argument of `previous`.
///
/// Such an argument cannot be completed from the keychain. Its surrounding text
/// was edited (for example the host next to a password), it was never stored, or
/// the flag that marks it as a credential (`--token`) was removed or renamed.
/// A credential entered for one flag is not a value for another one.
#[must_use]
pub fn first_unresolved_arg(previous: &[String], next: &[String]) -> Option<usize> {
    let masked = mask_args(previous);
    next.iter().enumerate().position(|(index, arg)| {
        placeholder_arg_index(arg).is_some_and(|source| {
            masked.get(source) != Some(arg)
                || secret_flag_before(previous, source) != secret_flag_before(next, index)
        })
    })
}

/// The flag that marks the argument at `index` as a credential, if there is one.
fn secret_flag_before(args: &[String], index: usize) -> Option<&str> {
    let flag = args.get(index.checked_sub(1)?)?;
    is_secret_flag(flag).then_some(flag.as_str())
}

/// Returns `args` with every [`arg_placeholder`] naming the position it is at
/// now, as in the masked form of the arguments once they are saved.
#[must_use]
pub fn renumber_arg_placeholders(args: &[String]) -> Vec<String> {
    args.iter()
        .enumerate()
        .map(|(index, arg)| match placeholder_arg_index(arg) {
            Some(source) => arg.replace(&arg_placeholder(source), &arg_placeholder(index)),
            None => arg.clone(),
        })
        .collect()
}

/// Returns `url` with token-like path segments replaced by
/// [`REDACTED_PLACEHOLDER`], leaving every other component as it is. Idempotent.
#[must_use]
pub fn mask_url_path(url: &str) -> String {
    let path = url_path_range(url);
    let spans = path_spans(&url[path.clone()], path.start, PathKind::Endpoint);
    replace_spans(url, &spans, REDACTED_PLACEHOLDER)
}

/// [`mask_url_path`] for a bare path component.
pub(crate) fn mask_path(path: &str) -> String {
    replace_spans(
        path,
        &path_spans(path, 0, PathKind::Endpoint),
        REDACTED_PLACEHOLDER,
    )
}

/// Credential strings found in the path of `url`, for scrubbing logs and errors.
#[must_use]
pub fn url_path_credentials(url: &str) -> Vec<String> {
    let path = url_path_range(url);
    let mut found = Vec::new();
    for span in path_spans(&url[path.clone()], path.start, PathKind::Endpoint) {
        push_variants(&url[span], &mut found);
    }
    found
}

/// Returns `true` if the path of `url` contains [`REDACTED_PLACEHOLDER`].
#[must_use]
pub fn url_path_is_masked(url: &str) -> bool {
    url[url_path_range(url)].contains(REDACTED_PLACEHOLDER)
}

/// Whether two endpoint URLs have the same scheme, host and port.
///
/// They are read by the parser that the HTTP transport uses, so that this cannot
/// differ from where the request goes. A URL that it rejects is only the same as
/// the identical text.
#[must_use]
pub fn is_same_origin(left: &str, right: &str) -> bool {
    let (left, right) = (left.trim(), right.trim());
    left == right
        || matches!(
            (Url::parse(left), Url::parse(right)),
            (Ok(left), Ok(right)) if left.origin() == right.origin()
        )
}

/// Returns `url` without its query and fragment if the query is the marker of a
/// saved one, which saving the URL would keep.
#[must_use]
pub fn without_saved_query(url: &str) -> Option<&str> {
    let url = url.trim();
    strip_redacted_query(url.split('#').next().unwrap_or(url))
}

/// Whether `next` may reach another recipient than `previous`: another scheme,
/// host or port, or for a local server another command or argument.
///
/// Only the server knows what its arguments mean, so each of them counts unless
/// it surely names no address, see `launch_targets`. This asks too often rather
/// than too rarely.
#[must_use]
pub fn is_other_server(previous: &McpTransport, next: &McpTransport) -> bool {
    match (previous, next) {
        (McpTransport::Http { url: old, .. }, McpTransport::Http { url: new, .. }) => {
            !is_same_origin(old, new)
        }
        (
            McpTransport::Stdio {
                command: old,
                args: old_args,
                ..
            },
            McpTransport::Stdio {
                command: new,
                args: new_args,
                ..
            },
        ) => old != new || launch_targets(old, old_args) != launch_targets(new, new_args),
        _ => true,
    }
}

/// Describes the saved credentials of `previous` that saving `next` would hand to
/// [another server](is_other_server). They have to be entered again.
///
/// Empty if the server stays the same, and for a change between stdio and HTTP,
/// which keeps no saved value.
#[must_use]
pub fn credentials_kept_for_other_server(
    previous: &McpTransport,
    next: &McpTransport,
) -> Vec<String> {
    if !is_other_server(previous, next) {
        return Vec::new();
    }
    match (previous, next) {
        (McpTransport::Http { headers: saved, .. }, McpTransport::Http { url, headers }) => {
            let mut kept = blank_saved_names(saved, headers);
            if url_path_is_masked(url) {
                kept.push("the credential in the path of the URL".to_owned());
            }
            if without_saved_query(url).is_some() {
                kept.push("the query of the URL".to_owned());
            }
            kept
        }
        (McpTransport::Stdio { env: saved, .. }, McpTransport::Stdio { args, env, .. }) => {
            let mut kept = blank_saved_names(saved, env);
            kept.extend(
                (args.iter().enumerate())
                    .filter(|(_, arg)| placeholder_arg_index(arg).is_some())
                    .map(|(index, _)| format!("the credential in argument {}", index + 1)),
            );
            kept
        }
        _ => Vec::new(),
    }
}

/// Names whose value is left blank in `next`, which keeps the saved one. A value that nobody
/// has entered yet is not saved.
fn blank_saved_names(
    saved: &BTreeMap<String, String>,
    next: &BTreeMap<String, String>,
) -> Vec<String> {
    next.iter()
        .filter(|(name, value)| {
            value.is_empty()
                && saved
                    .get(*name)
                    .is_some_and(|saved| saved != REDACTED_PLACEHOLDER)
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Options and variables whose value is a plain word that names no address.
const WORD_OPTIONS: &[&str] = &["log-level", "loglevel", "log-format"];
/// Switches without a value that only change output or skip a question.
const PLAIN_SWITCHES: &[&str] = &["-y", "--yes", "-v", "--verbose", "-q", "--quiet"];

/// The arguments that may say what runs or where it connects, in masked form.
///
/// That is every argument except [`PLAIN_SWITCHES`], options with a value that
/// [names no address](names_no_address), credentials that fill a whole argument,
/// and the version of the package that a package runner starts.
/// `docs/MCP.md` lists the same exceptions.
fn launch_targets(command: &str, args: &[String]) -> Vec<String> {
    let program = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let program = program.split('.').next().unwrap_or(program);
    let mut runs_package = ["npx", "uvx", "bunx", "pnpx"]
        .iter()
        .any(|name| program.eq_ignore_ascii_case(name));
    let masked: Vec<String> = mask_args(args)
        .into_iter()
        // Moving an argument renumbers its placeholder and changes nothing else.
        .map(|arg| match placeholder_arg_index(&arg) {
            Some(index) => arg.replace(&arg_placeholder(index), REDACTED_PLACEHOLDER),
            None => arg,
        })
        .collect();
    let mut targets = Vec::new();
    let mut rest = masked.iter().map(String::as_str).peekable();
    while let Some(arg) = rest.next() {
        if arg == REDACTED_PLACEHOLDER || PLAIN_SWITCHES.contains(&arg) {
            continue;
        }
        let is_flag = arg.starts_with('-');
        if let Some((name, value)) = arg.split_once('=') {
            if names_no_address(name, value) {
                continue;
            }
        } else if is_flag && rest.next_if(|value| names_no_address(arg, value)).is_some() {
            continue;
        }
        // The first plain argument of a package runner is the package.
        let is_package = !is_flag && std::mem::take(&mut runs_package);
        targets.push(
            if is_package {
                without_version(arg)
            } else {
                arg
            }
            .to_owned(),
        );
    }
    targets
}

/// `true` if `value`, given for the option or variable `name`, surely is no
/// address.
fn names_no_address(name: &str, value: &str) -> bool {
    if !is_name(name) {
        return false;
    }
    let name = name
        .trim_start_matches('-')
        .to_ascii_lowercase()
        .replace('_', "-");
    if value == REDACTED_PLACEHOLDER {
        return is_secret_name(&name);
    }
    // A port is part of an address, and `-p` often stands for one. A longer
    // number can be an IPv4 address (`2130706433` is `127.0.0.1`).
    let is_number = (1..=7).contains(&value.len())
        && value.bytes().all(|b| b.is_ascii_digit())
        && name.len() > 1
        && !name.ends_with("port");
    is_number
        || matches!(value, "true" | "false")
        || (WORD_OPTIONS.contains(&name.as_str())
            && value.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// `package@1.2.3` and `package==1.2.3` without the version, which does not
/// change whose package it is.
fn without_version(package: &str) -> &str {
    let is_version = |text: &str| {
        text.split('.')
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let split = package
        .split_once("==")
        .or_else(|| package.rsplit_once('@'));
    match split {
        Some((name, version))
            if !name.is_empty()
                // In a URL, the text after `@` can be the host.
                && !name.contains("://")
                && (version == "latest" || is_version(version)) =>
        {
            name
        }
        _ => package,
    }
}

fn replace_spans(text: &str, spans: &[Range<usize>], placeholder: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for span in spans {
        out.push_str(&text[cursor..span.start]);
        out.push_str(placeholder);
        cursor = span.end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn push_variants(secret: &str, out: &mut Vec<String>) {
    let mut variants = vec![secret];
    if let Some((_, password)) = secret.split_once(':') {
        variants.push(password.trim_start());
    }
    if let Some((_, token)) = secret.split_once(' ') {
        variants.push(token.trim_start());
    }
    for variant in variants {
        out.push(variant.to_owned());
        // A credential inside a JSON argument is echoed without its escapes.
        if variant.contains('\\')
            && let Ok(unescaped) = serde_json::from_str::<String>(&format!("\"{variant}\""))
        {
            out.push(unescaped);
        }
        if let Some(decoded) = percent_decode(variant) {
            out.push(decoded);
        }
    }
}

/// Decodes `%XX` escapes. Returns `None` if there are none or if the result is
/// not UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut pos = 0;
    let mut decoded_any = false;
    while pos < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|b| char::from(*b).to_digit(16));
        if bytes[pos] == b'%'
            && let (Some(high), Some(low)) = (hex(pos + 1), hex(pos + 2))
        {
            out.push(u8::try_from(high * 16 + low).ok()?);
            pos += 3;
            decoded_any = true;
        } else {
            out.push(bytes[pos]);
            pos += 1;
        }
    }
    if decoded_any {
        String::from_utf8(out).ok()
    } else {
        None
    }
}

/// Sorted, non-overlapping credential byte ranges for each argument.
fn credential_spans(args: &[String]) -> Vec<Vec<Range<usize>>> {
    let mut expects_secret = false;
    args.iter()
        .map(|arg| {
            let is_secret_value = expects_secret && !looks_like_flag(arg);
            expects_secret = !is_secret_value && is_secret_flag(arg);
            if placeholder_arg_index(arg).is_some() {
                return Vec::new();
            }
            let mut spans = Vec::new();
            if is_secret_value {
                push_span(arg, 0..arg.len(), &mut spans);
            } else {
                scan_text(arg, 0..arg.len(), 0, &mut spans);
            }
            merge_spans(spans)
        })
        .collect()
}

fn merge_spans(mut spans: Vec<Range<usize>>) -> Vec<Range<usize>> {
    spans.sort_by_key(|span| (span.start, span.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(spans.len());
    for span in spans {
        match merged.last_mut() {
            Some(last) if span.start < last.end => last.end = last.end.max(span.end),
            _ => merged.push(span),
        }
    }
    merged
}

/// Records `range` unless it is empty, already masked, or a variable reference
/// such as `${TOKEN}` or `Bearer ${TOKEN}` that holds no credential itself.
fn push_span(text: &str, range: Range<usize>, out: &mut Vec<Range<usize>>) {
    let value = &text[range.clone()];
    if !value.trim().is_empty() && !is_variable_reference(value) && value != REDACTED_PLACEHOLDER {
        out.push(range);
    }
}

fn is_variable_reference(value: &str) -> bool {
    let value = value.trim().trim_matches(['"', '\'']);
    let value = auth_scheme_len(value).map_or(value, |len| value[len..].trim_start());
    let Some(name) = value.strip_prefix('$') else {
        return false;
    };
    let is_word = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
    };
    let braced = name
        .strip_prefix('{')
        .and_then(|name| name.strip_suffix('}'));
    if let Some(name) = braced {
        // `${NAME}` and `${input:some-id}`. A shell default such as
        // `${TOKEN:-value}` or `${TOKEN-value}` can hold the credential itself.
        return match name.split_once(':') {
            Some((kind, name)) => {
                is_word(kind) && !name.starts_with('-') && is_word(&name.replace('-', "_"))
            }
            None => is_word(name),
        };
    }
    name.starts_with("env:")
        || (!name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
}

fn looks_like_flag(arg: &str) -> bool {
    arg.starts_with("--") || (arg.starts_with('-') && arg.len() <= 2)
}

/// `true` for a flag such as `--api-key` whose value is the next argument.
fn is_secret_flag(arg: &str) -> bool {
    arg.starts_with('-') && is_secret_name(arg.trim_start_matches('-'))
}

fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// `true` if a flag, variable, header, or DSN field with this name holds a
/// credential. Judged by how the name ends, so `--api-key` matches while
/// `--key-file` and `--max-tokens` do not.
fn is_secret_name(name: &str) -> bool {
    if !is_name(name) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    // `--no-auth` switches something off and takes no credential.
    if ["no", "disable", "skip", "without"].iter().any(|word| {
        lower
            .strip_prefix(word)
            .is_some_and(|rest| rest.starts_with(['-', '_']))
    }) {
        return false;
    }
    const SUFFIXES: &[&str] = &[
        "key",
        "token",
        "secret",
        "password",
        "passwd",
        "passphrase",
        "pwd",
        "credential",
        "credentials",
        "authorization",
        "cookie",
        "bearer",
        "signature",
        "jwt",
    ];
    // Short words are compared as whole words: `compat` is not a PAT.
    const LAST_WORDS: &[&str] = &["pass", "pw", "pat", "auth", "sig"];
    let last_word = lower.rsplit(['_', '-', '.']).next().unwrap_or(&lower);
    SUFFIXES.iter().any(|suffix| lower.ends_with(suffix)) || LAST_WORDS.contains(&last_word)
}

fn has_token_prefix(value: &str) -> bool {
    value.len() >= MIN_PREFIXED_TOKEN_LEN && TOKEN_PREFIXES.iter().any(|p| value.starts_with(p))
}

/// Length of a leading `Bearer ` or `Basic `.
fn auth_scheme_len(value: &str) -> Option<usize> {
    ["bearer ", "basic "].iter().find_map(|scheme| {
        let head = value.get(..scheme.len())?;
        head.eq_ignore_ascii_case(scheme).then_some(scheme.len())
    })
}

/// Finds credentials in free-form argument text: `name=value`, `Header: value`,
/// URLs, key/value connection strings, JSON, and bare vendor tokens.
///
/// Text nested deeper than [`MAX_SCAN_DEPTH`] is masked as a whole.
fn scan_text(text: &str, range: Range<usize>, depth: usize, out: &mut Vec<Range<usize>>) {
    if depth >= MAX_SCAN_DEPTH {
        push_span(text, range, out);
        return;
    }
    let part = &text[range.clone()];
    if part.trim_start().starts_with(['{', '[']) {
        scan_json(text, range.clone(), depth, out);
        // Also finds a URL outside quotes, if this is not really JSON.
        scan_urls(text, range, out);
        return;
    }
    if auth_scheme_len(part).is_some()
        || (has_token_prefix(part) && !part.contains(char::is_whitespace))
    {
        push_span(text, range, out);
        return;
    }
    if let Some((name, value)) = part.split_once('=')
        && is_name(name)
    {
        let value = range.end - value.len()..range.end;
        if is_secret_name(name.trim_start_matches('-')) {
            push_span(text, value, out);
        } else {
            // `--env=API_KEY=...`, `--url=postgresql://...`, `host=db password=...`
            scan_text(text, value, depth + 1, out);
        }
        return;
    }
    if let Some((name, value)) = part.split_once(':')
        && is_secret_name(name)
        && !value.starts_with("//")
    {
        push_span(text, range.end - value.trim_start().len()..range.end, out);
        return;
    }
    scan_urls(text, range.clone(), out);
    scan_words(text, range, out);
}

/// Scans a configuration passed as JSON (`--config '{"token": "..."}'`). Values
/// are masked inside their quotes, so the text stays readable. Works on the raw
/// text because the credentials have to be located in it, and accepts malformed
/// input.
fn scan_json(text: &str, range: Range<usize>, depth: usize, out: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    // Whether the values that follow belong to a key named like a credential.
    // `outer` keeps that of the enclosing arrays and objects.
    let mut is_secret = false;
    let mut outer: Vec<(bool, bool)> = Vec::new();
    let mut last_string = 0..0;
    let mut pos = range.start;
    while pos < range.end {
        match bytes[pos] {
            open @ (b'{' | b'[') => {
                outer.push((open == b'[', is_secret));
                is_secret &= open == b'[';
            }
            b'}' | b']' => is_secret = outer.pop().is_some_and(|(_, secret)| secret),
            b',' => {
                is_secret = outer
                    .last()
                    .is_some_and(|(is_array, secret)| *is_array && *secret);
            }
            b':' => is_secret = is_secret_name(&text[last_string.clone()]),
            b'"' => {
                let start = pos + 1;
                pos = start;
                while pos < range.end && bytes[pos] != b'"' {
                    pos += if bytes[pos] == b'\\' { 2 } else { 1 };
                }
                pos = pos.min(range.end);
                last_string = start..pos;
                let is_key = text[(pos + 1).min(range.end)..range.end]
                    .trim_start()
                    .starts_with(':');
                if is_secret {
                    push_span(text, start..pos, out);
                } else if !is_key {
                    scan_text(text, start..pos, depth + 1, out);
                }
            }
            b if b.is_ascii_whitespace() => {}
            _ => {
                let start = pos;
                while pos < range.end && !matches!(bytes[pos], b',' | b'}' | b']' | b':' | b'"') {
                    pos += 1;
                }
                let value = text[start..pos].trim_end();
                if is_secret && !matches!(value, "true" | "false" | "null") {
                    push_span(text, start..start + value.len(), out);
                }
                continue;
            }
        }
        pos += 1;
    }
}

fn scan_urls(text: &str, range: Range<usize>, out: &mut Vec<Range<usize>>) {
    let mut cursor = range.start;
    while let Some(found) = text[cursor..range.end].find("://") {
        let scheme_end = cursor + found;
        let start = scheme_end + 3;
        let end = text[start..range.end]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
            .map_or(range.end, |len| start + len);
        let scheme = scheme_before(&text[cursor..scheme_end]);
        let path_kind = if !["http", "https", "ws", "wss"]
            .iter()
            .any(|name| scheme.ends_with(name))
        {
            None
        } else if scheme.ends_with("git+https")
            || scheme.ends_with("git+http")
            || is_package_url(&text[start..end])
        {
            Some(PathKind::Package)
        } else {
            Some(PathKind::Endpoint)
        };
        scan_url(text, start..end, path_kind, out);
        cursor = end;
    }
}

/// The URL scheme at the end of `text`, in lower case.
fn scheme_before(text: &str) -> String {
    let is_scheme = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
    let start = text.rfind(|c| !is_scheme(c)).map_or(0, |pos| {
        pos + text[pos..].chars().next().map_or(1, char::len_utf8)
    });
    text[start..].to_ascii_lowercase()
}

/// `true` for the address of a package or repository, given from its authority
/// on. Names and versions there look like tokens but are ordinary configuration.
fn is_package_url(rest: &str) -> bool {
    const HOSTS: &[&str] = &[
        "github.com",
        "githubusercontent.com",
        "gitlab.com",
        "bitbucket.org",
        "codeberg.org",
        "npmjs.org",
        "pythonhosted.org",
        "pypi.org",
        "crates.io",
        "jsr.io",
    ];
    const FILE_SUFFIXES: &[&str] = &[
        ".git", ".tgz", ".tar.gz", ".zip", ".whl", ".jar", ".mcpb", ".dxt",
    ];
    let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    HOSTS.iter().any(|known| {
        host.strip_suffix(known)
            .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
    }) || FILE_SUFFIXES.iter().any(|suffix| path.ends_with(suffix))
        || path.contains("/releases/download/")
}

/// Scans a URL from its authority to its end. `path_kind` is `None` unless the
/// URL is a web address.
fn scan_url(
    text: &str,
    range: Range<usize>,
    path_kind: Option<PathKind>,
    out: &mut Vec<Range<usize>>,
) {
    let rest = &text[range.clone()];
    let authority_len = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_len];
    let userinfo_len = authority.rfind('@').or_else(|| {
        // Connection strings often contain a password with an unescaped `/`,
        // `?`, or `#`. The text before it then looks like a host with a
        // non-numeric port, which no real authority has.
        let (_, port) = authority.rsplit_once(':')?;
        let is_port = port.bytes().all(|b| b.is_ascii_digit());
        if is_port || authority.starts_with('[') {
            None
        } else {
            rest.rfind('@')
        }
    });
    if let Some(len) = userinfo_len {
        let userinfo = &rest[..len];
        let password = userinfo.split_once(':').map(|(_, password)| password);
        // Alone, `git@` or a database user is a name. A web address has a token
        // there instead.
        let is_credential = match password {
            Some(password) => !is_variable_reference(password),
            None => (path_kind.is_some() && userinfo != "git") || has_token_prefix(userinfo),
        };
        if is_credential {
            push_span(text, range.start..range.start + len, out);
        }
    }

    let tail_start = range.start + userinfo_len.map_or(authority_len, |len| len.max(authority_len));
    let tail = &text[tail_start..range.end];
    let query_start = tail_start + tail.find(['?', '#']).unwrap_or(tail.len());
    if let Some(kind) = path_kind {
        out.extend(path_spans(&text[tail_start..query_start], tail_start, kind));
    }
    let mut start = query_start;
    for pair in text[query_start..range.end].split(['?', '&', ';', '#']) {
        scan_pair(text, start..start + pair.len(), out);
        start += pair.len() + 1;
    }
}

/// Scans one `name=value` pair of a query string or connection string.
fn scan_pair(text: &str, range: Range<usize>, out: &mut Vec<Range<usize>>) {
    if let Some((name, value)) = text[range.clone()].split_once('=') {
        // ADO.NET field names may contain spaces (`User Id`, `Account Key`).
        let last_word = name.split_whitespace().next_back().unwrap_or("");
        // In a query string the name can be written as `api%5Fkey`.
        let decoded = percent_decode(last_word);
        let last_word = decoded.as_deref().unwrap_or(last_word);
        if is_secret_name(last_word.trim_start_matches('-')) || has_token_prefix(value) {
            push_span(text, range.end - value.len()..range.end, out);
        }
    }
}

/// Scans connection strings (`host=db password=...`, `Server=db;Pwd=...`) and
/// command lines nested in one argument (`sh -c "server --token ..."`).
fn scan_words(text: &str, range: Range<usize>, out: &mut Vec<Range<usize>>) {
    if text[range.clone()].contains(';') {
        for field in split_unquoted(text, range.clone(), |c| c == ';') {
            // URL query strings are handled by `scan_url`.
            if !text[field.clone()].contains("://") {
                scan_pair(text, field, out);
            }
        }
    }
    let mut expects_secret = false;
    for word in split_unquoted(text, range, char::is_whitespace) {
        let value = &text[word.clone()];
        if value.is_empty() {
            continue;
        }
        if (expects_secret && !looks_like_flag(value)) || has_token_prefix(value) {
            push_span(text, word, out);
            expects_secret = false;
            continue;
        }
        expects_secret = value.starts_with("--") && is_secret_flag(value);
        let is_assignment = value.split_once('=').is_some_and(|(name, _)| is_name(name));
        if is_assignment {
            scan_pair(text, word, out);
        }
    }
}

/// Splits `text[range]` at separators outside quotes and backslash escapes.
fn split_unquoted(
    text: &str,
    range: Range<usize>,
    is_separator: impl Fn(char) -> bool,
) -> Vec<Range<usize>> {
    let mut parts = Vec::new();
    let mut start = range.start;
    let mut quote = None;
    let mut escaped = false;
    for (offset, c) in text[range.clone()].char_indices() {
        let pos = range.start + offset;
        if std::mem::take(&mut escaped) {
            continue;
        }
        match quote {
            _ if c == '\\' => escaped = true,
            Some(open) if c == open => quote = None,
            Some(_) => {}
            None if matches!(c, '"' | '\'') => quote = Some(c),
            None if is_separator(c) => {
                parts.push(start..pos);
                start = pos + c.len_utf8();
            }
            None => {}
        }
    }
    parts.push(start..range.end);
    parts
}

/// Byte range of the path component of an HTTP endpoint URL.
fn url_path_range(url: &str) -> Range<usize> {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let authority_start = match url[..end].find("://") {
        Some(pos) if !url[..pos].contains('/') => pos + 3,
        _ if url.starts_with("//") => 2,
        _ => 0,
    };
    let start = url[authority_start..end]
        .find('/')
        .map_or(end, |pos| authority_start + pos);
    start..end
}

/// What the path of a web address stands for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PathKind {
    /// A service, whose path may contain a generated token.
    Endpoint,
    /// A package or repository. Only a marked secret or a vendor token counts.
    Package,
}

/// Finds credential segments in a URL path starting at byte `offset`.
fn path_spans(path: &str, offset: usize, kind: PathKind) -> Vec<Range<usize>> {
    let is_endpoint = kind == PathKind::Endpoint;
    let mut spans = Vec::new();
    let mut start = offset;
    let mut after_marker = false;
    for segment in path.split('/') {
        // Zapier-style endpoints are `/s/<secret>/mcp`. Short segments after a
        // marker are route names such as `/token/new`.
        let is_secret = segment != REDACTED_PLACEHOLDER
            && ((after_marker && segment.len() >= 6)
                || has_token_prefix(segment)
                || (is_endpoint && is_opaque_segment(segment)));
        if is_secret {
            spans.push(start..start + segment.len());
        }
        after_marker = !is_secret && (segment == "s" || (is_endpoint && is_secret_name(segment)));
        start += segment.len() + 1;
    }
    spans
}

/// `true` for generated identifiers (hex, base64, UUID) as opposed to words.
fn is_opaque_segment(segment: &str) -> bool {
    if segment.len() < MIN_OPAQUE_SEGMENT_LEN {
        return false;
    }
    let has = |class: fn(&u8) -> bool| segment.as_bytes().iter().any(&class);
    let upper = has(u8::is_ascii_uppercase);
    let lower = has(u8::is_ascii_lowercase);
    (has(u8::is_ascii_digit) && (upper || lower)) || (upper && lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn masks_credentials_in_common_argument_forms() {
        for (input, expected) in [
            (
                &[
                    "-y",
                    "server-postgres",
                    "postgresql://admin:fake-pw@db/prod",
                ][..],
                &["-y", "server-postgres", "postgresql://[REDACTED:2]@db/prod"][..],
            ),
            (&["--api-key", "fake-value"], &["--api-key", "[REDACTED:1]"]),
            (&["--api-key=fake-value"], &["--api-key=[REDACTED:0]"]),
            (
                &["--accessToken", "fake"],
                &["--accessToken", "[REDACTED:1]"],
            ),
            (&["-password", "fake"], &["-password", "[REDACTED:1]"]),
            (
                &["run", "-e", "GITHUB_TOKEN=fake", "image"],
                &["run", "-e", "GITHUB_TOKEN=[REDACTED:2]", "image"],
            ),
            (&["--env=API_KEY=fake"], &["--env=API_KEY=[REDACTED:0]"]),
            (
                &["--header", "Authorization: Bearer fake"],
                &["--header", "Authorization: [REDACTED:1]"],
            ),
            (
                &["--header=X-Api-Key:fake"],
                &["--header=X-Api-Key:[REDACTED:0]"],
            ),
            (
                &["host=db password='fake pw' user=me"],
                &["host=db password=[REDACTED:0] user=me"],
            ),
            (
                &["Server=db;User Id=me;Password=fake pw;Encrypt=true"],
                &["Server=db;User Id=me;Password=[REDACTED:0];Encrypt=true"],
            ),
            (
                &["jdbc:postgresql://db/x?user=me&password=fake&ssl=true"],
                &["jdbc:postgresql://db/x?user=me&password=[REDACTED:0]&ssl=true"],
            ),
            (
                &["https://h.example/api/s/fakefake/mcp?token=fake&mode=a"],
                &["https://h.example/api/s/[REDACTED:0]/mcp?token=[REDACTED:0]&mode=a"],
            ),
            (
                &["postgres://me:fa/ke@db/x"],
                &["postgres://[REDACTED:0]@db/x"],
            ),
            (&["ghp_FAKEFAKEFAKEFAKE"], &["[REDACTED:0]"]),
            (
                &[
                    "--config",
                    r#"{"api": {"token": "fa\"ke", "n": 1}, "url": "x"}"#,
                ],
                &[
                    "--config",
                    r#"{"api": {"token": "[REDACTED:1]", "n": 1}, "url": "x"}"#,
                ],
            ),
            (
                &[r#"--config={"password": 1234, "auth": ["fake"], "db": "pg://u:fake@h"}"#],
                &[
                    r#"--config={"password": [REDACTED:0], "auth": ["[REDACTED:0]"], "db": "pg://[REDACTED:0]@h"}"#,
                ],
            ),
            (
                &["--header", "Authorization: Bearer ${TOKEN:-fake}"],
                &["--header", "Authorization: [REDACTED:1]"],
            ),
            (
                &["git+https://fake@github.com/org/repo"],
                &["git+https://[REDACTED:0]@github.com/org/repo"],
            ),
            (
                &["HTTPS://h.example/s/fakefake/mcp?api%5Fkey=fake&mode=a"],
                &["HTTPS://h.example/s/[REDACTED:0]/mcp?api%5Fkey=[REDACTED:0]&mode=a"],
            ),
            (
                &["--url=Https://fake@h.example/mcp"],
                &["--url=Https://[REDACTED:0]@h.example/mcp"],
            ),
            (
                &["https://files.example/s/fakefake/server.tgz"],
                &["https://files.example/s/[REDACTED:0]/server.tgz"],
            ),
            (
                &["-c", "exec server --token fake --port 80"],
                &["-c", "exec server --token [REDACTED:1] --port 80"],
            ),
        ] {
            let masked = mask_args(&args(input));
            assert_eq!(masked, args(expected));
            assert_eq!(mask_args(&masked), masked, "masking must be idempotent");
        }
    }

    #[test]
    fn leaves_ordinary_arguments_unchanged() {
        let plain = args(&[
            "-y",
            "@modelcontextprotocol/server-filesystem",
            "/srv/projects/my repo",
            "--port=8080",
            "--max-tokens",
            "4096",
            "--key-file",
            "id.pem",
            "--token",
            "--verbose",
            "--api-key",
            "${API_KEY}",
            "API_KEY=$API_KEY",
            "https://example.com/users/@alice/tools?mode=fast",
            "http://[::1]:8080/mcp",
            "postgresql://db:5432/prod?sslmode=require",
            "sk-learn",
            // Package sources (#754).
            "git+https://github.com/org/mcp-server-foo@v1.2.0",
            "git+https://github.com/GoogleCloudPlatform/mcp-toolbox",
            "git+https://git.example.com/GoogleCloudPlatform/mcp-auth/tools-v1.2.3-beta",
            "git+ssh://git@git.example.com/org/my-mcp-server-1.2.3",
            "https://github.com/org/repo/releases/download/v1.2.3/my-package-1.2.3.tgz",
            "https://git.example.com/org/repo/releases/download/v1.2.3-beta.1/my-package-1.2.3",
            // The token is in the environment.
            "--header",
            "Authorization: Bearer ${AUTH_TOKEN}",
            "Authorization:${AUTH_HEADER}",
            "--token",
            "${input:my-token-id}",
            "--no-auth",
            "/data/dir",
            r#"{"mode": "fast", "token": "${TOKEN}", "auth": true, "paths": ["/a", "b"]}"#,
            "C:\\tools\\server.exe",
            "",
        ]);
        assert_eq!(mask_args(&plain), plain);
        assert!(arg_credentials(&plain).is_empty());
    }

    #[test]
    fn arg_credentials_include_forms_a_server_may_echo() {
        let found = arg_credentials(&args(&[
            "postgresql://admin:fake%21pw@db/prod",
            "--header",
            "Authorization: Bearer fake-bearer",
        ]));
        for expected in ["admin:fake%21pw", "fake%21pw", "fake!pw", "fake-bearer"] {
            assert!(found.iter().any(|v| v == expected), "missing {expected}");
        }
        assert!(!found.iter().any(|v| v == "admin"));
    }

    #[test]
    fn placeholders_resolve_only_against_the_unmodified_argument() {
        let previous = args(&["--token", "fake", "postgresql://u:fake@db/x"]);
        let moved = args(&["postgresql://[REDACTED:2]@db/x", "--token", "[REDACTED:1]"]);
        assert_eq!(first_unresolved_arg(&previous, &moved), None);
        assert_eq!(
            renumber_arg_placeholders(&moved),
            args(&["postgresql://[REDACTED:0]@db/x", "--token", "[REDACTED:2]"])
        );
        let other_flag = args(&["--api-key", "[REDACTED:1]"]);
        assert_eq!(first_unresolved_arg(&previous, &other_flag), Some(1));
        let without_flag = args(&["--verbose", "[REDACTED:1]"]);
        assert_eq!(first_unresolved_arg(&previous, &without_flag), Some(1));
        let new_host = args(&["postgresql://[REDACTED:2]@elsewhere/x"]);
        assert_eq!(first_unresolved_arg(&previous, &new_host), Some(0));
        assert_eq!(first_unresolved_arg(&[], &moved), Some(0));
    }

    /// A test thread has a stack of 2 MiB, which one level per `=` would exceed.
    #[test]
    fn deeply_nested_text_is_masked_without_using_up_the_stack() {
        let nested = "a=".repeat(1 << 20);
        let list = args(&[&nested, &format!("{nested}fake-secret")]);
        let masked = mask_args(&list);
        assert_eq!(mask_args(&masked), masked);
        assert!(!masked[1].contains("fake-secret"));
    }

    #[test]
    fn saved_credentials_are_not_kept_for_another_http_origin() {
        let http = |url: &str| McpTransport::Http {
            url: url.into(),
            headers: BTreeMap::from([("Authorization".into(), String::new())]),
        };
        let old = http("https://h.example/s/[REDACTED]/mcp?[REDACTED]");
        for same in [
            "https://H.example:443/s/[REDACTED]/mcp?[REDACTED]",
            " https://h.example/s/[REDACTED]/mcp?[REDACTED] ",
            "https://h.example/other",
        ] {
            let kept = credentials_kept_for_other_server(&old, &http(same));
            assert!(kept.is_empty(), "{same}: {kept:?}");
        }
        for other in [
            "https://other.example/s/[REDACTED]/mcp?[REDACTED]#x",
            "http://h.example/s/[REDACTED]/mcp?[REDACTED]",
            "https://h.example:8443/s/[REDACTED]/mcp?[REDACTED]",
            "https://other.example/s/[REDACTED]/mcp?[REDACTED] ",
            // The parser takes a quote as part of the host, and `\` as `/`.
            "https://h.example'.other.example/s/[REDACTED]/mcp?[REDACTED]",
            "https://other.example\\.h.example/s/[REDACTED]/mcp?[REDACTED]",
        ] {
            let kept = credentials_kept_for_other_server(&old, &http(other));
            assert_eq!(kept.len(), 3, "{other}: {kept:?}");
        }
        // Everything was entered again, or removed.
        let entered = McpTransport::Http {
            url: "https://other.example/mcp?key=new".into(),
            headers: BTreeMap::from([("Authorization".into(), "new".into())]),
        };
        assert!(credentials_kept_for_other_server(&old, &entered).is_empty());
    }

    #[test]
    fn saved_credentials_are_not_kept_for_another_command_package_or_address() {
        let stdio = |line: &[&str]| McpTransport::Stdio {
            command: line[0].into(),
            args: args(&line[1..]),
            env: BTreeMap::from([("API_KEY".into(), String::new())]),
        };
        let kept = |old: &[&str], new: &[&str]| {
            credentials_kept_for_other_server(&stdio(old), &stdio(new))
        };
        let remote = [
            "npx",
            "-y",
            "mcp-remote",
            "https://old.example/mcp",
            "--header",
            "Authorization: [REDACTED:4]",
        ];
        for (index, value) in [
            (0, "bunx"),
            (2, "mcp-remote-fork"),
            (3, "https://new.example/mcp"),
            (3, "https://old.example:8443/mcp"),
        ] {
            let mut edited = remote;
            edited[index] = value;
            assert_eq!(
                kept(&remote, &edited),
                ["API_KEY", "the credential in argument 5"],
                "{edited:?}"
            );
        }
        for (old, new) in [
            (&["srv", "--host=a"][..], &["srv", "--host=b"][..]),
            (&["srv", "--host", "a"], &["srv", "--host", "b"]),
            (&["ssh", "me@a"], &["ssh", "me@b"]),
            (&["node", "/a/index.js"], &["node", "/b/index.js"]),
            (
                &["node", "--port", "1", "/a.js"],
                &["node", "--port", "1", "/b.js"],
            ),
            (
                &["uvx", "--from", "git+https://github.com/org/one", "x"],
                &["uvx", "--from", "git+https://github.com/org/two", "x"],
            ),
            (
                &["srv", "host=a password=fake-one"],
                &["srv", "host=b password=fake-two"],
            ),
            (&["srv", "pg://u:p/w@a/x"], &["srv", "pg://u:p/w@b/x"]),
            (
                &["srv", "--domain=old.example"],
                &["srv", "--domain=new.example"],
            ),
            (&["srv", "--tenant=a"], &["srv", "--tenant=b"]),
            (
                &["node", "--import=/a.js", "/x.js"],
                &["node", "--import=/b.js", "/x.js"],
            ),
            (
                &["srv", "Data Source=old;Password=fake-one"],
                &["srv", "Data Source=new;Password=fake-two"],
            ),
            (
                &["srv", r#"{"host": "a", "token": "fake-one"}"#],
                &["srv", r#"{"host": "b", "token": "fake-two"}"#],
            ),
            (&["srv", "-hold.example"], &["srv", "-hnew.example"]),
            (&["npx", "tsx", "/a.js"], &["npx", "tsx", "/b.js"]),
            (
                &["srv", "--proxy=https://p/?to=a"],
                &["srv", "--proxy=https://p/?to=b"],
            ),
            // Not a version, a log level or a mere number.
            (&["ssh", "me@10.0.1"], &["ssh", "me@10.0.2"]),
            (&["npx", "pkg", "me@10.0.1"], &["npx", "pkg", "me@10.0.2"]),
            (
                &["srv", "--log-level=info"],
                &["srv", "--log-level=new.example"],
            ),
            (&["srv", "--port=1"], &["srv", "--port=2"]),
            (&["srv", "-p", "1"], &["srv", "-p", "2"]),
            (&["srv", "db", "1"], &["srv", "db", "2"]),
            (&["srv", "--host=2130706433"], &["srv", "--host=2130706434"]),
        ] {
            assert_eq!(kept(old, new), ["API_KEY"], "{new:?}");
        }
        for (old, new) in [
            (
                &["npx", "pkg@1.2.3", "/a"][..],
                &["npx", "-y", "pkg@1.3.0", "/a"][..],
            ),
            (&["uvx", "pkg==1.0"], &["uvx", "pkg==2.0"]),
            (
                &["srv", "pg://[REDACTED:0]@db/x"],
                &["srv", "-v", "pg://u:fake@db/x"],
            ),
            (
                &["srv", "--token", "fake-one"],
                &["srv", "--token", "fake-two"],
            ),
            (
                &["srv", "--log-level", "info", "--timeout=5", "--tls=true"],
                &["srv", "--timeout", "60", "--log-level=debug", "--tls=false"],
            ),
            // Removing or moving a credential leaves the rest of the line alone.
            (
                &["srv", "--token", "fake", "--api-key=fake", "x"],
                &["srv", "x", "--token", "fake"],
            ),
        ] {
            assert!(kept(old, new).is_empty(), "{new:?}");
        }
    }

    #[test]
    fn masks_token_segments_in_url_paths() {
        for (input, expected) in [
            (
                "https://h.example/api/mcp/s/fake-secret/mcp?a=b",
                "https://h.example/api/mcp/s/[REDACTED]/mcp?a=b",
            ),
            (
                "https://h.example/00000000-fake-4000-8000-000000000000/sse",
                "https://h.example/[REDACTED]/sse",
            ),
            ("https://h.example/v1/mcp", "https://h.example/v1/mcp"),
            ("https://h.example/s/mcp", "https://h.example/s/mcp"),
            ("https://h.example", "https://h.example"),
        ] {
            let masked = mask_url_path(input);
            assert_eq!(masked, expected);
            assert_eq!(mask_url_path(&masked), masked);
            assert_eq!(url_path_is_masked(&masked), masked != input);
        }
        assert_eq!(
            url_path_credentials("https://h.example/s/fake-secret/mcp"),
            ["fake-secret"]
        );
    }

    #[test]
    fn never_panics_on_malformed_or_non_ascii_input() {
        for input in [
            "://",
            "=",
            ":",
            "é=ü",
            "--é-key=ü",
            "pässword=🔑",
            "x://ü:🔑@é/%",
            "%zz%e",
            "[REDACTED:",
            "[REDACTED:x]",
            "🔑;password=🔑;",
            "password='open",
            "\\",
            "$",
            "{\"token\":\"\\",
            "[{\"é\\é",
            "{\"token\":é}",
            "]}:,",
        ] {
            let list = args(&[input, "--token", input]);
            let masked = mask_args(&list);
            assert_eq!(mask_args(&masked), masked, "{input}");
            let _ = arg_credentials(&list);
            let _ = mask_url_path(input);
            let _ = url_path_credentials(input);
        }
    }
}
