//! Replaces private details in text that is about to be shared.
//!
//! This finds known forms only, listed in [`shale_core::REDACTION_FINDS`]. It prefers to replace
//! a little too much over leaving part of a detail behind, and it can never prove that a text
//! holds nothing private.

use shale_core::RedactionCounts;

use crate::knowledge::{REDACTED_PLACEHOLDERS, redact_secrets};

// The replacements hold no Markdown syntax and no spaces, so they cannot turn into a link
// definition or split a link destination.
const KEY_REMOVED: &str = "‹key-removed›";
const PATH_REMOVED: &str = "‹path-removed›";
const MAIL_REMOVED: &str = "‹mail-address-removed›";
const QUERY_REMOVED: &str = "?removed";

/// Key prefixes that [`redact_secrets`] does not know, with the shortest length of the rest.
const KEY_PREFIXES: &[(&str, usize)] = &[
    ("xoxs-", 16),
    ("xoxe.", 16),
    ("xapp-", 16),
    ("glpat-", 16),
    ("xai-", 20),
    ("pplx-", 20),
    ("r8_", 20),
    ("npm_", 20),
    ("pypi-", 20),
    ("sk_live_", 16),
    ("sk_test_", 16),
    ("rk_live_", 16),
    ("rk_test_", 16),
    ("whsec_", 16),
    ("SG.", 20),
    ("dop_v1_", 20),
    ("ya29.", 20),
    ("GOCSPX-", 16),
    ("shpat_", 16),
    ("tvly-", 16),
    ("AGE-SECRET-KEY-", 20),
];

/// Returns `text` without the private details that have a known form, and counts them.
pub(crate) fn redact_text(text: &str, counts: &mut RedactionCounts) -> String {
    let mut text = redact_secrets(text);
    for placeholder in REDACTED_PLACEHOLDERS {
        let found = text.matches(placeholder).count();
        if found > 0 {
            counts.keys += found;
            text = text.replace(placeholder, KEY_REMOVED);
        }
    }

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut emitted = 0;
    // The query of the web address that the scan is inside of.
    let mut query: Option<(usize, usize)> = None;
    // Where the last web address ends. Addresses inside it need no search of their own.
    let mut address_end = 0;
    let mut i = 0;
    while i < bytes.len() {
        if !matches!(
            bytes[i],
            b'@' | b'%' | b'/' | b'\\' | b':' | b'?' | b'#' | b'A'..=b'Z' | b'a'..=b'z'
        ) {
            i += 1;
            continue;
        }
        let found = if query.is_some_and(|(start, _)| start == i) {
            let end = query.take().map_or(i, |(_, end)| end);
            counts.web_address_details += 1;
            Some((i, end, QUERY_REMOVED))
        } else if let Some(end) = key_end(bytes, i) {
            counts.keys += 1;
            Some((i, end, KEY_REMOVED))
        } else if let Some(end) = login_end(bytes, i) {
            counts.keys += 1;
            Some((i + 3, end, KEY_REMOVED))
        } else if let Some(end) = private_path_end(&text, i) {
            counts.folder_paths += 1;
            Some((i, end, PATH_REMOVED))
        } else if let Some((start, end)) = mail_address(&text, i, emitted) {
            counts.mail_addresses += 1;
            Some((start, end, MAIL_REMOVED))
        } else {
            if i >= address_end
                && let Some(end) = web_address_end(&text, i)
            {
                address_end = end;
                query = private_query_start(&text[i..end]).map(|start| (i + start, end));
            }
            None
        };
        if let Some((start, end, replacement)) = found {
            out.push_str(&text[emitted..start]);
            out.push_str(replacement);
            emitted = end;
            i = end;
        } else {
            i += 1;
        }
    }
    if emitted == 0 {
        return text;
    }
    out.push_str(&text[emitted..]);
    out
}

