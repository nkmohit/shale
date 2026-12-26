//! Tests of knowledge folders and citations.

use shale_core::{
    Conversation, ConversationId, ConversationTree, CoreEvent, KnowledgeFileStatus,
    KnowledgeIndexState, Message, MessageId, MessageStatus, NotificationLevel, ProviderKind,
};

use super::super::ShaleUiState;
use super::super::knowledge::{KnowledgeCitation, KnowledgeFolder, MAX_CACHED_MESSAGE_CITATIONS};

#[test]
fn finished_index_run_shows_totals_and_names_what_changed() {
    let mut state = ShaleUiState {
        knowledge_folders: vec![KnowledgeFolder {
            id: "docs".into(),
            name: "docs".into(),
            path: "docs".into(),
            indexed_files: 3_000,
            chunk_count: 9_000,
            semantic_chunk_count: None,
            enabled: true,
            index_report: None,
            index_state: KnowledgeIndexState::Ready,
            last_indexed_at: None,
            storage_bytes: None,
        }],
        ..ShaleUiState::default()
    };
    let mut finish_run = |files_indexed, files_removed, files_skipped| {
        state.apply_core_event(CoreEvent::KnowledgeFolderIndexed {
            folder_id: "docs".into(),
            folder_name: Some("docs".into()),
            files_indexed,
            chunks_indexed: files_indexed,
            semantic_chunks_embedded: 0,
            semantic_chunks_failed: 0,
            files_skipped,
            files_removed,
            doc_count: 3_000,
            chunk_count: 9_000,
            elapsed_ms: 5,
        });
        let folder = &state.knowledge_folders[0];
        assert_eq!((folder.indexed_files, folder.chunk_count), (3_000, 9_000));
        state.notifications.last().unwrap().message.clone()
    };

    assert_eq!(finish_run(0, 0, 0), "Up to date: 3,000 files (no changes)");
    assert_eq!(
        finish_run(12, 10, 4),
        "Up to date: 3,000 files (12 updated, 10 removed, 4 could not be indexed)"
    );
}

#[test]
fn knowledge_index_events_surface_semantic_coverage_and_failures() {
    let mut state = ShaleUiState::default();
    let summary = |semantic_chunk_count| shale_core::KnowledgeFolderSummary {
        id: "kb".into(),
        name: "docs".into(),
        root_path: "docs".into(),
        enabled: true,
        doc_count: 3,
        chunk_count: 3,
        semantic_chunk_count,
        last_indexed_at: None,
        index_report: None,
        index_state: KnowledgeIndexState::Ready,
        storage_bytes: None,
    };
    let indexed = |embedded, failed| CoreEvent::KnowledgeFolderIndexed {
        folder_id: "kb".into(),
        folder_name: Some("docs".into()),
        files_indexed: 3,
        chunks_indexed: 3,
        semantic_chunks_embedded: embedded,
        semantic_chunks_failed: failed,
        files_skipped: 0,
        files_removed: 0,
        doc_count: 3,
        chunk_count: 3,
        elapsed_ms: 5,
    };

    state.apply_core_event(indexed(2, 1));
    let toast = state.notifications.last().expect("toast");
    assert_eq!(toast.level, NotificationLevel::Warning);
    assert!(toast.message.contains("2 embedded, 1 failed"));

    state.apply_core_event(indexed(0, 0));
    let toast = state.notifications.last().expect("toast");
    assert_eq!(toast.level, NotificationLevel::Success);
    assert!(!toast.message.contains("semantic"));

    state.apply_core_event(CoreEvent::KnowledgeFoldersUpdated {
        folders: vec![summary(Some(2))],
    });
    assert_eq!(
        state.knowledge_folders[0].stats_label(),
        "3 files · 3 chunks · 2/3 semantic"
    );
    state.apply_core_event(CoreEvent::KnowledgeFoldersUpdated {
        folders: vec![summary(None)],
    });
    assert_eq!(
        state.knowledge_folders[0].stats_label(),
        "3 files · 3 chunks"
    );
}

