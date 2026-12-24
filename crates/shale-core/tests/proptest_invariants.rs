//! Property-based adversarial tests for `ConversationTree` invariants and
//! Shale's native Markdown, LaTeX math, and Mermaid parsers.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashSet;

use proptest::prelude::*;
use shale_core::diff::extract_fenced_artifacts;
use shale_core::markdown::{split_markdown_blocks, split_rich_blocks, split_rich_frozen_and_tail};
use shale_core::math::{find_math_spans, parse_latex_detailed, render_inline_math_unicode};
use shale_core::mermaid::parse_and_layout_mermaid;
use shale_core::provider::{ProviderKind, TokenUsage};
use shale_core::tokens::{TokenEstimator, estimate_tokens};
use shale_core::tree::{Conversation, ConversationTree, Message, MessageStatus};

#[derive(Debug, Clone)]
enum TreeOp {
    InsertRoot {
        is_assistant: bool,
        tokens: u64,
    },
    InsertChild {
        parent_ix: usize,
        is_assistant: bool,
        tokens: u64,
    },
    SwitchSibling {
        node_ix: usize,
        delta: isize,
    },
    SwitchToBranch {
        node_ix: usize,
    },
    ForkAt {
        node_ix: usize,
    },
    RemoveSubtree {
        node_ix: usize,
    },
    RoundtripFromMessages,
}

fn tree_op_strategy() -> impl Strategy<Value = TreeOp> {
    prop_oneof![
        3 => (any::<bool>(), 0u64..5_000).prop_map(|(is_assistant, tokens)| TreeOp::InsertRoot {
            is_assistant,
            tokens,
        }),
        8 => (0usize..64, any::<bool>(), 0u64..5_000).prop_map(
            |(parent_ix, is_assistant, tokens)| TreeOp::InsertChild {
                parent_ix,
                is_assistant,
                tokens,
            }
        ),
        4 => (0usize..64, prop_oneof![Just(-1isize), Just(1isize)]).prop_map(
            |(node_ix, delta)| TreeOp::SwitchSibling { node_ix, delta }
        ),
        4 => (0usize..64).prop_map(|node_ix| TreeOp::SwitchToBranch { node_ix }),
        2 => (0usize..64).prop_map(|node_ix| TreeOp::ForkAt { node_ix }),
        1 => (0usize..64).prop_map(|node_ix| TreeOp::RemoveSubtree { node_ix }),
        2 => Just(TreeOp::RoundtripFromMessages),
    ]
}