/// Whether a word starts at `i`. In quoted program text such as `"a\nsk-…"`, the letter before
/// the word can be the end of an escape.
fn starts_word(bytes: &[u8], i: usize) -> bool {
    let Some(previous) = i.checked_sub(1).map(|p| bytes[p]) else {
        return true;
    };
    !(previous.is_ascii_alphanumeric() || previous == b'_') || ends_escape(bytes, i)
}

fn ends_escape(bytes: &[u8], i: usize) -> bool {
    i >= 2 && matches!(bytes[i - 1], b'n' | b'r' | b't') && bytes[i - 2] == b'\\'
}

fn is_key_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn key_end(bytes: &[u8], i: usize) -> Option<usize> {
    if !starts_word(bytes, i) {
        return None;
    }
    let rest = &bytes[i..];
    let run = |from: usize, allow_dot: bool| {
        rest[from..]
            .iter()
            .take_while(|b| is_key_byte(**b) || (allow_dot && **b == b'.'))
            .count()
    };
    if rest.starts_with(b"eyJ") {
        // A JSON Web Token is three such parts joined by dots. The last one can be empty.
        // The limit keeps a long run of near matches from being read again and again.
        let header = rest
            .iter()
            .take(4096)
            .take_while(|b| is_key_byte(**b))
            .count();
        if header >= 10 && rest[header..].starts_with(b".eyJ") {
            let payload = header + 1 + run(header + 1, false);
            if rest.get(payload) == Some(&b'.') {
                return Some(i + payload + 1 + run(payload + 1, false));
            }
        }
        return None;
    }
    let (prefix, minimum) = KEY_PREFIXES
        .iter()
        .find(|(prefix, _)| rest.starts_with(prefix.as_bytes()))?;
    let length = run(prefix.len(), prefix.ends_with('.'));
    (length >= *minimum).then_some(i + prefix.len() + length)
}

/// Matches `://user:password@` at the colon and returns where the login ends.
fn login_end(bytes: &[u8], i: usize) -> Option<usize> {
    let authority = bytes[i..].strip_prefix(b"://")?;
    let length = authority
        .iter()
        .take(512)
        .position(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'?' | b'#' | b'"' | b'<'))
        .unwrap_or(authority.len().min(512));
    let at = authority[..length].iter().rposition(|b| *b == b'@')?;
    let login = &authority[..at];
    // `ssh://git@host` names no secret. A web address has no use for a bare name, so there it
    // is a token.
    let is_web = bytes[..i].ends_with(b"http") || bytes[..i].ends_with(b"https");
    let is_removed = login == KEY_REMOVED.as_bytes();
    (!login.is_empty() && !is_removed && (is_web || login.contains(&b':'))).then_some(i + 3 + at)
}

/// Whether `ch` always ends a path or web address in running text.
fn ends_address(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(
            ch,
            '"' | '\'' | '`' | '<' | '>' | '|' | '‹' | '›' | '“' | '”'
        )
}

/// Returns the length of the start of `text` that `ends` does not end. A closing bracket ends
/// it too, unless it was opened inside.
fn address_length(text: &str, ends: impl Fn(usize, char) -> bool) -> usize {
    let mut open_brackets = 0_usize;
    for (offset, ch) in text.char_indices() {
        if ends_address(ch) || ends(offset, ch) {
            return offset;
        }
        match ch {
            '(' | '[' | '{' => open_brackets += 1,
            ')' | ']' | '}' => match open_brackets.checked_sub(1) {
                Some(left) => open_brackets = left,
                None => return offset,
            },
            _ => {}
        }
    }
    text.len()
}

/// Matches a web address at `i` and returns where it ends.
fn web_address_end(text: &str, i: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let rest = &bytes[i..];
    let is_web = [b"http://".as_slice(), b"https://"].iter().any(|scheme| {
        rest.len() > scheme.len() && rest[..scheme.len()].eq_ignore_ascii_case(scheme)
    });
    if !is_web || !starts_word(bytes, i) {
        return None;
    }
    let address = &text[i..];
    let address = &address[..address_length(address, |_, ch| ch == '\\')];
    let address = address.trim_end_matches(['.', ',', ';', ':', '!', '*', '_']);
    Some(i + address.len())
}