#[test]
fn knowledge_folder_stats_and_skipped_pluralize_counts() {
    let make = |indexed_files, chunk_count, semantic_chunk_count| KnowledgeFolder {
        id: "kb".into(),
        name: "docs".into(),
        path: "docs".into(),
        indexed_files,
        chunk_count,
        semantic_chunk_count,
        enabled: true,
        index_report: None,
        index_state: KnowledgeIndexState::Ready,
        last_indexed_at: None,
        storage_bytes: None,
    };

    assert_eq!(make(0, 0, None).stats_label(), "0 files");
    assert_eq!(make(1, 1, None).stats_label(), "1 file · 1 chunk");
    assert_eq!(make(2, 42, None).stats_label(), "2 files · 42 chunks");
    assert_eq!(
        make(1_000, 1_234, Some(42)).stats_label(),
        "1,000 files · 1,234 chunks · 42/1,234 semantic"
    );

    let with_report = |failed_count, online_only_count| {
        let mut folder = make(1, 1, None);
        folder.index_report = Some(shale_core::KnowledgeIndexReport {
            failed_count,
            online_only_count,
            eligible_files: 1,
            ..shale_core::KnowledgeIndexReport::default()
        });
        folder
    };
    assert_eq!(with_report(0, 0).skipped_files_summary(), None);
    assert_eq!(
        with_report(1, 1).skipped_files_summary().as_deref(),
        Some("1 file could not be indexed · 1 online-only file skipped")
    );
    assert_eq!(
        with_report(2, 1_000).skipped_files_summary().as_deref(),
        Some("2 files could not be indexed · 1,000 online-only files skipped")
    );
}

pub(super) fn test_core_citation(tag: &str) -> shale_core::KnowledgeCitation {
    shale_core::KnowledgeCitation {
        citation_index: 1,
        folder_id: "docs".into(),
        folder_name: "docs".into(),
        relative_path: format!("notes/{tag}.md"),
        start_line: 10,
        end_line: 24,
        excerpt: format!("Retrieved RAG excerpt for {tag}."),
        score: 0.92,
        ..Default::default()
    }
}

#[test]
fn saved_citations_show_without_an_event_and_after_eviction() {
    let (mut tree, msgs) = build_rag_tree("Reopened Thread", 1);
    let conversation_id = tree.conversation().id;
    tree.get_mut(msgs[0]).expect("reply").citations = vec![test_core_citation("alpha")];
    let reply = tree.get(msgs[0]).expect("reply").clone();
    let mut state = ShaleUiState {
        active_tree: Some(tree),
        ..ShaleUiState::default()
    };

    let shown = state.citations_for_message(&reply);
    assert_eq!(shown[0].location(), "notes/alpha.md:10-24");
    assert_eq!(shown[0].status_notice(), None);

    let mut changed = test_core_citation("alpha");
    changed.file_status = KnowledgeFileStatus::Changed;
    state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
        conversation_id,
        message_id: reply.id,
        citations: vec![changed],
    });
    assert_eq!(
        state.citations_for_message(&reply)[0].status_notice(),
        Some("File differs from the version used for this reply")
    );

    state.remove_message_citation(reply.id);
    assert_eq!(state.citations_for_message(&reply).len(), 1);
}

#[test]
fn citations_keep_line_range_and_folder_name() {
    let (tree, msgs) = build_rag_tree("Cited Thread", 1);
    let conversation_id = tree.conversation().id;
    let mut state = ShaleUiState {
        active_tree: Some(tree),
        ..ShaleUiState::default()
    };
    let mut single_line = test_core_citation("beta");
    single_line.citation_index = 2;
    single_line.folder_name = "archive".into();
    single_line.end_line = single_line.start_line;
    state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
        conversation_id,
        message_id: msgs[0],
        citations: vec![test_core_citation("alpha"), single_line],
    });

    let shown: Vec<(String, &str, &str)> = state.message_citations[&msgs[0]]
        .iter()
        .map(|c| (c.location(), c.folder_id.as_str(), c.folder_name.as_str()))
        .collect();
    assert_eq!(
        shown,
        [
            ("notes/alpha.md:10-24".to_owned(), "docs", "docs"),
            ("notes/beta.md:10".to_owned(), "docs", "archive"),
        ]
    );
}

