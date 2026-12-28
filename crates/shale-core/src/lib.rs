//! Pure domain models, conversation tree engine, provider contracts, theme tokens,
//! and UI/backend event protocol for Shale.
//!
//! This crate intentionally contains zero UI, networking, or disk I/O dependencies.

// `clippy.toml` in this crate lists the I/O that it must not perform.
#![deny(clippy::disallowed_methods, clippy::disallowed_types)]

pub mod analytics;
pub mod arena;
pub mod artifact;
pub mod branch_choice;
pub mod context_budget;
pub mod diff;
pub mod draft;
pub mod elicitation;
pub mod error;
pub mod events;
pub mod filename;
pub mod folder_setup;
pub mod format;
pub mod hidden_text;
pub mod html_export;
pub mod ids;
pub mod image;
pub mod image_tokens;
pub mod jsonc;
pub mod library;
pub mod local_models;
pub mod local_runtime;
pub mod locale;
pub mod markdown;
pub mod math;
pub mod mcp;
pub mod mcp_context;
pub mod mcp_credentials;
pub mod mention;
pub mod mermaid;
pub mod open_target;
pub mod outside_text;
pub mod panic;
pub mod preset;
pub mod prompts;
pub mod provider;
pub mod provider_choice;
pub mod rating;
pub mod reply_pricing;
pub mod request_limits;
pub mod request_snapshot;
pub mod save;
pub mod session;
pub mod shortcut;
pub mod text;
pub mod text_encoding;
pub mod theme;
pub mod theme_contrast;
pub mod think;
pub mod throughput;
pub mod tokens;
pub mod tool_media;
pub mod tree;
pub mod usage_by_day;
pub mod vision;
pub mod voice;
pub mod web_search;

pub use analytics::{
    CostPeriod, CostSummary, ModelCostBreakdown, SNIPPET_CLOSE, SNIPPET_OPEN, SearchArchivedScope,
    SearchHit, SearchHitSource, SearchOptions, SearchPage, SearchSort, UsageRecord, UsageSource,
};
pub use arena::{
    ARENA_ELO_K, ARENA_INITIAL_ELO, ArenaAttemptUsage, ArenaColumn, ArenaContext, ArenaHeadToHead,
    ArenaLeaderboard, ArenaLeaderboardBuilder, ArenaModelStanding, ArenaSession,
    ArenaSessionSummary, MAX_ARENA_COLUMNS,
};
pub use artifact::{
    ArtifactHistory, ArtifactRevision, DEFAULT_DIFF_CONTEXT_LINES, MIN_REVISION_SIMILARITY_PERCENT,
    MIN_STRUCTURED_BLOCK_LINES, MIN_SUBSTANTIAL_CODE_LINES, extract_branch_artifacts,
    extract_message_artifacts, extract_tree_artifacts, format_line_quote,
    has_versions_on_other_branches, sanitize_artifact_filename,
};
pub use context_budget::{
    BudgetStatus, BudgetThresholds, COMPACTION_PROMPT_HEADER, CombinedSpendEvaluation,
    CompactionConfig, CompactionPlan, ContextBudgetBreakdown, ContextWindowBudget,
    DEFAULT_AUTO_TITLE_MAX_CHARS, DEFAULT_COMPACTION_SUGGEST_PCT, DEFAULT_CRITICAL_THRESHOLD_PCT,
    DEFAULT_WARNING_THRESHOLD_PCT, FALLBACK_CONVERSATION_TITLE, KNOWLEDGE_RESERVE_TOKENS,
    MAX_KNOWLEDGE_CONTEXT_CHARS, RequestContents, SpendEvaluation, SpendGuardrail, SpendScope,
    SpendStatus, TokenCalibration, TrimmedHistory, build_compaction_prompt,
    calculate_context_budget, calculate_context_budget_from_history_tokens,
    calculate_context_budget_from_history_tokens_with_thresholds,
    calculate_context_budget_with_thresholds, evaluate_session_and_monthly_spend,
    format_compaction_message_body, generate_auto_title, generate_auto_title_with_max_chars,
    max_input_tokens, plan_branch_compaction, plan_branch_compaction_for_budget,
    reserved_output_tokens, scale_tokens, trim_history_to_context_window,
    truncate_conversation_title,
};
pub use diff::{
    ArtifactKind, DetectedArtifact, DiffHunk, DiffLine, DiffStats, LineDiff,
    MAX_MYERS_COMBINED_LINES, SideBySideHunk, SideBySideRow, SideCell, SideCellKind,
    build_side_by_side, build_side_by_side_hunks, collapse_hunks, compute_line_diff,
    detect_artifact_kind, extract_fenced_artifacts, format_unified_diff, parse_unified_diff,
};
pub use draft::{ComposerTarget, UnsentDraft};
pub use elicitation::{
    ElicitationField, ElicitationFieldKind, ElicitationKind, ElicitationOption, ElicitationRequest,
    ElicitationResponse, ElicitationTextFormat, ElicitationUrlWarning,
};
pub use error::{CoreError, CoreResult};
pub use events::{
    ActivePreset, AppCommand, AppPreferences, ArenaRequest, ArenaTarget,
    AttachmentBlobMaintenanceSummary, AutoContextMode, AutoTitleMode,
    ConversationKnowledgeOverride, ConversationSummary, CoreEvent,
    DEFAULT_AUTO_COMPACT_THRESHOLD_PCT, DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT, DEFAULT_MAX_TOOL_ROUNDS,
    DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS, DEFAULT_SYSTEM_DARK_THEME, DEFAULT_SYSTEM_LIGHT_THEME,
    DatabaseCompactionResult, DatabaseMaintenanceStatus, DecodedPreferences,
    DiscoveredRuntimeSummary, ExportFormat, ExternalAppKind, GlobalHotkeyState, GlobalHotkeyStatus,
    ImportSummary, IndexedFileEntry, KnowledgeCitation, KnowledgeEmbeddingConfig,
    KnowledgeFileStatus, KnowledgeFolderProposal, KnowledgeFolderSummary, KnowledgeIndexReport,
    KnowledgeIndexRun, KnowledgeIndexState, KnowledgePreviewHit, KnowledgeSkipReason,
    KnowledgeSkippedFile, MAX_AUTO_COMPACT_THRESHOLD_PCT, MAX_MAX_TOOL_ROUNDS,
    MAX_RESPONSE_HEADER_TIMEOUT_SECS, MIN_AUTO_COMPACT_THRESHOLD_PCT, MIN_MAX_TOOL_ROUNDS,
    MIN_RESPONSE_HEADER_TIMEOUT_SECS, Notice, NoticeScope, NotificationDuration, NotificationLevel,
    PreferenceChange, SearchIndexStatus, SendMode, StoredData, SyncStatus, TokenMeasurement,
    ToolRefusal, UpdateCheckStatus, UpdateDownloadStatus, is_safe_knowledge_relative_path,
};

