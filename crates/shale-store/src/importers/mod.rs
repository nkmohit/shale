//! Universal chat history migration and import suite for Shale.
//!
//! Supports automatic format detection and clean-room streaming parsing for
//! user-exported archives from:
//! * **ChatGPT** (`conversations.json` and sharded `conversations-NNN.json` directories)
//! * **Claude** (`conversations.json` with `chat_messages` arrays)
//! * **Cherry Studio** (`indexedDB` backup JSON and flat `topics`/`conversations` exports)
//! * **Chatbox** (`chat-sessions` JSON exports; settings/secrets are never read)
//! * **Open WebUI** (chat exports, preserving branching trees in `chat.history.messages`)
//! * **Shale native JSON** (lossless round-trip of [`crate::export_conversation_json`])
//! * **Markdown** (`# Title` with `## User` / `## Assistant` or `**User:**` / `**Assistant:**` turns)
//! * **JSONL** (per-line `{ role, content, ... }` turns or fine-tuning `{ messages: [...] }` records)
//!
//! All imports enforce strict input byte size, JSON nesting depth, and total
//! message count bounds, validate timestamps and roles, deduplicate existing
//! conversations, and persist atomically inside a single SQLite WAL transaction
//! with automatic FTS5 full-text indexing.

mod chatbox;
mod cherry;
mod claude;
mod common;
mod detect;
mod jsonl;
mod markdown;
mod materialize;
mod openwebui;
mod persist;
mod serde_helpers;
mod shale;
mod stream;
mod types;

use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::path::{Path, PathBuf};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::import_chatgpt::{import_chatgpt_in_tx, import_chatgpt_reader_in_tx};

use chatbox::stream_chatbox;
use cherry::stream_cherry_studio;
use claude::stream_claude;
use common::{check_json_depth, strip_utf8_bom, trim_leading_ws};
use detect::detect_import_format_trimmed;
use jsonl::stream_jsonl;
use markdown::parse_markdown;
use openwebui::stream_open_webui;
use persist::TxPersister;
use shale::stream_shale_json;
use stream::{BoundedJsonReader, read_append_up_to, read_prefix_up_to};

pub use detect::detect_import_format;
pub use types::{
    FORMAT_SNIFF_PREFIX_BYTES, ImportInput, ImportOptions, ImportReport, ImportSourceFormat,
    MAX_IMPORT_BYTES, MAX_IMPORT_JSON_DEPTH, MAX_IMPORT_MESSAGES,
};

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

impl Store {
    /// Auto-detects the source format (unless overridden in `options`), validates
    /// size/depth/message-count bounds, streams the export, and persists all
    /// conversations atomically in a SQLite WAL transaction with FTS5 indexing.
    pub fn import_auto<'a>(
        &self,
        input: impl Into<ImportInput<'a>>,
        options: ImportOptions,
    ) -> StoreResult<ImportReport> {
        import_auto(self, input, options)
    }

    /// Convenience wrapper around [`Store::import_auto`] for any [`Read`] source.
    pub fn import_auto_reader<R: Read>(
        &self,
        reader: R,
        options: ImportOptions,
    ) -> StoreResult<ImportReport> {
        import_auto(self, ImportInput::reader(reader), options)
    }

    /// Convenience wrapper around [`Store::import_auto`] for a filesystem path.
    pub fn import_auto_path(
        &self,
        path: impl AsRef<Path>,
        options: ImportOptions,
    ) -> StoreResult<ImportReport> {
        import_auto(self, ImportInput::path(path.as_ref()), options)
    }
}

/// Auto-detects the export format and imports conversations into `store`.
pub fn import_auto<'a>(
    store: &Store,
    input: impl Into<ImportInput<'a>>,
    mut options: ImportOptions,
) -> StoreResult<ImportReport> {
    let max_bytes = options.effective_max_bytes();
    let max_depth = options.effective_max_depth();
    let max_messages = options.effective_max_messages();

    match input.into() {
        ImportInput::Path(path) => {
            let meta = std::fs::metadata(path)?;
            if meta.is_dir() {
                return import_directory(store, path, &options, max_bytes, max_depth, max_messages);
            }
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
            {
                return Err(StoreError::Import(
                    "zip archives are not read directly; extract the archive and import the JSON, \
                     Markdown, or JSONL file"
                        .to_owned(),
                ));
            }
            let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
            if meta.len() > max_bytes_u64 {
                return Err(StoreError::Import(format!(
                    "input file size ({} bytes) exceeds maximum allowed limit of {max_bytes} bytes",
                    meta.len()
                )));
            }
            if options.default_title.is_none()
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                let trimmed = stem.trim();
                if !trimmed.is_empty() {
                    options.default_title = Some(trimmed.to_owned());
                }
            }
            let file = File::open(path)?;
            import_stream(store, file, &options, max_bytes, max_depth, max_messages)
        }
        ImportInput::Bytes(bytes) => {
            if bytes.len() > max_bytes {
                return Err(StoreError::Import(format!(
                    "input size ({} bytes) exceeds maximum allowed limit of {max_bytes} bytes",
                    bytes.len()
                )));
            }
            import_bytes(store, bytes, &options, max_depth, max_messages)
        }
        ImportInput::Reader(reader) => {
            import_stream(store, reader, &options, max_bytes, max_depth, max_messages)
        }
    }
}