#[test]
fn knowledge_citation_copy_path_builds_native_paths_and_rejects_escapes() {
    let state = ShaleUiState {
        knowledge_folders: vec![
            KnowledgeFolder {
                id: "unix".into(),
                name: "docs".into(),
                path: "/Users/sam/docs/".into(),
                indexed_files: 1,
                chunk_count: 1,
                semantic_chunk_count: None,
                enabled: true,
                index_report: None,
                index_state: KnowledgeIndexState::Ready,
                last_indexed_at: None,
                storage_bytes: None,
            },
            KnowledgeFolder {
                id: "win".into(),
                name: "notes".into(),
                path: r"C:\Users\sam\notes\".into(),
                indexed_files: 1,
                chunk_count: 1,
                semantic_chunk_count: None,
                enabled: true,
                index_report: None,
                index_state: KnowledgeIndexState::Ready,
                last_indexed_at: None,
                storage_bytes: None,
            },
            KnowledgeFolder {
                id: "root".into(),
                name: "root".into(),
                path: "/".into(),
                indexed_files: 1,
                chunk_count: 1,
                semantic_chunk_count: None,
                enabled: true,
                index_report: None,
                index_state: KnowledgeIndexState::Ready,
                last_indexed_at: None,
                storage_bytes: None,
            },
        ],
        ..ShaleUiState::default()
    };

    assert_eq!(
        state
            .knowledge_citation_copy_path("unix", "guides/setup.md")
            .as_deref(),
        Some("/Users/sam/docs/guides/setup.md")
    );
    assert_eq!(
        state
            .knowledge_citation_copy_path("win", "guides/setup.md")
            .as_deref(),
        Some(r"C:\Users\sam\notes\guides\setup.md")
    );
    assert_eq!(
        state
            .knowledge_citation_copy_path("root", "guide.md")
            .as_deref(),
        Some("/guide.md")
    );
    assert_eq!(
        state
            .knowledge_citation_copy_path("removed", "guides/setup.md")
            .as_deref(),
        Some("guides/setup.md")
    );
    for unsafe_path in [
        "",
        "../secret.txt",
        "guides/../../secret.txt",
        "/etc/passwd",
        r"..\secret.txt",
        "C:/Windows/win.ini",
        "guides/a\0b.md",
    ] {
        assert_eq!(
            state.knowledge_citation_copy_path("unix", unsafe_path),
            None,
            "expected `{unsafe_path}` to be rejected"
        );
    }
}

pub(super) fn build_rag_tree(
    title: &str,
    assistant_count: usize,
) -> (ConversationTree, Vec<MessageId>) {
    let conv = Conversation::new(title);
    let conv_id = conv.id;
    let mut messages = Vec::with_capacity(assistant_count * 2);
    let mut assistant_ids = Vec::with_capacity(assistant_count);
    let mut parent = None;
    for turn in 0..assistant_count {
        let user = Message::user(conv_id, parent, format!("Question {turn}"));
        let user_id = user.id;
        let assistant = Message::assistant(
            conv_id,
            Some(user_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            format!("Grounded answer {turn} [1]."),
            MessageStatus::Complete,
        );
        let assistant_id = assistant.id;
        parent = Some(assistant_id);
        messages.push(user);
        messages.push(assistant);
        assistant_ids.push(assistant_id);
    }
    let tree = ConversationTree::from_messages(conv, messages).expect("tree");
    (tree, assistant_ids)
}

#[test]
fn message_citations_pruned_on_active_and_inactive_conversation_deletion() {
    let mut state = ShaleUiState::default();

    let (tree_a, msgs_a) = build_rag_tree("RAG Thread A", 2);
    let conv_a_id = tree_a.conversation().id;
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a),
    });
    for (ix, &msg_id) in msgs_a.iter().enumerate() {
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: conv_a_id,
            message_id: msg_id,
            citations: vec![test_core_citation(&format!("a-{ix}"))],
        });
        state.expanded_sources.insert(msg_id);
    }

    let (tree_b, msgs_b) = build_rag_tree("RAG Thread B", 2);
    let conv_b_id = tree_b.conversation().id;
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_b),
    });
    for (ix, &msg_id) in msgs_b.iter().enumerate() {
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: conv_b_id,
            message_id: msg_id,
            citations: vec![test_core_citation(&format!("b-{ix}"))],
        });
        state.expanded_sources.insert(msg_id);
    }

    assert_eq!(state.message_citations.len(), 4);
    assert_eq!(state.message_citation_conversations.len(), 4);
    assert_eq!(state.message_citation_order.len(), 4);

    // Deleting inactive Conversation A prunes all of A's citations and expanded_sources
    // without disturbing active Conversation B.
    state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: conv_a_id,
    });
    for &msg_id in &msgs_a {
        assert!(!state.message_citations.contains_key(&msg_id));
        assert!(!state.message_citation_conversations.contains_key(&msg_id));
        assert!(!state.expanded_sources.contains(&msg_id));
    }
    for &msg_id in &msgs_b {
        assert!(state.message_citations.contains_key(&msg_id));
        assert!(state.expanded_sources.contains(&msg_id));
    }
    assert_eq!(state.message_citations.len(), 2);
    assert_eq!(state.message_citation_order.len(), 2);

    // Deleting active Conversation B prunes all remaining citations cleanly.
    state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: conv_b_id,
    });
    assert!(state.message_citations.is_empty());
    assert!(state.message_citation_conversations.is_empty());
    assert!(state.message_citation_order.is_empty());
    assert!(state.expanded_sources.is_empty());

    // Directly inserted active-tree citations (without tracking metadata) are also pruned
    // when the active conversation is deleted.
    let (tree_c, msgs_c) = build_rag_tree("Direct Fixture Thread", 1);
    let conv_c_id = tree_c.conversation().id;
    state.active_tree = Some(tree_c);
    state.message_citations.insert(
        msgs_c[0],
        vec![KnowledgeCitation {
            index: 1,
            folder_id: "docs".into(),
            folder_name: "docs".into(),
            path: "README.md".into(),
            start_line: 1,
            end_line: 1,
            excerpt: "Direct entry".into(),
            url: None,
            file_status: KnowledgeFileStatus::Unknown,
        }],
    );
    state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: conv_c_id,
    });
    assert!(state.message_citations.is_empty());
}

