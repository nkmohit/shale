//! What the user allowed when a dialog returned a file to save to.
//!
//! A dialog's answer is about the file that existed at that moment. The write comes later, and
//! until then another Shale window or another program can put a different file there.

use std::path::{Component, Path};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// Returns `true` if `path` is a file or folder that a sandboxed app reaches through the
/// XDG document portal, such as `/run/user/1000/doc/1a2b3c/notes.md`.
///
/// A Flatpak gets such a path from a file dialog. Its last part is the real name, but the
/// folders are not the real ones, so they mean nothing to the user. If the user chose a file,
/// only that name reaches the host. The portal accepts any other name next to it as a
/// temporary file, and deletes it later.
#[must_use]
pub fn is_portal_document(path: &Path) -> bool {
    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir) {
        return false;
    }
    let mut next = || parts.next().and_then(|part| part.as_os_str().to_str());
    if next() != Some("run") {
        return false;
    }
    let is_portal_mount = match next() {
        Some("flatpak") => next() == Some("doc"),
        Some("user") => {
            next().is_some_and(|uid| uid.bytes().all(|b| b.is_ascii_digit()))
                && next() == Some("doc")
        }
        _ => false,
    };
    // The ID of the document and the name of the file.
    is_portal_mount && next().is_some() && next().is_some()
}

/// Identifies the exact file that existed at a path when Shale looked.
///
/// Two equal values mean that nobody has replaced or changed the file in between.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    /// The volume and the number of the file on it. `None` if the system does not report them.
    pub file_id: Option<(u64, u64)>,
    pub size: u64,
    /// Time of the last change to the contents.
    pub modified: Option<SystemTime>,
}

/// What a save may do if a file already exists at the chosen path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SavePermission {
    /// The user agreed to no replacement, because the name was free or because Shale does not
    /// know. The save may only create a new file.
    #[default]
    CreateOnly,
    /// The user agreed to replace this one file. Any other file at the path is kept.
    Replace(FileIdentity),
    /// The user wants to keep an existing file and save under the next free name.
    KeepBoth,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_documents_are_told_apart_from_ordinary_paths() {
        for path in [
            "/run/user/1000/doc/1a2b3c/notes.md",
            "/run/flatpak/doc/1a2b3c/folder/notes.md",
        ] {
            assert!(is_portal_document(Path::new(path)), "{path}");
        }
        for path in [
            "/home/ada/Downloads/notes.md",
            "/run/user/1000/notes.md",
            "/run/user/1000/doc",
            "/run/user/1000/doc/1a2b3c",
            "/run/user/ada/doc/1a2b3c/notes.md",
            "/tmp/run/user/1000/doc/1a2b3c/notes.md",
            "run/user/1000/doc/1a2b3c/notes.md",
            "",
        ] {
            assert!(!is_portal_document(Path::new(path)), "{path}");
        }
    }
}
