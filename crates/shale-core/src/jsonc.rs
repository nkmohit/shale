//! Conversion of JSONC (JSON with comments and trailing commas) to plain JSON.
//!
//! Used for every JSONC document Shale reads: Zed themes and the settings files
//! of other apps.

/// Failure while converting JSONC to JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum JsoncError {
    /// A `/*` comment has no closing `*/`.
    #[error("unterminated /* block comment")]
    UnterminatedBlockComment,
}

/// Strips a UTF-8 BOM, `//` line comments, `/* ... */` block comments, and
/// trailing commas before `}` or `]`, leaving string literals untouched.
///
/// A block comment becomes a space, or keeps its newlines, so the tokens on
/// either side stay separate and parser line numbers still match the input.
///
/// # Errors
/// Returns [`JsoncError::UnterminatedBlockComment`] when a `/*` is never closed.
/// The rest of the document is not discarded, because parsing what precedes the
/// comment would accept a truncated file as if it were complete.
pub fn strip_jsonc(input: &str) -> Result<String, JsoncError> {
    let without_bom = input.strip_prefix('\u{feff}').unwrap_or(input);
    let without_comments = strip_jsonc_comments(without_bom)?;
    Ok(strip_trailing_commas(&without_comments))
}

fn strip_jsonc_comments(input: &str) -> Result<String, JsoncError> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut copy_from = 0usize;
    let mut i = 0usize;
    let mut in_string = false;

    while i < len {
        let b = bytes[i];
        if in_string {
            if b == b'\\' {
                i = (i + 2).min(len);
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }

        if b == b'/' && i + 1 < len {
            let next = bytes[i + 1];
            if next == b'/' {
                out.push_str(&input[copy_from..i]);
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                copy_from = i;
                continue;
            }
            if next == b'*' {
                out.push_str(&input[copy_from..i]);
                i += 2;
                let mut closed = false;
                let mut saw_newline = false;
                while i + 1 < len {
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    if bytes[i] == b'\n' {
                        out.push('\n');
                        saw_newline = true;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(JsoncError::UnterminatedBlockComment);
                }
                if !saw_newline {
                    out.push(' ');
                }
                copy_from = i;
                continue;
            }
        }

        i += 1;
    }

    out.push_str(&input[copy_from..]);
    Ok(out)
}

fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut copy_from = 0usize;
    let mut i = 0usize;
    let mut in_string = false;

    while i < len {
        let b = bytes[i];
        if in_string {
            if b == b'\\' {
                i = (i + 2).min(len);
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }

        if b == b',' {
            let mut lookahead = i + 1;
            while lookahead < len && matches!(bytes[lookahead], b' ' | b'\t' | b'\r' | b'\n') {
                lookahead += 1;
            }
            if lookahead < len && matches!(bytes[lookahead], b'}' | b']') {
                out.push_str(&input[copy_from..i]);
                copy_from = i + 1;
            }
        }

        i += 1;
    }

    out.push_str(&input[copy_from..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_comments_and_trailing_commas_outside_strings() {
        let input = "\u{feff}{ // note\n \"a\": \"/* k\u{e9}pt, */ // \\\" ,}\", /* x\ny */ \"b\": [1, 2,],\n}";
        let cleaned = strip_jsonc(input).expect("valid JSONC");
        let value: serde_json::Value = serde_json::from_str(&cleaned).expect("valid JSON");
        assert_eq!(value["a"], "/* k\u{e9}pt, */ // \" ,}");
        assert_eq!(value["b"], serde_json::json!([1, 2]));
        assert_eq!(cleaned.matches('\n').count(), input.matches('\n').count());
    }

    #[test]
    fn unterminated_block_comment_is_an_error() {
        for input in ["{} /*", "{} /* tail", "{} /*/", "/* {}\n", "{} /* *"] {
            assert_eq!(
                strip_jsonc(input),
                Err(JsoncError::UnterminatedBlockComment),
                "input: {input:?}"
            );
        }
    }

    #[test]
    fn block_comment_does_not_join_adjacent_tokens() {
        let cleaned = strip_jsonc("[1/**/2]").expect("comment is closed");
        assert!(serde_json::from_str::<serde_json::Value>(&cleaned).is_err());
    }
}
