//! Markdown export and import round trips for message text that looks like
//! document structure (#399, #555, #562).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use proptest::prelude::*;
use shale_core::{Conversation, ConversationTree, Message, MessageStatus, ProviderKind, Role};
use shale_store::{ImportOptions, MemorySecretStore, Store, export_conversation_markdown};

#[derive(Clone, Debug, PartialEq)]
struct Turn {
    role: Role,
    content: String,
    reasoning: Option<String>,
}

fn turn(role: Role, content: &str) -> Turn {
    Turn {
        role,
        content: content.to_owned(),
        reasoning: None,
    }
}

fn reasoned(reasoning: &str, content: &str) -> Turn {
    Turn {
        reasoning: Some(reasoning.to_owned()),
        ..turn(Role::Assistant, content)
    }
}

fn export(turns: &[Turn]) -> String {
    let conv = Conversation::new("Round trip");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let mut parent = None;
    for turn in turns {
        let mut msg = Message::assistant(
            conv_id,
            parent,
            ProviderKind::OpenAi,
            "gpt-5",
            turn.content.as_str(),
            MessageStatus::Cancelled,
        );
        if turn.role != Role::Assistant {
            msg.model_id = None;
            msg.provider_id = None;
        }
        msg.role = turn.role;
        msg.reasoning = turn.reasoning.clone();
        parent = Some(tree.insert_message(msg).unwrap());
    }
    export_conversation_markdown(&tree)
}

fn import(markdown: &str) -> Vec<Turn> {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    store
        .import_auto(markdown.as_bytes(), ImportOptions::default())
        .unwrap();
    let id = store.list_conversations().unwrap()[0].id;
    let tree = store.load_tree(id).unwrap();
    tree.current_active_path()
        .iter()
        .map(|msg| {
            let expected_model = (msg.role == Role::Assistant).then_some("gpt-5");
            assert_eq!(msg.model_id.as_deref(), expected_model);
            Turn {
                role: msg.role,
                content: msg.content.clone(),
                reasoning: msg.reasoning.clone(),
            }
        })
        .collect()
}

#[test]
fn role_like_lines_stay_inside_their_message() {
    let turns = [
        turn(Role::User, "Write me an image prompt"),
        turn(
            Role::Assistant,
            "Sure!\n\n**Prompt:** a red fox in snow\n\n## System\n\nUse 16:9.\n\n### Tool",
        ),
    ];
    assert_eq!(import(&export(&turns)), turns);
}

#[test]
fn message_cut_off_inside_a_fence_does_not_swallow_later_turns() {
    let turns = [
        turn(Role::User, "Write a python script"),
        turn(
            Role::Assistant,
            "Sure:\n\n```python\nimport os\nfor f in os.listdir('.'):\n    print(f",
        ),
        turn(Role::User, "Please finish the script"),
        turn(Role::Assistant, "Here is the complete script."),
    ];
    let markdown = export(&turns);
    // The fence is closed for viewers, and the note says why.
    assert!(markdown.contains("    print(f\n```\n<!-- "));
    assert!(markdown.contains("_(message truncated inside a code block)_"));
    assert_eq!(import(&markdown), turns);
}

#[test]
fn fence_repair_matches_the_open_fence_and_leaves_closed_ones_alone() {
    // A longer fence, and one indented inside a list item.
    assert!(export(&[turn(Role::User, "~~~~md\n```\nx")]).contains("\nx\n~~~~\n<!-- "));
    assert!(export(&[turn(Role::User, "1. Run\n\n   ```sh\n   ls")]).contains("ls\n   ```\n<!-- "));

    for closed in [
        "```\nx\n```",
        "- ```sh\n  ls\n  ```\n\ndone",
        "1. ```sh\n   ls\n\n   pwd\n   ```",
        "- ```sh\n  ls\n\nthe list item ended, and its fence with it",
        "a ``` b",
    ] {
        let markdown = export(&[turn(Role::User, closed)]);
        assert!(!markdown.contains("truncated"), "repaired {closed:?}");
    }
}

#[test]
fn fences_that_ended_with_their_list_item_are_not_repaired() {
    for ended in [
        // Never closed, but the item ends before the last line.
        "- a\n\n  ```sh\n  x\n\ndone",
        "- a\n\n  ~~~sh\n  x\n\ndone",
        "- a\n  - b\n\n    ```sh\n    x\n\n  back in the outer item",
        "- a\n  - b\n\n    ```sh\n    x\n- c",
        "-\t~~~\n\tx\n\ndone",
        "- a\nstill the same paragraph\n\n  ```sh\n  x\n\ndone",
        "> Note\n2. Run:\n   ```sh\n   ls\n\ndone",
        // Closed by a line indented deeper than the opening one.
        "1. Run:\n\n   ```sh\n   ls\n    ```\n\ndone",
        "- a\n  - b\n\n    ~~~\n    x\n      ~~~\n\ndone",
    ] {
        let turns = [turn(Role::User, ended), turn(Role::Assistant, "next")];
        let markdown = export(&turns);
        assert!(!markdown.contains("truncated"), "repaired {ended:?}");
        assert!(markdown.contains(&format!("{ended}\n<!-- ")));
        assert_eq!(import(&markdown), turns);
    }
}

