use std::time::Instant;

use crate::diff::{ArtifactKind, compute_line_diff, parse_unified_diff};
use crate::ids::MessageId;
use crate::provider::ProviderKind;
use crate::tree::{Conversation, ConversationTree, Message};

use super::extract::{extract_tree_artifacts, has_versions_on_other_branches};
use super::filename::{neutralize_extension, sanitize_artifact_filename};
use super::format_line_quote;
use super::history::ArtifactHistory;

fn make_long_code(lines: usize, prefix: &str) -> String {
    (1..=lines)
        .map(|i| format!("let {prefix}_{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn push_user(tree: &mut ConversationTree, parent: Option<MessageId>, text: &str) -> MessageId {
    let conv_id = tree.conversation().id;
    tree.insert_message(Message::user(conv_id, parent, text))
        .expect("insert user message")
}

fn push_assistant(
    tree: &mut ConversationTree,
    parent: Option<MessageId>,
    text: impl Into<String>,
) -> MessageId {
    let conv_id = tree.conversation().id;
    tree.insert_message(Message::assistant(
        conv_id,
        parent,
        ProviderKind::Anthropic,
        "claude-sonnet-4-6",
        text,
        crate::tree::MessageStatus::Complete,
    ))
    .expect("insert assistant message")
}

#[test]
fn extractor_detects_named_substantial_and_diff_while_ignoring_short_snippets() {
    let mut tree = ConversationTree::new(Conversation::new("Artifacts"));
    let u1 = push_user(&mut tree, None, "Generate code");
    let long_rust = make_long_code(14, "val");
    let body = format!(
        "Short inline snippet:\n```rust\nlet x = 1;\nlet y = 2;\n```\n\n\
             Named file:\n```rust:crates/foo.rs\npub fn hi() -> i32 {{ 42 }}\n```\n\n\
             Substantial unnamed block:\n```rust\n{long_rust}\n```\n\n\
             Unified diff:\n```diff\n@@ -1,2 +1,2 @@\n-old\n+new\n ctx\n```\n"
    );
    push_assistant(&mut tree, Some(u1), body);

    let histories = extract_tree_artifacts(&tree);
    assert_eq!(
        histories.len(),
        3,
        "short 2-line unnamed snippet must be ignored"
    );
    assert_eq!(histories[0].filename.as_deref(), Some("crates/foo.rs"));
    assert_eq!(histories[0].kind, ArtifactKind::Code);
    assert_eq!(histories[1].filename, None);
    assert_eq!(histories[1].language.as_deref(), Some("rust"));
    assert_eq!(histories[1].revisions[0].line_count, 14);
    assert_eq!(histories[2].kind, ArtifactKind::Diff);
}

#[test]
fn multi_turn_revision_grouping_and_branch_isolation() {
    let mut tree = ConversationTree::new(Conversation::new("Branching Artifacts"));
    let u1 = push_user(&mut tree, None, "Write v1");
    let a1 = push_assistant(
        &mut tree,
        Some(u1),
        "```rust:src/lib.rs\npub fn alpha() -> i32 { 1 }\n```",
    );

    let u2 = push_user(&mut tree, Some(a1), "Update to v2");
    let a2 = push_assistant(
        &mut tree,
        Some(u2),
        "```rust:src/lib.rs\npub fn alpha() -> i32 { 2 }\n```",
    );

    let u3 = push_user(&mut tree, Some(a2), "Update to v3");
    let a3 = push_assistant(
        &mut tree,
        Some(u3),
        "```rust:src/lib.rs\npub fn alpha() -> i32 { 3 }\n```",
    );

    let main_branch = extract_tree_artifacts(&tree);
    assert_eq!(main_branch.len(), 1);
    assert_eq!(main_branch[0].version_count(), 3);
    assert_eq!(main_branch[0].revisions[0].version, 1);
    assert_eq!(main_branch[0].revisions[1].version, 2);
    assert_eq!(main_branch[0].revisions[2].version, 3);

    // Diff v2 -> v3
    let hunks = main_branch[0].hunks_for_revision(2, 3);
    assert_eq!(hunks.len(), 1);
    let sbs = main_branch[0].side_by_side_hunks_for_revision(2, 3);
    assert_eq!(sbs.len(), 1);
    assert_eq!(sbs[0].rows.len(), 1);

    // Create a sibling branch under u2 with a completely different revision!
    let a2_alt = push_assistant(
        &mut tree,
        Some(u2),
        "```rust:src/lib.rs\npub fn alpha() -> i32 { 99 }\n```",
    );
    // Active path now ends at a2_alt (v1 from a1 + v2 from a2_alt)
    let alt_branch = extract_tree_artifacts(&tree);
    assert_eq!(alt_branch.len(), 1);
    assert_eq!(alt_branch[0].version_count(), 2);
    assert!(alt_branch[0].revisions[1].content.contains("99"));

    // Switch back to original sibling branch via switch_sibling
    let switched = tree.switch_sibling(a2_alt, -1).expect("switch sibling");
    assert_eq!(switched, a3);
    let restored_branch = extract_tree_artifacts(&tree);
    assert_eq!(restored_branch.len(), 1);
    assert_eq!(restored_branch[0].version_count(), 3);
    assert!(restored_branch[0].revisions[2].content.contains("3"));
}

const CSV_PARSER: &str = "import csv\nimport sys\n\ndef parse(path):\n    rows = []\n    with open(path) as handle:\n        reader = csv.reader(handle)\n        for row in reader:\n            rows.append(row)\n    return rows\n\nif __name__ == '__main__':\n    print(parse(sys.argv[1]))";
const HTTP_ROUTE: &str = "import sys\nfrom flask import Flask, jsonify\n\napp = Flask(__name__)\n\n@app.route('/users')\ndef users():\n    found = query('users')\n    if not found:\n        return jsonify([]), 404\n    return jsonify(found)\n\nif __name__ == '__main__':\n    app.run(port=8080)";

fn fence(info: &str, code: &str) -> String {
    format!("```{info}\n{code}\n```\n")
}

/// Builds a branch with one user turn before every reply.
fn branch(replies: &[String]) -> ConversationTree {
    let mut tree = ConversationTree::new(Conversation::new("Unnamed"));
    let mut parent = None;
    for reply in replies {
        let user = push_user(&mut tree, parent, "Next");
        parent = Some(push_assistant(&mut tree, Some(user), reply.clone()));
    }
    tree
}

fn contents(history: &ArtifactHistory) -> Vec<&str> {
    history
        .revisions
        .iter()
        .map(|r| r.content.as_str())
        .collect()
}

#[test]
fn language_aliases_share_one_history() {
    let edited = CSV_PARSER.replace("rows.append(row)", "rows.append(tuple(row))");
    for (first, second) in [("python", "py"), ("py", "python")] {
        let tree = branch(&[fence(first, CSV_PARSER), fence(second, &edited)]);
        let histories = extract_tree_artifacts(&tree);
        assert_eq!(histories.len(), 1);
        assert_eq!(contents(&histories[0]), [CSV_PARSER, edited.as_str()]);
        assert_eq!(histories[0].revisions[1].version, 2);
    }
    let config = "a: 1\nb: 2\nc: 3\nd: 4\ne: 5\nf: 6";
    let tree = branch(&[fence("yaml", config), fence("yml", config)]);
    assert_eq!(extract_tree_artifacts(&tree).len(), 1);
}

#[test]
fn unrelated_blocks_of_one_language_are_separate_artifacts() {
    for lang in ["python", ""] {
        let tree = branch(&[fence(lang, CSV_PARSER), fence(lang, HTTP_ROUTE)]);
        let histories = extract_tree_artifacts(&tree);
        assert_eq!(histories.len(), 2);
        assert_eq!(contents(&histories[0]), [CSV_PARSER]);
        assert_eq!(contents(&histories[1]), [HTTP_ROUTE]);
        assert_ne!(histories[0].id, histories[1].id);
        assert_ne!(histories[0].title, histories[1].title);
        assert!(!histories[1].can_diff(0));
    }
}

#[test]
fn a_block_inserted_before_an_edited_one_does_not_take_its_history() {
    let edited = CSV_PARSER.replace("rows = []", "rows = list()");
    let tree = branch(&[
        fence("python", CSV_PARSER),
        fence("python", HTTP_ROUTE) + &fence("python", &edited),
    ]);
    let histories = extract_tree_artifacts(&tree);
    assert_eq!(histories.len(), 2);
    assert_eq!(contents(&histories[0]), [CSV_PARSER, edited.as_str()]);
    assert_eq!(contents(&histories[1]), [HTTP_ROUTE]);
}

#[test]
fn similar_blocks_in_one_reply_stay_apart_and_each_keeps_its_own_history() {
    let sync = make_long_code(20, "sync");
    let variant = sync.replace("sync_3 ", "other_3 ");
    let both = fence("rust", &sync) + &fence("rust", &variant);
    let swapped = fence("rust", &variant) + &fence("rust", &sync);
    let tree = branch(&[both, swapped]);
    let histories = extract_tree_artifacts(&tree);
    assert_eq!(histories.len(), 2);
    assert_eq!(contents(&histories[0]), [sync.as_str(), sync.as_str()]);
    assert_eq!(
        contents(&histories[1]),
        [variant.as_str(), variant.as_str()]
    );
}

#[test]
fn similarity_limit_is_exact() {
    let old = make_long_code(20, "a");
    let with_kept = |kept: usize| {
        let kept: Vec<&str> = old.lines().take(kept).collect();
        format!(
            "{}\n{}",
            kept.join("\n"),
            make_long_code(20 - kept.len(), "b")
        )
    };
    for (kept, expected) in [(14, 1), (13, 2)] {
        let tree = branch(&[fence("rust", &old), fence("rust", &with_kept(kept))]);
        assert_eq!(extract_tree_artifacts(&tree).len(), expected, "{kept} kept");
    }
}

#[test]
fn a_block_that_only_grew_or_shrank_is_a_revision() {
    let small = make_long_code(15, "a");
    let grown = format!("{small}\n{}", make_long_code(30, "b"));
    // 14 of 15 lines are above the limit of 90 percent, and 13 are below it.
    let edited = grown.replacen("a_3 ", "c_3 ", 1);
    let edited_twice = edited.replacen("a_5 ", "c_5 ", 1);
    for (first, second, expected) in [
        (&small, &grown, 1),
        (&grown, &small, 1),
        (&small, &edited, 1),
        (&small, &edited_twice, 2),
    ] {
        let tree = branch(&[fence("rust", first), fence("rust", second)]);
        assert_eq!(extract_tree_artifacts(&tree).len(), expected);
    }
}

#[test]
fn small_diagrams_keep_their_versions_and_unrelated_ones_stay_apart() {
    let icon = |shape: &str| {
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\">{shape}</svg>"
        )
    };
    let circle = icon("<circle cx=\"5\" cy=\"5\" r=\"4\" fill=\"red\"/>");
    let cases = [
        (
            "mermaid",
            "graph TD\n  A-->B\n  B-->C".to_owned(),
            "graph TD\n  A-->B\n  B-->D".to_owned(),
            1,
        ),
        (
            "mermaid",
            "graph TD\n  A[Login]-->B[Home]\n  B-->C[Logout]".to_owned(),
            "graph TD\n  A[Cart]-->B[Pay]\n  B-->C[Ship]".to_owned(),
            2,
        ),
        ("svg", circle.clone(), circle.replace("red", "blue"), 1),
        ("svg", circle, icon("<path d=\"M12 5v14\"/>"), 2),
    ];
    for (lang, first, second, expected) in cases {
        let tree = branch(&[fence(lang, &first), fence(lang, &second)]);
        assert_eq!(
            extract_tree_artifacts(&tree).len(),
            expected,
            "{first} / {second}"
        );
    }
}

#[test]
fn versions_on_other_branches_are_reported_but_not_mixed_in() {
    for (info, other, expected) in [
        ("python", CSV_PARSER, true),
        ("python", HTTP_ROUTE, false),
        ("python:a.py", HTTP_ROUTE, true),
    ] {
        let mut tree = branch(&[fence(info, other)]);
        let first = tree.conversation().active_leaf.expect("reply");
        let histories = extract_tree_artifacts(&tree);
        assert!(!has_versions_on_other_branches(&tree, &histories[0]));

        let user = tree.get(first).expect("reply").parent_id;
        push_assistant(&mut tree, user, fence(info, CSV_PARSER));
        let histories = extract_tree_artifacts(&tree);
        assert_eq!(histories.len(), 1);
        assert_eq!(contents(&histories[0]), [CSV_PARSER]);
        assert_eq!(
            has_versions_on_other_branches(&tree, &histories[0]),
            expected,
            "{info}"
        );
    }
}

#[test]
fn a_streaming_block_joins_only_when_its_reply_ends_and_its_id_still_resolves() {
    let mut tree = branch(&[fence("python", CSV_PARSER)]);
    let parent = tree.conversation().active_leaf;
    let conv_id = tree.conversation().id;
    let user = push_user(&mut tree, parent, "Again");
    let reply = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(user),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            fence("py", CSV_PARSER),
            crate::tree::MessageStatus::Streaming,
        ))
        .expect("insert streaming reply");
    let streaming = extract_tree_artifacts(&tree);
    assert_eq!(streaming.len(), 2);

    tree.get_mut(reply).expect("reply").status = crate::tree::MessageStatus::Complete;
    let done = extract_tree_artifacts(&tree);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].id, streaming[0].id);
    assert_eq!(
        done[0].revision_index_for_unnamed_id(&streaming[1].id),
        Some(1)
    );
}

