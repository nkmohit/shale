//! Source checks that keep the message keys in the code and in `en.ftl` the same.
//!
//! These run with the ordinary unit tests, so CI needs no extra tool. They read
//! the crate's own sources from disk, which only test code may do.

use std::path::{Path, PathBuf};

#[expect(clippy::disallowed_methods, reason = "a test may read the sources")]
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read source directory") {
        let path = entry.expect("read directory entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Reads a source file without its comment lines and trailing test modules.
#[expect(clippy::disallowed_methods, reason = "a test may read the sources")]
fn production_code(path: &Path) -> String {
    let source = std::fs::read_to_string(path).expect("read source file");
    let lines: Vec<&str> = source.lines().collect();
    // `mod tests;` declares a file and can stand anywhere, so only a block ends the code.
    let end = lines
        .windows(2)
        .position(|pair| {
            pair[0] == "#[cfg(test)]" && pair[1].starts_with("mod ") && pair[1].ends_with('{')
        })
        .unwrap_or(lines.len());
    lines[..end]
        .iter()
        .copied()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Contents of the string literal at the start of `code`. Keys contain no escapes.
fn leading_literal(code: &str) -> Option<&str> {
    let (literal, _) = code.trim_start().strip_prefix('"')?.split_once('"')?;
    Some(literal)
}

#[test]
fn every_key_used_in_code_exists_in_english() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let english = super::catalog(shale_core::UiLocale::En);
    let mut used = 0;
    for path in files {
        // This directory holds the lookup itself and deliberately unknown keys.
        if path.starts_with(src.join("i18n")) {
            continue;
        }
        let code = production_code(&path);
        for call in [".t(", ".t_with(", "message_key("] {
            for (at, _) in code.match_indices(call) {
                let Some(key) = leading_literal(&code[at + call.len()..]) else {
                    continue;
                };
                used += 1;
                assert!(
                    english.has_message(key),
                    "{}: message {key:?} is missing from locales/en.ftl",
                    path.display()
                );
            }
        }
    }
    assert!(used > 100, "only {used} message lookups were found");
}

/// Keys also reach the lookup through tables such as `SettingsTab::message_key`,
/// where a misspelled key shows up here as the correct one being unused.
#[test]
fn every_english_key_is_used_in_code() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let code: String = files.iter().map(|path| production_code(path)).collect();
    let unused: Vec<&str> = super::catalog_source(shale_core::UiLocale::En)
        .lines()
        .filter(|line| line.starts_with(|c: char| c.is_ascii_lowercase()))
        .filter_map(|line| line.split_once(" =").map(|(key, _)| key))
        .filter(|key| !code.contains(&format!("\"{key}\"")))
        .collect();
    assert!(unused.is_empty(), "unused messages: {unused:?}");
}

fn contains_word_ci(text: &str, word: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let needle = word.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(rel) = lower[from..].find(&needle) {
        let start = from + rel;
        let end = start + needle.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

/// Extracts double-quoted string literals from a Rust snippet, skipping escapes and char literals.
fn double_quoted_literals(code: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\\')
                && let Some(rel) = bytes[i + 2..].iter().position(|&b| b == b'\'')
            {
                i += 2 + rel + 1;
                continue;
            }
            if bytes.get(i + 2) == Some(&b'\'') {
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'"' {
            let start = i + 1;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    out.push(&code[start..i]);
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

fn is_identifier_like(value: &str) -> bool {
    !value.is_empty()
        && !value.contains(' ')
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b':' | b'.' | b'{' | b'}')
        })
}

fn is_diagnostic_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with(".expect(")
        || trimmed.starts_with("assert")
        || trimmed.starts_with("debug_assert")
        || trimmed.starts_with("panic!")
        || trimmed.starts_with("tracing::")
        || trimmed.starts_with("#[")
}

#[test]
fn catalogs_follow_canonical_terminology_and_ellipsis_rules() {
    let english = super::catalog_source(shale_core::UiLocale::En);
    let banned_en_words = [
        "thread",
        "threads",
        "conversation",
        "conversations",
        "persona",
        "personas",
        "fork",
        "forks",
        "forked",
        "forking",
    ];
    let banned_en_phrases = [
        "New Chat",
        "Open in New Window",
        "Apply Zed Theme",
        "Reduced Motion",
        "Always-Visible Focus Rings",
        "Typography & Reading",
        "UI Zoom",
        "MCP Servers",
        "Usage & Cost",
        "Keybindings",
        "Search conversations",
    ];
    for line in english.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(" = ") else {
            continue;
        };
        for word in banned_en_words {
            assert!(
                !contains_word_ci(value, word),
                "en.ftl key {key:?} uses non-canonical word {word:?}: {value:?}"
            );
        }
        for phrase in banned_en_phrases {
            assert!(
                !value.contains(phrase),
                "en.ftl key {key:?} uses non-canonical label {phrase:?}: {value:?}"
            );
        }
    }

    for &locale in shale_core::UiLocale::ALL {
        let source = super::catalog_source(locale);
        for line in source.lines() {
            if line.trim_start().starts_with('#') {
                continue;
            }
            assert!(
                !line.contains("..."),
                "{} must use Unicode ellipsis '…' instead of '...': {line:?}",
                locale.tag()
            );
            assert!(
                !line.contains("Search conversations"),
                "{} references stale palette label 'Search conversations': {line:?}",
                locale.tag()
            );
        }
    }

    let ja = super::catalog_source(shale_core::UiLocale::Ja);
    for stale in ["会話", "スレッド"] {
        assert!(
            !ja.contains(stale),
            "ja.ftl must use チャット instead of {stale}"
        );
    }
    let es = super::catalog_source(shale_core::UiLocale::Es);
    for stale in ["conversación", "conversaciones", "hilo", "hilos"] {
        assert!(
            !contains_word_ci(es, stale),
            "es.ftl must use chat instead of {stale}"
        );
    }
    let de = super::catalog_source(shale_core::UiLocale::De);
    for stale in ["Unterhaltung", "Unterhaltungen"] {
        assert!(
            !contains_word_ci(de, stale),
            "de.ftl must use Chat instead of {stale}"
        );
    }
}

