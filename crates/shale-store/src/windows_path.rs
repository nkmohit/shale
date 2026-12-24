//! Conversion between ordinary and extended-length ("verbatim") Windows paths.
//!
//! `std::fs::canonicalize` always returns `\\?\C:\...` or `\\?\UNC\server\...` on
//! Windows. That form is right for file access and containment checks, but many
//! programs reject it and users do not recognize it, so it is neither stored nor
//! shown unless the path cannot be written without it.
//!
//! Everything here is string logic, so it behaves the same (and is tested) on every
//! platform. Canonical paths on other systems start with `/` and are left alone.

use std::borrow::Cow;
use std::path::Path;

const VERBATIM: &str = r"\\?\";
const VERBATIM_UNC: &str = r"\\?\UNC\";

/// Longest path, in UTF-16 units, that programs without long path support accept
/// (`MAX_PATH` without its terminating NUL).
const MAX_ORDINARY_PATH: usize = 259;

/// Removes the `\\?\` prefix of a drive or network path, even if the result is too
/// long or otherwise unusable for opening the file. Use it for labels and comparisons
/// only, and [`simplify_windows_path`] for paths that will be opened.
#[must_use]
pub fn strip_verbatim_prefix(path: &str) -> Cow<'_, str> {
    if let Some(share) = path.strip_prefix(VERBATIM_UNC) {
        return Cow::Owned(format!(r"\\{share}"));
    }
    match path.strip_prefix(VERBATIM) {
        Some(rest) if is_drive_path(rest) => Cow::Borrowed(rest),
        _ => Cow::Borrowed(path),
    }
}

/// Returns `path` without its `\\?\` prefix, or unchanged if the shorter form would
/// not name the same file: it is too long, or has a part that Windows would rewrite
/// or reject (such as `notes.` or `NUL`).
#[must_use]
pub fn simplify_windows_path(path: &str) -> Cow<'_, str> {
    let (parts, min_parts) = if let Some(share) = path.strip_prefix(VERBATIM_UNC) {
        // Without both a server and a share name there is no ordinary form.
        (share, 2)
    } else {
        match path.strip_prefix(VERBATIM) {
            // Skips the drive, as in `C:\`.
            Some(rest) if is_drive_path(rest) => (&rest[3..], 0),
            _ => return Cow::Borrowed(path),
        }
    };
    // A trailing separator, as in `C:\`, does not start another part.
    let parts = parts.strip_suffix('\\').unwrap_or(parts);
    let part_count = if parts.is_empty() {
        0
    } else {
        parts.split('\\').count()
    };
    let is_ordinary =
        part_count >= min_parts && (part_count == 0 || parts.split('\\').all(is_ordinary_name));

    let simple = strip_verbatim_prefix(path);
    if is_ordinary && simple.encode_utf16().count() <= MAX_ORDINARY_PATH {
        simple
    } else {
        Cow::Borrowed(path)
    }
}

/// Path of an indexed file for opening it: as short as [`simplify_windows_path`]
/// allows for the whole path, whichever form `root` was stored in.
pub(crate) fn indexed_file_path(root: &str, relative_path: &str) -> String {
    let verbatim_root = if root.starts_with(VERBATIM) {
        root.to_owned()
    } else if let Some(share) = root.strip_prefix(r"\\") {
        format!("{VERBATIM_UNC}{share}")
    } else if is_drive_path(root) {
        format!("{VERBATIM}{root}")
    } else {
        let joined = Path::new(root).join(relative_path);
        return joined.to_string_lossy().into_owned();
    };
    // Windows does not normalize verbatim paths, so `/` must not remain in them.
    let joined = format!(
        r"{}\{}",
        verbatim_root.trim_end_matches('\\'),
        relative_path.replace('/', r"\")
    );
    simplify_windows_path(&joined).into_owned()
}

fn is_drive_path(path: &str) -> bool {
    matches!(path.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
}

/// Whether Windows takes `name` literally in a path without the `\\?\` prefix.
fn is_ordinary_name(name: &str) -> bool {
    let has_invalid_char = name
        .chars()
        .any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '/' | '|' | '?' | '*'));
    // Trailing dots and spaces are dropped, which also covers `.` and `..`.
    if name.is_empty() || has_invalid_char || name.ends_with(['.', ' ']) {
        return false;
    }
    // Device names are reserved with any extension: `nul.txt` is the null device.
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let is_device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device));
    !is_device && !is_numbered_port(stem)
}