/// Convenience free function for importing from any [`Read`] source.
pub fn import_auto_reader<R: Read>(
    store: &Store,
    reader: R,
    options: ImportOptions,
) -> StoreResult<ImportReport> {
    import_auto(store, ImportInput::reader(reader), options)
}

/// Convenience free function for importing from a filesystem path.
pub fn import_auto_file(
    store: &Store,
    path: impl AsRef<Path>,
    options: ImportOptions,
) -> StoreResult<ImportReport> {
    import_auto(store, ImportInput::path(path.as_ref()), options)
}

fn read_bounded<R: Read>(reader: R, max_bytes: usize) -> StoreResult<Vec<u8>> {
    let cap_plus_one = (max_bytes as u64).saturating_add(1);
    let mut limited = reader.take(cap_plus_one);
    let mut buf = Vec::new();
    limited.read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(StoreError::Import(format!(
            "input stream exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }
    Ok(buf)
}

fn stream_json_format<'de, R: serde_json::de::Read<'de>>(
    format: ImportSourceFormat,
    de: &mut serde_json::Deserializer<R>,
    persister: &mut TxPersister<'_, '_>,
) -> StoreResult<()> {
    match format {
        ImportSourceFormat::Claude => stream_claude(de, persister),
        ImportSourceFormat::CherryStudio => stream_cherry_studio(de, persister),
        ImportSourceFormat::Chatbox => stream_chatbox(de, persister),
        ImportSourceFormat::OpenWebUi => stream_open_webui(de, persister),
        ImportSourceFormat::ShaleJson => stream_shale_json(de, persister),
        _ => unreachable!("non-JSON format dispatched to stream_json_format"),
    }
}

fn import_directory(
    store: &Store,
    dir: &Path,
    options: &ImportOptions,
    max_bytes: usize,
    max_depth: usize,
    max_messages: usize,
) -> StoreResult<ImportReport> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("conversations") && n.ends_with(".json"))
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(StoreError::Import(format!(
            "no conversations*.json files found in {}",
            dir.display()
        )));
    }

    let mut total_bytes: usize = 0;
    let mut shards: Vec<Vec<u8>> = Vec::with_capacity(files.len());
    for file_path in &files {
        let remaining = max_bytes.saturating_sub(total_bytes);
        let bytes = read_bounded(File::open(file_path)?, remaining)?;
        total_bytes = total_bytes.saturating_add(bytes.len());
        let stripped = strip_utf8_bom(&bytes);
        check_json_depth(stripped, max_depth)?;
        shards.push(bytes);
    }

    let first_non_empty = shards
        .iter()
        .find(|s| !trim_leading_ws(strip_utf8_bom(s)).is_empty())
        .ok_or_else(|| StoreError::Import("all files in directory are empty".to_owned()))?;
    let format = match options.format_override {
        Some(f) => f,
        None => detect_import_format(first_non_empty)?,
    };

    if format != ImportSourceFormat::ChatGpt {
        return Err(StoreError::Import(format!(
            "directory shard import is only supported for ChatGPT exports (detected {format})"
        )));
    }

    let report = store.with_tx(|tx| {
        let mut combined = ImportReport::new(ImportSourceFormat::ChatGpt);
        for shard in &shards {
            let trimmed = strip_utf8_bom(shard);
            if trim_leading_ws(trimmed).is_empty() {
                continue;
            }
            let part = import_chatgpt_in_tx(
                tx,
                trimmed,
                options.skip_existing,
                max_messages,
                combined.messages_imported,
            )?;
            combined.conversations_imported += part.imported_conversations;
            combined.messages_imported += part.imported_messages;
            combined.skipped += part.skipped;
            for w in part.warnings {
                combined.push_warning(w);
            }
        }
        Ok(combined)
    })?;

    if report.messages_imported > 0 && options.optimize_fts {
        store.optimize_fts()?;
    }
    Ok(report)
}

