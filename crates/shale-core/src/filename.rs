//! File name rules shared by conversation exports and artifact saves.
//!
//! Names are derived from conversation titles and model output, so they must be
//! valid on every desktop OS no matter which one Shale runs on: an export is often
//! synced or copied to another machine. This module only builds strings. Checking
//! for existing files belongs to the crate that writes them.

/// Longest title-derived stem, in characters.
const MAX_EXPORT_STEM_CHARS: usize = 60;

/// Longest generated name, in UTF-8 bytes.
///
/// Most file systems allow 255 bytes or UTF-16 units per name, but eCryptfs home folders
/// on Linux allow only 143 bytes. This leaves room there for `.json` and ` (9999)`.
const MAX_FILE_NAME_BYTES: usize = 130;

/// Longest text after the last dot, in bytes, that is still kept as an extension
/// when a name has to be shortened.
const MAX_EXTENSION_BYTES: usize = 16;

/// Returns `true` if `ch` may appear in a file name on Windows, macOS, and Linux.
///
/// Also rejects invisible bidirectional formatting characters. They are legal, but
/// they can make `report<RLO>fdp.exe` read as `reportexe.pdf`.
///
/// Unicode noncharacters are rejected because macOS refuses to create such names. macOS
/// also refuses some unassigned code points, but which ones depends on its version, so
/// file writers retry with [`ascii_fallback_file_name`] instead.
pub(crate) fn is_portable_filename_char(ch: char) -> bool {
    !ch.is_control()
        && !matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        && !matches!(
            ch,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
                | '\u{FDD0}'..='\u{FDEF}'
        )
        // The last two code points of every plane are noncharacters.
        && (ch as u32) & 0xFFFE != 0xFFFE
}

/// Derives a lowercase, dash-separated file name stem (no extension) from a
/// conversation title, keeping letters of every script.
///
/// Returns `None` if nothing usable is left, so that the caller picks a fallback.
#[must_use]
pub fn export_filename_stem(title: &str) -> Option<String> {
    let mut stem = String::with_capacity(64);
    for ch in title.chars().filter(|ch| {
        // Tabs and newlines are control characters, but they still separate words.
        ch.is_whitespace() || is_portable_filename_char(*ch)
    }) {
        if ch.is_whitespace() || matches!(ch, '-' | '_') {
            if !stem.is_empty() && !stem.ends_with('-') {
                stem.push('-');
            }
        } else {
            stem.extend(ch.to_lowercase());
        }
    }

    let limit = stem
        .char_indices()
        .nth(MAX_EXPORT_STEM_CHARS)
        .map_or(stem.len(), |(index, _)| index);
    let stem = portable_file_name(&stem[..limit]);
    (!stem.is_empty()).then_some(stem)
}

/// Cleans `name` into a file name that is valid on Windows, macOS, and Linux.
///
/// This is the one place for rules that every generated file name must follow:
///
/// - Characters that some OS rejects are removed, including path separators.
/// - Dots, dashes, and spaces are trimmed from both ends. A leading dot would hide the
///   file, and Windows drops trailing dots and spaces.
/// - Windows device names get an underscore, for example `con_.py`.
/// - Long names are shortened, keeping a short extension.
///
/// Returns an empty string if nothing usable is left. Do not use it for a path that the
/// user typed or picked: that should be written as given, or fail.
#[must_use]
pub fn portable_file_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .filter(|ch| is_portable_filename_char(*ch))
        .collect();
    let name = avoid_reserved_device_name(trim_file_name(&clean));
    if name.len() <= MAX_FILE_NAME_BYTES {
        return name;
    }
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if name.len() - dot <= MAX_EXTENSION_BYTES => name.split_at(dot),
        _ => (name.as_str(), ""),
    };
    let stem = truncate_to_bytes(stem, MAX_FILE_NAME_BYTES - extension.len());
    format!("{}{extension}", trim_file_name(stem))
}

/// Reduces a generated `name` to ASCII, for a file system that rejected it.
///
/// Uses `default_stem` if the part before the first dot has no ASCII letters or digits.
#[must_use]
pub fn ascii_fallback_file_name(name: &str, default_stem: &str) -> String {
    let ascii: String = name.chars().filter(char::is_ascii).collect();
    let (stem, extension) = match ascii.find('.') {
        Some(dot) => ascii.split_at(dot),
        None => (ascii.as_str(), ""),
    };
    let stem = if stem.contains(|ch: char| ch.is_ascii_alphanumeric()) {
        trim_file_name(stem)
    } else {
        default_stem
    };
    portable_file_name(&format!("{stem}{extension}"))
}

fn trim_file_name(name: &str) -> &str {
    name.trim_matches(|ch: char| matches!(ch, '.' | '-') || ch.is_whitespace())
}

/// Cuts `text` to at most `max_bytes` without splitting a character.
fn truncate_to_bytes(text: &str, max_bytes: usize) -> &str {
    &text[..text.floor_char_boundary(max_bytes)]
}