/// Returns where the query of `address` starts, or its fragment if that holds values.
fn private_query_start(address: &str) -> Option<usize> {
    let start = address.find(['?', '#'])?;
    let details = &address[start..];
    let is_private = if details.starts_with('?') {
        details.len() > 1 && details != QUERY_REMOVED
    } else {
        details.contains('=')
    };
    is_private.then_some(start)
}

/// Matches a home folder or Windows drive path at `i` and returns where it ends.
fn private_path_end(text: &str, i: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let rest = &text[i..];
    let previous = i.checked_sub(1).map(|p| bytes[p]);

    let is_name = |text: &str| {
        text.chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))
    };
    let is_windows = if bytes[i].is_ascii_alphabetic() {
        let after_drive = rest[1..].strip_prefix(':')?;
        let folder = after_drive.trim_start_matches(['\\', '/']);
        let separators = after_drive.len() - folder.len();
        if !(1..=4).contains(&separators) || !starts_word(bytes, i) {
            return None;
        }
        let is_home = folder
            .get(..5)
            .is_some_and(|name| name.eq_ignore_ascii_case("users"));
        let mut letters = folder.chars();
        // In quoted program text, `Q:\nWhat` is a line break and not a folder.
        let is_escape = separators == 1
            && matches!(letters.next(), Some('n' | 'r' | 't'))
            && letters
                .next()
                .is_some_and(|c| c.is_uppercase() || c == '\\');
        let is_drive = bytes[i].is_ascii_uppercase()
            && after_drive.starts_with('\\')
            && is_name(folder)
            && !is_escape;
        if !is_home && !is_drive {
            return None;
        }
        true
    } else if matches!(bytes[i], b'/' | b'\\') {
        let home = unix_home_length(rest)?;
        if !is_name(&rest[home..]) {
            return None;
        }
        let starts_path = match previous {
            None => true,
            // `file:///Users/…` and `vscode://file/Users/…`
            Some(b'/') => text[..i].ends_with("file://"),
            Some(b'.' | b'~' | b'\\' | b'_') => false,
            Some(previous) if previous.is_ascii_alphanumeric() => {
                text[..i].ends_with("://file")
                    || ends_escape(bytes, i)
                    // A compiler flag such as `-I/home/…`.
                    || (i >= 2
                        && bytes[i - 2] == b'-'
                        && (i == 2 || !bytes[i - 3].is_ascii_alphanumeric()))
            }
            Some(_) => true,
        };
        if !starts_path {
            return None;
        }
        false
    } else {
        return None;
    };

    // A quoted path ends at its quote, whatever it contains.
    if let Some(quote @ (b'"' | b'\'' | b'`')) = previous
        && let Some(length) = rest.find(['"', '\'', '`', '\n'])
        && rest.as_bytes()[length] == quote
        && length <= 1024
    {
        return Some(i + length);
    }

    let mut end = 0;
    loop {
        end += address_length(&rest[end..], |offset, ch| {
            let at = end + offset;
            matches!(ch, ';' | ',')
                || (ch == ':' && !(is_windows && at == 1))
                // An escaped line break in quoted program text.
                || (!is_windows
                    && ch == '\\'
                    && matches!(rest.as_bytes().get(at + 1), Some(b'n' | b'r' | b't' | b'"')))
        });
        let Some(more) = path_continues(&rest[..end], &rest[end..], is_windows) else {
            break;
        };
        end += more;
    }
    let path = rest[..end].trim_end_matches(['.', '!', '?', '*']);
    Some(i + path.len())
}

/// Returns the length of the home folder prefix of a Unix path, up to the user name.
fn unix_home_length(path: &str) -> Option<usize> {
    const HOMES: &[&str] = &[
        "/Users/",
        "/home/",
        "/var/home/",
        "\\/Users\\/",
        "\\/home\\/",
    ];
    if let Some(home) = HOMES.iter().find(|home| path.starts_with(**home)) {
        return Some(home.len());
    }
    // Windows drives in WSL (`/mnt/c/Users/…`) and Git Bash (`/c/Users/…`).
    let mount = if path.starts_with("/mnt/") { 4 } else { 0 };
    let drive = path.as_bytes().get(mount..mount + 9)?;
    (drive[0] == b'/'
        && drive[1].is_ascii_alphabetic()
        && drive[2..].eq_ignore_ascii_case(b"/users/"))
    .then_some(mount + 9)
}

