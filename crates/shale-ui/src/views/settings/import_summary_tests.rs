use super::data_cards::import_summary_text;

#[test]
fn import_summary_leaves_the_reasons_to_the_warning_list() {
    let mut summary = shale_core::ImportSummary {
        format: "Shale JSON".into(),
        conversations_imported: 0,
        messages_imported: 0,
        merged_conversations: vec![],
        messages_merged: 0,
        skipped: 1,
        warnings: vec!["skipped chat \"A\":\n its message ids are used".into()],
    };
    assert_eq!(
        import_summary_text(&summary),
        "Imported 0 chats (0 messages) from Shale JSON, skipped 1"
    );
    // The notification has no list, so it names the first reasons.
    assert_eq!(
        summary.details().as_deref(),
        Some("• skipped chat \"A\": its message ids are used")
    );

    summary.warnings = vec!["é".repeat(500); 6];
    let text = summary.details().unwrap();
    assert!(text.ends_with("• and 2 more"));
    assert!(text.chars().count() < 1_100);
}

#[test]
fn import_summary_pluralizes_counts() {
    let make = |conversations_imported, messages_imported, messages_merged, skipped| {
        shale_core::ImportSummary {
            format: "ChatGPT".into(),
            conversations_imported,
            messages_imported,
            merged_conversations: vec![],
            messages_merged,
            skipped,
            warnings: vec![],
        }
    };
    assert_eq!(
        import_summary_text(&make(1, 1, 1, 0)),
        "Imported 1 chat (1 message) from ChatGPT, merged 1 new message into existing chats"
    );
    assert_eq!(
        import_summary_text(&make(2, 42, 1_000, 1_000)),
        "Imported 2 chats (42 messages) from ChatGPT, merged 1,000 new messages into existing chats, skipped 1,000"
    );
}
