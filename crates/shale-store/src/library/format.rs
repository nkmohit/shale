//! The library file format and its limits, shared by the writer and the reader.
//!
//! A library file is a list of JSON objects, one per line. The first line names the
//! format and its version, every other line is one [`Record`], and the last one is
//! [`Record::End`], so that a file that was cut off is noticed. Items that others refer
//! to come first, and the messages of a chat follow their chat. This lets both sides
//! hold one chat at a time.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use shale_core::library::{LibraryCounts, LibraryKnowledgeFolder};
use shale_core::{
    ArenaSession, AssistantPreset, AutoTitleMode, Conversation, Folder, McpTransport, Message,
    PromptTemplate, ProviderId, ProviderKind, SendMode,
};

use crate::error::{StoreError, StoreResult};
use crate::importers::{MAX_IMPORT_MESSAGES, MAX_SHALE_JSON_IMPORT_BYTES, check_shale_json_limits};

/// Format marker on the first line of a library file.
pub const LIBRARY_FORMAT: &str = "shale.library";
/// Library file version that this Shale writes and the newest one it reads.
pub const LIBRARY_VERSION: u32 = 1;

/// Most bytes on one line (256 MiB). A message with nine images at the attachment limit fits.
pub(super) const MAX_RECORD_BYTES: usize = 256 * 1024 * 1024;

/// Most bytes on a line that is not a message, a chat or an Arena run (16 MiB).
const MAX_SMALL_RECORD_BYTES: usize = 16 * 1024 * 1024;

/// Most bytes in front of the first chat (64 MiB). An import reads and saves all of it in one
/// transaction, during which nobody else can write.
const MAX_SETUP_BYTES: usize = 64 * 1024 * 1024;

/// Most chats, and most Arena runs. Their ids are kept in memory to find duplicates.
const MAX_LARGE_ITEMS: u64 = 1_000_000;

/// Most items of every other kind.
const MAX_SMALL_ITEMS: u64 = 10_000;

#[derive(Serialize)]
pub(super) struct Header {
    pub(super) format: &'static str,
    pub(super) version: u32,
    pub(super) created_at: DateTime<Utc>,
}

/// The part of the first line that every version must keep.
#[derive(Deserialize)]
pub(super) struct HeaderProbe {
    pub(super) format: String,
    pub(super) version: u64,
}

/// One line of a library file. The order of the variants is the order in the file.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub(super) enum Record {
    Folder(Folder),
    McpServer(LibraryServer),
    Preset(Box<AssistantPreset>),
    Prompt(PromptTemplate),
    Provider(LibraryProvider),
    KnowledgeFolder(LibraryKnowledgeFolder),
    Settings(Box<LibrarySettings>),
    Chat(LibraryChat),
    Message(Box<Message>),
    ArenaRun(ArenaSession),
    End(LibraryCounts),
}

impl Record {
    /// Position of this kind in the file. A chat and its messages share one.
    pub(super) fn position(&self) -> u8 {
        match self {
            Self::Folder(_) => 1,
            Self::McpServer(_) => 2,
            Self::Preset(_) => 3,
            Self::Prompt(_) => 4,
            Self::Provider(_) => 5,
            Self::KnowledgeFolder(_) => 6,
            Self::Settings(_) => 7,
            Self::Chat(_) | Self::Message(_) => 8,
            Self::ArenaRun(_) => 9,
            Self::End(_) => 10,
        }
    }

    pub(super) fn check_size(&self, bytes: usize) -> Result<(), String> {
        let limit = match self {
            Self::Chat(_) | Self::Message(_) | Self::ArenaRun(_) => MAX_RECORD_BYTES,
            _ => MAX_SMALL_RECORD_BYTES,
        };
        if bytes > limit {
            return Err(format!(
                "it is larger than the maximum of {} MiB",
                limit / (1024 * 1024)
            ));
        }
        Ok(())
    }

    /// Counts this item, and fails once there are more of its kind than an import accepts.
    pub(super) fn count_into(&self, counts: &mut LibraryCounts) -> StoreResult<()> {
        let (count, limit, kind) = match self {
            Self::Folder(_) => (&mut counts.folders, MAX_SMALL_ITEMS, "folders"),
            Self::McpServer(_) => (&mut counts.mcp_servers, MAX_SMALL_ITEMS, "MCP servers"),
            Self::Preset(_) => (&mut counts.presets, MAX_SMALL_ITEMS, "presets"),
            Self::Prompt(_) => (&mut counts.prompts, MAX_SMALL_ITEMS, "prompts"),
            Self::Provider(_) => (&mut counts.providers, MAX_SMALL_ITEMS, "providers"),
            Self::KnowledgeFolder(_) => (
                &mut counts.knowledge_folders,
                MAX_SMALL_ITEMS,
                "knowledge folders",
            ),
            Self::Chat(_) => (&mut counts.chats, MAX_LARGE_ITEMS, "chats"),
            Self::ArenaRun(_) => (&mut counts.arena_runs, MAX_LARGE_ITEMS, "Arena runs"),
            // Limited for each chat by `ChatSize`.
            Self::Message(_) => (&mut counts.messages, u64::MAX, "messages"),
            Self::Settings(_) | Self::End(_) => return Ok(()),
        };
        if *count >= limit {
            return Err(StoreError::Import(format!(
                "a library file can hold at most {limit} {kind}"
            )));
        }
        *count += 1;
        Ok(())
    }
}

