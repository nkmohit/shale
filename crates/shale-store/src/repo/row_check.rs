//! Checks that a stored row still decodes into its domain type.
//!
//! Most list queries fail as a whole when one row cannot be decoded, so rows
//! copied out of a damaged database are checked before they are kept.

use rusqlite::Row;
use shale_core::{
    ArenaSessionId, AssistantPreset, ConversationId, FolderId, McpTransport, MessageId, PresetId,
    ProviderId, ProviderKind, UsageSource,
};

use crate::error::{StoreError, StoreResult};

use super::arena::{arena_from_row, arena_row};
use super::conversations::{CONVERSATION_COLUMNS_WITHOUT_TAGS, ConversationRow};
use super::messages::{MESSAGE_COLUMNS, MessageRow};
use super::prompts::decode_prompt_template_row;
use super::{enum_from_string, parse_id, parse_json, parse_opt_id};

/// How to read and decode every row of one table.
pub(crate) struct RowCheck {
    pub(crate) table: &'static str,
    /// Columns in the order that `decode` reads them.
    pub(crate) columns: &'static str,
    pub(crate) decode: fn(&Row<'_>) -> StoreResult<()>,
}

pub(crate) const ROW_CHECKS: &[RowCheck] = &[
    RowCheck {
        table: "folders",
        columns: "id, name, sort_order, parent_id, instructions, default_preset_id",
        decode: |r| {
            parse_id::<FolderId>("folder id", &r.get::<_, String>(0)?)?;
            r.get::<_, String>(1)?;
            r.get::<_, i32>(2)?;
            parse_opt_id::<FolderId>("folder parent", r.get(3)?)?;
            r.get::<_, Option<String>>(4)?;
            parse_opt_id::<PresetId>("folder preset", r.get(5)?)?;
            Ok(())
        },
    },
    RowCheck {
        table: "conversations",
        // `tags_json` is repaired and rewritten from the union of `conversation_tags`
        // and valid `conversations.tags_json` entries during salvage, so malformed
        // `tags_json` must not discard the surviving conversation row.
        columns: CONVERSATION_COLUMNS_WITHOUT_TAGS,
        decode: |r| {
            ConversationRow::read_without_tags(r)?
                .into_conversation()
                .map(drop)
        },
    },
    RowCheck {
        table: "messages",
        columns: MESSAGE_COLUMNS,
        decode: |r| MessageRow::read(r)?.into_message().map(drop),
    },
    RowCheck {
        table: "presets",
        columns: "data_json, id, name",
        decode: |r| {
            parse_json::<AssistantPreset>("preset", &r.get::<_, String>(0)?)?;
            r.get::<_, String>(1)?;
            r.get::<_, String>(2)?;
            Ok(())
        },
    },
    RowCheck {
        table: "provider_configs",
        columns: "id, kind, display_name, base_url, enabled, keychain_account",
        decode: |r| {
            parse_id::<ProviderId>("provider id", &r.get::<_, String>(0)?)?;
            enum_from_string::<ProviderKind>("provider kind", &r.get::<_, String>(1)?)?;
            r.get::<_, String>(2)?;
            r.get::<_, String>(3)?;
            r.get::<_, bool>(4)?;
            r.get::<_, String>(5)?;
            Ok(())
        },
    },
    RowCheck {
        table: "mcp_servers",
        columns: "transport_json, id, name, enabled, tool_timeout_secs",
        decode: |r| {
            parse_json::<McpTransport>("mcp transport", &r.get::<_, String>(0)?)?;
            r.get::<_, String>(1)?;
            r.get::<_, String>(2)?;
            r.get::<_, bool>(3)?;
            r.get::<_, Option<i64>>(4)?;
            Ok(())
        },
    },
    RowCheck {
        table: "arena_sessions",
        columns: "id, prompt, columns_json, winner, winner_blind, created_at, context_json",
        decode: |r| arena_from_row(arena_row(r)?).map(drop),
    },
    RowCheck {
        table: "reply_ratings",
        columns: "id, message_id, conversation_id, arena_session_id, arena_column, provider_id, \
                  model_id, replied_at, rating, note",
        decode: |r| {
            r.get::<_, i64>(0)?;
            parse_opt_id::<MessageId>("rated message", r.get(1)?)?;
            parse_opt_id::<ConversationId>("rated conversation", r.get(2)?)?;
            parse_opt_id::<ArenaSessionId>("rated arena session", r.get(3)?)?;
            r.get::<_, Option<i64>>(4)?;
            r.get::<_, String>(5)?;
            r.get::<_, String>(6)?;
            r.get::<_, i64>(7)?;
            r.get::<_, i64>(8)?;
            r.get::<_, Option<String>>(9)?;
            Ok(())
        },
    },
    RowCheck {
        table: "message_request_snapshots",
        columns: "message_id, conversation_id, payload_json, payload_bytes, captured_at",
        decode: super::request_snapshots::validate_request_snapshot_row,
    },
    RowCheck {
        table: "usage_ledger",
        columns: "id, source, provider_id, model_id, occurred_at, input_tokens, output_tokens, \
                  reasoning_tokens, cached_tokens, cache_creation_tokens, request_count, \
                  generated_images, cost_usd, pricing_json",
        decode: |r| {
            // A new id could not be assigned behind a damaged one near the limit.
            const HIGHEST_PLAUSIBLE_ID: i64 = 1 << 48;

            let id: i64 = r.get(0)?;
            if !(1..HIGHEST_PLAUSIBLE_ID).contains(&id) {
                return Err(StoreError::corrupt("usage ledger id", id));
            }
            enum_from_string::<UsageSource>("ledger source", &r.get::<_, String>(1)?)?;
            enum_from_string::<ProviderKind>("ledger provider", &r.get::<_, String>(2)?)?;
            r.get::<_, String>(3)?;
            for integer_column in 4..12 {
                r.get::<_, i64>(integer_column)?;
            }
            r.get::<_, Option<f64>>(12)?;
            r.get::<_, Option<String>>(13)?;
            Ok(())
        },
    },
    RowCheck {
        table: "prompt_templates",
        columns: "id, slug, title, description, category, body, tags_json, \
                  is_global, is_builtin, use_count, updated_at",
        decode: |r| decode_prompt_template_row(r).map(drop),
    },
    RowCheck {
        table: "app_settings",
        columns: "key, value",
        decode: |r| {
            r.get::<_, String>(0)?;
            r.get::<_, String>(1)?;
            Ok(())
        },
    },
    RowCheck {
        table: "knowledge_folders",
        columns: "id, name, root_path, enabled, doc_count, chunk_count, last_indexed_at, \
                  index_report_json",
        decode: |r| {
            for text_column in 0..3 {
                r.get::<_, String>(text_column)?;
            }
            r.get::<_, bool>(3)?;
            r.get::<_, i64>(4)?;
            r.get::<_, i64>(5)?;
            r.get::<_, Option<i64>>(6)?;
            r.get::<_, Option<String>>(7)?;
            Ok(())
        },
    },
    RowCheck {
        table: "knowledge_documents",
        columns: "id, folder_id, relative_path, content_hash, byte_size, modified_unix, line_count",
        decode: |r| {
            for text_column in 0..4 {
                r.get::<_, String>(text_column)?;
            }
            for integer_column in 4..7 {
                r.get::<_, i64>(integer_column)?;
            }
            Ok(())
        },
    },
    RowCheck {
        table: "knowledge_chunks",
        columns: "id, folder_id, document_id, relative_path, content, start_line, end_line, \
                  vector_blob, semantic_vector_blob, semantic_model",
        decode: |r| {
            for text_column in 0..5 {
                r.get::<_, String>(text_column)?;
            }
            r.get::<_, i64>(5)?;
            r.get::<_, i64>(6)?;
            r.get::<_, Vec<u8>>(7)?;
            r.get::<_, Option<Vec<u8>>>(8)?;
            r.get::<_, Option<String>>(9)?;
            Ok(())
        },
    },
    RowCheck {
        table: "attachment_blobs",
        columns: "sha256, mime, size, bytes",
        decode: |r| {
            let sha256: String = r.get(0)?;
            if !crate::attachments::is_valid_sha256_hex(&sha256) {
                return Err(StoreError::corrupt("attachment blob hash", sha256));
            }
            r.get::<_, String>(1)?;
            let size: i64 = r.get(2)?;
            let bytes: Vec<u8> = r.get(3)?;
            if size < 0 || i64::try_from(bytes.len()).ok() != Some(size) {
                return Err(StoreError::corrupt("attachment blob size", sha256));
            }
            if crate::attachments::sha256_hex(&bytes) != sha256 {
                return Err(StoreError::corrupt("attachment blob checksum", sha256));
            }
            Ok(())
        },
    },
];

/// Tables without a rowid. `columns` lists all of them.
pub(crate) const KEYED_ROW_CHECKS: &[RowCheck] = &[
    RowCheck {
        table: "conversation_knowledge_folders",
        columns: "conversation_id, folder_id, enabled",
        decode: |r| {
            parse_id::<ConversationId>("conversation id", &r.get::<_, String>(0)?)?;
            r.get::<_, String>(1)?;
            r.get::<_, bool>(2)?;
            Ok(())
        },
    },
    RowCheck {
        table: "branch_choices",
        columns: "conversation_id, parent_id, child_id",
        decode: |r| {
            parse_id::<ConversationId>("conversation id", &r.get::<_, String>(0)?)?;
            parse_id::<MessageId>("branch choice parent", &r.get::<_, String>(1)?)?;
            parse_id::<MessageId>("branch choice child", &r.get::<_, String>(2)?)?;
            Ok(())
        },
    },
    RowCheck {
        table: "message_attachment_blobs",
        columns: "message_id, sha256",
        decode: |r| {
            parse_id::<MessageId>("attachment blob message", &r.get::<_, String>(0)?)?;
            let sha256: String = r.get(1)?;
            if !crate::attachments::is_valid_sha256_hex(&sha256) {
                return Err(StoreError::corrupt("attachment blob hash", sha256));
            }
            Ok(())
        },
    },
    RowCheck {
        table: "conversation_tags",
        columns: "conversation_id, tag",
        decode: |r| {
            parse_id::<ConversationId>("conversation id", &r.get::<_, String>(0)?)?;
            r.get::<_, String>(1)?;
            Ok(())
        },
    },
];