fn import_stream<R: Read>(
    store: &Store,
    mut reader: R,
    options: &ImportOptions,
    max_bytes: usize,
    max_depth: usize,
    max_messages: usize,
) -> StoreResult<ImportReport> {
    let sniff_target = FORMAT_SNIFF_PREFIX_BYTES.saturating_add(1);
    let initial_cap = sniff_target.min(max_bytes.saturating_add(1));
    let mut prefix = read_prefix_up_to(&mut reader, initial_cap)?;
    if prefix.len() > max_bytes {
        return Err(StoreError::Import(format!(
            "input stream exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }

    let mut skipped_bytes = 0usize;
    if prefix.starts_with(&[0xEF, 0xBB, 0xBF]) {
        prefix.drain(..3);
        skipped_bytes = 3;
    }

    // Drain any leading ASCII whitespace while enforcing the global `max_bytes`
    // cap so `prefix[0]` starts on the first non-whitespace byte.
    loop {
        let ws_len = prefix.len() - trim_leading_ws(&prefix).len();
        if ws_len > 0 {
            prefix.drain(..ws_len);
            skipped_bytes = skipped_bytes.saturating_add(ws_len);
        }
        if !prefix.is_empty() {
            break;
        }
        let remaining = max_bytes.saturating_sub(skipped_bytes);
        let chunk_cap = sniff_target.min(remaining.saturating_add(1));
        prefix = read_prefix_up_to(&mut reader, chunk_cap)?;
        if skipped_bytes.saturating_add(prefix.len()) > max_bytes {
            return Err(StoreError::Import(format!(
                "input stream exceeds maximum allowed limit of {max_bytes} bytes"
            )));
        }
        if prefix.is_empty() {
            return Err(StoreError::Import("import input is empty".to_owned()));
        }
    }

    // Refill after trimming leading whitespace so format detection inspects the
    // full `FORMAT_SNIFF_PREFIX_BYTES` content window with exact parity against
    // slice-based detection, while still retaining the global `max_bytes` limit.
    let remaining = max_bytes.saturating_sub(skipped_bytes);
    let target_cap = sniff_target.min(remaining.saturating_add(1));
    if prefix.len() < target_cap {
        let needed = target_cap - prefix.len();
        read_append_up_to(&mut reader, &mut prefix, needed)?;
        if skipped_bytes.saturating_add(prefix.len()) > max_bytes {
            return Err(StoreError::Import(format!(
                "input stream exceeds maximum allowed limit of {max_bytes} bytes"
            )));
        }
    }

    let has_more = prefix.len() > FORMAT_SNIFF_PREFIX_BYTES;
    let format = match options.format_override {
        Some(fmt) => fmt,
        None => detect_import_format_trimmed(&prefix, has_more)?,
    };

    let depth_limit = if matches!(
        format,
        ImportSourceFormat::ChatGpt
            | ImportSourceFormat::Claude
            | ImportSourceFormat::CherryStudio
            | ImportSourceFormat::Chatbox
            | ImportSourceFormat::OpenWebUi
            | ImportSourceFormat::ShaleJson
            | ImportSourceFormat::Jsonl
    ) {
        Some(max_depth)
    } else {
        None
    };

    let first_non_ws = prefix.first().copied();
    let chained = Cursor::new(prefix).chain(reader);
    let mut guarded = BoundedJsonReader::new(
        chained,
        skipped_bytes,
        max_bytes,
        depth_limit,
        format != ImportSourceFormat::ChatGpt,
    );

    let report = store.with_tx(|tx| {
        if format == ImportSourceFormat::ChatGpt {
            let is_single_object = first_non_ws == Some(b'{');
            let buf_reader = BufReader::with_capacity(64 * 1024, &mut guarded);
            let res = import_chatgpt_reader_in_tx(
                tx,
                buf_reader,
                is_single_object,
                options.skip_existing,
                max_messages,
                0,
            );
            let part = match res {
                Ok(part) => {
                    if let Some(guard_err) = guarded.take_error() {
                        return Err(guard_err);
                    }
                    part
                }
                Err(err) => {
                    if let Some(guard_err) = guarded.take_error() {
                        return Err(guard_err);
                    }
                    return Err(err);
                }
            };
            let mut report = ImportReport::new(ImportSourceFormat::ChatGpt);
            report.conversations_imported = part.imported_conversations;
            report.messages_imported = part.imported_messages;
            report.skipped = part.skipped;
            for w in part.warnings {
                report.push_warning(w);
            }
            return Ok(report);
        }

        let mut persister = TxPersister::new(tx, format, options.skip_existing, max_messages);

        let parse_result = match format {
            ImportSourceFormat::Claude
            | ImportSourceFormat::CherryStudio
            | ImportSourceFormat::Chatbox
            | ImportSourceFormat::OpenWebUi
            | ImportSourceFormat::ShaleJson => {
                let buf_reader = BufReader::with_capacity(64 * 1024, &mut guarded);
                let mut de = serde_json::Deserializer::from_reader(buf_reader);
                stream_json_format(format, &mut de, &mut persister)
            }
            ImportSourceFormat::Jsonl => {
                let buf_reader = BufReader::with_capacity(64 * 1024, &mut guarded);
                stream_jsonl(buf_reader, options.default_title.as_deref(), &mut persister)
            }
            ImportSourceFormat::Markdown => {
                let mut full = Vec::new();
                match guarded.read_to_end(&mut full) {
                    Ok(_) => match std::str::from_utf8(&full) {
                        Ok(text) => match parse_markdown(
                            text,
                            options.default_title.as_deref(),
                            persister.report_mut(),
                        ) {
                            Ok(convs) => {
                                let mut res = Ok(());
                                for conv in convs {
                                    if let Err(e) = persister.push_parsed(conv) {
                                        res = Err(e);
                                        break;
                                    }
                                }
                                res
                            }
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(StoreError::Import(format!(
                            "import input is not valid UTF-8: {e}"
                        ))),
                    },
                    Err(io_err) => Err(StoreError::Io(io_err)),
                }
            }
            ImportSourceFormat::ChatGpt => unreachable!(),
        };

        if let Err(err) = parse_result {
            if let Some(guard_err) = guarded.take_error() {
                return Err(guard_err);
            }
            return Err(err);
        }
        if let Some(guard_err) = guarded.take_error() {
            return Err(guard_err);
        }

        Ok(persister.into_report())
    })?;

    if report.messages_imported > 0 && options.optimize_fts {
        store.optimize_fts()?;
    }

    Ok(report)
}

fn import_bytes(
    store: &Store,
    raw_bytes: &[u8],
    options: &ImportOptions,
    max_depth: usize,
    max_messages: usize,
) -> StoreResult<ImportReport> {
    let bytes = strip_utf8_bom(raw_bytes);
    if trim_leading_ws(bytes).is_empty() {
        return Err(StoreError::Import("import input is empty".to_owned()));
    }

    let format = match options.format_override {
        Some(fmt) => fmt,
        None => detect_import_format(bytes)?,
    };

    if matches!(
        format,
        ImportSourceFormat::ChatGpt
            | ImportSourceFormat::Claude
            | ImportSourceFormat::CherryStudio
            | ImportSourceFormat::Chatbox
            | ImportSourceFormat::OpenWebUi
            | ImportSourceFormat::ShaleJson
            | ImportSourceFormat::Jsonl
    ) {
        check_json_depth(bytes, max_depth)?;
    }

    if format == ImportSourceFormat::ChatGpt {
        let report = store.with_tx(|tx| {
            let part = import_chatgpt_in_tx(tx, bytes, options.skip_existing, max_messages, 0)?;
            let mut report = ImportReport::new(ImportSourceFormat::ChatGpt);
            report.conversations_imported = part.imported_conversations;
            report.messages_imported = part.imported_messages;
            report.skipped = part.skipped;
            for w in part.warnings {
                report.push_warning(w);
            }
            Ok(report)
        })?;
        if report.messages_imported > 0 && options.optimize_fts {
            store.optimize_fts()?;
        }
        return Ok(report);
    }

    let text = std::str::from_utf8(bytes)
        .map_err(|e| StoreError::Import(format!("import input is not valid UTF-8: {e}")))?;

    let report = store.with_tx(|tx| {
        let mut persister = TxPersister::new(tx, format, options.skip_existing, max_messages);

        match format {
            ImportSourceFormat::Claude
            | ImportSourceFormat::CherryStudio
            | ImportSourceFormat::Chatbox
            | ImportSourceFormat::OpenWebUi
            | ImportSourceFormat::ShaleJson => {
                let mut de = serde_json::Deserializer::from_slice(bytes);
                stream_json_format(format, &mut de, &mut persister)?;
            }
            ImportSourceFormat::Markdown => {
                let convs = parse_markdown(
                    text,
                    options.default_title.as_deref(),
                    persister.report_mut(),
                )?;
                for conv in convs {
                    persister.push_parsed(conv)?;
                }
            }
            ImportSourceFormat::Jsonl => {
                stream_jsonl(
                    Cursor::new(bytes),
                    options.default_title.as_deref(),
                    &mut persister,
                )?;
            }
            ImportSourceFormat::ChatGpt => unreachable!(),
        }

        Ok(persister.into_report())
    })?;

    if report.messages_imported > 0 && options.optimize_fts {
        store.optimize_fts()?;
    }

    Ok(report)
}
