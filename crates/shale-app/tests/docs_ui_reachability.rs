//! Regression check ensuring documented user workflows in README.md,
//! docs/MIGRATION.md, and docs/KNOWLEDGE.md correspond to real UI entry points
//! in `crates/shale-ui` and command handlers in `crates/shale-app`, and that
//! every `crates/**` path cited by the project's Markdown docs exists.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("shale-app must live under <workspace>/crates/shale-app")
        .to_path_buf()
}

fn read_text(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()))
}

/// Returns the source of the view `name`: `<name>.rs`, all Rust files below the folder `<name>/`, or both.
fn read_view_sources(root: &Path, name: &str) -> String {
    let views = root.join("crates/shale-ui/src/views");
    let mut files = Vec::new();
    let single_file = views.join(name).with_extension("rs");
    if single_file.is_file() {
        files.push(single_file);
    }
    let mut folders = vec![views.join(name)];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries {
            let path = entry.expect("readable directory entry").path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    assert!(!files.is_empty(), "no source files for the view `{name}`");
    files.sort();
    files.iter().map(|file| read_text(file)).collect()
}

#[test]
fn documented_importers_and_knowledge_have_ui_and_engine_wiring() {
    let root = workspace_root();

    let readme = read_text(&root.join("README.md"));
    let migration = read_text(&root.join("docs/MIGRATION.md"));
    let knowledge = read_text(&root.join("docs/KNOWLEDGE.md"));

    // Screenshot harness provenance must be explicitly disclosed in README.md.
    assert!(
        readme.contains("render_screenshots") && readme.contains("demo_showcase_state()"),
        "README.md must disclose that gallery screenshots are rendered by render_screenshots from demo_showcase_state()"
    );

    // Removed hardcoded ChatGPT-only UI button claims must not reappear.
    assert!(
        !migration.contains("Import conversations.json"),
        "docs/MIGRATION.md must not reference the removed hardcoded 'Import conversations.json' button"
    );
    assert!(
        !migration.contains("AppCommand::ImportChatGpt"),
        "docs/MIGRATION.md should document Universal Chat Import (AppCommand::ImportAuto), not legacy ImportChatGpt"
    );

    // Core UI workflows must be documented in MIGRATION.md and KNOWLEDGE.md.
    for needle in [
        "Universal Chat Import (8 Formats)",
        "Import External IDE / App Config",
        "Local Knowledge Base (RAG)",
    ] {
        assert!(
            migration.contains(needle),
            "docs/MIGRATION.md missing documented UI workflow: {needle}"
        );
    }

    for needle in [
        "Settings → Data",
        "Add folder",
        "Reindex",
        "LOCAL KNOWLEDGE",
    ] {
        assert!(
            knowledge.contains(needle),
            "docs/KNOWLEDGE.md missing documented UI control: {needle}"
        );
    }

    // Verify the corresponding UI entry points exist in shale-ui.
    let settings_rs = read_view_sources(&root, "settings");
    let inspector_rs = read_view_sources(&root, "inspector");
    let composer_rs = read_view_sources(&root, "composer");
    let empty_state_rs = read_view_sources(&root, "empty_state");

    for id in [
        "settings-knowledge-card",
        "settings-knowledge-add-btn",
        "settings-universal-import-card",
        "settings-import-auto-btn",
        "settings-external-config-card",
        "settings-import-config-btn",
        "settings-mcp-import-claude-btn",
        "settings-mcp-import-cursor-btn",
        "settings-mcp-import-vscode-btn",
        "settings-mcp-import-zed-btn",
    ] {
        assert!(
            settings_rs.contains(id),
            "expected UI control `{id}` in the sources of the settings view"
        );
    }

    assert!(
        inspector_rs.contains("inspector-knowledge-reindex-"),
        "expected Inspector knowledge controls in the sources of the inspector view"
    );
    assert!(
        composer_rs.contains("composer-knowledge-toggle"),
        "expected Composer RAG toggle in the sources of the composer view"
    );
    assert!(
        empty_state_rs.contains("empty-card-import"),
        "expected Empty State import quick card in the sources of the empty_state view"
    );

    // Verify shale-app engine handles all corresponding AppCommand variants.
    let engine_dispatch_rs = read_text(&root.join("crates/shale-app/src/engine/dispatch.rs"));
    for cmd in [
        "AppCommand::ImportAuto",
        "AppCommand::ImportExternalConfig",
        "AppCommand::ImportDefaultExternalConfig",
        "AppCommand::AddKnowledgeFolder",
        "AppCommand::RemoveKnowledgeFolder",
        "AppCommand::ToggleKnowledgeFolder",
        "AppCommand::ReindexKnowledgeFolder",
        "AppCommand::CancelKnowledgeIndex",
    ] {
        assert!(
            engine_dispatch_rs.contains(cmd),
            "expected engine handler for `{cmd}` in crates/shale-app/src/engine/dispatch.rs"
        );
    }
}

/// Returns every workspace path starting with `crates/` that `text` mentions.
///
/// Relative links such as `../crates/shale-app` count. Longer names or URLs that
/// merely contain `crates/`, such as `https://crates.io/crates/serde`, do not.
/// Line suffixes (`mod.rs:12-48`) are dropped, and a glob or placeholder
/// (`crates/shale-ui/src/*.rs`) is reduced to its parent directory.
fn referenced_crate_paths(text: &str) -> Vec<&str> {
    const PREFIX: &str = "crates/";

    text.match_indices(PREFIX)
        .filter_map(|(start, _)| {
            let before = text[..start].trim_end_matches("../");
            let continues_longer_path = before
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'));
            if continues_longer_path {
                return None;
            }

            let rest = &text[start..];
            let len = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.')))
                .unwrap_or(rest.len());
            let path = &rest[..len];
            if rest[len..].starts_with(['*', '{', '<']) {
                let parent_end = path.rfind('/').map_or(len, |slash| slash + 1);
                return Some(&path[..parent_end]);
            }
            // A trailing dot is sentence punctuation, not part of the path.
            Some(path.trim_end_matches('.'))
        })
        .collect()
}

#[test]
fn crate_path_extraction_handles_links_suffixes_and_globs() {
    let text = "See [`crates/a/src/lib.rs`](../crates/a/src/lib.rs), crates/b/src/. \
                [1] crates/c/src/mod.rs:12-48 and crates/d/src/*.rs or crates/e/{x,y}.rs, \
                not https://crates.io/crates/serde or my-crates/f.";
    assert_eq!(
        referenced_crate_paths(text),
        [
            "crates/a/src/lib.rs",
            "crates/a/src/lib.rs",
            "crates/b/src/",
            "crates/c/src/mod.rs",
            "crates/d/src/",
            "crates/e/",
        ]
    );
}

#[test]
fn documented_crate_paths_exist() {
    let root = workspace_root();

    // Root and `docs/` Markdown is discovered so that new guides are covered.
    let mut docs = vec![root.join("fuzz/README.md")];
    for dir in [root.clone(), root.join("docs")] {
        let entries = fs::read_dir(&dir)
            .unwrap_or_else(|err| panic!("failed to list {}: {err}", dir.display()));
        for entry in entries {
            let path = entry.expect("readable directory entry").path();
            if path.extension().is_some_and(|ext| ext == "md") {
                docs.push(path);
            }
        }
    }
    docs.sort();

    let mut checked = 0usize;
    let mut missing = Vec::new();
    for doc in &docs {
        for (index, line) in read_text(doc).lines().enumerate() {
            for path in referenced_crate_paths(line) {
                checked += 1;
                if !root.join(path).exists() {
                    let doc = doc.strip_prefix(&root).unwrap_or(doc);
                    missing.push(format!("{}:{}: {path}", doc.display(), index + 1));
                }
            }
        }
    }

    assert!(checked > 0, "expected the docs to reference crates/ paths");
    assert!(
        missing.is_empty(),
        "docs reference crates/ paths that do not exist:\n{}",
        missing.join("\n")
    );
}
