//! Rules deciding what may be written to log files and crash reports.
//!
//! Error and panic strings routinely embed the value that caused them: serde
//! quotes the offending JSON string, `str` slicing panics print the string, and
//! provider errors repeat the response body. None of that can be told apart from
//! harmless text after the fact, so these helpers keep only the parts that are
//! known to be fixed wording and drop everything else.

/// Appended wherever text was dropped.
pub const WITHHELD: &str = "[details withheld]";

/// Longest fixed description kept from an error message.
const MAX_ERROR_SUMMARY_CHARS: usize = 120;

/// Fixed SQLite and OS phrases that are worth keeping from the withheld part.
const KNOWN_CAUSES: &[&str] = &[
    "database is locked",
    "database or disk is full",
    "database disk image is malformed",
    "disk I/O error",
    "attempt to write a readonly database",
    "unable to open database file",
    "UNIQUE constraint failed",
    "FOREIGN KEY constraint failed",
    "NOT NULL constraint failed",
];

/// Prefixes of standard library panic messages that only carry numbers.
const NUMERIC_PANIC_PREFIXES: &[&str] = &[
    "index out of bounds: the len is ",
    "range start index ",
    "range end index ",
    "slice index starts at ",
];

/// Prefixes of standard library panic messages that are followed by a value.
const VALUE_PANIC_PREFIXES: &[&str] = &[
    "called `Result::unwrap()` on an `Err` value",
    "called `Result::unwrap_err()` on an `Ok` value",
    "assertion `left == right` failed",
    "assertion `left != right` failed",
];

/// Reduces an error to its leading description plus any known cause.
///
/// Error types in this workspace format as `description: value`, so the text up
/// to the first separator or quote is fixed wording.
#[must_use]
pub fn summarize_error(text: &str) -> String {
    let boundary = text
        .find([':', '"', '\'', '`', '(', '{', '\n', '\r'])
        .unwrap_or(text.len());
    let mut summary: String = text[..boundary]
        .trim_end()
        .chars()
        .take(MAX_ERROR_SUMMARY_CHARS)
        .collect();
    let withheld = summary.len() < text.trim_end().len();

    let rest = &text[boundary..];
    for cause in KNOWN_CAUSES.iter().filter(|cause| rest.contains(**cause)) {
        summary.push_str(": ");
        summary.push_str(cause);
    }
    if let Some(code) = os_error_code(rest) {
        summary.push_str(&format!(" (os error {code})"));
    }
    if withheld {
        summary.push(' ');
        summary.push_str(WITHHELD);
    }
    summary
}

/// Extracts `N` from the `(os error N)` suffix that `std::io::Error` prints.
fn os_error_code(text: &str) -> Option<i32> {
    let (_, tail) = text.rsplit_once("(os error ")?;
    tail.split_once(')')?.0.parse().ok()
}

/// Describes a panic payload without repeating runtime values.
///
/// A `&'static str` payload is a literal from the source code. A `String` was
/// formatted at runtime and is only kept when it matches a standard library
/// message whose variable parts are known. The panic location, which is always
/// recorded, identifies the rest.
#[must_use]
pub fn describe_panic_payload(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(literal) = payload.downcast_ref::<&'static str>() {
        return (*literal).to_owned();
    }
    let Some(formatted) = payload.downcast_ref::<String>() else {
        return format!("non-string panic payload {WITHHELD}");
    };
    if NUMERIC_PANIC_PREFIXES
        .iter()
        .any(|prefix| formatted.starts_with(prefix))
        && !formatted.contains(['`', '"', '\''])
    {
        return formatted.clone();
    }
    VALUE_PANIC_PREFIXES
        .iter()
        .find(|prefix| formatted.starts_with(**prefix))
        .map_or_else(
            || format!("formatted panic message {WITHHELD}"),
            |prefix| format!("{prefix} {WITHHELD}"),
        )
}

/// Replaces everything between the first and last double quote.
///
/// The span is deliberately greedy: a quoted value may itself contain quotes.
#[must_use]
pub fn remove_quoted_text(text: &str) -> String {
    match (text.find('"'), text.rfind('"')) {
        (Some(start), Some(end)) if start < end => {
            format!("{}{WITHHELD}{}", &text[..start], &text[end + 1..])
        }
        _ => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_summaries_keep_the_kind_and_drop_the_value() {
        for (error, expected) in [
            (
                "HTTP 401: Incorrect API key provided",
                "HTTP 401 [details withheld]",
            ),
            (
                "sqlite error: database is locked",
                "sqlite error: database is locked [details withheld]",
            ),
            (
                "io error: No space left on device (os error 28)",
                "io error (os error 28) [details withheld]",
            ),
            (
                "task 7 panicked with message \"my diary\"",
                "task 7 panicked with message [details withheld]",
            ),
            ("request cancelled", "request cancelled"),
        ] {
            assert_eq!(summarize_error(error), expected);
        }
    }

    #[test]
    fn panic_payloads_never_repeat_runtime_values() {
        let literal: Box<dyn std::any::Any + Send> = Box::new("tree has no root");
        assert_eq!(describe_panic_payload(literal.as_ref()), "tree has no root");

        let bounds: Box<dyn std::any::Any + Send> =
            Box::new("index out of bounds: the len is 3 but the index is 9".to_owned());
        assert!(describe_panic_payload(bounds.as_ref()).ends_with("the index is 9"));

        for leaky in [
            "byte index 1 is not a char boundary; it is inside 'é' of `é my diary`",
            "called `Result::unwrap()` on an `Err` value: Json(\"my diary\")",
            "unexpected reply my diary",
        ] {
            let payload: Box<dyn std::any::Any + Send> = Box::new(leaky.to_owned());
            let described = describe_panic_payload(payload.as_ref());
            assert!(!described.contains("my diary"), "{described}");
            assert!(described.contains(WITHHELD), "{described}");
        }
    }
}