fn assert_tree_invariants(tree: &ConversationTree) {
    let all: Vec<&Message> = tree.all_messages().collect();
    let count = all.len();
    assert_eq!(tree.len(), count);

    let mut ids = HashSet::with_capacity(count);
    for msg in &all {
        assert!(ids.insert(msg.id), "duplicate message id in tree");
        assert_eq!(msg.conversation_id, tree.conversation().id);
        if let Some(pid) = msg.parent_id {
            assert!(tree.get(pid).is_some(), "missing parent referenced by node");
            assert_ne!(pid, msg.id, "self-cycle detected");
        }
    }

    if let Some(leaf) = tree.conversation().active_leaf {
        assert!(tree.get(leaf).is_some(), "active_leaf must exist in tree");
        let path = tree.active_path(leaf);
        assert!(
            !path.is_empty(),
            "active_path for valid leaf must be non-empty"
        );
        assert_eq!(path.last().map(|m| m.id), Some(leaf));
        assert_eq!(path.first().and_then(|m| m.parent_id), None);

        let mut seen = HashSet::with_capacity(path.len());
        for pair in path.windows(2) {
            assert_eq!(pair[1].parent_id, Some(pair[0].id));
        }
        for m in &path {
            assert!(seen.insert(m.id), "cycle detected in active_path");
        }
    } else {
        assert!(tree.is_empty(), "non-empty tree must have an active_leaf");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn conversation_tree_preserves_invariants_across_random_operations(
        ops in prop::collection::vec(tree_op_strategy(), 1..60)
    ) {
        let mut tree = ConversationTree::new(Conversation::new("Proptest Conversation"));
        let mut known_ids = Vec::new();

        for (step, op) in ops.into_iter().enumerate() {
            match op {
                TreeOp::InsertRoot { is_assistant, tokens } => {
                    let mut msg = if is_assistant {
                        Message::assistant(
                            tree.conversation().id,
                            None,
                            ProviderKind::Anthropic,
                            "claude-sonnet-5-5",
                            format!("root-{step}"),
                            MessageStatus::Complete,
                        )
                    } else {
                        Message::user(tree.conversation().id, None, format!("root-{step}"))
                    };
                    if is_assistant {
                        msg.usage = Some(TokenUsage {
                            input_tokens: tokens,
                            output_tokens: tokens / 2,
                            ..Default::default()
                        });
                    }
                    let id = tree.insert_message(msg).expect("insert root");
                    known_ids.push(id);
                }
                TreeOp::InsertChild { parent_ix, is_assistant, tokens } => {
                    let parent = (!known_ids.is_empty()).then(|| known_ids[parent_ix % known_ids.len()]);
                    let mut msg = if is_assistant {
                        Message::assistant(
                            tree.conversation().id,
                            parent,
                            ProviderKind::OpenAi,
                            "gpt-6.2-sol",
                            format!("child-{step}"),
                            MessageStatus::Complete,
                        )
                    } else {
                        Message::user(tree.conversation().id, parent, format!("child-{step}"))
                    };
                    if is_assistant {
                        msg.usage = Some(TokenUsage {
                            input_tokens: tokens,
                            output_tokens: tokens / 2,
                            ..Default::default()
                        });
                    }
                    let id = tree.insert_message(msg).expect("insert child");
                    known_ids.push(id);
                }
                TreeOp::SwitchSibling { node_ix, delta } => {
                    if !known_ids.is_empty() {
                        let target = known_ids[node_ix % known_ids.len()];
                        let _ = tree.switch_sibling(target, delta);
                    }
                }
                TreeOp::SwitchToBranch { node_ix } => {
                    if !known_ids.is_empty() {
                        let target = known_ids[node_ix % known_ids.len()];
                        tree.switch_to_branch(target).expect("switch_to_branch");
                    }
                }
                TreeOp::ForkAt { node_ix } => {
                    if !known_ids.is_empty() {
                        let pivot = known_ids[node_ix % known_ids.len()];
                        let forked = tree
                            .fork_from(pivot, format!("Fork {step}"))
                            .expect("fork_from");
                        assert_tree_invariants(&forked);
                        for m in forked.all_messages() {
                            prop_assert!(m.usage.is_none());
                            prop_assert!(m.latency.is_none());
                        }
                    }
                }
                TreeOp::RemoveSubtree { node_ix } => {
                    if !known_ids.is_empty() {
                        let target = known_ids[node_ix % known_ids.len()];
                        let len_before = tree.len();
                        let removed = tree.remove_subtree(target).expect("remove_subtree");
                        prop_assert_eq!(tree.len(), len_before - removed.len());
                        known_ids.retain(|id| !removed.contains(id));
                        prop_assert_eq!(known_ids.len(), tree.len());
                        if let Some(leaf) = tree.conversation().active_leaf {
                            prop_assert!(tree.children_of(Some(leaf)).is_empty());
                        }
                    }
                }
                TreeOp::RoundtripFromMessages => {
                    let conv = tree.conversation().clone();
                    let msgs: Vec<Message> = tree.all_messages().cloned().collect();
                    let rebuilt = ConversationTree::from_messages(conv.clone(), msgs.clone())
                        .expect("from_messages");
                    assert_tree_invariants(&rebuilt);
                    prop_assert_eq!(rebuilt.len(), tree.len());
                    let json = serde_json::to_string(&(conv, msgs)).expect("serialize snapshot");
                    let (dec_conv, dec_msgs): (Conversation, Vec<Message>) =
                        serde_json::from_str(&json).expect("deserialize snapshot");
                    let decoded = ConversationTree::from_messages(dec_conv, dec_msgs)
                        .expect("rebuild from json");
                    assert_tree_invariants(&decoded);
                    prop_assert_eq!(decoded.len(), tree.len());
                }
            }

            assert_tree_invariants(&tree);
        }
    }

    #[test]
    fn markdown_math_and_mermaid_parsers_never_panic_on_arbitrary_utf8(
        input in ".{0,512}"
    ) {
        let _ = split_markdown_blocks(&input);
        let _ = find_math_spans(&input);
        let _ = parse_latex_detailed(&input);
        let _ = render_inline_math_unicode(&input);
        let _ = parse_and_layout_mermaid(&input);
    }

    #[test]
    fn parsers_handle_adversarial_delimiter_storms(
        tokens in prop::collection::vec(
            prop_oneof![
                Just("```"),
                Just("~~~"),
                Just("$$"),
                Just("$"),
                Just("\\frac{"),
                Just("}"),
                Just("\\left("),
                Just("\\right)"),
                Just("flowchart TD\n"),
                Just("A --> B\n"),
                Just("subgraph S\n"),
                Just("end\n"),
                Just("| a | b |\n"),
                Just("\n"),
                Just("αβγ"),
            ],
            0..80
        )
    ) {
        let joined = tokens.concat();
        let _ = split_markdown_blocks(&joined);
        let _ = parse_latex_detailed(&joined);
        let _ = render_inline_math_unicode(&joined);
        let _ = parse_and_layout_mermaid(&joined);
    }

    #[test]
    fn rich_blocks_cover_all_text_in_order_for_nested_math(
        tokens in prop::collection::vec(
            prop_oneof![
                3 => Just("\n"),
                2 => Just("$$"),
                1 => Just("\\["),
                1 => Just("\\]"),
                2 => Just("  "),
                2 => Just("    "),
                1 => Just("\t"),
                2 => Just("- "),
                1 => Just("10. "),
                1 => Just("> "),
                1 => Just("```"),
                1 => Just("`"),
                1 => Just("x"),
                1 => Just("α"),
                1 => Just("\r\n"),
            ],
            0..60
        )
    ) {
        let input = tokens.concat();
        let mut cursor = 0usize;
        for block in split_rich_blocks(&input) {
            let range = block.byte_range();
            prop_assert!(range.start >= cursor && range.end > range.start);
            // Nothing but blank lines and list indentation may fall between blocks.
            prop_assert!(input[cursor..range.start].trim().is_empty());
            cursor = range.end;
        }
        prop_assert!(input[cursor..].trim().is_empty());
        let (frozen, tail) = split_rich_frozen_and_tail(&input);
        prop_assert_eq!(&input[frozen..], tail);
    }

    #[test]
    fn fenced_artifact_ranges_stay_ordered_and_in_bounds_for_nested_containers(
        tokens in prop::collection::vec(
            prop_oneof![
                Just("```"),
                Just("~~~"),
                Just("- "),
                Just("1. "),
                Just("> "),
                Just(" "),
                Just("    "),
                Just("\t"),
                Just("\n"),
                Just("\r\n"),
                Just("αβγ"),
            ],
            0..80
        )
    ) {
        let input = tokens.concat();
        let mut previous_end = 0;
        for artifact in extract_fenced_artifacts(&input) {
            prop_assert!(artifact.start >= previous_end);
            prop_assert!(artifact.start < artifact.end);
            prop_assert!(input.get(artifact.byte_range()).is_some());
            previous_end = artifact.end;
        }
    }

    #[test]
    fn token_estimator_is_independent_of_how_text_is_split(
        pieces in prop::collection::vec("[a-c0-2 \t\r\n=;éж世🦀]{0,12}", 0..40)
    ) {
        let mut estimator = TokenEstimator::default();
        let mut text = String::new();
        for piece in &pieces {
            estimator.push_str(piece);
            text.push_str(piece);
            prop_assert_eq!(estimator.tokens(), estimate_tokens(&text));
            prop_assert_eq!(estimator.byte_len(), text.len());
        }
    }
}
