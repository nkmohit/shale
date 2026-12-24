//! Canvas, Artifact, generated-image, and attached-text imports (issue #451).

use serde_json::Value;
use shale_core::extract_branch_artifacts;

use super::*;

/// Builds a one-conversation ChatGPT export whose messages form a single chain.
fn chatgpt_chain(messages: Vec<Value>) -> String {
    let count = messages.len();
    let mut mapping = serde_json::Map::new();
    for (i, message) in messages.into_iter().enumerate() {
        let children: Vec<String> = (i + 1 < count)
            .then(|| format!("n{}", i + 1))
            .into_iter()
            .collect();
        mapping.insert(
            format!("n{i}"),
            json!({
                "id": format!("n{i}"),
                "parent": i.checked_sub(1).map(|p| format!("n{p}")),
                "children": children,
                "message": message,
            }),
        );
    }
    json!([{
        "conversation_id": "d1111111-1111-4111-8111-111111111111",
        "title": "Canvas chat",
        "create_time": 1700000000.0,
        "current_node": format!("n{}", count - 1),
        "mapping": mapping,
    }])
    .to_string()
}

fn text_node(role: &str, text: &str) -> Value {
    json!({
        "author": { "role": role },
        "recipient": "all",
        "content": { "content_type": "text", "parts": [text] },
        "metadata": {}
    })
}

fn canvas_node(function: &str, payload: &Value) -> Value {
    json!({
        "author": { "role": "assistant" },
        "recipient": format!("canmore.{function}"),
        // Newer exports put tool calls on the otherwise dropped commentary channel.
        "channel": "commentary",
        "content": { "content_type": "code", "language": "json", "text": payload.to_string() },
        "metadata": { "model_slug": "gpt-4o" }
    })
}

fn image_node(tool: &str) -> Value {
    json!({
        "author": { "role": "tool", "name": tool },
        "recipient": "all",
        "content": {
            "content_type": "multimodal_text",
            "parts": [{ "content_type": "image_asset_pointer", "asset_pointer": "sediment://file_1" }]
        },
        "metadata": {}
    })
}

