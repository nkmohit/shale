//! Property-based adversarial tests for Shale's 8-format chat import detector
//! and bounded importer pipeline.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use proptest::prelude::*;
use shale_store::{ImportOptions, MemorySecretStore, Store, detect_import_format, import_auto};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn detect_import_format_and_import_auto_never_panic_on_arbitrary_bytes(
        payload in prop::collection::vec(any::<u8>(), 0..2048)
    ) {
        let _ = detect_import_format(&payload);
        let store = Store::open_in_memory(Arc::new(MemorySecretStore::new()))
            .expect("in-memory store");
        let _ = import_auto(&store, &payload, ImportOptions::default());
    }

    #[test]
    fn import_auto_handles_adversarial_json_markdown_and_jsonl_shapes(
        chunks in prop::collection::vec(
            prop_oneof![
                Just("{\"mapping\":{}}".to_owned()),
                Just("{\"chat_messages\":[]}".to_owned()),
                Just("{\"conversations\":[]}".to_owned()),
                Just("{\"role\":\"user\",\"content\":\"hi\"}\n".to_owned()),
                Just("# Chat Title\n\n**User**: hello\n\n**Assistant**: world\n".to_owned()),
                Just("[{\"id\":\"1\",\"title\":\"t\"}]".to_owned()),
                Just("{[[[".to_owned()),
                Just("null".to_owned()),
                ".{0,40}",
            ],
            0..20
        )
    ) {
        let joined = chunks.concat();
        let _ = detect_import_format(joined.as_bytes());
        let store = Store::open_in_memory(Arc::new(MemorySecretStore::new()))
            .expect("in-memory store");
        let _ = import_auto(&store, joined.as_bytes(), ImportOptions::default());
    }
}