#[test]
fn message_citations_bounded_across_many_rag_conversations_preserving_active() {
    let mut state = ShaleUiState::default();

    // Active conversation A has 5 RAG-grounded messages.
    let (tree_a, msgs_a) = build_rag_tree("Active RAG Thread", 5);
    let conv_a_id = tree_a.conversation().id;
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a),
    });
    for (ix, &msg_id) in msgs_a.iter().enumerate() {
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: conv_a_id,
            message_id: msg_id,
            citations: vec![test_core_citation(&format!("active-{ix}"))],
        });
    }

    // Flood with citations from many background conversations while A remains active.
    let total_bg = MAX_CACHED_MESSAGE_CITATIONS + 64;
    let mut bg_msg_ids = Vec::with_capacity(total_bg);
    for ix in 0..total_bg {
        let bg_conv_id = ConversationId::new();
        let bg_msg_id = MessageId::new();
        bg_msg_ids.push(bg_msg_id);
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: bg_conv_id,
            message_id: bg_msg_id,
            citations: vec![test_core_citation(&format!("bg-{ix}"))],
        });
        assert!(
            state.message_citations.len() <= MAX_CACHED_MESSAGE_CITATIONS,
            "message_citations exceeded cap during background RAG flood: {}",
            state.message_citations.len()
        );
    }

    assert_eq!(state.message_citations.len(), MAX_CACHED_MESSAGE_CITATIONS);
    assert_eq!(
        state.message_citation_conversations.len(),
        MAX_CACHED_MESSAGE_CITATIONS
    );
    assert_eq!(
        state.message_citation_order.len(),
        MAX_CACHED_MESSAGE_CITATIONS
    );

    // Every citation belonging to the active conversation must remain intact.
    for &msg_id in &msgs_a {
        assert!(
            state.message_citations.contains_key(&msg_id),
            "active-conversation citation {msg_id} was evicted by background conversations"
        );
    }
    // Oldest background citations must have been evicted; most recent must remain.
    assert!(!state.message_citations.contains_key(&bg_msg_ids[0]));
    assert!(
        state
            .message_citations
            .contains_key(bg_msg_ids.last().expect("bg"))
    );

    // Now switch across many distinct RAG-grounded conversations sequentially.
    let switch_count = MAX_CACHED_MESSAGE_CITATIONS + 40;
    let mut last_active_msgs = Vec::new();
    for ix in 0..switch_count {
        let (tree, msgs) = build_rag_tree(&format!("Switched RAG {ix}"), 2);
        let conv_id = tree.conversation().id;
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });
        for (m_ix, &msg_id) in msgs.iter().enumerate() {
            state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
                conversation_id: conv_id,
                message_id: msg_id,
                citations: vec![test_core_citation(&format!("sw-{ix}-{m_ix}"))],
            });
        }
        assert!(
            state.message_citations.len() <= MAX_CACHED_MESSAGE_CITATIONS,
            "message_citations exceeded cap after switch {ix}: {}",
            state.message_citations.len()
        );
        last_active_msgs = msgs;
    }

    assert_eq!(state.message_citations.len(), MAX_CACHED_MESSAGE_CITATIONS);
    assert_eq!(
        state.message_citation_conversations.len(),
        state.message_citations.len()
    );
    assert_eq!(
        state.message_citation_order.len(),
        state.message_citations.len()
    );
    for &msg_id in &last_active_msgs {
        assert!(
            state.message_citations.contains_key(&msg_id),
            "currently active conversation citation must remain immediately visible"
        );
    }
}

