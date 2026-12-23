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

use std::ops::Range;

use crate::mcp::REDACTED_PLACEHOLDER;

const ARG_PLACEHOLDER_PREFIX: &str = "[REDACTED:";

/// Shortest text accepted as a token on its vendor prefix alone, so names such
/// as `sk-learn` are not mistaken for credentials.
const MIN_PREFIXED_TOKEN_LEN: usize = 16;
/// Shortest URL path segment that can be classified as an opaque token.
const MIN_OPAQUE_SEGMENT_LEN: usize = 16;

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
/// Without that flag the restored value would no longer be recognised and masked.
#[must_use]
pub fn first_unresolved_arg(previous: &[String], next: &[String]) -> Option<usize> {
    let follows_secret_flag = |args: &[String], index: usize| {
        index
            .checked_sub(1)
            .and_then(|i| args.get(i))
            .is_some_and(|flag| is_secret_flag(flag))
    };
    let masked = mask_args(previous);
    next.iter().enumerate().position(|(index, arg)| {
        placeholder_arg_index(arg).is_some_and(|source| {
            masked.get(source) != Some(arg)
                || (*arg == arg_placeholder(source)
                    && follows_secret_flag(previous, source)
                    && !follows_secret_flag(next, index))
        })
    })
}

/// Returns `url` with token-like path segments replaced by
/// [`REDACTED_PLACEHOLDER`], leaving every other component as it is. Idempotent.
#[must_use]
pub fn mask_url_path(url: &str) -> String {
    let path = url_path_range(url);
    let spans = path_spans(&url[path.clone()], path.start);
    replace_spans(url, &spans, REDACTED_PLACEHOLDER)
}

/// [`mask_url_path`] for a bare path component.
pub(crate) fn mask_path(path: &str) -> String {
    replace_spans(path, &path_spans(path, 0), REDACTED_PLACEHOLDER)
}

/// Credential strings found in the path of `url`, for scrubbing logs and errors.
#[must_use]
pub fn url_path_credentials(url: &str) -> Vec<String> {
    let path = url_path_range(url);
    let mut found = Vec::new();
    for span in path_spans(&url[path.clone()], path.start) {
        push_variants(&url[span], &mut found);
    }
    found
}

/// Returns `true` if the path of `url` contains [`REDACTED_PLACEHOLDER`].
#[must_use]
pub fn url_path_is_masked(url: &str) -> bool {
    url[url_path_range(url)].contains(REDACTED_PLACEHOLDER)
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
                scan_text(arg, 0..arg.len(), &mut spans);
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
/// such as `${TOKEN}` that holds no credential itself.
fn push_span(text: &str, range: Range<usize>, out: &mut Vec<Range<usize>>) {
    let value = &text[range.clone()];
    if !value.trim().is_empty() && !is_variable_reference(value) && value != REDACTED_PLACEHOLDER {
        out.push(range);
    }
}

fn is_variable_reference(value: &str) -> bool {
    let value = value.trim().trim_matches(['"', '\'']);
    let Some(name) = value.strip_prefix('$') else {
        return false;
    };
    (name.starts_with('{') && name.find('}') == Some(name.len() - 1))
        || name.starts_with("env:")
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

fn has_auth_scheme(value: &str) -> bool {
    ["bearer ", "basic "].iter().any(|scheme| {
        value
            .get(..scheme.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
    })
}

/// Finds credentials in free-form argument text: `name=value`, `Header: value`,
/// URLs, key/value connection strings, and bare vendor tokens.
fn scan_text(text: &str, range: Range<usize>, out: &mut Vec<Range<usize>>) {
    let part = &text[range.clone()];
    if has_auth_scheme(part) || (has_token_prefix(part) && !part.contains(char::is_whitespace)) {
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
            scan_text(text, value, out);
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

fn scan_urls(text: &str, range: Range<usize>, out: &mut Vec<Range<usize>>) {
    let mut cursor = range.start;
    while let Some(found) = text[cursor..range.end].find("://") {
        let scheme_end = cursor + found;
        let start = scheme_end + 3;
        let end = text[start..range.end]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
            .map_or(range.end, |len| start + len);
        let is_http = ["http", "https", "ws", "wss"]
            .iter()
            .any(|scheme| text[range.start..scheme_end].ends_with(scheme));
        scan_url(text, start..end, is_http, out);
        cursor = end;
    }
}

/// Scans a URL from its authority to its end.
fn scan_url(text: &str, range: Range<usize>, is_http: bool, out: &mut Vec<Range<usize>>) {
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
        let password = rest[..len].split_once(':').map_or("", |(_, p)| p);
        if !is_variable_reference(password) {
            push_span(text, range.start..range.start + len, out);
        }
    }

    let tail_start = range.start + userinfo_len.map_or(authority_len, |len| len.max(authority_len));
    let tail = &text[tail_start..range.end];
    let query_start = tail_start + tail.find(['?', '#']).unwrap_or(tail.len());
    if is_http {
        out.extend(path_spans(&text[tail_start..query_start], tail_start));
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

/// Finds credential segments in a URL path starting at byte `offset`.
fn path_spans(path: &str, offset: usize) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut start = offset;
    let mut after_marker = false;
    for segment in path.split('/') {
        // Zapier-style endpoints are `/s/<secret>/mcp`. Short segments after a
        // marker are route names such as `/token/new`.
        let is_secret = segment != REDACTED_PLACEHOLDER
            && ((after_marker && segment.len() >= 6)
                || has_token_prefix(segment)
                || is_opaque_segment(segment));
        if is_secret {
            spans.push(start..start + segment.len());
        }
        after_marker = !is_secret && (segment == "s" || is_secret_name(segment));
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
        let moved = args(&[
            "postgresql://[REDACTED:2]@db/x",
            "--api-key",
            "[REDACTED:1]",
        ]);
        assert_eq!(first_unresolved_arg(&previous, &moved), None);
        let without_flag = args(&["--verbose", "[REDACTED:1]"]);
        assert_eq!(first_unresolved_arg(&previous, &without_flag), Some(1));
        let new_host = args(&["postgresql://[REDACTED:2]@elsewhere/x"]);
        assert_eq!(first_unresolved_arg(&previous, &new_host), Some(0));
        assert_eq!(first_unresolved_arg(&[], &moved), Some(0));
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
