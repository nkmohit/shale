//! Source checks that keep user-facing text in the message catalogs.
//!
//! These run with the ordinary unit tests, so CI needs no extra tool. They read
//! the crate's own sources from disk, which only test code may do.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Calls whose string argument is shown to the user or read by a screen reader.
const TEXT_SINKS: &[&str] = &[
    ".child(",
    ".label(",
    ".tooltip(",
    ".tooltip_with_action(",
    ".aria_label(",
    ".accessibility_label(",
    ".placeholder(",
    "text_tooltip(",
];

/// Literals that are the same in every language.
const UNTRANSLATED: &[&str] = &["Shale", "v0.1.0"];

/// Hard-coded literals that are still allowed in views that have not been moved to
/// the catalogs. A view that is not listed must have none.
///
/// Only ever lower these numbers: move new text to `locales/en.ftl` instead.
const REMAINING_LITERALS: &[(&str, usize)] = &[
    ("arena.rs", 32),
    ("artifact_pane.rs", 19),
    ("composer.rs", 35),
    ("inspector.rs", 27),
    ("mod.rs", 26),
    ("overlays.rs", 35),
    ("quick_ask.rs", 15),
    ("rich_blocks.rs", 7),
    ("settings.rs", 155),
    ("thread.rs", 46),
    ("toast.rs", 3),
];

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

/// Reads a source file without its comment lines and trailing test module.
fn production_code(path: &Path) -> String {
    let source = std::fs::read_to_string(path).expect("read source file");
    source
        .lines()
        .take_while(|line| *line != "#[cfg(test)]")
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Contents of the string literal at the start of `code`, looking through
/// `format!(`. Escapes are left as written, which is enough for these checks.
fn leading_literal(code: &str) -> Option<&str> {
    let code = code.trim_start();
    let code = code.strip_prefix("format!(").unwrap_or(code).trim_start();
    let body = code.strip_prefix('"')?;
    let mut escaped = false;
    let end = body.find(|c| {
        let closes = c == '"' && !escaped;
        escaped = c == '\\' && !escaped;
        closes
    })?;
    Some(&body[..end])
}

/// Whether `literal` holds a word once its `{…}` format arguments are removed.
fn is_prose(literal: &str) -> bool {
    let mut depth = 0_usize;
    let mut run = 0;
    for c in literal.chars() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && c.is_alphabetic() {
            run += 1;
            // A single letter is a unit such as `{n}s`, not a word.
            if run == 2 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

fn hard_coded_text(code: &str) -> Vec<&str> {
    let mut found = Vec::new();
    for sink in TEXT_SINKS {
        for (at, _) in code.match_indices(sink) {
            if let Some(literal) = leading_literal(&code[at + sink.len()..])
                && is_prose(literal)
                && !UNTRANSLATED.contains(&literal)
            {
                found.push(literal);
            }
        }
    }
    found
}

#[test]
fn literal_detection_sees_text_and_ignores_values() {
    let code = r#"
        div().child("Hello")
            .label(
                format!("{count} items"),
            )
            .child("Shale").child("·").child(format!("{px}px")).child(l.t("new-chat"))
            .aria_label("a \"quoted\" name")
    "#;
    assert_eq!(
        hard_coded_text(code),
        ["Hello", "{px}px", "{count} items", r#"a \"quoted\" name"#]
    );
}

#[test]
fn views_do_not_gain_hard_coded_text() {
    let views = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views");
    let allowed: BTreeMap<&str, usize> = REMAINING_LITERALS.iter().copied().collect();
    let mut files = Vec::new();
    rust_files(&views, &mut files);
    assert!(files.len() >= 10, "views were not found in {views:?}");
    files.sort();

    let mut failures = Vec::new();
    for path in files {
        let name = path
            .strip_prefix(&views)
            .expect("file is inside views")
            .to_string_lossy()
            .replace('\\', "/");
        let code = production_code(&path);
        let found = hard_coded_text(&code);
        let limit = allowed.get(name.as_str()).copied().unwrap_or(0);
        if found.len() > limit {
            failures.push(format!(
                "{name}: {} hard-coded literals, at most {limit} allowed: {found:#?}",
                found.len()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "user-facing text belongs in locales/en.ftl (see docs/LOCALIZATION.md)\n{}",
        failures.join("\n")
    );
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
