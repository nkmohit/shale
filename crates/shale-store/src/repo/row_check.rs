//! Checks that a stored row still decodes into its domain type.
//!
//! Most list queries fail as a whole when one row cannot be decoded, so rows
//! copied out of a damaged database are checked before they are kept.

use rusqlite::Row;
use shale_core::{AssistantPreset, FolderId, McpTransport, ProviderId, ProviderKind};

use crate::error::StoreResult;

use super::arena::{arena_from_row, arena_row};
use super::conversations::{CONVERSATION_COLUMNS, ConversationRow};
use super::messages::{MESSAGE_COLUMNS, MessageRow};
use super::prompts::decode_prompt_template_row;
use super::{enum_from_string, parse_id, parse_json};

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
        columns: "id, name, sort_order",
        decode: |r| {
            parse_id::<FolderId>("folder id", &r.get::<_, String>(0)?)?;
            r.get::<_, String>(1)?;
            r.get::<_, i32>(2)?;
            Ok(())
        },
    },
    RowCheck {
        table: "conversations",
        columns: CONVERSATION_COLUMNS,
        decode: |r| ConversationRow::read(r)?.into_conversation().map(drop),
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
        columns: "id, prompt, columns_json, winner, created_at",
        decode: |r| arena_from_row(arena_row(r)?).map(drop),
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
        columns: "id, name, root_path, enabled, doc_count, chunk_count, last_indexed_at",
        decode: |r| {
            for text_column in 0..3 {
                r.get::<_, String>(text_column)?;
            }
            r.get::<_, bool>(3)?;
            r.get::<_, i64>(4)?;
            r.get::<_, i64>(5)?;
            r.get::<_, Option<i64>>(6)?;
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
];
