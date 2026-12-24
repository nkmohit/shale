//! Comprehensive unit and edge-case test suite for `shale-core`'s prompt library,
//! Myers/LCS line-diff & artifact detection engine, and context-window / compaction /
//! auto-title / spend guardrail primitives.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;

use std::time::Instant;

use shale_core::{
    ArtifactKind, Attachment, AttachmentId, AttachmentKind, BudgetStatus, BudgetThresholds,
    CompactionConfig, ContextWindowBudget, ConversationId, DEFAULT_AUTO_TITLE_MAX_CHARS, DiffLine,
    FALLBACK_CONVERSATION_TITLE, Message, MessageStatus, PromptBuiltinContext, PromptCategory,
    PromptError, PromptImportMode, PromptLibrary, PromptTemplate, ProviderKind, Role, SideCellKind,
    SpendGuardrail, SpendScope, SpendStatus, build_compaction_prompt, build_side_by_side,
    build_side_by_side_hunks, calculate_context_budget, collapse_hunks, compute_line_diff,
    detect_artifact_kind, discover_template_variables, evaluate_session_and_monthly_spend,
    extract_fenced_artifacts, format_unified_diff, generate_auto_title,
    generate_auto_title_with_max_chars, parse_slash_invocation, parse_unified_diff,
    plan_branch_compaction, plan_branch_compaction_for_budget, render_template_with,
};

mod budget_compaction_and_titles;
mod diff_and_artifacts;
mod prompts;