#[test]
fn message_citations_revisit_refreshes_lru_and_caps_single_long_conversation() {
    let mut state = ShaleUiState::default();

    // Load Thread A and Thread B with one cited message each.
    let (tree_a, msgs_a) = build_rag_tree("Thread A", 1);
    let conv_a_id = tree_a.conversation().id;
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a.clone()),
    });
    state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
        conversation_id: conv_a_id,
        message_id: msgs_a[0],
        citations: vec![test_core_citation("thread-a")],
    });

    let (tree_b, msgs_b) = build_rag_tree("Thread B", 1);
    let conv_b_id = tree_b.conversation().id;
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_b),
    });
    state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
        conversation_id: conv_b_id,
        message_id: msgs_b[0],
        citations: vec![test_core_citation("thread-b")],
    });

    // Revisit Thread A so its citation becomes more recent than Thread B's.
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a),
    });

    // Switch through MAX_CACHED_MESSAGE_CITATIONS - 1 new threads (forcing 1 eviction).
    for ix in 0..(MAX_CACHED_MESSAGE_CITATIONS - 1) {
        let (tree, msgs) = build_rag_tree(&format!("Filler {ix}"), 1);
        let conv_id = tree.conversation().id;
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: conv_id,
            message_id: msgs[0],
            citations: vec![test_core_citation(&format!("filler-{ix}"))],
        });
    }

    assert_eq!(state.message_citations.len(), MAX_CACHED_MESSAGE_CITATIONS);
    assert!(
        !state.message_citations.contains_key(&msgs_b[0]),
        "least-recently-visited Thread B citation should be evicted first"
    );
    assert!(
        state.message_citations.contains_key(&msgs_a[0]),
        "recently-revisited Thread A citation should survive the first eviction"
    );

    // Updating an existing message's citations must replace in place without duplicating
    // entries, and an empty citation update removes the entry cleanly.
    let (long_tree, long_msgs) =
        build_rag_tree("Single Long RAG Thread", MAX_CACHED_MESSAGE_CITATIONS + 20);
    let long_conv_id = long_tree.conversation().id;
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(long_tree),
    });
    for (ix, &msg_id) in long_msgs.iter().enumerate() {
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: long_conv_id,
            message_id: msg_id,
            citations: vec![test_core_citation(&format!("long-{ix}"))],
        });
        assert!(state.message_citations.len() <= MAX_CACHED_MESSAGE_CITATIONS);
    }

    assert_eq!(state.message_citations.len(), MAX_CACHED_MESSAGE_CITATIONS);
    assert_eq!(
        state.message_citation_order.len(),
        MAX_CACHED_MESSAGE_CITATIONS
    );
    // Oldest 20 messages from the single over-cap conversation were evicted; newest survive.
    for &old_id in &long_msgs[..20] {
        assert!(!state.message_citations.contains_key(&old_id));
    }
    for &recent_id in &long_msgs[20..] {
        assert!(state.message_citations.contains_key(&recent_id));
    }

    let last_id = *long_msgs.last().expect("last msg");
    state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
        conversation_id: long_conv_id,
        message_id: last_id,
        citations: vec![test_core_citation("updated-last")],
    });
    assert_eq!(state.message_citations.len(), MAX_CACHED_MESSAGE_CITATIONS);
    assert_eq!(
        state.message_citation_order.len(),
        MAX_CACHED_MESSAGE_CITATIONS
    );
    assert_eq!(
        state.message_citations[&last_id][0].path,
        "notes/updated-last.md"
    );

    state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
        conversation_id: long_conv_id,
        message_id: last_id,
        citations: Vec::new(),
    });
    assert!(!state.message_citations.contains_key(&last_id));
    assert!(!state.message_citation_conversations.contains_key(&last_id));
    assert_eq!(
        state.message_citations.len(),
        MAX_CACHED_MESSAGE_CITATIONS - 1
    );
    assert_eq!(
        state.message_citation_order.len(),
        MAX_CACHED_MESSAGE_CITATIONS - 1
    );
}

