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
