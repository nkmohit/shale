//! Regression check ensuring documented user workflows in README.md,
//! docs/MIGRATION.md, and docs/KNOWLEDGE.md correspond to real UI entry points
//! in `crates/shale-ui` and command handlers in `crates/shale-app`.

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
    let settings_data_rs = read_text(&root.join("crates/shale-ui/src/views/settings/data.rs"));
    let settings_mcp_rs = read_text(&root.join("crates/shale-ui/src/views/settings/mcp.rs"));
    let inspector_rs = read_text(&root.join("crates/shale-ui/src/views/inspector.rs"));
    let composer_rs = read_text(&root.join("crates/shale-ui/src/views/composer.rs"));
    let empty_state_rs = read_text(&root.join("crates/shale-ui/src/views/empty_state.rs"));

    for id in [
        "settings-knowledge-card",
        "settings-knowledge-add-btn",
        "settings-universal-import-card",
        "settings-import-auto-btn",
        "settings-external-config-card",
        "settings-import-config-btn",
    ] {
        assert!(
            settings_data_rs.contains(id),
            "expected UI control `{id}` in crates/shale-ui/src/views/settings/data.rs"
        );
    }

    for id in [
        "settings-mcp-import-claude-btn",
        "settings-mcp-import-cursor-btn",
        "settings-mcp-import-vscode-btn",
        "settings-mcp-import-zed-btn",
    ] {
        assert!(
            settings_mcp_rs.contains(id),
            "expected UI control `{id}` in crates/shale-ui/src/views/settings/mcp.rs"
        );
    }

    assert!(
        inspector_rs.contains("inspector-knowledge-reindex-"),
        "expected Inspector knowledge controls in crates/shale-ui/src/views/inspector.rs"
    );
    assert!(
        composer_rs.contains("composer-knowledge-toggle"),
        "expected Composer RAG toggle in crates/shale-ui/src/views/composer.rs"
    );
    assert!(
        empty_state_rs.contains("empty-card-import"),
        "expected Empty State import quick card in crates/shale-ui/src/views/empty_state.rs"
    );

    // Verify shale-app engine handles all corresponding AppCommand variants.
    let engine_rs = read_text(&root.join("crates/shale-app/src/engine.rs"));
    for cmd in [
        "AppCommand::ImportAuto",
        "AppCommand::ImportExternalConfig",
        "AppCommand::AddKnowledgeFolder",
        "AppCommand::RemoveKnowledgeFolder",
        "AppCommand::ToggleKnowledgeFolder",
        "AppCommand::ReindexKnowledgeFolder",
    ] {
        assert!(
            engine_rs.contains(cmd),
            "expected engine handler for `{cmd}` in crates/shale-app/src/engine.rs"
        );
    }
}
