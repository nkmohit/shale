//! Optional user-authored `keymap.json` loader for in-app keyboard shortcut overrides.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use shale_core::shortcut::{KeymapOverrideBlock, sanitize_keymap_overrides};

/// Upper bound on `keymap.json` size read from disk so a corrupted file cannot stall startup.
pub const MAX_KEYMAP_FILE_BYTES: u64 = 256 * 1024;

/// Result of reading an optional `keymap.json` file alongside the database.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LoadedKeymapFile {
    /// Sanitized override blocks ready to apply under `AppPreferences::keybindings`.
    pub blocks: Vec<KeymapOverrideBlock>,
    /// Human-readable warning when `keymap.json` exists but could not be loaded or parsed.
    pub warning: Option<String>,
}

/// Returns the expected `keymap.json` path adjacent to `db_path`, if `db_path` has a parent folder.
#[must_use]
pub fn keymap_path_for_db(db_path: &Path) -> Option<PathBuf> {
    db_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join("keymap.json"))
}

/// Loads and sanitizes an optional `keymap.json` file without failing startup or panicking.
#[must_use]
pub fn load_keymap_file(path: &Path) -> LoadedKeymapFile {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return LoadedKeymapFile::default(),
        Err(err) => {
            return LoadedKeymapFile {
                blocks: Vec::new(),
                warning: Some(format!(
                    "Could not read keymap.json: {err}. Using defaults."
                )),
            };
        }
    };

    let mut raw = Vec::new();
    if let Err(err) = file
        .take(MAX_KEYMAP_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
    {
        return LoadedKeymapFile {
            blocks: Vec::new(),
            warning: Some(format!(
                "Could not read keymap.json: {err}. Using defaults."
            )),
        };
    }
    if raw.len() as u64 > MAX_KEYMAP_FILE_BYTES {
        return LoadedKeymapFile {
            blocks: Vec::new(),
            warning: Some(format!(
                "keymap.json exceeds the {} KiB limit and was ignored.",
                MAX_KEYMAP_FILE_BYTES / 1024
            )),
        };
    }

    let text = match String::from_utf8(raw) {
        Ok(text) => text,
        Err(err) => {
            return LoadedKeymapFile {
                blocks: Vec::new(),
                warning: Some(format!(
                    "keymap.json is not valid UTF-8 ({err}). Using defaults."
                )),
            };
        }
    };

    let mut blocks: Vec<KeymapOverrideBlock> = match serde_json::from_str(&text) {
        Ok(blocks) => blocks,
        Err(err) => {
            return LoadedKeymapFile {
                blocks: Vec::new(),
                warning: Some(format!(
                    "Could not parse keymap.json ({err}). Using defaults."
                )),
            };
        }
    };
    sanitize_keymap_overrides(&mut blocks);
    LoadedKeymapFile {
        blocks,
        warning: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_keymap_file_returns_empty_without_warning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let loaded = load_keymap_file(&dir.path().join("keymap.json"));
        assert!(loaded.blocks.is_empty());
        assert!(loaded.warning.is_none());
    }

    #[test]
    fn valid_keymap_file_loads_and_sanitizes() {
        use shale_core::shortcut::KeymapBindingTarget;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("keymap.json");
        std::fs::write(
            &path,
            r#"[{ "context": " Shale ", "bindings": {
                " ctrl-alt-b ": " shale::ToggleSidebar ",
                "ctrl-n": null,
                "ctrl-i": ["zed::Unbind", " shale::ToggleInspector "]
            } }]"#,
        )
        .expect("write");
        let loaded = load_keymap_file(&path);
        assert!(loaded.warning.is_none());
        assert_eq!(loaded.blocks.len(), 1);
        assert_eq!(
            loaded.blocks[0].bindings.get("ctrl-alt-b"),
            Some(&KeymapBindingTarget::action("shale::ToggleSidebar"))
        );
        assert_eq!(
            loaded.blocks[0].bindings.get("ctrl-n"),
            Some(&KeymapBindingTarget::NoAction)
        );
        assert_eq!(
            loaded.blocks[0].bindings.get("ctrl-i"),
            Some(&KeymapBindingTarget::unbind("shale::ToggleInspector"))
        );
    }

    #[test]
    fn malformed_utf8_and_oversized_keymap_files_warn_instead_of_panicking() {
        let dir = tempfile::tempdir().expect("tempdir");

        let bad_json = dir.path().join("bad.json");
        std::fs::write(&bad_json, "{ not valid json").expect("write");
        let loaded = load_keymap_file(&bad_json);
        assert!(loaded.blocks.is_empty());
        assert!(
            loaded
                .warning
                .is_some_and(|w| w.contains("parse keymap.json"))
        );

        let bad_utf8 = dir.path().join("utf8.json");
        std::fs::write(&bad_utf8, [0xff, 0xfe]).expect("write");
        let loaded = load_keymap_file(&bad_utf8);
        assert!(loaded.blocks.is_empty());
        assert!(loaded.warning.is_some_and(|w| w.contains("UTF-8")));

        let huge = dir.path().join("huge.json");
        let bytes = vec![b' '; (MAX_KEYMAP_FILE_BYTES + 1) as usize];
        std::fs::write(&huge, bytes).expect("write");
        let loaded = load_keymap_file(&huge);
        assert!(loaded.blocks.is_empty());
        assert!(loaded.warning.is_some_and(|w| w.contains("limit")));
    }

    #[test]
    fn keymap_path_sits_next_to_database() {
        let path = keymap_path_for_db(Path::new("/tmp/shale-test/shale.db"));
        assert_eq!(path, Some(PathBuf::from("/tmp/shale-test/keymap.json")));
    }
}
