//! Writes a library file from one state of the database, holding one message at a time.

use std::fs::File;
use std::io::{BufWriter, Seek as _, SeekFrom, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;
use rusqlite::Connection;
use shale_core::ConversationId;
use shale_core::library::LibraryCounts;

use crate::error::{StoreError, StoreResult};
use crate::export::{PortableConversation, redact_private_details};
use crate::importers::quoted_title;
use crate::repo::{
    is_damaged_row, is_local_chat_tx, load_conversation_without_params, readable_start,
    visit_arena_sessions, visit_messages,
};

use super::format::{
    ChatSize, Header, LIBRARY_FORMAT, LIBRARY_VERSION, LibraryProvider, LibraryServer,
    LibrarySettings, Record, SetupSize, check_line,
};
use super::portable::{
    excess_parts, portable_provider_address, portable_transport, redact_arena_run, redact_preset,
};
use super::reason_of;
use super::rows::{LibraryRows, named};

/// What a finished export contains.
pub(super) struct Written {
    pub(super) bytes: u64,
    pub(super) contents: LibraryCounts,
    pub(super) left_out: Vec<String>,
}

struct LibraryWriter<'a> {
    output: BufWriter<&'a mut File>,
    line: Vec<u8>,
    bytes: u64,
    contents: LibraryCounts,
    setup_size: SetupSize,
    cancel: &'a AtomicBool,
}

impl LibraryWriter<'_> {
    /// Writes one record and returns its size and structure. A record that the reader
    /// would refuse is not written, and the error is [`StoreError::Import`].
    fn write(&mut self, record: &Record) -> StoreResult<(usize, usize)> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(StoreError::Stopped);
        }
        self.line.clear();
        self.line.shrink_to(1024 * 1024);
        serde_json::to_writer(&mut self.line, record)?;
        let structure = check_line(&self.line).map_err(StoreError::Import)?;
        record
            .check_size(self.line.len())
            .and_then(|()| self.setup_size.add(record, self.line.len()))
            .map_err(StoreError::Import)?;
        record.count_into(&mut self.contents)?;
        self.write_line()?;
        Ok((self.line.len() - 1, structure))
    }

    fn write_line(&mut self) -> StoreResult<()> {
        self.line.push(b'\n');
        self.output.write_all(&self.line)?;
        self.bytes += self.line.len() as u64;
        Ok(())
    }

    /// Removes everything that was written after `bytes`.
    fn rewind(&mut self, bytes: u64, contents: LibraryCounts) -> StoreResult<()> {
        self.output.flush()?;
        let file = self.output.get_mut();
        file.set_len(bytes)?;
        file.seek(SeekFrom::Start(bytes))?;
        self.bytes = bytes;
        self.contents = contents;
        Ok(())
    }
}

/// Whether `error` is about one item, so that the others can still be exported.
fn concerns_one_item(error: &StoreError) -> bool {
    matches!(error, StoreError::Import(_)) || is_damaged_row(error)
}

pub(super) fn write_library(
    conn: &Connection,
    file: &mut File,
    cancel: &AtomicBool,
) -> StoreResult<Written> {
    let mut writer = LibraryWriter {
        output: BufWriter::with_capacity(256 * 1024, file),
        line: Vec::new(),
        bytes: 0,
        contents: LibraryCounts::default(),
        setup_size: SetupSize::default(),
        cancel,
    };
    serde_json::to_writer(
        &mut writer.line,
        &Header {
            format: LIBRARY_FORMAT,
            version: LIBRARY_VERSION,
            created_at: Utc::now(),
        },
    )?;
    writer.write_line()?;

    let mut left_out = Vec::new();
    write_configuration(conn, &mut writer, &mut left_out)?;

    let mut statement =
        conn.prepare("SELECT id, title FROM conversations ORDER BY created_at, id")?;
    let mut chats = statement.query([])?;
    while let Some(chat) = chats.next()? {
        let id = chat.get::<_, String>(0).map_err(StoreError::from);
        let (bytes, contents) = (writer.bytes, writer.contents);
        match id.and_then(|id| write_chat(conn, &mut writer, &id)) {
            Ok(()) => {}
            Err(error) if concerns_one_item(&error) => {
                writer.rewind(bytes, contents)?;
                left_out.push(format!(
                    "{}: {}",
                    named("Chat", &readable_start(chat, 1)),
                    reason_of(&error)
                ));
            }
            Err(error) => return Err(error),
        }
    }

    visit_arena_sessions(conn, |prompt, run| {
        let written = run.and_then(|mut run| {
            redact_arena_run(&mut run);
            writer.write(&Record::ArenaRun(run)).map(|_| ())
        });
        match written {
            Err(error) if concerns_one_item(&error) => {
                left_out.push(format!(
                    "{}: {}",
                    named("Arena run", prompt),
                    reason_of(&error)
                ));
                Ok(())
            }
            other => other,
        }
    })?;

    let contents = writer.contents;
    writer.write(&Record::End(contents))?;
    writer.output.flush()?;
    Ok(Written {
        bytes: writer.bytes,
        contents,
        left_out,
    })
}