/// Appends `_` to the part before the first dot if Windows reserves it for a device.
///
/// Windows resolves `CON`, `con.md` and `nul.tar.gz` to a device in any folder.
fn avoid_reserved_device_name(name: &str) -> String {
    let base_len = name.find('.').unwrap_or(name.len());
    let (base, rest) = name.split_at(base_len);
    let upper = base.trim_end().to_ascii_uppercase();
    let is_numbered_port = ["COM", "LPT"].iter().any(|port| {
        upper.strip_prefix(port).is_some_and(|number| {
            let mut chars = number.chars();
            // Windows also treats the superscript digits as port numbers.
            matches!(chars.next(), Some('0'..='9' | '¹' | '²' | '³')) && chars.next().is_none()
        })
    });
    if is_numbered_port
        || matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
    {
        format!("{base}_{rest}")
    } else {
        name.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stem(title: &str) -> String {
        export_filename_stem(title).unwrap_or_default()
    }

    #[test]
    fn export_stem_keeps_letters_of_every_script() {
        assert_eq!(stem("日本語メモ"), "日本語メモ");
        assert_eq!(stem("Привет, Мир"), "привет,-мир");
        assert_eq!(stem("ملاحظات العمل"), "ملاحظات-العمل");
        assert_eq!(stem("हिन्दी नोट्स"), "हिन्दी-नोट्स");
        assert_eq!(stem("New Chat"), "new-chat");
        assert_eq!(stem("C++ vs C#"), "c++-vs-c#");
    }

    #[test]
    fn export_stem_strips_characters_that_some_os_rejects() {
        assert_eq!(stem("a<b>c:d\"e/f\\g|h?i*j"), "abcdefghij");
        assert_eq!(stem("line\none\ttwo\u{7}\0"), "line-one-two");
        assert_eq!(stem("../../.hidden. . "), "hidden");
        assert_eq!(stem("report\u{202E}fdp"), "reportfdp");
        for empty in ["", "   ", "???", "...", "-_-"] {
            assert_eq!(export_filename_stem(empty), None, "{empty:?}");
        }
    }

    #[test]
    fn portable_file_name_cleans_any_text() {
        for (name, expected) in [
            ("a/b\\c:d*e?.md", "abcde.md"),
            (" ..notes.txt. . ", "notes.txt"),
            // macOS rejects noncharacters with "Illegal byte sequence".
            ("a\u{FFFF}b\u{FDD0}c\u{1FFFE}.md", "abc.md"),
            ("メモ 🦀.md", "メモ 🦀.md"),
            ("\u{FFFF}?", ""),
        ] {
            assert_eq!(portable_file_name(name), expected);
        }
        assert_eq!(stem("plan\u{FFFF} b"), "plan-b");
    }

    #[test]
    fn ascii_fallback_keeps_what_it_can() {
        for (name, expected) in [
            ("\u{378}-trip-notes.md", "trip-notes.md"),
            ("trip-plan-\u{378}.md", "trip-plan.md"),
            ("日本語.md", "conversation.md"),
            ("データ.tar.gz", "conversation.tar.gz"),
            ("日本語", "conversation"),
            ("con語.md", "con_.md"),
        ] {
            assert_eq!(ascii_fallback_file_name(name, "conversation"), expected);
        }
    }

    #[test]
    fn reserved_windows_device_names_are_renamed() {
        for (title, expected) in [
            ("CON", "con_"),
            ("nul", "nul_"),
            ("Com1", "com1_"),
            ("LPT9", "lpt9_"),
            ("com¹", "com¹_"),
            ("aux.notes", "aux_.notes"),
            ("console", "console"),
            ("com10", "com10"),
        ] {
            assert_eq!(stem(title), expected);
        }
        assert_eq!(portable_file_name("con.py"), "con_.py");
        assert_eq!(portable_file_name("NUL.tar.gz"), "NUL_.tar.gz");
        assert_eq!(portable_file_name("main.py"), "main.py");
    }

    #[test]
    fn long_names_are_cut_on_character_boundaries() {
        assert_eq!(stem(&"a".repeat(500)).len(), MAX_EXPORT_STEM_CHARS);
        assert_eq!(
            stem(&"é".repeat(500)).chars().count(),
            MAX_EXPORT_STEM_CHARS
        );
        // Wider characters reach the byte limit before the character limit.
        for wide in ["語", "🦀"] {
            let len = stem(&wide.repeat(500)).len();
            assert!((MAX_FILE_NAME_BYTES - 3..=MAX_FILE_NAME_BYTES).contains(&len));
            // The longest numbered export must still fit in an eCryptfs folder.
            assert!(len + " (9999).json".len() <= 143);
        }

        let long = portable_file_name(&format!("{}.html", "é".repeat(300)));
        assert!(long.len() <= MAX_FILE_NAME_BYTES);
        assert!(long.ends_with("é.html"));
        let no_extension = portable_file_name(&format!("a.{}", "b".repeat(300)));
        assert_eq!(no_extension.len(), MAX_FILE_NAME_BYTES);
        assert_eq!(portable_file_name(&long), long, "must be idempotent");
    }
}