#[test]
fn message_citations_active_eviction_invalidates_both_incoming_and_evicted_rows() {
    let mut state = ShaleUiState::default();

    // Single active conversation with MAX_CACHED_MESSAGE_CITATIONS + 1 assistant turns,
    // plus one sibling branch message on the last turn to test off-branch arrivals.
    let (mut tree, msgs) =
        build_rag_tree("Active Eviction Effects", MAX_CACHED_MESSAGE_CITATIONS + 1);
    let conv_id = tree.conversation().id;
    let last_active_id = *msgs.last().expect("257th assistant msg");
    let last_parent = tree.get(last_active_id).and_then(|m| m.parent_id);
    let off_branch_msg = Message::assistant(
        conv_id,
        last_parent,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Sibling branch answer [1].",
        MessageStatus::Complete,
    );
    let off_branch_id = off_branch_msg.id;
    tree.insert_message(off_branch_msg)
        .expect("insert off-branch assistant");
    tree.conversation_mut().active_leaf = Some(last_active_id);

    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });

    // Fill the cache with 1 inactive citation and MAX_CACHED_MESSAGE_CITATIONS - 1 active
    // citations, then add the 256th active citation: inactive eviction must only remeasure
    // the incoming active row.
    let bg_conv_id = ConversationId::new();
    let bg_msg_id = MessageId::new();
    let bg_effect = state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
        conversation_id: bg_conv_id,
        message_id: bg_msg_id,
        citations: vec![test_core_citation("inactive-bg")],
    });
    assert!(bg_effect.remeasure_rows().is_empty());

    for (ix, &msg_id) in msgs[..MAX_CACHED_MESSAGE_CITATIONS].iter().enumerate() {
        let expected_row = state.active_row_index(msg_id).expect("active row");
        let eff = state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: conv_id,
            message_id: msg_id,
            citations: vec![test_core_citation(&format!("active-{ix}"))],
        });
        assert_eq!(eff.remeasure_row, Some(expected_row));
        assert!(
            eff.extra_remeasure_rows.is_empty(),
            "inactive eviction should not invalidate any second active row"
        );
        assert_eq!(eff.remeasure_rows(), vec![expected_row]);
    }
    assert!(!state.message_citations.contains_key(&bg_msg_id));
    assert_eq!(state.message_citations.len(), MAX_CACHED_MESSAGE_CITATIONS);

    // Expand Sources on the oldest cited active message, then load citations for the 257th.
    let oldest_id = msgs[0];
    let oldest_row = state.active_row_index(oldest_id).expect("oldest row");
    let incoming_row = state
        .active_row_index(last_active_id)
        .expect("incoming 257th row");
    state.expanded_sources.insert(oldest_id);

    let eviction_effect = state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
        conversation_id: conv_id,
        message_id: last_active_id,
        citations: vec![test_core_citation("active-256")],
    });

    assert!(!state.message_citations.contains_key(&oldest_id));
    assert!(
        !state
            .message_citation_conversations
            .contains_key(&oldest_id)
    );
    assert!(
        !state.expanded_sources.contains(&oldest_id),
        "evicted message must also be removed from expanded_sources"
    );
    assert!(state.message_citations.contains_key(&last_active_id));
    assert_eq!(eviction_effect.remeasure_row, Some(incoming_row));
    assert_eq!(eviction_effect.extra_remeasure_rows, vec![oldest_row]);
    assert_eq!(
        eviction_effect.remeasure_rows(),
        vec![incoming_row, oldest_row]
    );

    // Loading citations for an off-branch message of the active conversation evicts the next
    // oldest active-branch citation (`msgs[1]`) and must still request remeasurement for it.
    let second_oldest_id = msgs[1];
    let second_oldest_row = state
        .active_row_index(second_oldest_id)
        .expect("second oldest row");
    assert!(state.active_row_index(off_branch_id).is_none());
    let off_branch_effect = state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
        conversation_id: conv_id,
        message_id: off_branch_id,
        citations: vec![test_core_citation("off-branch")],
    });
    assert!(!state.message_citations.contains_key(&second_oldest_id));
    assert_eq!(off_branch_effect.remeasure_row, Some(second_oldest_row));
    assert!(off_branch_effect.extra_remeasure_rows.is_empty());
    assert_eq!(off_branch_effect.remeasure_rows(), vec![second_oldest_row]);
}