/// Imports `payload` and returns the only conversation's active path and report.
fn import_single(store: &Store, payload: &str) -> (Vec<Message>, UniversalReport) {
    let report = store
        .import_auto(payload.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(report.conversations_imported, 1);
    let id = store.list_conversations().unwrap()[0].id;
    let tree = store.load_tree(id).unwrap();
    let path = tree.current_active_path().into_iter().cloned().collect();
    (path, report)
}

fn assert_searchable(store: &Store, token: &str) {
    let (hits, _) = store.search_messages(token, 10).unwrap();
    assert_eq!(hits.len(), 1, "{token} should be found by FTS");
}

#[test]
fn chatgpt_canvas_and_generated_image_survive_import() {
    let store = mem_store();
    let payload = chatgpt_chain(vec![
        text_node("user", "Write a poem in canvas"),
        canvas_node(
            "create_textdoc",
            &json!({ "name": "Sea Poem", "type": "document", "content": "# Sea\n\nzephyrcanvas waves" }),
        ),
        text_node("tool", "Successfully created text document."),
        text_node("assistant", "I wrote the poem in canvas."),
        text_node("user", "Now draw it"),
        image_node("dalle.text2im"),
        text_node("assistant", ""),
    ]);
    let (path, report) = import_single(&store, &payload);

    let contents: Vec<&str> = path.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(
        contents,
        [
            "Write a poem in canvas",
            "**Canvas: Sea Poem**\n\n```markdown title=\"Sea Poem\"\n# Sea\n\nzephyrcanvas waves\n```",
            "I wrote the poem in canvas.",
            "Now draw it",
            "*[generated image omitted]*",
        ]
    );
    assert_eq!(path[1].role, Role::Assistant);
    assert_eq!(path[1].model_id.as_deref(), Some("gpt-4o"));
    assert_eq!(path[4].role, Role::Assistant);
    assert_eq!(
        report.warnings,
        [
            "ChatGPT conversation \"Canvas chat\": 1 generated image(s) omitted (id d1111111-1111-4111-8111-111111111111)"
        ]
    );
    assert_searchable(&store, "zephyrcanvas");
}

#[test]
fn chatgpt_canvas_updates_keep_the_document_identity() {
    let store = mem_store();
    let update = |pattern: &str, replacement: &str| {
        canvas_node(
            "update_textdoc",
            &json!({ "updates": [{ "pattern": pattern, "multiple": false, "replacement": replacement }] }),
        )
    };
    let payload = chatgpt_chain(vec![
        text_node("user", "Write a script"),
        canvas_node(
            "create_textdoc",
            &json!({ "name": "tool.py", "type": "code/python", "content": "print(1)" }),
        ),
        text_node("user", "Rewrite it"),
        update(".*", "print('fullrewrite')"),
        text_node("user", "Tweak it"),
        update("print\\(.*\\)", "print('partialedit')"),
    ]);
    let (path, report) = import_single(&store, &payload);

    assert_eq!(
        path[3].content,
        "**Canvas: tool.py**\n\n```python title=\"tool.py\"\nprint('fullrewrite')\n```"
    );
    assert_eq!(
        path[5].content,
        "**Canvas edit: tool.py**\n\n```python title=\"tool.py (edit 1)\"\nprint('partialedit')\n```"
    );
    assert_eq!(
        report.warnings,
        [
            "ChatGPT conversation \"Canvas chat\": 1 partial canvas edit(s) imported as changed text only (id d1111111-1111-4111-8111-111111111111)"
        ]
    );
    assert_searchable(&store, "partialedit");

    // The fragment must not become a third revision of the document.
    let messages: Vec<&Message> = path.iter().collect();
    let artifacts = extract_branch_artifacts(&messages);
    let revisions: Vec<(&str, usize)> = artifacts
        .iter()
        .map(|a| (a.title.as_str(), a.revisions.len()))
        .collect();
    assert_eq!(revisions, [("tool.py", 2), ("tool.py (edit 1)", 1)]);
}

#[test]
fn chatgpt_unreadable_canvas_warns_and_source_page_scans_stay_hidden() {
    let store = mem_store();
    let mut truncated = canvas_node("create_textdoc", &json!({}));
    truncated["content"]["text"] = json!("{\"name\":\"Cut\",\"content\":\"truncatedtoken");
    let payload = chatgpt_chain(vec![
        text_node("user", "Summarize the PDF"),
        image_node("myfiles_browser"),
        truncated,
        canvas_node(
            "create_textdoc",
            &json!({ "name": "Empty", "type": "document", "content": "" }),
        ),
    ]);
    let (path, report) = import_single(&store, &payload);

    assert_eq!(path.len(), 3, "a page scan is not a generated image");
    assert!(path[1].content.starts_with("*[canvas: Untitled]*"));
    assert_eq!(path[2].content, "*[canvas: Empty]*");
    assert_eq!(
        report.warnings,
        [
            "ChatGPT conversation \"Canvas chat\": 2 canvas document(s) without readable document content (id d1111111-1111-4111-8111-111111111111)"
        ]
    );
    assert_searchable(&store, "truncatedtoken");
}

#[test]
fn claude_artifacts_and_extracted_attachments_survive_import() {
    let store = mem_store();
    let artifact =
        |input: Value| json!({ "type": "tool_use", "name": "artifacts", "input": input });
    let payload = json!([{
        "uuid": "d2222222-2222-4222-8222-222222222222",
        "name": "Artifact chat",
        "chat_messages": [
            {
                "uuid": "m1",
                "sender": "human",
                "text": "Build a page from this",
                "content": [{ "type": "text", "text": "Build a page from this" }],
                "attachments": [
                    { "file_name": "paste.txt", "file_type": "txt", "file_size": 20,
                      "extracted_content": "    pastedtoken\n```\nnested\n```" },
                    { "file_name": "notes.md", "file_type": "", "extracted_content": "" },
                    { "file_name": "data", "file_type": "mystery" }
                ]
            },
            {
                "uuid": "m2",
                "sender": "assistant",
                "content": [
                    { "type": "text", "text": "Here it is" },
                    artifact(json!({ "command": "create", "id": "page", "title": "Landing Page",
                        "type": "text/html", "content": "<p>artifacttoken</p>" })),
                    { "type": "tool_result", "name": "artifacts", "content": [] },
                    { "type": "text", "text": "Let me know." }
                ]
            },
            {
                "uuid": "m3",
                "sender": "assistant",
                "text": "Prose kept in the message text",
                "content": [
                    artifact(json!({ "command": "update", "id": "page",
                        "old_str": "artifacttoken", "new_str": "edittoken" })),
                    artifact(json!({ "command": "rewrite", "id": "page", "content": "<p>final</p>" })),
                    artifact(json!({ "command": "create", "title": "Lost" }))
                ]
            }
        ]
    }])
    .to_string();
    let (path, report) = import_single(&store, &payload);

    assert_eq!(
        path[0].content,
        "Build a page from this\n\n**Attached: paste.txt**\n\n\
         ````text title=\"paste.txt\"\n    pastedtoken\n```\nnested\n```\n````"
    );
    let mime_types: Vec<&str> = path[0]
        .attachments
        .iter()
        .map(|a| a.mime_type.as_str())
        .collect();
    assert_eq!(
        mime_types,
        ["text/plain", "text/markdown", "application/octet-stream"]
    );
    assert_eq!(
        path[1].content,
        "Here it is\n\n**Artifact: Landing Page**\n\n\
         ```html title=\"Landing Page\"\n<p>artifacttoken</p>\n```\n\nLet me know."
    );
    assert_eq!(
        path[2].content,
        "Prose kept in the message text\n\n\
         **Artifact edit: Landing Page**\n\n```html title=\"Landing Page (edit 1)\"\nedittoken\n```\n\n\
         **Artifact: Landing Page**\n\n```html title=\"Landing Page\"\n<p>final</p>\n```\n\n\
         *[artifact: Lost]*"
    );
    assert_eq!(
        report.warnings,
        [
            "Claude conversation \"Artifact chat\": 1 partial artifact edit(s) imported as changed text only (id d2222222-2222-4222-8222-222222222222)",
            "Claude conversation \"Artifact chat\": 1 artifact(s) without document content (id d2222222-2222-4222-8222-222222222222)",
        ]
    );
    for token in ["pastedtoken", "artifacttoken", "edittoken"] {
        assert_searchable(&store, token);
    }

    // The chat is stored now, so its warnings are not repeated.
    let again = store
        .import_auto(payload.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!((again.conversations_imported, again.skipped), (0, 1));
    assert_eq!(
        again.warnings,
        ["skipped 1 chat: already in Shale, with nothing new in the file"]
    );
}

#[test]
fn claude_pastes_with_the_same_name_stay_separate_documents() {
    let store = mem_store();
    let paste = |id: &str, name: &str, body: &str| {
        json!({
            "uuid": id,
            "sender": "human",
            "text": "Look at this",
            "attachments": [{ "file_name": name, "file_type": "txt", "file_size": 100_000,
                "extracted_content": body }]
        })
    };
    let payload = json!([{
        "uuid": "d3333333-3333-4333-8333-333333333333",
        "name": "Two pastes",
        "chat_messages": [
            paste("p1", "paste.txt", "first body"),
            paste("p2", "Paste.txt", "unrelated body"),
            paste("p3", "paste.txt (2)", "third body"),
            paste("p4", "paste.txt", "fourth body"),
        ]
    }])
    .to_string();
    let (path, _) = import_single(&store, &payload);

    let messages: Vec<&Message> = path.iter().collect();
    let artifacts = extract_branch_artifacts(&messages);
    let mut titles: Vec<&str> = artifacts.iter().map(|a| a.title.as_str()).collect();
    titles.sort_unstable();
    assert_eq!(
        titles,
        [
            "Paste.txt (2)",
            "paste.txt",
            "paste.txt (2) (2)",
            "paste.txt (3)"
        ]
    );
    assert!(artifacts.iter().all(|a| a.revisions.len() == 1));

    // The text is part of the message, so its attachment record must not count again.
    for message in &path {
        assert!(shale_core::estimate_message_tokens(message) < 100);
    }
}

/// Builds a one-conversation Claude export with a chat title of choice.
fn claude_chat(name: &str, messages: Value) -> String {
    json!([{
        "uuid": "d4444444-4444-4444-8444-444444444444",
        "name": name,
        "chat_messages": messages,
    }])
    .to_string()
}

fn claude_artifact(input: Value) -> Value {
    json!({ "type": "tool_use", "name": "artifacts", "input": input })
}

#[test]
fn claude_messages_that_hold_only_a_file_are_kept_and_name_it() {
    let messages = |linked: bool| {
        let mut messages = json!([
            { "uuid": "m1", "sender": "human", "text": "",
              "attachments": [{ "file_name": "scan.pdf", "extracted_content": "" }] },
            { "uuid": "m2", "sender": "assistant", "text": "A scan." },
            { "uuid": "m3", "sender": "human", "content": [],
              "files": [{ "file_name": "photo.png" }, { "file_name": "photo.png" },
                        { "file_uuid": "nameless" }] },
            { "uuid": "m4", "sender": "assistant",
              "content": [{ "type": "thinking", "thinking": "Only thoughts" }] },
        ]);
        if linked {
            for index in 1..4 {
                messages[index]["parent_message_uuid"] = json!(format!("m{index}"));
            }
        }
        messages
    };
    for linked in [false, true] {
        let store = mem_store();
        let (path, _) = import_single(&store, &claude_chat("Files", messages(linked)));
        let contents: Vec<&str> = path.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            contents,
            [
                "*[attachment: scan.pdf]*",
                "A scan.",
                "*[attachments: photo.png, attachment]*",
                "*[thinking without an answer]*",
            ],
            "linked: {linked}"
        );
        assert_eq!(path[0].attachments[0].name, "scan.pdf");
        assert_eq!(path[3].reasoning.as_deref(), Some("Only thoughts"));
        assert_searchable(&store, "photo");
    }
}

#[test]
fn claude_warnings_use_the_title_and_id_of_the_stored_chat() {
    let store = mem_store();
    let payload = claude_chat(
        "",
        json!([
            { "uuid": "m1", "sender": "human", "text": "Plan my garden" },
            "not a message",
            { "uuid": "m2", "sender": "alien", "text": "lost" },
            { "uuid": "m3", "sender": "alien", "text": "lost too" },
            { "uuid": "m4", "sender": "assistant", "content": [
                claude_artifact(json!({ "command": "create", "title": "Beds" })) ] },
        ]),
    );
    let (_, report) = import_single(&store, &payload);

    let stored = &store.list_conversations().unwrap()[0];
    assert_eq!(stored.title, "Plan my garden");
    let warning = |what: &str| {
        format!(
            "Claude conversation \"Plan my garden\": {what} (id {})",
            stored.id
        )
    };
    assert_eq!(
        report.warnings,
        [
            warning("1 artifact(s) without document content"),
            warning("1 malformed message(s) skipped"),
            warning("2 message(s) from an unknown sender skipped, such as \"alien\""),
        ]
    );
    let again = store
        .import_auto(payload.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!(
        again.warnings,
        ["skipped 1 chat: already in Shale, with nothing new in the file"]
    );
}

#[test]
fn claude_chat_without_readable_messages_says_which_one_and_why() {
    let store = mem_store();
    let payload = claude_chat("Odd", json!([{ "sender": "alien", "text": "lost" }]));
    let report = store
        .import_auto(payload.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!((report.conversations_imported, report.skipped), (0, 1));
    assert!(
        report.warnings.contains(
            &"skipped Claude conversation \"Odd\" (id d4444444-4444-4444-8444-444444444444): \
          1 message(s) from an unknown sender skipped, such as \"alien\""
                .to_owned()
        )
    );
}

#[test]
fn claude_edits_of_a_page_are_not_revisions_of_each_other() {
    let store = mem_store();
    let edit = |id: &str, text: &str| {
        json!({ "uuid": id, "sender": "assistant", "content": [claude_artifact(
            json!({ "command": "update", "id": "page", "old_str": "x", "new_str": text })) ] })
    };
    let payload = claude_chat(
        "Page",
        json!([
            { "uuid": "m1", "sender": "assistant", "content": [claude_artifact(
                json!({ "command": "create", "id": "page", "title": "Landing Page",
                    "type": "text/html", "content": "<p>x</p>" })) ] },
            edit("m2", "<h1>Title</h1>"),
            edit("m3", "<footer>End</footer>"),
        ]),
    );
    let (path, _) = import_single(&store, &payload);

    let messages: Vec<&Message> = path.iter().collect();
    let artifacts = extract_branch_artifacts(&messages);
    let mut titles: Vec<&str> = artifacts.iter().map(|a| a.title.as_str()).collect();
    titles.sort_unstable();
    assert_eq!(
        titles,
        [
            "Landing Page",
            "Landing Page (edit 1)",
            "Landing Page (edit 2)"
        ]
    );
    assert!(artifacts.iter().all(|a| a.revisions.len() == 1));
}

#[test]
fn claude_code_artifact_keeps_its_language_when_a_later_call_omits_it() {
    let store = mem_store();
    let code = |id: &str, input: Value| json!({ "uuid": id, "sender": "assistant", "content": [claude_artifact(input)] });
    let code_type = "application/vnd.ant.code";
    let payload = claude_chat(
        "Code",
        json!([
            code(
                "m1",
                json!({ "id": "a", "title": "tool", "type": code_type,
                "language": "python", "content": "print(1)" })
            ),
            code(
                "m2",
                json!({ "id": "a", "type": code_type, "content": "print(2)" })
            ),
            code("m3", json!({ "id": "a", "content": "print(3)" })),
            code(
                "m4",
                json!({ "id": "a", "type": "text/html", "content": "<p>4</p>" })
            ),
        ]),
    );
    let (path, _) = import_single(&store, &payload);
    for (message, language) in path.iter().zip(["python", "python", "python", "html"]) {
        let fence = format!("```{language} title=\"tool\"");
        assert!(message.content.contains(&fence), "{}", message.content);
    }
}

#[test]
fn dropped_tool_calls_are_counted_once_per_chat() {
    let store = mem_store();
    let payload = claude_chat(
        "Tools",
        json!([
            { "uuid": "m1", "sender": "human", "text": "Search it" },
            { "uuid": "m2", "sender": "assistant", "content": [
                { "type": "tool_use", "name": "web_search", "input": { "query": "a" } },
                { "type": "tool_result", "name": "web_search", "content": [] },
                { "type": "server_tool_use", "name": "repl", "input": {} },
                { "type": "text", "text": "Found it" } ] },
        ]),
    );
    let (path, report) = import_single(&store, &payload);
    assert_eq!(path[1].content, "Found it");
    assert_eq!(
        report.warnings,
        [
            "Claude conversation \"Tools\": 2 tool call(s) and their output not imported (id d4444444-4444-4444-8444-444444444444)"
        ]
    );

    let store = mem_store();
    let mut python_call = text_node("assistant", "print(1)");
    python_call["recipient"] = json!("python");
    let payload = chatgpt_chain(vec![
        text_node("user", "Compute it"),
        python_call,
        text_node("tool", "1"),
        canvas_node("comment_textdoc", &json!({ "comments": [] })),
        text_node("assistant", "It is 1"),
    ]);
    let (path, report) = import_single(&store, &payload);
    assert_eq!(path.len(), 2);
    assert_eq!(
        report.warnings,
        [
            "ChatGPT conversation \"Canvas chat\": 2 tool call(s) and their output not imported (id d1111111-1111-4111-8111-111111111111)"
        ]
    );
}

#[test]
fn chatgpt_oversized_canvas_payload_is_kept_as_text() {
    let store = mem_store();
    let payload_with = |values: usize| {
        canvas_node(
            "create_textdoc",
            &json!({ "name": "Big", "content": "body", "extra": vec![0; values] }),
        )
    };
    let (path, report) = import_single(
        &store,
        &chatgpt_chain(vec![payload_with(100), payload_with(20_000)]),
    );
    assert!(path[0].content.starts_with("**Canvas: Big**"));
    assert!(path[1].content.starts_with("*[canvas: Untitled]*"));
    assert!(path[1].content.contains("\"name\":\"Big\""));
    assert_eq!(report.warnings.len(), 1);
    assert!(report.warnings[0].contains("1 canvas document(s) without readable"));
}

#[test]
fn warnings_name_every_affected_chat() {
    let store = mem_store();
    let chats: Vec<Value> = (0..300)
        .map(|n| {
            json!({ "uuid": format!("chat-{n}"), "name": format!("Chat {n}"), "chat_messages": [
                { "sender": "human", "text": "Hi" }, "not a message" ] })
        })
        .collect();
    let report = store
        .import_auto(
            json!(chats).to_string().as_bytes(),
            ImportOptions::default(),
        )
        .unwrap();
    assert_eq!(report.warnings.len(), 300);
    assert_eq!(report.warnings_not_listed, 0);
    assert!(report.warnings[299].starts_with("Claude conversation \"Chat 299\": "));
}

/// Files take another way through the importer than the in-memory exports above.
#[test]
fn chatgpt_file_import_reports_every_warning_and_does_not_repeat_it() {
    let store = mem_store();
    let dir = tempdir().unwrap();
    let path = dir.path().join("conversations.json");
    let edit = json!({ "updates": [{ "pattern": "a", "replacement": "b" }] });
    let mut unreadable = canvas_node("create_textdoc", &json!({}));
    unreadable["content"]["text"] = json!("{\"name\": \"cut");
    let export = chatgpt_chain(vec![
        text_node("user", "Draw and write"),
        canvas_node("update_textdoc", &edit),
        unreadable,
        canvas_node("comment_textdoc", &json!({ "comments": [] })),
        image_node("dalle.text2im"),
    ]);
    std::fs::write(&path, format!("{}, 7]", export.strip_suffix(']').unwrap())).unwrap();

    let import = || {
        store
            .import_auto_path(&path, ImportOptions::default())
            .unwrap()
    };
    let report = import();
    assert_eq!((report.conversations_imported, report.skipped), (1, 1));
    let expected = [
        "1 generated image(s) omitted",
        "1 partial canvas edit(s) imported as changed text only",
        "1 canvas document(s) without readable document content",
        "1 tool call(s) and their output not imported",
    ]
    .map(|what| {
        format!(
            "ChatGPT conversation \"Canvas chat\": {what} (id d1111111-1111-4111-8111-111111111111)"
        )
    });
    assert_eq!(report.warnings[..4], expected);
    assert_eq!(
        report.warnings[4..],
        ["skipped malformed ChatGPT conversation entry"]
    );

    // The chat is stored now, so only what is still true is reported.
    assert_eq!(
        import().warnings,
        [
            "skipped 1 chat already in Shale",
            "skipped malformed ChatGPT conversation entry"
        ]
    );
}

#[test]
fn many_small_edits_do_not_repeat_a_long_document_name_without_limit() {
    let long_name = "é".repeat(200);
    let stored_bytes = |payload: &str| {
        let store = mem_store();
        let (path, _) = import_single(&store, payload);
        path.iter().map(|m| m.content.len()).sum::<usize>()
    };

    let updates = vec![json!({ "pattern": "a", "replacement": "b" }); 5_000];
    let mut messages = vec![canvas_node(
        "create_textdoc",
        &json!({ "name": long_name, "type": "document", "content": "a" }),
    )];
    messages.extend(vec![
        canvas_node(
            "update_textdoc",
            &json!({ "updates": updates })
        );
        4
    ]);
    let canvas = chatgpt_chain(messages);
    // With the full name in each title, this would be more than ten times the file.
    assert!(stored_bytes(&canvas) < 3 * canvas.len());

    let mut blocks = vec![claude_artifact(
        json!({ "id": "a", "command": "create", "title": long_name, "content": "a" }),
    )];
    blocks.extend(vec![
        claude_artifact(
            json!({ "id": "a", "command": "update", "new_str": "b" })
        );
        20_000
    ]);
    let claude = claude_chat(
        "Edits",
        json!([{ "uuid": "m1", "sender": "assistant", "content": blocks }]),
    );
    assert!(stored_bytes(&claude) < 3 * claude.len());
}

/// The model of a chat is stored with every reply, so a crafted long one would be
/// multiplied by the number of messages.
#[test]
fn overlong_model_name_is_not_repeated_for_every_reply() {
    let message =
        json!({ "uuid": "m1", "sender": "assistant", "text": "Hi", "model": "m".repeat(257) });
    let (path, _) = import_single(&mem_store(), &claude_chat("Model", json!([message])));
    assert_eq!(path[0].model_id, None);
}