#[test]
fn fences_still_open_at_the_end_are_closed_inside_their_list_item() {
    for (open, close) in [
        ("- a\n  - b\n\n    ```sh\n    x", "    ```"),
        ("- ```sh\n  ls", "  ```"),
        ("1. - ~~~~\n     x\n     ~~~", "     ~~~~"),
        ("1. a\n\n   ```go\n\tx", "   ```"),
        // The unindented line ends the item, so it opens a new fence.
        ("1. Run:\n   ```sh\n   ls\n```\n\ndone", "```"),
        // Not a list: the item ended at the blank line, or it is a rule.
        ("-\n\n  ```\n  x\n\ndone", "  ```"),
        ("* * *\n  ```\n  x\n\ndone", "  ```"),
    ] {
        let turns = [turn(Role::User, open), turn(Role::Assistant, "next")];
        let markdown = export(&turns);
        assert!(
            markdown.contains(&format!("{open}\n{close}\n<!-- ")),
            "{open:?} was not closed with {close:?}"
        );
        assert!(markdown.contains("truncated"));
        assert_eq!(import(&markdown), turns);
    }
}

#[test]
fn reasoning_with_details_tags_survives_and_stays_hidden() {
    let reasoning = "Step 1: emit </details> in html.\n\n</details>\n\n<details>\n````\nStep 2";
    let turns = [
        turn(Role::User, "hi"),
        reasoned(reasoning, "partial"),
        reasoned("Cut off in\n```rust\nfn main() {", ""),
        turn(Role::User, "go on"),
    ];
    let markdown = export(&turns);
    // A fence longer than any inside it keeps the tags inert in a viewer.
    assert!(markdown.contains(&format!("\n`````text\n{reasoning}\n`````\n")));
    assert_eq!(import(&markdown), turns);

    // Ordinary reasoning still renders as Markdown.
    assert!(!export(&[reasoned("Some *plain* thought", "ok")]).contains("```"));
}

#[test]
fn messages_quoting_a_shale_export_roundtrip() {
    let inner = export(&[turn(Role::User, "inner"), reasoned("why", "reply")]);
    let outer = export(&[turn(Role::User, &inner), turn(Role::Assistant, "nested")]);
    let turns = [turn(Role::User, &outer), reasoned(&inner, &outer)];
    assert_eq!(import(&export(&turns)), turns);
}

#[test]
fn export_converted_to_crlf_imports_with_the_original_text() {
    let turns = [
        turn(Role::User, "a\n\nb"),
        reasoned("x </details>\ny", "```\ncut"),
    ];
    assert_eq!(import(&export(&turns).replace('\n', "\r\n")), turns);
}

#[test]
fn version_2_exports_still_import() {
    let v2 = concat!(
        "# Old export\n\n- **Created:** 2026-04-01 10:00 UTC\n\n---\n",
        "<!-- shale:markdown v=2 -->\n\n",
        "## User\n\nhi\n\n\n",
        "## Assistant · gpt-5 — branch 1 of 2\n\n",
        "<details>\n<summary>Reasoning</summary>\n\n",
        "emit </details> in html.\nmore\n\n</details>\n\n",
        "answer\n\n",
        "<!-- shale:meta:start -->\n_Tokens: 1 in / 2 out_\n<!-- shale:meta:end -->\n\n",
    );
    let expected = [
        turn(Role::User, "hi"),
        reasoned("emit </details> in html.\nmore", "answer"),
    ];
    assert_eq!(import(v2), expected);
    assert_eq!(import(&v2.replace('\n', "\r\n")), expected);
}

/// Text assembled from lines that the exporter or importer treats specially.
fn structural_text() -> impl Strategy<Value = String> {
    let line = prop_oneof![
        prop::sample::select(vec![
            "",
            "## System",
            "### Tool",
            "## Assistant · gpt-4.1",
            "**Prompt:** a red fox",
            "**User**: hi",
            "# Title",
            "```",
            "```rust",
            "   ````",
            "~~~",
            "- ```sh",
            "  ```",
            "- item",
            "  - nested",
            "    ~~~sh",
            "\t```",
            "<details>",
            "<summary>Reasoning</summary>",
            "</details>",
            "<!--",
            "<!-- shale:markdown v=2 -->",
            "<!-- shale:markdown v=3 boundary=0 -->",
            "<!-- shale:0:turn role=user -->",
            "<!-- shale:0:/content -->",
            "<!-- shale:1:/reasoning -->",
            "<!-- shale:meta:start -->",
            "<!-- shale:meta:end -->",
            "_Tokens: 1 in / 2 out_",
            "ends with a carriage return\r",
        ])
        .prop_map(str::to_owned),
        "[ -~é🦊\t]{0,24}",
    ];
    prop::collection::vec(line, 0..10).prop_map(|lines| lines.join("\n"))
}

fn arbitrary_turn() -> impl Strategy<Value = Turn> {
    (
        prop::sample::select(vec![Role::System, Role::User, Role::Assistant, Role::Tool]),
        structural_text(),
        prop::option::of(structural_text()),
    )
        .prop_map(|(role, content, reasoning)| Turn {
            role,
            content,
            // The export has no reasoning block for blank reasoning.
            reasoning: reasoning.filter(|text| !text.trim().is_empty()),
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn export_then_import_is_the_identity(
        turns in prop::collection::vec(arbitrary_turn(), 1..6)
    ) {
        prop_assert_eq!(import(&export(&turns)), turns);
    }
}