#[test]
fn unified_diff_parser_handles_unicode_eof_marker_and_truncated_streams() {
    let patch = "\
--- a/greeting.txt
+++ b/greeting.txt
@@ -1,3 +1,3 @@
 こんにちは世界
-旧バージョン 🚀
+新バージョン ✨
\\ No newline at end of file
@@ -10,2 +10,3 @@
 context
+added line
@@ -99,invalid
+dangling truncated line";

    let hunks = parse_unified_diff(patch);
    assert_eq!(hunks.len(), 2);
    assert_eq!(hunks[0].old_start, 1);
    assert_eq!(hunks[1].old_start, 10);
    assert!(
        hunks[0]
            .lines
            .iter()
            .any(|l| l.content().contains("新バージョン"))
    );
}

#[test]
fn line_diff_5000_lines_completes_quickly() {
    let old: String = (0..5_000)
        .map(|i| format!("line_{i}: shared_payload_value"))
        .collect::<Vec<_>>()
        .join("\n");
    let new: String = (0..5_000)
        .map(|i| {
            if i % 500 == 0 {
                format!("line_{i}: UPDATED_payload_value")
            } else {
                format!("line_{i}: shared_payload_value")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let start = Instant::now();
    let diff = compute_line_diff(&old, &new);
    let elapsed = start.elapsed();

    assert_eq!(diff.stats.added, 10);
    assert_eq!(diff.stats.removed, 10);
    assert!(!diff.used_fallback);
    // Generous ceiling in debug builds on shared CI runners while still catching regressions.
    assert!(
        elapsed.as_millis() < 250,
        "5,000-line diff took {elapsed:?}, expected fast Myers completion"
    );
}

#[test]
fn sanitize_filename_and_format_line_quote_are_safe() {
    assert_eq!(
        sanitize_artifact_filename("../../etc/passwd", Some("rust"), ArtifactKind::Code),
        "passwd.rs"
    );
    assert_eq!(
        sanitize_artifact_filename("crates/shale-core/src/lib.rs", None, ArtifactKind::Code),
        "lib.rs"
    );
    assert_eq!(
        sanitize_artifact_filename("Mermaid Diagram", None, ArtifactKind::Mermaid),
        "Mermaid-Diagram.mmd"
    );
    assert_eq!(
        sanitize_artifact_filename("src/データ.py", None, ArtifactKind::Code),
        "データ.py"
    );
    assert_eq!(
        sanitize_artifact_filename("con", Some("python"), ArtifactKind::Code),
        "con_.py"
    );
    assert_eq!(
        sanitize_artifact_filename("\u{200B}", Some("python"), ArtifactKind::Code),
        "artifact.py"
    );
    let long = sanitize_artifact_filename(&"x".repeat(400), None, ArtifactKind::Html);
    assert!(long.len() < 200 && long.ends_with("x.html"), "{long}");

    let quoted = format_line_quote("src/main.rs", Some("rust"), "a\nb\nc\nd", 2, 3);
    assert!(quoted.contains("Regarding `src/main.rs` (L2-L3):"));
    assert!(quoted.contains("```rust\nb\nc\n```"));
}

#[test]
fn saved_names_keep_only_known_text_and_source_extensions() {
    for (raw, expected) in [
        ("Invoice.pdf.bat", "Invoice.pdf.bat.txt"),
        ("Q3 report.pdf.HTA", "Q3-report.pdf.HTA.txt"),
        ("setup.ps1", "setup.ps1.txt"),
        ("run.CMD", "run.CMD.txt"),
        ("a.vbs", "a.vbs.txt"),
        ("App.desktop", "App.desktop.txt"),
        ("Docs.url", "Docs.url.txt"),
        ("x.library-ms", "x.library-ms.txt"),
        ("go.command", "go.command.txt"),
        ("Site.webloc", "Site.webloc.txt"),
        ("tool.exe", "tool.exe.txt"),
        // Windows drops trailing dots and spaces, which would expose the inner extension.
        ("Invoice.bat. . ", "Invoice.bat.txt"),
        ("Invoice.bat::$DATA", "Invoice.batDATA.txt"),
        // Source files keep their extension unless they pose as a document.
        ("Invoice.pdf.js", "Invoice.pdf.js.txt"),
        ("photo.JPG.html", "photo.JPG.html.txt"),
        ("Statement.xlsm.js", "Statement.xlsm.js.txt"),
        ("photo.heic.js", "photo.heic.js.txt"),
        ("notes.md.js", "notes.md.js.txt"),
        ("Invoice.pdf .js", "Invoice.pdf-.js.txt"),
        ("Invoice.pdf\u{200b}.js", "Invoice.pdf\u{200b}.js.txt"),
        ("Invoice.pdf.test.js", "Invoice.pdf.test.js.txt"),
        ("jquery-3.7.1.min.js", "jquery-3.7.1.min.js"),
        ("vite.config.mjs", "vite.config.mjs"),
        ("app.js", "app.js"),
        ("app.test.js", "app.test.js"),
        ("scripts/deploy.sh", "deploy.sh"),
        ("Main.RS", "Main.RS"),
        ("index.html", "index.html"),
    ] {
        let name = sanitize_artifact_filename(raw, Some("python"), ArtifactKind::Code);
        assert_eq!(name, expected);
        // The engine cleans the name again, without the language, before it writes.
        assert_eq!(
            sanitize_artifact_filename(&name, None, ArtifactKind::Code),
            name
        );
    }
}

#[test]
fn saved_names_never_name_a_windows_device() {
    for (raw, expected) in [
        ("con", "con_.py"),
        ("NUL.txt", "NUL_.txt"),
        ("aux.tar.json", "aux_.tar.json"),
        ("com1.rs", "com1_.rs"),
        ("LPT9.md", "LPT9_.md"),
        ("console.rs", "console.rs"),
        ("com10.rs", "com10.rs"),
    ] {
        let name = sanitize_artifact_filename(raw, Some("python"), ArtifactKind::Code);
        assert_eq!(name, expected);
    }
}

#[test]
fn default_extensions_are_kept_when_a_name_is_cleaned_again() {
    for language in [
        "rust", "ts", "tsx", "js", "jsx", "python", "go", "json", "toml", "yaml", "markdown",
        "sql", "bash", "css", "c", "cpp", "java", "ruby", "xml", "other",
    ] {
        let name = sanitize_artifact_filename("name", Some(language), ArtifactKind::Code);
        assert_eq!(neutralize_extension(&name), name);
    }
    for kind in [
        ArtifactKind::Html,
        ArtifactKind::Svg,
        ArtifactKind::Mermaid,
        ArtifactKind::Diff,
    ] {
        let name = sanitize_artifact_filename("name", None, kind);
        assert_eq!(neutralize_extension(&name), name);
    }
}
