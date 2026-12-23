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
/// Common file systems allow 255 bytes or UTF-16 units per name. Staying well below
/// that leaves room for a ` (2)` suffix and for a reasonably deep folder.
const MAX_FILE_NAME_BYTES: usize = 180;

/// Longest text after the last dot, in bytes, that is still kept as an extension
/// when a name has to be shortened.
const MAX_EXTENSION_BYTES: usize = 16;

/// Returns `true` if `ch` may appear in a file name on Windows, macOS, and Linux.
///
/// Also rejects invisible bidirectional formatting characters. They are legal, but
/// they can make `report<RLO>fdp.exe` read as `reportexe.pdf`.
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
        )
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
        .map_or(stem.len(), |(index, _)| index)
        .min(MAX_FILE_NAME_BYTES);
    // A leading dot would hide the file, and Windows drops trailing dots.
    let stem = truncate_to_bytes(&stem, limit).trim_matches(['-', '.']);
    (!stem.is_empty()).then(|| avoid_reserved_device_name(stem))
}

/// Shortens a sanitized `stem.ext` name to a safe length, keeping its extension, and
/// renames Windows device names such as `con.py`.
pub(crate) fn portable_file_name(name: &str) -> String {
    let name = avoid_reserved_device_name(name);
    if name.len() <= MAX_FILE_NAME_BYTES {
        return name;
    }
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if name.len() - dot <= MAX_EXTENSION_BYTES => name.split_at(dot),
        _ => (name.as_str(), ""),
    };
    let stem = truncate_to_bytes(stem, MAX_FILE_NAME_BYTES - extension.len());
    format!("{}{extension}", stem.trim_end_matches(['-', '.']))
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
        assert_eq!(stem(&"語".repeat(500)).chars().count(), 60);
        // Four-byte characters reach the byte limit before the character limit.
        assert_eq!(stem(&"🦀".repeat(500)).len(), MAX_FILE_NAME_BYTES);

        let long = portable_file_name(&format!("{}.html", "é".repeat(300)));
        assert!(long.len() <= MAX_FILE_NAME_BYTES);
        assert!(long.ends_with("é.html"));
        let no_extension = portable_file_name(&format!("a.{}", "b".repeat(300)));
        assert_eq!(no_extension.len(), MAX_FILE_NAME_BYTES);
        assert_eq!(portable_file_name(&long), long, "must be idempotent");
    }
}
