//! The engine never loses, repeats or misplaces unsent text (#695, #696).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rusqlite::Connection;
use shale_app::{EngineConfig, EngineHandle, ShaleEngine};
use shale_core::{
    AppCommand, Attachment, AttachmentId, AttachmentKind, Conversation, ConversationId, CoreEvent,
    Message, ModelParams, ProviderKind, UnsentDraft, WindowId, encode_base64,
};
use shale_store::{MemorySecretStore, Store, export_conversation_json};
use tempfile::{TempDir, tempdir};

struct Fixture {
    dir: TempDir,
    chat: ConversationId,
    prompt: Message,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let store = open(dir.path());
        // Nothing listens there, so a reply fails after the message was saved.
        let mut card = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        card.base_url = "http://127.0.0.1:9/v1".into();
        store.upsert_provider_config(&card).unwrap();
        let conversation = Conversation::new("Drafts");
        let prompt = Message::user(conversation.id, None, "Hello");
        store.create_conversation(&conversation).unwrap();
        store.insert_message(&prompt).unwrap();
        store
            .set_active_leaf(conversation.id, Some(prompt.id))
            .unwrap();
        Self {
            dir,
            chat: conversation.id,
            prompt,
        }
    }

    fn engine(&self) -> (EngineHandle, shale_app::CoreEventReceiver) {
        ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            Arc::new(open(self.dir.path())),
            Arc::new(MemorySecretStore::new()),
            EngineConfig {
                auto_detect_local: false,
                ..EngineConfig::default()
            },
        )
    }

    fn sql(&self, sql: &str) {
        let connection = Connection::open(self.dir.path().join("drafts.db")).unwrap();
        connection.busy_timeout(Duration::from_secs(5)).unwrap();
        connection.execute_batch(sql).unwrap();
    }

    fn stored(&self, slot: Option<ConversationId>) -> UnsentDraft {
        open(self.dir.path()).composer_draft(slot).unwrap()
    }

    fn send(&self, content: &str, attachments: Vec<Attachment>) -> AppCommand {
        AppCommand::SendMessage {
            conversation_id: self.chat,
            parent_id: None,
            content: content.into(),
            attachments,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "none".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        }
    }

    fn save(&self, window_id: WindowId, text: &str, closing: bool) -> AppCommand {
        AppCommand::SaveComposerDraft {
            window_id,
            conversation_id: Some(self.chat),
            text: text.into(),
            attachments: None,
            includes_loaded: true,
            closing,
        }
    }

    /// Opens the chat in a window and returns the draft it gets.
    async fn load(
        &self,
        engine: &EngineHandle,
        events: &mut shale_app::CoreEventReceiver,
        window_id: WindowId,
    ) -> UnsentDraft {
        engine
            .send(AppCommand::LoadComposerDraft {
                window_id,
                conversation_id: Some(self.chat),
                request_seq: 1,
                take_new_chat_draft: false,
            })
            .unwrap();
        wait_for(events, |event| match event {
            CoreEvent::ComposerDraftLoaded { draft, .. } => Some(draft),
            _ => None,
        })
        .await
    }
}

fn open(dir: &Path) -> Store {
    Store::open(dir.join("drafts.db"), Arc::new(MemorySecretStore::new())).unwrap()
}