/// Returns the length of the next part of a path that contains spaces, such as
/// `C:\Users\Jane Doe\notes`. The part is accepted if a folder separator follows soon.
fn path_continues(path: &str, rest: &str, is_windows: bool) -> Option<usize> {
    if path.ends_with('\\') && rest.starts_with(' ') {
        // A space that is escaped for a shell.
        return Some(1);
    }
    let words = rest.strip_prefix(' ')?;
    if !words.starts_with(char::is_alphanumeric) {
        return None;
    }
    let is_part = |c: char| c.is_alphanumeric() || matches!(c, ' ' | '_' | '-' | '.' | '(' | ')');
    let length = words.find(|c| !is_part(c)).unwrap_or(words.len());
    let part = &words[..length];
    let next = words[length..].chars().next();
    if part.len() <= 64
        && part.matches(' ').count() <= 3
        && !part.contains(". ")
        && matches!(next, Some('/' | '\\'))
    {
        return Some(1 + length);
    }
    // `C:\Users\Jane Doe` ends with the user name, so the next name is part of it.
    let names = path.split(['\\', '/']).filter(|name| !name.is_empty());
    if is_windows
        && names.count() == 3
        && !path.contains(' ')
        && words.starts_with(char::is_uppercase)
    {
        let name = words
            .find(|c: char| !c.is_alphanumeric())
            .unwrap_or(words.len());
        return Some(1 + name);
    }
    None
}

