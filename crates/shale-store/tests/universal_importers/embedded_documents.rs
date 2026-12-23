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
        ["ChatGPT conversation \"Canvas chat\": 1 generated image(s) omitted"]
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
        "**Canvas edit: tool.py**\n\n```python\nprint('partialedit')\n```"
    );
    assert_eq!(
        report.warnings,
        [
            "ChatGPT conversation \"Canvas chat\": 1 partial canvas edit(s) imported as changed text only"
        ]
    );
    assert_searchable(&store, "partialedit");

    // The fragment must not become a third revision of the document.
    let messages: Vec<&Message> = path.iter().collect();
    let artifacts = extract_branch_artifacts(&messages);
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0].title, "tool.py");
    assert_eq!(artifacts[0].revisions.len(), 2);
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
            "ChatGPT conversation \"Canvas chat\": 2 canvas document(s) without readable document content"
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
         **Artifact edit: Landing Page**\n\n```html\nedittoken\n```\n\n\
         **Artifact: Landing Page**\n\n```html title=\"Landing Page\"\n<p>final</p>\n```\n\n\
         *[artifact: Lost]*"
    );
    assert_eq!(
        report.warnings,
        [
            "Claude conversation \"Artifact chat\": 1 partial artifact edit(s) imported as changed text only",
            "Claude conversation \"Artifact chat\": 1 artifact(s) without document content",
        ]
    );
    for token in ["pastedtoken", "artifacttoken", "edittoken"] {
        assert_searchable(&store, token);
    }

    // Nothing was imported the second time, so there is nothing to warn about.
    let again = store
        .import_auto(payload.as_bytes(), ImportOptions::default())
        .unwrap();
    assert_eq!((again.conversations_imported, again.skipped), (0, 1));
    assert_eq!(again.warnings, Vec::<String>::new());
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
