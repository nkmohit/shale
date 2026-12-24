//! Engine regression test for issue #556: the message the engine persists must
//! carry the timestamp the in-memory tree assigned, not the raw clock reading.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use shale_app::{EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, Conversation, ConversationTree, CoreEvent, Message, MessageStatus, ModelParams,
    ProviderConfig, ProviderKind,
};
use shale_store::{MemorySecretStore, Store};

#[tokio::test]
async fn regenerate_after_clock_correction_is_persisted_as_the_newest_branch() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets) as _).unwrap());

    // Nothing listens here: the reply is persisted before the request is made, and
    // its order does not depend on whether the request succeeds.
    let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    provider.base_url = "http://127.0.0.1:9/v1".into();
    provider.enabled = true;
    store.upsert_provider_config(&provider).unwrap();

    let fast = chrono::Utc::now() + chrono::Duration::hours(3);
    let conversation = Conversation::new("Clock jump");
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let mut prompt = Message::user(conversation_id, None, "Prompt");
    prompt.created_at = fast;
    let prompt_id = tree.insert_message(prompt).unwrap();
    let mut old_reply = Message::assistant(
        conversation_id,
        Some(prompt_id),
        ProviderKind::OpenAiCompatible,
        "gpt-4.1",
        "Old reply",
        MessageStatus::Complete,
    );
    old_reply.created_at = fast + chrono::Duration::seconds(5);
    let old_reply_id = tree.insert_message(old_reply).unwrap();
    store.save_tree(&tree).unwrap();
    // Also written while the clock was fast, just before the first chat.
    let mut other = Conversation::new("Other");
    other.updated_at = fast - chrono::Duration::minutes(5);
    store.create_conversation(&other).unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            rss_poll_interval: Duration::from_secs(60),
            ..EngineConfig::default()
        },
    );
    handle
        .send(AppCommand::Regenerate {
            conversation_id,
            assistant_message_id: old_reply_id,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let live = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await.expect("engine event channel closed") {
                CoreEvent::ConversationLoaded { tree } if tree.len() == 3 => return *tree,
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for the regenerated branch");

    let new_reply_id = live.conversation().active_leaf.unwrap();
    let expected = (1, 2, vec![old_reply_id, new_reply_id]);
    assert_eq!(live.siblings(new_reply_id), expected);
    let stored = store.load_tree(conversation_id).unwrap();
    assert_eq!(stored.siblings(new_reply_id), expected);
    assert!(stored.conversation().updated_at < fast);

    // The chat in use stays above the other one, in the store and in the open window.
    let sidebar = store.list_conversations().unwrap();
    assert_eq!(sidebar[0].id, conversation_id);
    assert_eq!(
        live.conversation().updated_at,
        stored.conversation().updated_at
    );
}