/// Matches a mail address whose `@` is at `i`. It cannot start before `earliest`.
fn mail_address(text: &str, i: usize, earliest: usize) -> Option<(usize, usize)> {
    let rest = &text[i..];
    let at = if rest.starts_with('@') {
        1
    } else if rest.starts_with("%40") {
        3
    } else {
        return None;
    };
    let mut start = i;
    for (offset, ch) in text[earliest..i].char_indices().rev().take(64) {
        if !ch.is_alphanumeric() && !matches!(ch, '.' | '_' | '%' | '+' | '-') {
            break;
        }
        start = earliest + offset;
    }
    // Only the letter of an escape such as `\n` belongs to the text before the address.
    if i - start > 1 && ends_escape(text.as_bytes(), start + 1) {
        start += 1;
    }
    let local = text[start..i].trim_start_matches(['.', '-', '%', '_']);
    let start = i - local.len();

    let domain = &rest[at..];
    let length = domain
        .find(|c: char| !c.is_alphanumeric() && !matches!(c, '.' | '-'))
        .unwrap_or(domain.len());
    let domain = domain[..length].trim_end_matches(['.', '-']);
    let (host, top) = domain.rsplit_once('.')?;
    let is_top_level = top.chars().count() >= 2
        && (top.chars().all(char::is_alphabetic) || top.starts_with("xn--"));
    (!local.is_empty() && !host.is_empty() && is_top_level)
        .then_some((start, i + at + domain.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redact(text: &str) -> (String, RedactionCounts) {
        let mut counts = RedactionCounts::default();
        (redact_text(text, &mut counts), counts)
    }

    #[track_caller]
    fn assert_redacts(text: &str, expected: &str) {
        let (redacted, counts) = redact(text);
        assert_eq!(redacted, expected, "input: {text}");
        assert!(counts.total() > 0);
        let (again, more) = redact(&redacted);
        assert_eq!(again, redacted, "a second pass must change nothing");
        assert_eq!(more.total(), 0);
    }

    #[test]
    fn replaces_keys_in_known_forms() {
        for key in [
            "sk-ant-api03-abcdefghijklmnop",
            "sk-proj-abcdefghijklmnop1234",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "AKIAIOSFODNN7EXAMPLE",
            "glpat-abcdefghijklmnopqrst",
            "sk_live_abcdefghijklmnop1234",
            "SG.abcdefghijkl.mnopqrstuvwxyz",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJl",
        ] {
            assert_redacts(&format!("use {key}, ok"), "use ‹key-removed›, ok");
        }
        assert_redacts(
            r#"{"log":"one\nglpat-abcdefghijklmnopqrst\ntwo"}"#,
            r#"{"log":"one\n‹key-removed›\ntwo"}"#,
        );
        assert_redacts(
            "postgres://app:hunter2@db.example.com/main",
            "postgres://‹key-removed›@db.example.com/main",
        );
        let (block, counts) =
            redact("-----BEGIN PRIVATE KEY-----\nMIIabc\n-----END PRIVATE KEY-----\nend");
        assert!(!block.contains("MIIabc") && block.ends_with("end"));
        assert_eq!(counts.keys, 1);
    }

    #[test]
    fn replaces_home_and_drive_paths_as_a_whole() {
        for (text, expected) in [
            ("open /Users/jane/work/a.rs:12", "open ‹path-removed›:12"),
            ("see (/home/jane/x).", "see (‹path-removed›)."),
            ("file:///Users/jane/a.txt", "file://‹path-removed›"),
            (
                "PATH=/usr/bin:/home/jane/bin",
                "PATH=/usr/bin:‹path-removed›",
            ),
            ("cc -I/home/jane/include", "cc -I‹path-removed›"),
            ("/mnt/c/Users/jane/a", "‹path-removed›"),
            (
                r"in C:\Users\Jane Doe\Documents\a.txt now",
                "in ‹path-removed› now",
            ),
            (r"dir C:\Users\Jane Doe", "dir ‹path-removed›"),
            (r"C:\work\secret.txt", "‹path-removed›"),
            (r#"{"p":"C:\\Users\\jane\\a"}"#, r#"{"p":"‹path-removed›"}"#),
            (r#"{"p":"\/Users\/jane\/a"}"#, r#"{"p":"‹path-removed›"}"#),
            ("`/Users/jane/My Files, 2/a`", "`‹path-removed›`"),
            (r"ls /Users/jane/My\ Files/a", "ls ‹path-removed›"),
            ("/Users/jane/Ünï/文件", "‹path-removed›"),
        ] {
            assert_redacts(text, expected);
        }
    }

    #[test]
    fn replaces_mail_addresses_and_web_queries() {
        for (text, expected) in [
            (
                "Mail jane.doe+x@example.co.uk.",
                "Mail ‹mail-address-removed›.",
            ),
            (r"hi\nbob@example.com", r"hi\n‹mail-address-removed›"),
            ("bob%40example.com", "‹mail-address-removed›"),
            ("grüße@bücher.example", "‹mail-address-removed›"),
            (
                "[a](https://x.example/p?token=abc) b",
                "[a](https://x.example/p?removed) b",
            ),
            (
                "https://x.example/cb#access_token=abc.",
                "https://x.example/cb?removed.",
            ),
        ] {
            assert_redacts(text, expected);
        }
    }

    #[test]
    fn keeps_ordinary_text() {
        for text in [
            "GET /api/home/settings and https://x.example/Users/list#top",
            "import foo@latest; @user, a@b, /usr/local/bin",
            r"Q:\nWhat is C: or std::io?",
            "ratio 3:4, a ? b : c, eyJ alone, SG. short",
            "",
            "日本語 🎉 \u{202e}abc",
        ] {
            let (redacted, counts) = redact(text);
            assert_eq!(redacted, text);
            assert_eq!(counts.total(), 0);
        }
    }

    #[test]
    fn long_hostile_text_is_scanned_quickly() {
        let started = std::time::Instant::now();
        for unit in [
            "/Users/a ",
            "http://",
            "a@",
            "://",
            "https://a/?",
            "C:\\Users\\A ",
            "eyJ",
            "%40",
        ] {
            let _ = redact(&unit.repeat(20_000));
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }
}