/// Writes one chat header and its redacted messages.
///
/// Portable `.shalelibrary` exports intentionally omit `reply_ratings` (both
/// chat message ratings here and Arena column ratings in [`redact_arena_run`]),
/// keeping profile-local rating analytics and personal notes local. Use a
/// per-chat Shale JSON export or a full database backup to transfer ratings.
fn write_chat(conn: &Connection, writer: &mut LibraryWriter<'_>, id: &str) -> StoreResult<()> {
    let id: ConversationId = id
        .parse()
        .map_err(|err| StoreError::corrupt("conversation id", err))?;
    writer.write(&Record::Chat(PortableConversation::new(
        load_conversation_without_params(conn, id)?,
        is_local_chat_tx(conn, id)?,
    )))?;
    let mut size = ChatSize::default();
    visit_messages(conn, id, |message| {
        let message = redact_private_details(&message).into_owned();
        let (bytes, structure) = writer.write(&Record::Message(Box::new(message)))?;
        size.add_message(bytes, structure)
            .map_err(StoreError::Import)
    })
}

fn write_configuration(
    conn: &Connection,
    writer: &mut LibraryWriter<'_>,
    left_out: &mut Vec<String>,
) -> StoreResult<()> {
    let rows = LibraryRows::load(conn)?;
    left_out.extend(
        rows.unreadable
            .iter()
            .map(|name| format!("{name}: its data is damaged")),
    );
    let mut unusable = Vec::new();
    let mut write = |name: &str, record: Record| match writer.write(&record) {
        Err(error) if concerns_one_item(&error) => {
            left_out.push(format!("{}: {}", quoted_title(name), reason_of(&error)));
            Ok(())
        }
        other => other.map(|_| ()),
    };
    for mut folder in rows.folders {
        // They apply to every chat in the folder, so a file must not bring them in.
        let has_setup = folder.instructions.take().is_some();
        if folder.default_preset_id.take().is_some() || has_setup {
            unusable.push(format!(
                "Folder {}: its instructions and preset are not in the file",
                quoted_title(&folder.name)
            ));
        }
        write(&folder.name.clone(), Record::Folder(folder))?;
    }
    const NO_ADDRESS: &str = "its address is too long or not a valid http(s) address";
    for server in rows.servers {
        if let Some(reason) = excess_parts(&server.transport) {
            unusable.push(format!(
                "MCP server {}: {reason}",
                quoted_title(&server.name)
            ));
            continue;
        }
        match portable_transport(&server.transport) {
            Some(transport) => write(
                &server.name.clone(),
                Record::McpServer(LibraryServer {
                    transport,
                    ..server
                }),
            )?,
            None => unusable.push(format!(
                "MCP server {}: {NO_ADDRESS}",
                quoted_title(&server.name)
            )),
        }
    }
    for mut preset in rows.presets {
        redact_preset(&mut preset);
        write(&preset.name.clone(), Record::Preset(Box::new(preset)))?;
    }
    for prompt in rows.prompts {
        write(&prompt.title.clone(), Record::Prompt(prompt))?;
    }
    for provider in rows.providers {
        match portable_provider_address(&provider.base_url) {
            Some(base_url) => write(
                &provider.display_name.clone(),
                Record::Provider(LibraryProvider {
                    base_url,
                    ..provider
                }),
            )?,
            None => {
                unusable.push(format!(
                    "Provider {}: {NO_ADDRESS}",
                    quoted_title(&provider.display_name)
                ));
            }
        }
    }
    for folder in rows.knowledge_folders {
        write(&folder.name.clone(), Record::KnowledgeFolder(folder))?;
    }
    if let Some(preferences) = rows.preferences {
        let settings = LibrarySettings::from_preferences(&preferences);
        write("Settings", Record::Settings(Box::new(settings)))?;
    }
    left_out.append(&mut unusable);
    Ok(())
}