/// Shared workspace application version derived from `CARGO_PKG_VERSION`.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub use filename::{ascii_fallback_file_name, export_filename_stem, portable_file_name};
pub use folder_setup::{
    FolderContext, FolderSaveOutcome, FolderSettings, FolderSetup, ImportedSetupOffer,
    InstructionLayers, PromptSource, ResolvedInstructions, folder_setup, resolve_instructions,
};
pub use hidden_text::{
    hidden_char_chip, is_invisible_char, reveal_hidden_chars, strip_invisible_chars,
    strip_terminal_codes,
};
pub use html_export::{
    HtmlExportOptions, HtmlExportReport, REDACTION_FINDS, REDACTION_MISSES, RedactionCounts,
};
pub use ids::{
    ArenaSessionId, AttachmentId, ConversationId, ElicitationId, FolderId, McpRequestId, MessageId,
    PresetId, ProviderId, ToolCallId, VoiceSessionId, WindowId,
};
pub use image::{MAX_IMAGE_BYTES, sniff_image_mime};
pub use image_tokens::{ImageSize, ImageTokenRule};
pub use local_models::{
    InstalledLocalModel, LocalModelPullOutcome, LocalModelPullProgress, LocalModelPullStage,
};
pub use local_runtime::{
    DEFAULT_LOCAL_CONTEXT_TOKENS, KeepLoaded, LoadedModel, ModelHost, OllamaSettings,
    ServedContext, is_hosted_ollama, is_ollama_cloud_model, ollama_model_key, same_ollama_model,
    server_address,
};
pub use locale::UiLocale;
pub use markdown::{
    ListTextDedenter, MarkdownBlock, MarkdownBlockKind, RichBlock, escape_math_fences,
    split_finished_rich_blocks, split_frozen_and_tail, split_markdown_blocks, split_rich_blocks,
    split_rich_frozen_and_tail,
};
pub use math::{
    AccentKind, MAX_MATH_DEPTH, MAX_MATH_INPUT_BYTES, MAX_MATH_TOKENS, MAX_MATRIX_CELLS, MathNode,
    MathSegment, MathSpace, MathSpan, MathStyle, MatrixStyle, ParsedMath, find_math_spans,
    parse_latex, parse_latex_detailed, render_inline_math_unicode, render_latex_unicode,
    split_inline_math,
};
pub use mcp::{
    CANCELLED_AFTER_START_MESSAGE, DEFAULT_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS,
    MIN_MCP_TOOL_TIMEOUT_SECS, McpAuthStatus, McpOAuthIndex, McpOAuthIndexStore, McpServerAuth,
    McpServerConfig, McpServerStatus, McpToolAnnotations, McpToolHint, McpToolSpec, McpTransport,
    ToolApprovalState, ToolCallOutput, ToolCallRecord, USER_CANCELLED_REASON,
};
pub use mcp_context::{
    McpCatalog, McpCompletionRef, McpListFailure, McpPromptArgument, McpPromptSpec,
    McpResourceSpec, McpResourceTemplateSpec, UriTemplateVariable, expand_uri_template,
    uri_template_variables,
};
pub use mention::{
    MentionCategory, MentionTrigger, decode_base64, decode_base64_utf8, encode_base64,
    parse_mention_trigger, strip_mention_trigger,
};
pub use mermaid::{
    DiagramKind, EdgeStyle, FlowDirection, LayoutEdge, LayoutGraph, LayoutGroup, LayoutNode,
    LayoutPoint, MAX_MERMAID_EDGES, MAX_MERMAID_INPUT_BYTES, MAX_MERMAID_LABEL_CHARS,
    MAX_MERMAID_NESTING, MAX_MERMAID_NODES, MermaidError, NodeShape, parse_and_layout_mermaid,
};
pub use open_target::{
    ImportFileKind, ImportFileProposal, MAX_MCP_CONFIG_JSON_BYTES, MAX_MCP_NAME_CHARS,
    MAX_OPEN_FILE_PATH_BYTES, MAX_OPEN_TARGETS_PER_LAUNCH, MAX_OPEN_URL_BYTES,
    MAX_PREFILL_PROMPT_BYTES, McpInstallProposal, OPEN_FILE_EXTENSIONS, OpenTarget,
    OpenTargetError, OpenUiAction, SHALE_URL_SCHEME, SettingsSection, ShaleUrlAction,
    is_url_like_arg, parse_file_url, parse_open_url, parse_shale_url, percent_decode_strict,
    percent_encode_utf8, validate_cli_file_path, validate_open_file_path,
};
pub use outside_text::{
    EXTERNAL_PROMPT_LABEL, OUTSIDE_TEXT_SUMMARY_NOTE, OutsideText, TextOrigin,
    clean_imported_messages, clean_json_strings, clean_outside_text, decode_inline_attachment_text,
    format_attachment_text, format_attachment_text_with_limit, format_tool_call_label,
    origins_in_messages, origins_that_suspend_grants, sanitize_attachment_label,
};
pub use panic::{catch_expected_panic, is_panic_expected};
pub use preset::{AssistantPreset, LOCAL_PRIVATE_PRESET_ID, PresetInstance, builtin_presets};
pub use prompts::{
    BUILTIN_PROMPT_VARIABLES, PROMPT_LIBRARY_SCHEMA_VERSION, PromptBuiltinContext, PromptCategory,
    PromptError, PromptImportMode, PromptImportReport, PromptLibrary, PromptLibraryExport,
    PromptSearchMatch, PromptTemplate, PromptVariable, RenderedPrompt, builtin_prompt_templates,
    discover_template_variables, is_builtin_variable, parse_slash_invocation, render_template_with,
};
pub use provider::{
    DEFAULT_ANTHROPIC_FAST_MODEL_ID, DEFAULT_GOOGLE_FAST_MODEL_ID, DEFAULT_GOOGLE_MODEL_ID,
    DEFAULT_LOCAL_MODEL_ID, DEFAULT_MODEL_ID, DEFAULT_OPENAI_FAST_MODEL_ID,
    DEFAULT_OPENAI_MODEL_ID, DEFAULT_QUICK_ASK_MODEL_ID, LongContextPricing, MAX_FALLBACK_ATTEMPTS,
    ModelInfo, ModelParams, ModelPricing, ProviderConfig, ProviderErrorClass, ProviderKind,
    ReasoningEffort, ResponseLatency, SecretKey, SecretStore, SecretTransaction, TokenUsage,
    builtin_model_catalog, default_image_price_usd, default_model_pricing,
    default_model_pricing_at, estimate_cost_for_model, estimate_cost_for_model_at,
    estimate_cost_with_images, estimate_cost_with_images_at, is_image_generation_model,
    is_quota_message, is_quota_message_lower, is_rate_limit_message, is_rate_limit_message_lower,
    is_rate_limit_or_quota_message, is_rate_limit_or_quota_message_lower, next_image_price_usd,
    pricing_change_instants, pricing_for_model_at, scheduled_model_pricing_at, should_fall_back,
};
pub use provider_choice::{
    EndpointClass, ProviderChoiceError, endpoint_class, only_card_of_kind, resolve_provider_card,
};
pub use rating::{MAX_RATING_NOTE_CHARS, ModelRatings, RatedReply, ReplyRating, Thumb};
pub use reply_pricing::{
    LOCAL_RUNTIME_ACCOUNTS, ProviderPrice, ReplyPricing, reply_cost_usd, unknown_cost_note,
};
pub use request_limits::{
    AttachmentRefusal, DOCUMENT_JSON_BYTES, ImageUsage, MAX_PDF_BYTES, MAX_STORED_IMAGE_BYTES,
    PDF_MIME_TYPE, PdfLimits, RequestLimits, is_first_party_anthropic, pdf_limits, request_limits,
    supports_native_pdf,
};
pub use request_snapshot::{
    MAX_REQUEST_SNAPSHOT_BYTES, MAX_REQUEST_SNAPSHOT_MESSAGES, MAX_REQUEST_SNAPSHOT_ROUNDS,
    MAX_REQUEST_SNAPSHOT_TOOLS, MAX_REQUEST_TEXT_FIELD_BYTES, MAX_REQUEST_TOOL_SCHEMA_BYTES,
    MAX_STORED_REQUEST_SNAPSHOT_TOTAL_BYTES, MAX_STORED_REQUEST_SNAPSHOTS, MessageRequestSnapshot,
    RequestAttachmentSnapshot, RequestMessageSnapshot, RequestRoundSnapshot,
    RequestToolCallSnapshot, RequestToolSnapshot, redact_request_json, redact_request_text,
};
pub use save::{FileIdentity, SavePermission, is_portal_document};
pub use text::{fold_for_match, grapheme_count, normalize_lowercase_char, truncate_graphemes};
pub use text_encoding::{BinaryContentError, DecodeDoubt, DecodedText, decode_text_bytes};
pub use theme::{
    ImportedZedTheme, LayoutTokens, MAX_ZED_THEME_JSON_BYTES, RgbaColor, ShaleThemeTokens,
    SyntaxColors, ThemeAppearance, TypographyTokens, builtin_community_themes, builtin_themes,
    contrasting_accent_foreground, import_zed_theme_json, import_zed_themes, is_builtin_theme_name,
};
pub use theme_contrast::ThemeContrastReport;
pub use think::{ThinkSegment, ThinkTagSplitter};
pub use throughput::{GenerationMeter, GenerationSample, MIN_GENERATION_WINDOW_MS};
pub use tokens::{
    ContextBudget, IMAGE_ATTACHMENT_ESTIMATE_TOKENS, MAX_INLINE_TEXT_ATTACHMENT_BYTES,
    MESSAGE_OVERHEAD_TOKENS, TokenEstimator, estimate_attachment_tokens,
    estimate_attachment_tokens_for, estimate_context_usage, estimate_message_tokens,
    estimate_message_tokens_for, estimate_message_tokens_without_images, estimate_next_turn_budget,
    estimate_tokens, estimate_tool_schema_tokens, estimate_turn_cost_usd, inline_image_data,
};
pub use tool_media::{
    ImageInfo, MAX_IMAGE_PIXELS, MAX_TOOL_IMAGE_BYTES_PER_MESSAGE, MAX_TOOL_IMAGES_PER_CALL,
    MAX_TOOL_OUTPUT_PARTS, ToolImage, ToolImageError, ToolOutputPart, decode_untrusted_base64,
    hidden_images_note, inspect_image, sniff_audio_mime, trim_tool_images,
};
pub use tree::{
    Attachment, AttachmentKind, BranchMapRow, Conversation, ConversationTree, Folder, InChatMatch,
    MAX_FOLDER_DEPTH, MAX_TAG_LENGTH, MAX_TAGS_PER_CONVERSATION, MCP_ATTACHMENT_PATH, Message,
    MessageStatus, ModelBinding, Role, StopReason, StreamErrorKind, SubtreeNode,
    move_text_to_reasoning, normalize_tag, normalize_tags, turn_request_count, web_origin,
};
pub use voice::{
    AudioCapability, DEFAULT_SPEECH_MODEL, DEFAULT_SPEECH_VOICE, DEFAULT_TRANSCRIPTION_MODEL,
    DictationStatus, MAX_SPEECH_CHUNK_CHARS, ReadAloudStatus, SpeechEngine, VoiceConfig,
    audio_api_base_url, dictation_insertion, speakable_text, split_speech_chunks,
};
pub use web_search::{
    BUILTIN_WEB_SERVER_ID, WEB_FETCH_TOOL, WEB_SEARCH_TOOL, WebSearchBackend, WebSearchConfig,
    WebSearchResult,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;

    #[test]
    fn ids_roundtrip_display_parse_and_serde() {
        let conv_id = ConversationId::new();
        let serialized = serde_json::to_string(&conv_id).expect("serialize id");
        let deserialized: ConversationId = serde_json::from_str(&serialized).expect("deserialize");
        assert_eq!(conv_id, deserialized);

        let parsed: ConversationId = conv_id.to_string().parse().expect("parse display string");
        assert_eq!(conv_id, parsed);
    }

    #[test]
    fn secret_key_redacts_debug_display_and_app_command() {
        let secret = SecretKey::new("sk-live-super-secret-value-9999");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert_eq!(secret.expose(), "sk-live-super-secret-value-9999");

        let cmd = AppCommand::SaveApiKey {
            provider_id: None,
            provider: ProviderKind::OpenAi,
            account: "provider:openai".into(),
            api_key: secret,
        };
        let debug_str = format!("{cmd:?}");
        assert!(!debug_str.contains("sk-live-super-secret"));
        assert!(debug_str.contains("[REDACTED]"));
    }

    #[test]
    fn promote_quick_ask_preserves_optional_conversation_id() {
        let conv_id = ConversationId::new();
        let cmd = AppCommand::PromoteQuickAsk {
            window_id: WindowId::new(),
            conversation_id: Some(conv_id),
            prompt: "What is WAL?".into(),
            response: "Write-ahead logging.".into(),
            reasoning: Some("Check SQLite journal modes.".into()),
            response_status: None,
            unsent_draft: None,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            model_chosen: false,
            params: ModelParams::default(),
            usage: None,
            latency: None,
            pricing: None,
            preset_id: ActivePreset::None,
        };
        assert!(matches!(
            cmd,
            AppCommand::PromoteQuickAsk {
                conversation_id: Some(id),
                ref prompt,
                ref response,
                ref reasoning,
                ..
            } if id == conv_id
                && prompt == "What is WAL?"
                && response == "Write-ahead logging."
                && reasoning.as_deref() == Some("Check SQLite journal modes.")
        ));

        let unallocated = AppCommand::PromoteQuickAsk {
            window_id: WindowId::new(),
            conversation_id: None,
            prompt: "Hi".into(),
            response: "Hello".into(),
            reasoning: None,
            response_status: None,
            unsent_draft: None,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            model_chosen: false,
            params: ModelParams::default(),
            usage: None,
            latency: None,
            pricing: None,
            preset_id: ActivePreset::None,
        };
        assert!(matches!(
            unallocated,
            AppCommand::PromoteQuickAsk {
                conversation_id: None,
                ..
            }
        ));
    }

    #[test]
    fn mcp_transport_redacts_env_and_headers_in_debug() {
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), "Bearer top-secret-token".into());
        let http = McpTransport::Http {
            url: "https://mcp.example.com".into(),
            headers,
        };
        let dbg = format!("{http:?}");
        assert!(!dbg.contains("top-secret-token"));
        assert!(dbg.contains("Authorization"));
        assert!(dbg.contains("[REDACTED]"));

        let mut env = BTreeMap::new();
        env.insert("GITHUB_TOKEN".into(), "ghp_secret_abc123".into());
        let stdio = McpTransport::Stdio {
            command: "npx".into(),
            args: vec!["-y".into(), "@modelcontextprotocol/server-github".into()],
            env,
        };
        let stdio_dbg = format!("{stdio:?}");
        assert!(!stdio_dbg.contains("ghp_secret_abc123"));
        assert!(stdio_dbg.contains("[REDACTED]"));
    }

    #[test]
    fn tree_branching_edit_sibling_navigation_and_preferred_path() {
        let conv = Conversation::new("Rust Ownership");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);

        // Root user message -> assistant reply -> follow-up user -> follow-up assistant
        let u1 = tree
            .insert_message(Message::user(conv_id, None, "Explain lifetimes"))
            .unwrap();
        let a1 = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(u1),
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                "Lifetimes track borrow validity.",
                MessageStatus::Complete,
            ))
            .unwrap();
        let u2 = tree
            .insert_message(Message::user(conv_id, Some(a1), "Give an example"))
            .unwrap();
        let a2 = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(u2),
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                "fn longest<'a>(x: &'a str, y: &'a str) -> &'a str",
                MessageStatus::Complete,
            ))
            .unwrap();

        assert_eq!(
            tree.current_active_path()
                .iter()
                .map(|m| m.id)
                .collect::<Vec<_>>(),
            vec![u1, a1, u2, a2]
        );

        // Edit u2 non-destructively -> creates sibling u2_b under a1
        let u2_b = tree
            .edit_and_branch(u2, "Explain HRTBs instead".into(), Vec::new())
            .unwrap();
        let a2_b = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(u2_b),
                ProviderKind::OpenAi,
                "gpt-4.1",
                "Higher-ranked trait bounds use `for<'a>`.",
                MessageStatus::Complete,
            ))
            .unwrap();

        // Create a third sibling branch u2_c under a1
        let u2_c = tree
            .edit_and_branch(u2_b, "Explain Pin and Unpin".into(), Vec::new())
            .unwrap();

        let (idx, total, sibs) = tree.siblings(u2_b);
        assert_eq!(idx, 1);
        assert_eq!(total, 3);
        assert_eq!(sibs, vec![u2, u2_b, u2_c]);

        // Active path currently ends at u2_c (3/3)
        assert_eq!(tree.conversation().active_leaf, Some(u2_c));

        // Switch -1 from u2_c -> moves to u2_b and descends to its preferred leaf a2_b
        let leaf = tree.switch_sibling(u2_c, -1).unwrap();
        assert_eq!(leaf, a2_b);
        assert_eq!(
            tree.active_path(leaf)
                .iter()
                .map(|m| m.id)
                .collect::<Vec<_>>(),
            vec![u1, a1, u2_b, a2_b]
        );

        // Switch -1 again from u2_b -> moves to u2 and descends to a2
        let leaf = tree.switch_sibling(u2_b, -1).unwrap();
        assert_eq!(leaf, a2);

        // Out-of-bounds sibling navigation returns typed error
        let err = tree.switch_sibling(u2, -1).unwrap_err();
        assert!(matches!(err, CoreError::InvalidBranchTarget { .. }));

        // Verify subtree_map contains all 7 messages with accurate depths and active flags
        let map = tree.subtree_map();
        assert_eq!(map.len(), 7);
        let active_nodes: Vec<MessageId> = map
            .iter()
            .filter(|n| n.is_on_active_path)
            .map(|n| n.message_id)
            .collect();
        assert_eq!(active_nodes, vec![u1, a1, u2, a2]);
        let u2_node = map.iter().find(|n| n.message_id == u2).unwrap();
        assert_eq!(u2_node.depth, 2);
        assert_eq!(u2_node.sibling_index, 0);
        assert_eq!(u2_node.sibling_count, 3);
    }

    #[test]
    fn tree_fork_from_creates_clean_independent_conversation() {
        let conv = Conversation::new("Original");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);

        let u1 = tree
            .insert_message(Message::user(conv_id, None, "First prompt"))
            .unwrap();
        let a1 = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(u1),
                ProviderKind::OpenAi,
                "gpt-4.1",
                "First answer",
                MessageStatus::Complete,
            ))
            .unwrap();
        let _u2 = tree
            .insert_message(Message::user(conv_id, Some(a1), "Second prompt"))
            .unwrap();

        let forked = tree.fork_from(a1, "Forked at First Answer").unwrap();
        assert_ne!(forked.conversation().id, tree.conversation().id);
        assert_eq!(forked.conversation().title, "Forked at First Answer");
        assert_eq!(forked.len(), 2);

        let path = forked.current_active_path();
        assert_eq!(path.len(), 2);
        assert_eq!(path[0].content, "First prompt");
        assert_eq!(path[1].content, "First answer");
        assert_eq!(path[1].parent_id, Some(path[0].id));
        assert_ne!(path[0].id, u1);
        assert_ne!(path[1].id, a1);
        assert_eq!(path[0].conversation_id, forked.conversation().id);
    }

    #[test]
    fn tree_fork_from_clears_usage_and_latency_on_cloned_messages() {
        let conv = Conversation::new("Original with Usage");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);

        let u1 = tree
            .insert_message(Message::user(conv_id, None, "Explain ownership"))
            .unwrap();
        let mut a1_msg = Message::assistant(
            conv_id,
            Some(u1),
            ProviderKind::OpenAi,
            "gpt-4o",
            "Ownership tracks resource lifetimes.",
            MessageStatus::Complete,
        );
        a1_msg.reasoning = Some("Consider stack vs heap.".into());
        a1_msg.usage = Some(TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 50_000,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        });
        a1_msg.latency = Some(ResponseLatency::from_metrics(150, 2_400, 120));
        let a1 = tree.insert_message(a1_msg).unwrap();

        let forked = tree.fork_from(a1, "Forked").unwrap();
        let path = forked.current_active_path();
        assert_eq!(path.len(), 2);
        assert_eq!(path[1].content, "Ownership tracks resource lifetimes.");
        assert_eq!(
            path[1].reasoning.as_deref(),
            Some("Consider stack vs heap.")
        );
        assert_eq!(path[1].model_id.as_deref(), Some("gpt-4o"));
        assert_eq!(path[1].provider_id, Some(ProviderKind::OpenAi));
        assert_eq!(path[1].usage, None);
        assert_eq!(path[1].latency, None);

        // Original tree retains its recorded usage and latency untouched.
        let orig_a1 = tree.get(a1).unwrap();
        assert_eq!(orig_a1.usage.unwrap().input_tokens, 1_000_000);
        assert!(orig_a1.latency.is_some());
    }

    #[test]
    fn tree_from_messages_detects_cycle_and_restores_order() {
        let conv = Conversation::new("Cycle Test");
        let conv_id = conv.id;
        let mut m1 = Message::user(conv_id, None, "A");
        let mut m2 = Message::user(conv_id, Some(m1.id), "B");
        m1.parent_id = Some(m2.id);
        m2.parent_id = Some(m1.id);

        let err = ConversationTree::from_messages(conv, vec![m1, m2]).unwrap_err();
        assert!(matches!(err, CoreError::CycleDetected(_)));
    }

    #[test]
    fn pricing_and_cost_calculation_matches_expected_rates() {
        let pricing = default_model_pricing("claude-sonnet-4-20250514").expect("sonnet pricing");
        let usage = TokenUsage {
            input_tokens: 100_000,
            output_tokens: 10_000,
            reasoning_tokens: 2_000,
            cached_tokens: 50_000,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        };
        // Uncached input: 50k * $3.00 / 1M = $0.15
        // Cached input:   50k * $0.30 / 1M = $0.015
        // Output:         10k * $15.00 / 1M = $0.15
        // Total = $0.315
        let cost = pricing.estimate_cost_usd(&usage);
        assert!((cost - 0.315).abs() < 1e-9, "got {cost}");

        // OpenRouter prefixed model resolves cleanly
        let or_pricing = default_model_pricing("openai/gpt-4o-mini").expect("gpt-4o-mini pricing");
        let simple_usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        };
        let or_cost = or_pricing.estimate_cost_usd(&simple_usage);
        assert!((or_cost - 0.75).abs() < 1e-9, "got {or_cost}");

        // Local providers are free
        assert_eq!(
            estimate_cost_for_model(ProviderKind::Ollama, "llama3.3:70b", &simple_usage),
            Some(0.0)
        );
    }

    #[test]
    fn arena_summary_shortens_prompt_and_interrupted_columns_become_cancelled() {
        let column = || ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default());
        let prompt = format!("\n  {}\nsecond line", "é".repeat(200));
        let mut session = ArenaSession::new(prompt, vec![column(), column(), column()]).unwrap();
        session.columns[0].status = MessageStatus::Complete;
        session.columns[1].status = MessageStatus::Streaming;
        session.pick_winner(0).unwrap();

        let summary = ArenaSessionSummary::new(&session, false);
        assert_eq!(summary.prompt_preview, format!("{}…", "é".repeat(160)));
        assert_eq!(summary.winner_model_id(), Some("gpt-4.1"));

        session.cancel_interrupted_columns();
        assert_eq!(session.columns[0].status, MessageStatus::Complete);
        assert_eq!(session.columns[1].status, MessageStatus::Cancelled);
        assert_eq!(session.columns[2].status, MessageStatus::Cancelled);
    }

    #[test]
    fn arena_session_validates_bounds_and_accumulates_deltas() {
        let empty = ArenaSession::new("Compare", Vec::new());
        assert!(matches!(empty, Err(CoreError::InvalidArenaConfig(_))));

        let cols = vec![
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
            ArenaColumn::new(
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                ModelParams::default(),
            ),
        ];
        let mut session = ArenaSession::new("Compare sorting algorithms", cols).unwrap();
        session
            .append_delta(0, "Quicksort ", Some("Thinking..."))
            .unwrap();
        session
            .append_delta(0, "averages O(n log n).", None)
            .unwrap();
        assert_eq!(session.columns[0].content, "Quicksort averages O(n log n).");
        assert_eq!(session.columns[0].reasoning.as_deref(), Some("Thinking..."));
        assert_eq!(session.columns[0].status, MessageStatus::Streaming);

        session.pick_winner(1).unwrap();
        assert_eq!(
            session.winning_column().map(|c| c.model_id.as_str()),
            Some("claude-sonnet-4-20250514")
        );
    }

    #[test]
    fn arena_blind_winner_flag_tracks_summary_restart_and_serde() {
        let cols = vec![
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
            ArenaColumn::new(
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                ModelParams::default(),
            ),
        ];
        let mut session = ArenaSession::new("Compare Rust and Go", cols).unwrap();
        assert!(!session.winner_blind);

        session.pick_winner_with_blind(1, true).unwrap();
        assert_eq!(session.winner, Some(1));
        assert!(session.winner_blind);
        assert!(ArenaSessionSummary::new(&session, false).winner_blind);

        // Serde round-trip preserves winner_blind, and older JSON without it defaults to false.
        let json = serde_json::to_value(&session).unwrap();
        assert_eq!(json["winner_blind"], serde_json::Value::Bool(true));
        let roundtrip: ArenaSession = serde_json::from_value(json.clone()).unwrap();
        assert!(roundtrip.winner_blind);

        let mut legacy = json;
        legacy.as_object_mut().unwrap().remove("winner_blind");
        let parsed_legacy: ArenaSession = serde_json::from_value(legacy).unwrap();
        assert!(!parsed_legacy.winner_blind);

        // Restarting the winning column clears winner and winner_blind together.
        session
            .restart_column(
                1,
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                ModelParams::default(),
            )
            .unwrap();
        assert_eq!(session.winner, None);
        assert!(!session.winner_blind);
        assert!(!ArenaSessionSummary::new(&session, false).winner_blind);
    }

    #[test]
    fn zed_theme_json_import_parses_dark_and_light_variants() {
        let zed_json = r##"{
            "name": "One",
            "author": "Zed Industries",
            "themes": [
                {
                    "name": "One Dark",
                    "appearance": "dark",
                    "style": {
                        "background": "#282c33ff",
                        "surface.background": "#2f343eff",
                        "elevated_surface.background": "#353b45ff",
                        "border": "#464b57ff",
                        "border.variant": "#363c46ff",
                        "text": "#dce0e5ff",
                        "text.muted": "#a9afbcff",
                        "text.accent": "#74ade8ff",
                        "success": "#a1c181ff",
                        "warning": "#dec184ff",
                        "error": "#d07277ff",
                        "syntax": {
                            "keyword": { "color": "#b477cfff" },
                            "string": { "color": "#a1c181ff" },
                            "comment": { "color": "#5d636fff" },
                            "function": { "color": "#73ade9ff" },
                            "type": { "color": "#6eb4bfff" }
                        }
                    }
                },
                {
                    "name": "One Light",
                    "appearance": "light",
                    "style": {
                        "background": "#fafafaff",
                        "surface.background": "#f0f0f1ff",
                        "text": "#383a42ff",
                        "text.muted": "#696c77ff",
                        "border": "#d0d1d4ff",
                        "text.accent": "#4078f2ff"
                    }
                }
            ]
        }"##;

        let imported = import_zed_theme_json(zed_json).expect("valid Zed theme JSON");
        assert_eq!(imported.len(), 2);

        let dark = &imported[0];
        assert_eq!(dark.name, "One Dark");
        assert_eq!(dark.appearance, ThemeAppearance::Dark);
        assert_eq!(dark.background, RgbaColor::rgb(0x28, 0x2c, 0x33));
        assert_eq!(dark.surface, RgbaColor::rgb(0x2f, 0x34, 0x3e));
        assert_eq!(dark.text, RgbaColor::rgb(0xdc, 0xe0, 0xe5));
        assert_eq!(dark.text_accent, RgbaColor::rgb(0x74, 0xad, 0xe8));
        assert_eq!(dark.syntax.keyword, RgbaColor::rgb(0xb4, 0x77, 0xcf));
        assert_eq!(dark.typography.sans_font, "Inter");
        assert_eq!(dark.typography.mono_font, "JetBrains Mono");
        assert_eq!(dark.typography.prose_size_px, 14.0);
        assert_eq!(dark.typography.code_size_px, 13.0);

        let light = &imported[1];
        assert_eq!(light.name, "One Light");
        assert_eq!(light.appearance, ThemeAppearance::Light);
        assert_eq!(light.background, RgbaColor::rgb(0xfa, 0xfa, 0xfa));
        assert_eq!(light.text_accent, RgbaColor::rgb(0x40, 0x78, 0xf2));
        // Unspecified syntax keys fall back to Shale Light defaults
        assert_eq!(
            light.syntax.keyword,
            ShaleThemeTokens::shale_light().syntax.keyword
        );

        // Invalid JSON fails cleanly
        assert!(matches!(
            import_zed_theme_json("{bad json"),
            Err(CoreError::InvalidThemeJson(_))
        ));
    }

    #[test]
    fn core_event_and_domain_types_serde_roundtrip() {
        let presets = builtin_presets();
        assert_eq!(presets.len(), 5);
        let presets_json = serde_json::to_string(&presets).unwrap();
        let presets_back: Vec<AssistantPreset> = serde_json::from_str(&presets_json).unwrap();
        assert_eq!(presets, presets_back);

        let tool_call =
            ToolCallRecord::pending("filesystem", "read_file", json!({"path": "Cargo.toml"}));
        let event = CoreEvent::ToolApprovalRequested {
            conversation_id: ConversationId::new(),
            message_id: MessageId::new(),
            tool_call,
        };
        let event_json = serde_json::to_string(&event).unwrap();
        let event_back: CoreEvent = serde_json::from_str(&event_json).unwrap();
        assert_eq!(event, event_back);

        let theme = ShaleThemeTokens::shale_dark();
        let theme_json = serde_json::to_string(&theme).unwrap();
        let theme_back: ShaleThemeTokens = serde_json::from_str(&theme_json).unwrap();
        assert_eq!(theme, theme_back);

        let summary = CostSummary::from_breakdowns(vec![
            ModelCostBreakdown {
                provider_kind: ProviderKind::OpenAi,
                model_id: "gpt-4.1".into(),
                request_count: 3,
                unpriced_requests: 0,
                usage: TokenUsage {
                    input_tokens: 1000,
                    output_tokens: 500,
                    reasoning_tokens: 0,
                    cached_tokens: 0,
                    cache_creation_tokens: 0,
                    provider_cost_usd: None,
                },
                cost_usd: 0.006,
            },
            ModelCostBreakdown {
                provider_kind: ProviderKind::Anthropic,
                model_id: "claude-opus-4-20250514".into(),
                request_count: 1,
                unpriced_requests: 0,
                usage: TokenUsage {
                    input_tokens: 2000,
                    output_tokens: 1000,
                    reasoning_tokens: 400,
                    cached_tokens: 500,
                    cache_creation_tokens: 0,
                    provider_cost_usd: None,
                },
                cost_usd: 0.10,
            },
        ]);
        assert_eq!(summary.total_requests, 4);
        assert_eq!(summary.total_usage.total_tokens(), 4500);
        assert_eq!(summary.by_model[0].model_id, "claude-opus-4-20250514");
    }

    #[test]
    fn rgba_color_parses_short_long_and_rejects_invalid() {
        assert_eq!(
            RgbaColor::from_hex("#0f8").unwrap(),
            RgbaColor::rgb(0x00, 0xFF, 0x88)
        );
        assert_eq!(
            RgbaColor::from_hex("#0f8a").unwrap(),
            RgbaColor::rgba(0x00, 0xFF, 0x88, 0xAA)
        );
        assert_eq!(
            RgbaColor::from_hex("112233").unwrap(),
            RgbaColor::rgb(0x11, 0x22, 0x33)
        );
        assert_eq!(
            RgbaColor::from_hex("#11223344").unwrap().to_hex(),
            "#11223344"
        );
        assert_eq!(RgbaColor::rgb(0x11, 0x22, 0x33).to_u32_rgb(), 0x0011_2233);
        assert!(matches!(
            RgbaColor::from_hex("#zzzzzz"),
            Err(CoreError::InvalidColor(_))
        ));
        assert!(matches!(
            RgbaColor::from_hex("#12345"),
            Err(CoreError::InvalidColor(_))
        ));
    }

    #[test]
    fn latency_provider_defaults_and_tree_usage_aggregation() {
        let lat = ResponseLatency::from_metrics(200, 1_200, 100);
        assert_eq!(lat.ttft_ms, 200);
        assert_eq!(lat.total_ms, 1_200);
        assert!((lat.tokens_per_sec - 100.0).abs() < 1e-6);

        // Buffered replies have no generation window, so no rate either.
        for (ttft_ms, total_ms, output_tokens) in [(900, 900, 350), (900, 904, 600)] {
            let buffered = ResponseLatency::from_metrics(ttft_ms, total_ms, output_tokens);
            assert_eq!(buffered.tokens_per_sec, 0.0);
            assert_eq!(buffered.measured_tokens_per_sec(), None);
        }

        let configs = ProviderConfig::default_configs();
        assert_eq!(configs.len(), ProviderKind::ALL.len());
        assert!(!builtin_model_catalog().is_empty());

        let conv = Conversation::new("Deep Tree");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);

        // Build a 1,000-message chain with a branch at message 500
        let mut parent = None;
        let mut branch_point = None;
        for i in 0..1_000 {
            let mut msg = Message::user(conv_id, parent, format!("msg {i}"));
            msg.usage = Some(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                reasoning_tokens: 0,
                cached_tokens: 0,
                cache_creation_tokens: 0,
                provider_cost_usd: None,
            });
            let id = tree.insert_message(msg).unwrap();
            if i == 500 {
                branch_point = Some(id);
            }
            parent = Some(id);
        }
        let orig_leaf = parent.unwrap();
        let pivot = branch_point.unwrap();

        let alt_branch = tree
            .edit_and_branch(pivot, "alt msg 500".into(), Vec::new())
            .unwrap();
        let alt_leaf = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(alt_branch),
                ProviderKind::OpenAi,
                "gpt-4.1",
                "alt reply",
                MessageStatus::Complete,
            ))
            .unwrap();

        let start = std::time::Instant::now();
        let switched_back = tree.switch_sibling(alt_branch, -1).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(switched_back, orig_leaf);
        assert!(elapsed.as_millis() < 50, "branch switch took {elapsed:?}");

        let switched_alt = tree.switch_to_branch(alt_branch).unwrap();
        assert_eq!(switched_alt, alt_leaf);

        assert_eq!(tree.total_usage().input_tokens, 10_000);
        assert_eq!(tree.active_path_usage().input_tokens, 5_000);
    }

    #[test]
    fn active_path_usage_and_cost_prices_each_turn_by_its_own_model() {
        let conv = Conversation::new("Multi-model pricing");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);

        // Empty tree has zero usage and zero cost.
        assert_eq!(
            tree.active_path_usage_and_cost(),
            (TokenUsage::default(), 0.0)
        );
        assert!((tree.active_path_cost_usd() - 0.0).abs() < 1e-12);

        // Turn 1: User -> Anthropic Sonnet
        let u1_id = tree
            .insert_message(Message::user(conv_id, None, "First question"))
            .unwrap();
        let sonnet_usage = TokenUsage {
            input_tokens: 100_000,
            output_tokens: 20_000,
            reasoning_tokens: 0,
            cached_tokens: 20_000,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        };
        let mut a1 = Message::assistant(
            conv_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "Sonnet answer",
            MessageStatus::Complete,
        );
        a1.usage = Some(sonnet_usage);
        let a1_cost = a1
            .estimated_cost_usd()
            .expect("Sonnet should have known pricing");
        let a1_id = tree.insert_message(a1).unwrap();

        // Turn 2: User -> OpenAI GPT-4.1 (active branch)
        let u2_id = tree
            .insert_message(Message::user(conv_id, Some(a1_id), "Second question"))
            .unwrap();
        let gpt_usage = TokenUsage {
            input_tokens: 80_000,
            output_tokens: 10_000,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        };
        let mut a2 = Message::assistant(
            conv_id,
            Some(u2_id),
            ProviderKind::OpenAi,
            "gpt-4.1",
            "GPT answer",
            MessageStatus::Complete,
        );
        a2.usage = Some(gpt_usage);
        let a2_cost = a2
            .estimated_cost_usd()
            .expect("GPT-4.1 should have known pricing");
        let a2_id = tree.insert_message(a2).unwrap();

        // Turn 3: User -> Ollama local model ($0.00)
        let u3_id = tree
            .insert_message(Message::user(conv_id, Some(a2_id), "Local follow-up"))
            .unwrap();
        let local_usage = TokenUsage {
            input_tokens: 50_000,
            output_tokens: 5_000,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        };
        let mut a3 = Message::assistant(
            conv_id,
            Some(u3_id),
            ProviderKind::Ollama,
            "llama3.3:70b",
            "Local answer",
            MessageStatus::Complete,
        );
        a3.usage = Some(local_usage);
        assert_eq!(a3.estimated_cost_usd(), Some(0.0));
        let a3_id = tree.insert_message(a3).unwrap();

        // Turn 4: User -> Unpriced cloud model (None cost, tokens still counted)
        let u4_id = tree
            .insert_message(Message::user(conv_id, Some(a3_id), "Unpriced follow-up"))
            .unwrap();
        let unpriced_usage = TokenUsage {
            input_tokens: 10_000,
            output_tokens: 2_000,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        };
        let mut a4 = Message::assistant(
            conv_id,
            Some(u4_id),
            ProviderKind::OpenRouter,
            "custom/unpriced-model",
            "Unpriced answer",
            MessageStatus::Complete,
        );
        a4.usage = Some(unpriced_usage);
        assert_eq!(a4.estimated_cost_usd(), None);
        let a4_id = tree.insert_message(a4).unwrap();

        // Add an inactive sibling branch off u2 with an expensive Opus turn.
        let opus_usage = TokenUsage {
            input_tokens: 200_000,
            output_tokens: 50_000,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        };
        let mut opus_sibling = Message::assistant(
            conv_id,
            Some(u2_id),
            ProviderKind::Anthropic,
            "claude-opus-4-20250514",
            "Opus alt answer",
            MessageStatus::Complete,
        );
        opus_sibling.usage = Some(opus_usage);
        let opus_cost = opus_sibling
            .estimated_cost_usd()
            .expect("Opus should have known pricing");
        let opus_id = tree.insert_message(opus_sibling).unwrap();

        // Switch back to the multi-model branch ending at a4_id.
        tree.switch_to_branch(a4_id).unwrap();
        let (active_usage, active_cost) = tree.active_path_usage_and_cost();
        assert_eq!(
            active_usage,
            sonnet_usage + gpt_usage + local_usage + unpriced_usage
        );
        assert_eq!(tree.active_path_usage(), active_usage);
        assert!((active_cost - (a1_cost + a2_cost)).abs() < 1e-12);
        assert!((tree.active_path_cost_usd() - active_cost).abs() < 1e-12);
        // Must differ from pricing all tokens at Ollama ($0.00) or Opus rates.
        assert!(active_cost > 0.0);

        // Switching to the Opus sibling branch updates both usage and per-turn cost.
        tree.switch_to_branch(opus_id).unwrap();
        let (alt_usage, alt_cost) = tree.active_path_usage_and_cost();
        assert_eq!(alt_usage, sonnet_usage + opus_usage);
        assert!((alt_cost - (a1_cost + opus_cost)).abs() < 1e-12);
    }

    #[test]
    fn rgba_color_rejects_non_ascii_without_panicking() {
        // 3-, 4-, 6-, and 8-byte UTF-8 payloads that previously risked slicing inside a char
        for bad in ["#🦀ab", "#ééé", "#🦀🦀", "#éééé", "#éa", "#🦀"] {
            assert!(
                matches!(RgbaColor::from_hex(bad), Err(CoreError::InvalidColor(_))),
                "expected InvalidColor for {bad:?}"
            );
        }

        // Verify Zed importer surfaces InvalidColor cleanly instead of panicking
        let bad_theme_json = r##"{
            "name": "Bad",
            "themes": [
                {
                    "name": "Bad Dark",
                    "appearance": "dark",
                    "style": {
                        "background": "#🦀ab"
                    }
                }
            ]
        }"##;
        assert!(matches!(
            import_zed_theme_json(bad_theme_json),
            Err(CoreError::InvalidColor(_))
        ));
    }

    #[test]
    fn default_themes_match_shale_indigo_tokens() {
        let dark = ShaleThemeTokens::shale_dark();
        assert_eq!(dark.background, RgbaColor::from_hex("#0F1013").unwrap());
        assert_eq!(dark.surface, RgbaColor::from_hex("#131418").unwrap());
        assert_eq!(
            dark.elevated_surface,
            RgbaColor::from_hex("#1E2026").unwrap()
        );
        assert_eq!(dark.border, RgbaColor::from_hex("#25272E").unwrap());
        assert_eq!(dark.text, RgbaColor::from_hex("#E8E9ED").unwrap());
        assert_eq!(dark.accent, RgbaColor::from_hex("#7C8CFF").unwrap());
        assert_eq!(
            dark.accent_foreground,
            RgbaColor::from_hex("#0F1013").unwrap()
        );

        let light = ShaleThemeTokens::shale_light();
        assert_eq!(light.background, RgbaColor::from_hex("#FFFFFF").unwrap());
        assert_eq!(light.surface, RgbaColor::from_hex("#F6F6F4").unwrap());
        assert_eq!(
            light.elevated_surface,
            RgbaColor::from_hex("#E9E9E6").unwrap()
        );
        assert_eq!(light.border, RgbaColor::from_hex("#E3E3DF").unwrap());
        assert_eq!(light.text, RgbaColor::from_hex("#1B1A17").unwrap());
        assert_eq!(light.accent, RgbaColor::from_hex("#4A55D6").unwrap());
        assert_eq!(
            light.accent_foreground,
            RgbaColor::from_hex("#FFFFFF").unwrap()
        );
    }

    #[test]
    fn tree_rejects_duplicate_message_ids() {
        let conv = Conversation::new("Dup Check");
        let conv_id = conv.id;
        let msg = Message::user(conv_id, None, "First");
        let dup = msg.clone();

        let mut tree = ConversationTree::new(conv.clone());
        tree.insert_message(msg.clone()).unwrap();
        let err = tree.insert_message(dup.clone()).unwrap_err();
        assert!(matches!(err, CoreError::InvalidBranchTarget { .. }));
        assert_eq!(tree.len(), 1);
        assert_eq!(tree.children_of(None).len(), 1);

        let bulk_err = ConversationTree::from_messages(conv, vec![msg, dup]).unwrap_err();
        assert!(matches!(bulk_err, CoreError::InvalidBranchTarget { .. }));
    }

    #[test]
    fn tree_from_messages_loads_10k_linear_chain_under_50ms() {
        let conv = Conversation::new("10k Linear");
        let conv_id = conv.id;
        let mut messages = Vec::with_capacity(10_000);
        let mut parent = None;
        for i in 0..10_000 {
            let msg = Message::user(conv_id, parent, format!("message {i}"));
            parent = Some(msg.id);
            messages.push(msg);
        }
        let expected_leaf = parent.unwrap();

        let start = std::time::Instant::now();
        let tree = ConversationTree::from_messages(conv, messages).unwrap();
        let elapsed = start.elapsed();

        assert_eq!(tree.len(), 10_000);
        assert_eq!(tree.conversation().active_leaf, Some(expected_leaf));
        assert_eq!(tree.current_active_path().len(), 10_000);
        assert!(
            elapsed.as_millis() < 50,
            "from_messages(10_000) took {elapsed:?} (budget < 50 ms)"
        );
    }

    #[test]
    fn tree_from_messages_reports_missing_parent_and_disconnected_cycle() {
        let conv = Conversation::new("Graph Validation");
        let conv_id = conv.id;

        // Missing parent error
        let missing = MessageId::new();
        let orphan = Message::user(conv_id, Some(missing), "orphan");
        let err = ConversationTree::from_messages(conv.clone(), vec![orphan]).unwrap_err();
        assert!(matches!(err, CoreError::ParentNotFound(id) if id == missing));

        // Valid root alongside a disconnected 2-node cycle
        let root = Message::user(conv_id, None, "valid root");
        let mut c1 = Message::user(conv_id, None, "cycle 1");
        let mut c2 = Message::user(conv_id, Some(c1.id), "cycle 2");
        c1.parent_id = Some(c2.id);
        c2.parent_id = Some(c1.id);

        let cyc_err = ConversationTree::from_messages(conv, vec![root, c1, c2]).unwrap_err();
        assert!(matches!(cyc_err, CoreError::CycleDetected(_)));
    }

    #[test]
    fn app_preferences_defaults_serde_and_sanitization_reject_bare_tools() {
        // Forward-compatible partial JSON deserialization fills missing fields with defaults.
        let mut prefs: AppPreferences = serde_json::from_str(
            r#"{
                "send_mode": "mod_enter_sends",
                "ui_font_scale": 99.0,
                "monthly_budget_usd": -5.0,
                "always_allow_tools": [
                    "read_file",
                    "fs::read_file",
                    "fs::read_file",
                    "a::b::c",
                    "::empty_server",
                    "git::status"
                ]
            }"#,
        )
        .expect("deserialize partial AppPreferences");
        assert_eq!(prefs.send_mode, SendMode::ModEnterSends);
        assert_eq!(prefs.active_theme_name, "Shale Dark");
        assert!(prefs.knowledge_rag_enabled);

        prefs.sanitize();
        assert!((prefs.ui_font_scale - 1.40).abs() < 1e-6);
        assert!((prefs.monthly_budget_usd - 0.0).abs() < 1e-6);
        assert_eq!(
            prefs.always_allow_tools,
            vec!["fs::read_file".to_owned(), "git::status".to_owned()]
        );

        let roundtrip_json = serde_json::to_string(&prefs).expect("serialize AppPreferences");
        let roundtrip: AppPreferences =
            serde_json::from_str(&roundtrip_json).expect("deserialize roundtrip");
        assert_eq!(prefs, roundtrip);
    }

    #[test]
    fn only_new_profiles_follow_the_system_theme() {
        // What a release without the setting stored after the user picked a theme.
        let mut existing: AppPreferences =
            serde_json::from_str(r#"{"active_theme_name":"Gruvbox Dark","is_dark":true}"#)
                .expect("deserialize preferences without the setting");
        existing.sanitize();
        assert!(!existing.theme_follows_system);
        assert_eq!(existing.active_theme_name, "Gruvbox Dark");

        let mut fresh = AppPreferences::for_new_profile();
        fresh.system_light_theme = " ".into();
        fresh.sanitize();
        assert!(fresh.theme_follows_system);
        assert_eq!(fresh.system_light_theme, "Shale Light");
        assert_eq!(fresh.system_dark_theme, "Shale Dark");
    }

    #[test]
    fn decode_stored_preferences_keeps_readable_fields_next_to_unreadable_ones() {
        for (bad_field, bad_value) in [
            ("active_provider", json!("some_future_provider")),
            ("auto_title_mode", json!("future_mode")),
            ("send_mode", json!("future_send_mode")),
            ("line_height", json!(null)),
        ] {
            let mut blob = json!({
                "is_dark": false,
                "monthly_budget_usd": 500.0,
                "always_allow_tools": ["s::t"],
                "active_model_id": "my-model",
            });
            blob[bad_field] = bad_value;
            let decoded = AppPreferences::decode_stored(&blob.to_string());
            assert_eq!(decoded.unreadable_fields, vec![bad_field.to_owned()]);
            let expected = AppPreferences {
                is_dark: false,
                monthly_budget_usd: 500.0,
                always_allow_tools: vec!["s::t".into()],
                active_model_id: "my-model".into(),
                active_provider_id: (bad_field == "active_provider")
                    .then_some(ProviderId::UNRESOLVED),
                ..AppPreferences::default()
            };
            assert_eq!(decoded.preferences, expected, "bad field {bad_field}");
        }

        let decoded = AppPreferences::decode_stored(
            r#"{"monthly_budget_usd": null, "always_allow_tools": ["s::t"]}"#,
        );
        assert_eq!(decoded.unreadable_fields, vec!["monthly_budget_usd"]);
        assert_eq!(decoded.preferences.always_allow_tools, vec!["s::t"]);
    }

    #[test]
    fn decode_stored_preferences_recovers_inside_nested_settings() {
        let decoded = AppPreferences::decode_stored(
            &json!({
                "model_params": {
                    "temperature": null,
                    "reasoning_effort": "extreme",
                    "system_prompt": "Be brief."
                },
                "knowledge_embeddings": { "enabled": "yes", "model": "nomic-embed-text" }
            })
            .to_string(),
        );
        assert_eq!(
            decoded.unreadable_fields,
            vec![
                "knowledge_embeddings.enabled",
                "model_params.reasoning_effort"
            ]
        );
        let params = &decoded.preferences.model_params;
        assert_eq!(params.system_prompt.as_deref(), Some("Be brief."));
        assert_eq!(params.temperature, None);
        assert_eq!(params.reasoning_effort, None);
        let embeddings = &decoded.preferences.knowledge_embeddings;
        assert_eq!(embeddings.model, "nomic-embed-text");
        assert!(!embeddings.enabled);
    }

    #[test]
    fn decode_stored_preferences_fails_closed_for_guarded_settings() {
        let decoded = AppPreferences::decode_stored(
            r#"{
                "always_allow_tools": ["s::t", {"key": "s::u", "until": "tomorrow"}],
                "confirm_over_budget_send": "always",
                "knowledge_rag_enabled": "ask",
                "monthly_budget_usd": 500.0
            }"#,
        );
        assert!(decoded.preferences.always_allow_tools.is_empty());
        assert!(decoded.preferences.confirm_over_budget_send);
        assert!(!decoded.preferences.knowledge_rag_enabled);
        assert!((decoded.preferences.monthly_budget_usd - 500.0).abs() < 1e-9);

        // A duplicated key is ambiguous even though each value is readable.
        let duplicated = AppPreferences::decode_stored(
            r#"{"always_allow_tools": [], "is_dark": false, "always_allow_tools": ["s::t"]}"#,
        );
        assert!(duplicated.preferences.always_allow_tools.is_empty());
        assert!(!duplicated.preferences.is_dark);
        assert!(!duplicated.unreadable_fields.is_empty());

        for raw in ["", "{\"is_dark\": fal", "[]", "null"] {
            let decoded = AppPreferences::decode_stored(raw);
            assert!(!decoded.unreadable_fields.is_empty(), "blob {raw:?}");
            assert!(decoded.preferences.always_allow_tools.is_empty());
            assert!(decoded.preferences.confirm_over_budget_send);
        }
    }

    #[test]
    fn apply_changes_keeps_every_setting_that_did_not_change() {
        let before = AppPreferences::default();
        let mut after = before.clone();
        after.reduced_motion = true;
        after.model_params.temperature = None;
        after.active_model_id = "another-model".into();
        after.active_theme_name = "Tokyo Night".into();
        after.always_allow_tools = vec!["other::tool".into()];

        let mut stored = AppPreferences {
            monthly_budget_usd: 500.0,
            is_dark: false,
            active_provider_id: Some(ProviderId::new()),
            active_provider: ProviderKind::Ollama,
            always_allow_tools: vec!["s::t".into()],
            ..AppPreferences::default()
        };
        stored.model_params.system_prompt = Some("Be brief.".into());
        let mut expected = stored.clone();
        stored.apply_changes(&before, &after);

        expected.reduced_motion = true;
        expected.model_params.temperature = None;
        // The model belongs to its provider, and the theme to its brightness.
        expected.active_provider_id = before.active_provider_id;
        expected.active_provider = before.active_provider;
        expected.active_model_id = "another-model".into();
        expected.active_theme_name = "Tokyo Night".into();
        expected.is_dark = before.is_dark;
        assert_eq!(stored, expected);
    }

    #[test]
    fn decode_stored_preferences_reports_nothing_for_a_clean_blob() {
        let prefs = AppPreferences {
            monthly_budget_usd: 42.0,
            always_allow_tools: vec!["s::t".into()],
            ..AppPreferences::default()
        };
        let decoded = AppPreferences::decode_stored(&serde_json::to_string(&prefs).unwrap());
        assert_eq!(decoded.preferences, prefs);
        assert!(decoded.unreadable_fields.is_empty());
        // Unknown fields written by a newer build are not damage.
        let newer = AppPreferences::decode_stored(r#"{"future_setting": 1}"#);
        assert!(newer.unreadable_fields.is_empty());
    }

    #[test]
    fn app_preferences_sanitize_bounds_model_params() {
        let sanitized = |temperature, top_p, max_tokens| {
            let mut prefs = AppPreferences {
                model_params: ModelParams {
                    temperature,
                    top_p,
                    max_tokens,
                    ..ModelParams::default()
                },
                ..AppPreferences::default()
            };
            prefs.sanitize();
            let params = prefs.model_params;
            (params.temperature, params.top_p, params.max_tokens)
        };
        assert_eq!(
            sanitized(Some(9.0), Some(1.5), Some(0)),
            (Some(2.0), Some(1.0), None)
        );
        assert_eq!(
            sanitized(Some(-1.0), Some(-0.5), Some(1)),
            (Some(0.0), Some(0.0), Some(1))
        );
        assert_eq!(
            sanitized(Some(f32::NAN), Some(f32::INFINITY), None),
            (None, None, None)
        );
    }

    #[test]
    fn preferences_saved_before_show_timestamps_existed_keep_timestamps_on() {
        let prefs: AppPreferences =
            serde_json::from_str(r#"{"keep_in_tray": true}"#).expect("older preferences");
        assert!(prefs.show_timestamps);
        // No longer offered in Settings, but an earlier choice stays readable.
        assert!(prefs.keep_in_tray);
    }

    #[test]
    fn high_contrast_themes_meet_wcag_aaa_contrast() {
        for theme in [
            ShaleThemeTokens::shale_high_contrast_dark(),
            ShaleThemeTokens::shale_high_contrast_light(),
        ] {
            let text_bg = theme.text.contrast_ratio(theme.background);
            let text_surface = theme.text.contrast_ratio(theme.surface);
            let text_elevated = theme.text.contrast_ratio(theme.elevated_surface);
            let muted_bg = theme.text_muted.contrast_ratio(theme.background);
            let muted_surface = theme.text_muted.contrast_ratio(theme.surface);
            let border_bg = theme.border.contrast_ratio(theme.background);
            let accent_bg = theme.accent.contrast_ratio(theme.background);
            let accent_fg = theme.accent_foreground.contrast_ratio(theme.accent);

            assert!(
                text_bg >= 7.0,
                "{}: text/background contrast {text_bg:.2} < 7.0",
                theme.name
            );
            assert!(
                text_surface >= 7.0,
                "{}: text/surface contrast {text_surface:.2} < 7.0",
                theme.name
            );
            assert!(
                text_elevated >= 7.0,
                "{}: text/elevated contrast {text_elevated:.2} < 7.0",
                theme.name
            );
            assert!(
                muted_bg >= 4.5,
                "{}: text_muted/background contrast {muted_bg:.2} < 4.5",
                theme.name
            );
            assert!(
                muted_surface >= 4.5,
                "{}: text_muted/surface contrast {muted_surface:.2} < 4.5",
                theme.name
            );
            assert!(
                border_bg >= 4.5,
                "{}: border/background contrast {border_bg:.2} < 4.5",
                theme.name
            );
            assert!(
                accent_bg >= 4.5,
                "{}: accent/background contrast {accent_bg:.2} < 4.5",
                theme.name
            );
            assert!(
                accent_fg >= 7.0,
                "{}: accent_foreground/accent contrast {accent_fg:.2} < 7.0",
                theme.name
            );
        }
    }

    #[test]
    fn app_preferences_apply_changes_takes_only_edited_fields() {
        let base = AppPreferences::default();
        let mut wanted = base.clone();
        wanted.sidebar_collapsed = true;
        wanted.prose_size_px = 15.1;
        let mut stored = base.clone();
        stored.monthly_budget_usd = 99.5;
        stored.prose_size_px = 16.0;
        stored.model_params.temperature = Some(0.3);
        let mut expected = stored.clone();
        expected.sidebar_collapsed = true;
        expected.prose_size_px = 15.1;
        stored.apply_changes(&base, &wanted);
        assert_eq!(stored, expected);

        // Clearing an optional value is a change too.
        let mut cleared = stored.clone();
        cleared.active_provider_id = None;
        cleared.model_params.temperature = None;
        let before = stored.clone();
        stored.apply_changes(&before, &cleared);
        assert_eq!(stored, cleared);
    }

    #[test]
    fn all_builtin_themes_meet_wcag_aa_contrast_across_all_surfaces() {
        const WCAG_AA_NORMAL_TEXT: f64 = 4.5;

        let themes = builtin_themes();
        assert_eq!(themes.len(), 8, "expected all 8 built-in themes");

        for theme in &themes {
            let surfaces = [
                ("background", theme.background),
                ("surface", theme.surface),
                ("elevated_surface", theme.elevated_surface),
            ];
            let foregrounds = [
                ("text", theme.text),
                ("text_muted", theme.text_muted),
                ("text_accent", theme.text_accent),
                ("accent", theme.accent),
                ("success", theme.success),
                ("warning", theme.warning),
                ("error", theme.error),
                ("syntax.keyword", theme.syntax.keyword),
                ("syntax.string", theme.syntax.string),
                ("syntax.comment", theme.syntax.comment),
                ("syntax.function", theme.syntax.function),
                ("syntax.type_name", theme.syntax.type_name),
                ("syntax.number", theme.syntax.number),
                ("syntax.operator", theme.syntax.operator),
                ("syntax.constant", theme.syntax.constant),
                ("syntax.variable", theme.syntax.variable),
                ("syntax.punctuation", theme.syntax.punctuation),
            ];

            for (fg_name, fg) in foregrounds {
                for (bg_name, bg) in surfaces {
                    let ratio = fg.contrast_ratio_over(bg);
                    assert!(
                        ratio >= WCAG_AA_NORMAL_TEXT,
                        "{}: {fg_name} ({fg}) on {bg_name} ({bg}) contrast {ratio:.2}:1 < {WCAG_AA_NORMAL_TEXT:.1}:1",
                        theme.name
                    );
                }
            }

            let accent_ratio = theme.accent_foreground.contrast_ratio_over(theme.accent);
            assert!(
                accent_ratio >= WCAG_AA_NORMAL_TEXT,
                "{}: accent_foreground ({}) on accent ({}) contrast {accent_ratio:.2}:1 < {WCAG_AA_NORMAL_TEXT:.1}:1",
                theme.name,
                theme.accent_foreground,
                theme.accent
            );
        }
    }

    #[test]
    fn rgba_composite_over_evaluates_translucent_contrast_accurately() {
        let bg = RgbaColor::rgb(0x00, 0x00, 0x00);
        let half_white = RgbaColor::rgba(0xFF, 0xFF, 0xFF, 0x80);
        let composited = half_white.composite_over(bg);
        assert_eq!(composited, RgbaColor::rgb(0x80, 0x80, 0x80));
        let ratio = half_white.contrast_ratio_over(bg);
        assert!(
            (ratio - composited.contrast_ratio(bg)).abs() < 1e-9,
            "contrast_ratio_over must match contrast of composited sRGB color"
        );
        assert!(
            ratio > 5.0 && ratio < 5.5,
            "50% white on black expected ~5.32:1, got {ratio:.2}:1"
        );
    }

    #[test]
    fn artifact_pane_preferences_default_for_old_files_clamp_and_round_trip() {
        use crate::artifact::{
            ARTIFACT_PANE_DEFAULT_WIDTH, ARTIFACT_PANE_MAX_WIDTH, ARTIFACT_PANE_MIN_WIDTH,
        };

        // Preferences saved before the fields existed.
        let old: AppPreferences = serde_json::from_str("{}").expect("deserialize");
        assert!(!old.artifact_pane_open);
        assert_eq!(old.artifact_pane_width_px, 460.0);
        assert!(old.restore_last_conversation);

        for (raw, expected) in [
            (650.0, 650.0),
            (10.0, ARTIFACT_PANE_MIN_WIDTH),
            (9_000.0, ARTIFACT_PANE_MAX_WIDTH),
            (f32::NAN, ARTIFACT_PANE_DEFAULT_WIDTH),
        ] {
            let mut prefs = AppPreferences {
                artifact_pane_open: true,
                artifact_pane_width_px: raw,
                ..AppPreferences::default()
            };
            prefs.sanitize();
            assert_eq!(prefs.artifact_pane_width_px, expected);
            let json = serde_json::to_string(&prefs).expect("serialize");
            let loaded: AppPreferences = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(loaded, prefs);
        }
    }

    #[test]
    fn response_header_timeout_defaults_for_old_preferences_and_clamps() {
        // Preferences saved before the field existed must load the default.
        let old: AppPreferences = serde_json::from_str("{}").expect("deserialize");
        assert_eq!(
            old.response_header_timeout_secs,
            DEFAULT_RESPONSE_HEADER_TIMEOUT_SECS
        );

        for (raw, expected) in [
            (0, MIN_RESPONSE_HEADER_TIMEOUT_SECS),
            (600, 600),
            (u32::MAX, MAX_RESPONSE_HEADER_TIMEOUT_SECS),
        ] {
            let mut prefs = AppPreferences {
                response_header_timeout_secs: raw,
                ..AppPreferences::default()
            };
            prefs.sanitize();
            assert_eq!(prefs.response_header_timeout_secs, expected);
        }
    }

    #[test]
    fn max_tool_rounds_defaults_for_old_preferences_and_clamps() {
        let old: AppPreferences = serde_json::from_str("{}").expect("deserialize");
        assert_eq!(old.max_tool_rounds, DEFAULT_MAX_TOOL_ROUNDS);

        for (raw, expected) in [
            (0, MIN_MAX_TOOL_ROUNDS),
            (1, 1),
            (25, 25),
            (100, 100),
            (u32::MAX, MAX_MAX_TOOL_ROUNDS),
        ] {
            let mut prefs = AppPreferences {
                max_tool_rounds: raw,
                ..AppPreferences::default()
            };
            prefs.sanitize();
            assert_eq!(prefs.max_tool_rounds, expected);
        }
    }

    #[test]
    fn app_preferences_typography_bounds_clamp_safely() {
        let mut too_low = AppPreferences {
            ui_font_scale: 0.25,
            prose_size_px: 4.0,
            code_size_px: 5.0,
            line_height: 0.5,
            ..AppPreferences::default()
        };
        too_low.sanitize();
        assert!((too_low.ui_font_scale - 0.85).abs() < 1e-6);
        assert!((too_low.prose_size_px - 12.0).abs() < 1e-6);
        assert!((too_low.code_size_px - 11.0).abs() < 1e-6);
        assert!((too_low.line_height - 1.3).abs() < 1e-6);

        let mut too_high = AppPreferences {
            ui_font_scale: 3.0,
            prose_size_px: 48.0,
            code_size_px: 40.0,
            line_height: 4.0,
            ..AppPreferences::default()
        };
        too_high.sanitize();
        assert!((too_high.ui_font_scale - 1.40).abs() < 1e-6);
        assert!((too_high.prose_size_px - 20.0).abs() < 1e-6);
        assert!((too_high.code_size_px - 18.0).abs() < 1e-6);
        assert!((too_high.line_height - 1.9).abs() < 1e-6);

        let mut non_finite = AppPreferences {
            ui_font_scale: f32::NAN,
            prose_size_px: f32::INFINITY,
            code_size_px: f32::NEG_INFINITY,
            line_height: f32::NAN,
            ..AppPreferences::default()
        };
        non_finite.sanitize();
        assert!((non_finite.ui_font_scale - 1.0).abs() < 1e-6);
        assert!((non_finite.prose_size_px - 14.0).abs() < 1e-6);
        assert!((non_finite.code_size_px - 13.0).abs() < 1e-6);
        assert!((non_finite.line_height - 1.55).abs() < 1e-6);
    }

    #[test]
    fn create_conversation_request_id_serde_is_backwards_compatible() {
        let tree = ConversationTree::new(Conversation::new("Created"));
        let created_ev = CoreEvent::ConversationCreated {
            request_id: Some(77),
            tree: Box::new(tree.clone()),
        };
        let created_json = serde_json::to_string(&created_ev).unwrap();
        let created_back: CoreEvent = serde_json::from_str(&created_json).unwrap();
        assert_eq!(created_back, created_ev);

        let legacy_created: CoreEvent = serde_json::from_value(json!({
            "ConversationCreated": {
                "tree": tree
            }
        }))
        .expect("ConversationCreated without request_id deserializes");
        assert!(matches!(
            legacy_created,
            CoreEvent::ConversationCreated {
                request_id: None,
                ..
            }
        ));

        let failed_ev = CoreEvent::ConversationCreateFailed {
            request_id: Some(77),
            error: "disk full".into(),
        };
        let failed_json = serde_json::to_string(&failed_ev).unwrap();
        let failed_back: CoreEvent = serde_json::from_str(&failed_json).unwrap();
        assert_eq!(failed_back, failed_ev);

        let legacy_failed: CoreEvent = serde_json::from_value(json!({
            "ConversationCreateFailed": {
                "error": "disk full"
            }
        }))
        .expect("ConversationCreateFailed without request_id deserializes");
        assert_eq!(
            legacy_failed,
            CoreEvent::ConversationCreateFailed {
                request_id: None,
                error: "disk full".into(),
            }
        );
    }

    #[test]
    fn insert_branches_keeps_the_active_branch_unless_told_otherwise() {
        let conv = Conversation::new("Branches");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);
        let assistant = |parent, text: &str| {
            Message::assistant(
                conv_id,
                Some(parent),
                ProviderKind::OpenAi,
                "gpt-4.1",
                text,
                MessageStatus::Complete,
            )
        };
        let user = tree
            .insert_message(Message::user(conv_id, None, "question"))
            .unwrap();
        let first = tree.insert_message(assistant(user, "first")).unwrap();
        let reply = tree
            .insert_message(Message::user(conv_id, Some(first), "reply"))
            .unwrap();

        let second = assistant(user, "second");
        let second_id = second.id;
        tree.insert_branches(vec![second], None).unwrap();
        assert_eq!(tree.conversation().active_leaf, Some(reply));
        assert_eq!(tree.siblings(first).1, 2);
        assert_eq!(
            tree.switch_to_branch(user).unwrap(),
            reply,
            "the new sibling must not become the remembered branch"
        );

        tree.insert_branches(Vec::new(), Some(second_id)).unwrap();
        assert_eq!(tree.conversation().active_leaf, Some(second_id));
    }

    #[test]
    fn restarting_an_arena_column_keeps_its_billed_usage() {
        let column = || ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default());
        let mut session = ArenaSession::new("Prompt", vec![column(), column()]).unwrap();
        session.columns[0].content = "partial".into();
        session.columns[0].status = MessageStatus::Cancelled;
        session.columns[0].cost_usd = Some(0.5);
        session.columns[0].usage = Some(TokenUsage {
            output_tokens: 7,
            ..TokenUsage::default()
        });
        session.pick_winner(0).unwrap();
        let untouched = session.columns[1].clone();

        session
            .restart_column(0, ProviderKind::Google, "gemini", ModelParams::default())
            .unwrap();
        let restarted = &session.columns[0];
        assert_eq!(restarted.status, MessageStatus::Pending);
        assert_eq!(restarted.model_id, "gemini");
        assert!(restarted.content.is_empty() && restarted.usage.is_none());
        assert_eq!(restarted.prior_attempts.len(), 1);
        assert_eq!(restarted.prior_attempts[0].model_id, "gpt-4.1");
        assert_eq!(session.columns[1], untouched);
        assert_eq!(session.winner, None);
        assert!((session.total_cost_usd() - 0.5).abs() < 1e-12);
        assert!(
            session
                .restart_column(2, ProviderKind::Google, "gemini", ModelParams::default())
                .is_err()
        );
    }
}