#[test]
fn settings_tab_labels_match_english_catalog_and_page_headings() {
    use crate::i18n::Translate as _;
    use crate::state::SettingsTab;

    for tab in SettingsTab::ALL {
        assert_eq!(
            tab.label(),
            shale_core::UiLocale::En.t(tab.message_key()).as_ref(),
            "SettingsTab::{tab:?} label must match en.ftl key {:?}",
            tab.message_key()
        );
    }

    let settings_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views/settings");
    let mut files = Vec::new();
    rust_files(&settings_dir, &mut files);
    let source: String = files.iter().map(|path| production_code(path)).collect();
    for heading in [
        "\"Presets\"",
        "\"Prompts\"",
        "\"Keyboard shortcuts\"",
        "\"MCP servers\"",
        "\"Usage & cost\"",
        "\"Data\"",
    ] {
        assert!(
            source.contains(heading),
            "expected canonical Settings page heading {heading} in views/settings/"
        );
    }
    for stale in [
        "\"Assistant Presets\"",
        "\"Prompt Library\"",
        "\"Keybindings\"",
        "\"Data & Portability\"",
        "\"Data and Portability\"",
        "\"MCP Servers\"",
        "\"Usage & Cost\"",
    ] {
        assert!(
            !source.contains(stale),
            "stale Settings heading {stale} found in views/settings/"
        );
    }
}

#[test]
fn views_avoid_non_canonical_terms_and_ascii_ellipsis() {
    let views_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views");
    let mut files = Vec::new();
    rust_files(&views_dir, &mut files);
    let banned_words = [
        "thread",
        "threads",
        "conversation",
        "conversations",
        "persona",
        "personas",
    ];
    let banned_phrases = [
        "New Chat",
        "Open in New Window",
        "Export Active Thread",
        "Nothing to Compact",
        "Nothing to Title",
        "Lowest Cost",
        "Selected Winner",
        "Reset Built-ins",
        "Restore Built-ins",
        "Reset to Preset",
        "Save as New Preset",
        "Create Custom Preset",
        "Create Prompt Template",
        "Add MCP Server",
        "Add Server",
        "Save Changes",
        "Keyboard Shortcuts",
        "Edit & Branch",
        "Export Markdown",
    ];
    for path in files {
        if path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().ends_with("_tests.rs") || n == "tests.rs")
        {
            continue;
        }
        let code = production_code(&path);
        for line in code.lines() {
            if is_diagnostic_line(line) {
                continue;
            }
            for lit in double_quoted_literals(line) {
                if is_identifier_like(lit) {
                    continue;
                }
                if lit.contains("...") && !lit.contains("default=...") {
                    panic!(
                        "{}: literal uses ASCII '...' instead of '…': {lit:?}",
                        path.display()
                    );
                }
                for word in banned_words {
                    assert!(
                        !contains_word_ci(lit, word),
                        "{}: literal uses non-canonical word {word:?}: {lit:?}",
                        path.display()
                    );
                }
                for phrase in banned_phrases {
                    assert!(
                        !lit.contains(phrase),
                        "{}: literal uses non-canonical phrase {phrase:?}: {lit:?}",
                        path.display()
                    );
                }
            }
        }
    }
}