/// `COM1` to `COM9` and `LPT1` to `LPT9`. Windows also accepts superscript digits.
fn is_numbered_port(stem: &str) -> bool {
    let Some((name, digit)) = stem.split_at_checked(3) else {
        return false;
    };
    (name.eq_ignore_ascii_case("COM") || name.eq_ignore_ascii_case("LPT"))
        && matches!(
            digit,
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbatim_paths_are_simplified_when_the_result_names_the_same_file() {
        for (verbatim, simple) in [
            (r"\\?\C:\Users\me\Notes", r"C:\Users\me\Notes"),
            (r"\\?\C:\", r"C:\"),
            (r"\\?\UNC\server\share\Notes", r"\\server\share\Notes"),
            (r"\\?\UNC\server\share", r"\\server\share"),
            (r"\\?\D:\console\com10\Ünï", r"D:\console\com10\Ünï"),
        ] {
            assert_eq!(simplify_windows_path(verbatim), simple);
        }
    }

    #[test]
    fn other_paths_are_left_alone() {
        for path in [
            "/Users/me/Notes",
            r"C:\Users\me\Notes",
            r"\\server\share\Notes",
            "",
            // No drive letter or share to go back to.
            r"\\?\Volume{b75e2c83-0000-0000-0000-602f00000000}\Notes",
            r"\\?\UNC\server",
            // Windows would open another file, or none.
            r"\\?\C:\notes.",
            r"\\?\C:\notes \a.md",
            r"\\?\C:\..\a.md",
            r"\\?\C:\a/b",
            r"\\?\C:\NUL",
            r"\\?\C:\docs\aux.md",
            r"\\?\C:\docs\com1.txt",
            r"\\?\UNC\server\share\lpt9",
        ] {
            assert_eq!(simplify_windows_path(path), path);
        }
    }

    #[test]
    fn long_paths_keep_the_prefix_but_labels_do_not() {
        let longest = format!(r"C:\{}", "é".repeat(256));
        let verbatim = format!(r"\\?\{longest}");
        assert_eq!(simplify_windows_path(&verbatim), longest);

        let too_long = format!("{verbatim}é");
        assert_eq!(simplify_windows_path(&too_long), too_long);
        assert_eq!(strip_verbatim_prefix(&too_long), format!("{longest}é"));
    }

    #[test]
    fn indexed_files_are_reachable_from_either_stored_form() {
        for root in [r"C:\Notes", r"\\?\C:\Notes"] {
            assert_eq!(indexed_file_path(root, "a/b.md"), r"C:\Notes\a\b.md");
            // Not an ordinary name, or too long: only the long form opens these.
            assert_eq!(indexed_file_path(root, "a./b.md"), r"\\?\C:\Notes\a.\b.md");
            let long_name = format!("{}.md", "x".repeat(252));
            assert_eq!(
                indexed_file_path(root, &long_name),
                format!(r"\\?\C:\Notes\{long_name}")
            );
        }
        for root in [r"\\server\share", r"\\?\UNC\server\share"] {
            assert_eq!(indexed_file_path(root, "b.md"), r"\\server\share\b.md");
        }
        assert_eq!(indexed_file_path(r"C:\", "b.md"), r"C:\b.md");
        #[cfg(unix)]
        assert_eq!(indexed_file_path("/notes", "a/b.md"), "/notes/a/b.md");
    }
}