async fn wait_for<T>(
    events: &mut shale_app::CoreEventReceiver,
    mut pick: impl FnMut(CoreEvent) -> Option<T>,
) -> T {
    let search = async {
        loop {
            let event = events.recv().await.expect("the engine is running");
            if let Some(found) = pick(event) {
                return found;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), search)
        .await
        .expect("the expected event arrives")
}

const FAIL_INSERTS: &str = "CREATE TRIGGER fail_inserts BEFORE INSERT ON messages
    WHEN NEW.role = 'assistant' BEGIN SELECT RAISE(ABORT, 'disk full'); END;";

fn file() -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: "notes.txt".into(),
        mime_type: "text/plain".into(),
        kind: AttachmentKind::TextSnippet,
        size_bytes: 1,
        path: None,
        data_base64: Some("YQ==".into()),
        blob_sha256: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_that_cannot_be_saved_becomes_a_draft_again() {
    let fixture = Fixture::new();
    let (engine, mut events) = fixture.engine();
    // The user's own row could be written. It must not stay behind when the rest fails.
    fixture.sql(FAIL_INSERTS);
    let attachment = file();
    engine
        .send(fixture.send("important", vec![attachment.clone()]))
        .unwrap();
    wait_for(&mut events, |event| {
        matches!(event, CoreEvent::SendRejected { conversation_id } if conversation_id == fixture.chat)
            .then_some(())
    })
    .await;

    let window = WindowId::new();
    let draft = fixture.load(&engine, &mut events, window).await;
    assert_eq!(draft.text, "important");
    assert_eq!(draft.attachments, std::slice::from_ref(&attachment));
    assert_eq!(fixture.stored(Some(fixture.chat)), draft);
    let tree = open(fixture.dir.path()).load_tree(fixture.chat).unwrap();
    assert_eq!(tree.len(), 1, "half a turn was saved");

    // Once it can be saved, the draft is gone.
    fixture.sql("DROP TRIGGER fail_inserts;");
    engine
        .send(fixture.send("important", vec![attachment]))
        .unwrap();
    engine.send(fixture.save(window, "", false)).unwrap();
    wait_for(&mut events, |event| {
        matches!(event, CoreEvent::MessageAdded { .. }).then_some(())
    })
    .await;
    engine.shutdown_and_wait().await;
    let stored = fixture.stored(Some(fixture.chat));
    assert_eq!(stored.text, "");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_message_that_cannot_be_saved_becomes_the_draft_of_its_chat() {
    let fixture = Fixture::new();
    let (engine, mut events) = fixture.engine();
    fixture.sql(FAIL_INSERTS);
    let new_chat = ConversationId::new();
    engine
        .send(AppCommand::StartConversation {
            folder_id: None,
            selection: None,
            request_id: Some(1),
            conversation_id: new_chat,
            title: None,
            preset_id: shale_core::ActivePreset::None,
            content: "first".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "none".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            knowledge_overrides: Default::default(),
        })
        .unwrap();
    wait_for(&mut events, |event| match event {
        CoreEvent::SendRejected { conversation_id } if conversation_id == new_chat => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(fixture.stored(Some(new_chat)).text, "first");
    assert_eq!(fixture.stored(None).text, "");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_that_cannot_be_saved_is_returned() {
    let fixture = Fixture::new();
    let (engine, mut events) = fixture.engine();
    fixture.sql(FAIL_INSERTS);
    engine
        .send(AppCommand::EditAndBranch {
            conversation_id: fixture.chat,
            target_message_id: fixture.prompt.id,
            new_content: "better".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "none".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let returned = wait_for(&mut events, |event| match event {
        CoreEvent::EditRejected {
            target_message_id,
            content,
            ..
        } => Some((target_message_id, content)),
        _ => None,
    })
    .await;
    assert_eq!(returned, (fixture.prompt.id, "better".to_owned()));
    let tree = open(fixture.dir.path()).load_tree(fixture.chat).unwrap();
    assert_eq!(tree.len(), 1);
    // An edit is not a draft.
    assert!(fixture.stored(Some(fixture.chat)).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quitting_right_after_typing_or_sending_keeps_the_text() {
    let fixture = Fixture::new();
    let (engine, _events) = fixture.engine();
    engine
        .send(fixture.save(WindowId::new(), "unfinished", false))
        .unwrap();
    engine.shutdown_and_wait().await;
    assert_eq!(fixture.stored(Some(fixture.chat)).text, "unfinished");

    // The message is in the chat or in the draft, depending on how far the engine got, and
    // never in both or in neither.
    let (engine, _events) = fixture.engine();
    let window = WindowId::new();
    engine.send(fixture.save(window, "", true)).unwrap();
    engine.send(fixture.send("sent", Vec::new())).unwrap();
    engine.shutdown_and_wait().await;
    let store = open(fixture.dir.path());
    let state = || {
        let tree = store.load_tree(fixture.chat).unwrap();
        let in_chat = tree.all_messages().any(|m| m.content == "sent");
        (in_chat, store.composer_draft(Some(fixture.chat)).unwrap())
    };
    // A save that had already begun finishes on its own thread.
    let mut attempts = 0;
    let (in_chat, draft) = loop {
        let (in_chat, draft) = state();
        attempts += 1;
        if in_chat != draft.text.contains("sent") || attempts == 100 {
            break (in_chat, draft);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_ne!(in_chat, draft.text.contains("sent"));
    assert!(draft.text.starts_with("unfinished"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_windows_on_one_chat_neither_repeat_nor_overwrite_a_draft() {
    let fixture = Fixture::new();
    let (engine, mut events) = fixture.engine();
    let (first, second) = (WindowId::new(), WindowId::new());

    engine.send(fixture.save(first, "one", false)).unwrap();
    let shown = fixture.load(&engine, &mut events, second).await;
    assert!(shown.is_empty(), "the text is already in the first window");
    engine.send(fixture.save(second, "two", false)).unwrap();
    engine.send(fixture.save(first, "one more", true)).unwrap();
    engine.send(fixture.save(second, "two", true)).unwrap();

    let draft = fixture.load(&engine, &mut events, first).await;
    assert!(draft.text.contains("one more") && draft.text.contains("two"));
    assert_eq!(draft.text.matches("two").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draft_is_deleted_with_its_chat_and_is_not_exported() {
    let fixture = Fixture::new();
    let (engine, mut events) = fixture.engine();
    let window = WindowId::new();
    engine.send(fixture.save(window, "private", false)).unwrap();
    fixture.load(&engine, &mut events, window).await;
    let store = open(fixture.dir.path());
    assert_eq!(fixture.stored(Some(fixture.chat)).text, "private");
    let tree = store.load_tree(fixture.chat).unwrap();
    let export = export_conversation_json(&tree).unwrap();
    assert!(!export.contains("private"));

    engine
        .send(AppCommand::DeleteConversation {
            conversation_id: fixture.chat,
        })
        .unwrap();
    wait_for(&mut events, |event| {
        matches!(event, CoreEvent::ConversationDeleted { .. }).then_some(())
    })
    .await;
    // The window reports its composer once more before it knows.
    engine.send(fixture.save(window, "private", true)).unwrap();
    engine.shutdown_and_wait().await;
    let rows: i64 = Connection::open(fixture.dir.path().join("drafts.db"))
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM app_settings WHERE key LIKE 'composer_draft%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_image_metadata_is_not_stored_with_a_draft() {
    // A 1x1 GIF with a comment block, which can hold anything a camera or editor puts there.
    let mut gif = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff".to_vec();
    gif.extend(b"\x21\xfe\x07my home\0");
    gif.extend(b"\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0\x3b");
    let image = |bytes: &[u8]| Attachment {
        kind: AttachmentKind::Image,
        mime_type: "image/gif".into(),
        data_base64: Some(encode_base64(bytes)),
        blob_sha256: None,
        ..file()
    };
    let photo = image(&gif);

    let fixture = Fixture::new();
    let (engine, _events) = fixture.engine();
    engine
        .send(AppCommand::SaveComposerDraft {
            window_id: WindowId::new(),
            conversation_id: Some(fixture.chat),
            text: "look".into(),
            attachments: Some(vec![photo.clone(), image(b"no image at all")]),
            includes_loaded: true,
            closing: false,
        })
        .unwrap();
    engine.shutdown_and_wait().await;

    let stored = fixture.stored(Some(fixture.chat));
    assert_eq!(stored.text, "look");
    let ids: Vec<_> = stored.attachments.iter().map(|a| a.id).collect();
    assert_eq!(ids, [photo.id]);
    let data = stored.attachments[0].data_base64.as_deref().unwrap();
    let bytes = STANDARD.decode(data).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.starts_with("GIF89a") && !text.contains("my home"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_written_without_a_chat_moves_into_the_new_chat() {
    let fixture = Fixture::new();
    let (engine, mut events) = fixture.engine();
    engine
        .send(AppCommand::SaveComposerDraft {
            window_id: WindowId::new(),
            conversation_id: None,
            text: "idea".into(),
            attachments: None,
            includes_loaded: true,
            closing: true,
        })
        .unwrap();
    engine
        .send(AppCommand::LoadComposerDraft {
            window_id: WindowId::new(),
            conversation_id: Some(fixture.chat),
            request_seq: 1,
            take_new_chat_draft: true,
        })
        .unwrap();
    let draft = wait_for(&mut events, |event| match event {
        CoreEvent::ComposerDraftLoaded { draft, .. } => Some(draft),
        _ => None,
    })
    .await;
    assert_eq!(draft.text, "idea");
    engine.shutdown_and_wait().await;
    assert_eq!(fixture.stored(Some(fixture.chat)).text, "idea");
    assert!(fixture.stored(None).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chat_gets_its_automatic_title_only_with_the_message() {
    let fixture = Fixture::new();
    open(fixture.dir.path())
        .rename_conversation(fixture.chat, "New Chat")
        .unwrap();
    let (engine, mut events) = fixture.engine();
    let title = || {
        let tree = open(fixture.dir.path()).load_tree(fixture.chat).unwrap();
        tree.conversation().title.clone()
    };

    fixture.sql(FAIL_INSERTS);
    engine
        .send(fixture.send("Plan the garden party", Vec::new()))
        .unwrap();
    wait_for(&mut events, |event| {
        matches!(event, CoreEvent::SendRejected { .. }).then_some(())
    })
    .await;
    assert_eq!(title(), "New Chat");

    fixture.sql("DROP TRIGGER fail_inserts;");
    engine
        .send(fixture.send("Fix the bicycle brakes", Vec::new()))
        .unwrap();
    wait_for(&mut events, |event| {
        matches!(event, CoreEvent::MessageAdded { .. }).then_some(())
    })
    .await;
    assert!(title().to_lowercase().contains("bicycle"), "{}", title());

    // A title that cannot be stored does not take the saved message back.
    let store = open(fixture.dir.path());
    store.rename_conversation(fixture.chat, "New Chat").unwrap();
    engine.shutdown_and_wait().await;
    let (engine, mut events) = fixture.engine();
    fixture.sql(
        "CREATE TRIGGER fail_titles BEFORE UPDATE OF title ON conversations
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    engine
        .send(fixture.send("Water the plants", Vec::new()))
        .unwrap();
    let saved = wait_for(&mut events, |event| match event {
        CoreEvent::MessageAdded { .. } => Some(true),
        CoreEvent::SendRejected { .. } => Some(false),
        _ => None,
    })
    .await;
    assert!(saved);
    let draft = fixture.stored(Some(fixture.chat)).text;
    assert_eq!(draft, "Plan the garden party", "only the rejected one");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_file_joins_the_draft_of_its_chat() {
    let fixture = Fixture::new();
    let (engine, mut events) = fixture.engine();
    let window = WindowId::new();
    engine.send(fixture.save(window, "see file", true)).unwrap();
    let attachment = file();
    let add = AppCommand::AddDraftAttachment {
        conversation_id: Some(fixture.chat),
        attachment: attachment.clone(),
    };
    engine.send(add).unwrap();
    let draft = fixture.load(&engine, &mut events, window).await;
    assert_eq!(draft.text, "see file");
    assert_eq!(draft.attachments, std::slice::from_ref(&attachment));
    assert_eq!(fixture.stored(Some(fixture.chat)), draft);

    // Quitting right after the file was read keeps it too.
    let second = file();
    engine
        .send(AppCommand::AddDraftAttachment {
            conversation_id: Some(fixture.chat),
            attachment: second.clone(),
        })
        .unwrap();
    engine.shutdown_and_wait().await;
    let stored = fixture.stored(Some(fixture.chat)).attachments;
    assert!(stored.contains(&attachment) && stored.contains(&second));
}