/// A chat without its model and parameters, except that it must stay local. Its messages follow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct LibraryChat {
    #[serde(flatten)]
    pub(super) conversation: Conversation,
    /// See [`shale_core::ModelParams::local_only`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) local_only: bool,
}

/// An MCP server without anything that could be a secret. See [`super::portable`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct LibraryServer {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) transport: McpTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tool_timeout_secs: Option<u64>,
}

/// A provider without the name of its keychain entry, which an import must not choose.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct LibraryProvider {
    pub(super) id: ProviderId,
    pub(super) kind: ProviderKind,
    pub(super) display_name: String,
    pub(super) base_url: String,
}

/// The preferences that make sense on another computer.
///
/// Tool permissions, the global shortcut, the search service and the selected provider
/// are left out on purpose.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct LibrarySettings {
    pub(super) send_mode: SendMode,
    pub(super) theme_name: String,
    pub(super) is_dark: bool,
    pub(super) ui_font_scale: f32,
    pub(super) prose_size_px: f32,
    pub(super) code_size_px: f32,
    pub(super) line_height: f32,
    pub(super) compact_density: bool,
    pub(super) reduced_motion: bool,
    pub(super) always_visible_focus_rings: bool,
    pub(super) monthly_budget_usd: f64,
    pub(super) budget_warning_pct: f64,
    pub(super) confirm_over_budget_send: bool,
    pub(super) auto_title_mode: AutoTitleMode,
    pub(super) knowledge_enabled: bool,
    pub(super) embeddings_url: String,
    pub(super) embeddings_model: String,
}

/// Size of everything in front of the first chat so far. The writer uses the same limit as
/// the reader, so that an export never writes a file that an import refuses.
#[derive(Default)]
pub(super) struct SetupSize(usize);

impl SetupSize {
    /// Adds a line of `bytes` if it fits. Chats and what follows them do not count.
    pub(super) fn add(&mut self, record: &Record, bytes: usize) -> Result<(), String> {
        if matches!(
            record,
            Record::Chat(_) | Record::Message(_) | Record::ArenaRun(_) | Record::End(_)
        ) {
            return Ok(());
        }
        let size = self.0.saturating_add(bytes);
        if size > MAX_SETUP_BYTES {
            return Err(format!(
                "everything except chats and Arena runs together is larger than the maximum of {} MiB",
                MAX_SETUP_BYTES / (1024 * 1024)
            ));
        }
        self.0 = size;
        Ok(())
    }
}

/// Size of a chat so far. A chat is held in memory while it is imported, so the limits of
/// a single chat export apply to it.
#[derive(Default)]
pub(super) struct ChatSize {
    messages: usize,
    bytes: usize,
    structure: usize,
}

impl ChatSize {
    pub(super) fn add_message(&mut self, bytes: usize, structure: usize) -> Result<(), String> {
        self.messages += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        self.structure = self.structure.saturating_add(structure);
        if self.messages > MAX_IMPORT_MESSAGES {
            return Err(format!(
                "it has more than the maximum of {MAX_IMPORT_MESSAGES} messages"
            ));
        }
        if self.bytes > MAX_SHALE_JSON_IMPORT_BYTES {
            return Err(format!(
                "it is larger than the maximum of {} MiB",
                MAX_SHALE_JSON_IMPORT_BYTES / (1024 * 1024)
            ));
        }
        if self.structure > crate::importers::MAX_SHALE_JSON_STRUCTURE {
            return Err("it has too many separate values to load".to_owned());
        }
        Ok(())
    }
}

/// Checks one line before it is parsed, or after it was serialized, and returns the weight
/// of its structure for [`ChatSize`].
pub(super) fn check_line(line: &[u8]) -> Result<usize, String> {
    if line.len() > MAX_RECORD_BYTES {
        return Err(format!(
            "it is larger than the maximum of {} MiB",
            MAX_RECORD_BYTES / (1024 * 1024)
        ));
    }
    check_shale_json_limits(line)
}
