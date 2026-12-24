//! Combines a library file with what is stored. The preview and the import run the same
//! code, so what the user agreed to is what happens.
//!
//! Everything except chats and Arena runs is small and is saved in one transaction. Chats
//! and runs follow in short steps, see [`super::steps`].

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};
use shale_core::library::{
    LibraryCounts, LibraryImportChoices, LibraryImportReport, LibraryKnowledgeFolder, clean_name,
    short_list,
};
use shale_core::mcp::{MAX_MCP_TOOL_TIMEOUT_SECS, MIN_MCP_TOOL_TIMEOUT_SECS};
use shale_core::{
    AppPreferences, ArenaSession, ArenaSessionId, AssistantPreset, Conversation, ConversationId,
    ConversationTree, CoreError, Folder, FolderId, McpServerConfig, Message, MessageId,
    PromptTemplate, ProviderConfig, ProviderKind, builtin_prompt_templates,
};

use crate::db::{PREFERENCES_SETTING_KEY, Store};
use crate::error::{StoreError, StoreResult};
use crate::importers::{
    ImportReport, ImportSourceFormat, MergedPosition, PersistNotes, persist_tree_tx, quoted_title,
};
use crate::repo::{
    conversation_exists_tx, get_setting_tx, insert_arena_session_tx, is_local_chat_tx, next_sort,
    set_local_only_tx, set_setting_tx, upsert_preset_tx, upsert_prompt_template_tx,
    upsert_provider_config_tx,
};

use super::LibraryImportOutcome;
use super::format::{ChatSize, LibraryProvider, LibraryServer, LibrarySettings, Record};
use super::portable::{
    MAX_NAME_LENGTH, clean_arena_run, clean_params, clean_text, describe_transport, excess_parts,
    mark_missing_values, name_or, portable_provider_address, portable_transport, redact_preset,
};
use super::read::{LibraryReader, ReadRecord};
use super::rows::{LibraryRows, readable_preferences};
use super::steps::{ChatPosition, Steps, insert_some_messages};

/// Setting that remembers under which id each imported MCP server is stored here, so that
/// importing the same library again finds the server, also after the user has edited it.
pub(super) const IMPORTED_SERVERS_SETTING_KEY: &str = "library.imported_mcp_servers.v1";

/// Most remarks in a report. Every chat of a hostile file could cause one.
const MAX_NOTES: usize = 200;

/// Longest id of an MCP server or a prompt in a file, and longest command of a prompt.
const MAX_ID_BYTES: usize = 200;

/// Most MCP servers that a preset turns on.
const MAX_PRESET_SERVERS: usize = 100;

/// Stands for the MCP servers of a preset that are not in the file. It is the id of no server.
/// Without it, a preset that is limited to such servers would get the tools of all others.
const LEFT_OUT_SERVER: &str = "library:left-out";

/// Characters of a list of names within one line of the report.
const MAX_LIST_LENGTH: usize = 1000;

/// What happens with chats and Arena runs.
#[derive(Clone, Copy)]
pub(super) enum Target<'a> {
    /// Change nothing.
    Preview(&'a Store),
    Import(&'a Steps<'a>),
}

/// What [`Importer::write_chat`] did.
struct WrittenChat {
    is_new: bool,
    messages: u64,
    /// The user deleted it here before it was complete, so nothing of it was added.
    is_deleted: bool,
}

/// What puts a chat in its place once its last message is stored.
enum LastStep {
    /// A new chat gets the position from the file.
    Complete(ChatPosition),
    /// A chat that was here before moves on to the new messages.
    Extend(Box<MergedPosition>),
}

/// A chat whose messages are still being read.
struct OpenChat {
    conversation: Conversation,
    /// It must stay on the computer or the local network.
    local_only: bool,
    messages: Vec<Message>,
    size: ChatSize,
}

pub(super) struct Importer<'a> {
    rows: LibraryRows,
    choices: LibraryImportChoices,
    new_keychain_account: &'a dyn Fn(ProviderKind) -> String,
    report: LibraryImportReport,
    /// Report and remarks of the code that also imports single chats.
    chat_report: ImportReport,
    chat_notes: PersistNotes,
    added_servers: Vec<McpServerConfig>,
    /// Ids in the file, to refuse a file that has one twice.
    seen: HashSet<(u8, String)>,
    /// Folder in the file to folder here.
    folder_ids: HashMap<FolderId, FolderId>,
    /// MCP server in the file to MCP server here.
    server_ids: HashMap<String, String>,
    /// The content of [`IMPORTED_SERVERS_SETTING_KEY`].
    imported_servers: HashMap<String, String>,
    used_hotkeys: HashSet<u8>,
    chats_without_folder: u64,
    kept: Vec<String>,
    replaced: Vec<String>,
    /// Settings that replace the ones here at the end.
    new_settings: Option<LibrarySettings>,
    counts: LibraryCounts,
    /// The first chat or Arena run, read by [`Self::run_setup`].
    next_record: Option<ReadRecord>,
}

impl<'a> Importer<'a> {
    pub(super) fn new(
        conn: &Connection,
        choices: LibraryImportChoices,
        new_keychain_account: &'a dyn Fn(ProviderKind) -> String,
    ) -> StoreResult<Self> {
        let rows = LibraryRows::load(conn)?;
        let imported_servers = get_setting_tx(conn, IMPORTED_SERVERS_SETTING_KEY)?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        Ok(Self {
            used_hotkeys: rows.presets.iter().filter_map(|p| p.hotkey_slot).collect(),
            rows,
            choices,
            new_keychain_account,
            report: LibraryImportReport::default(),
            chat_report: ImportReport::new(ImportSourceFormat::ShaleJson),
            chat_notes: PersistNotes::default(),
            added_servers: Vec::new(),
            seen: HashSet::new(),
            folder_ids: HashMap::new(),
            server_ids: HashMap::new(),
            imported_servers,
            chats_without_folder: 0,
            kept: Vec::new(),
            replaced: Vec::new(),
            new_settings: None,
            counts: LibraryCounts::default(),
            next_record: None,
        })
    }

    fn count(&mut self, reader: &LibraryReader<'_>, record: &Record) -> StoreResult<()> {
        record.count_into(&mut self.counts)?;
        if let Some(id) = record_id(record)
            && !self.seen.insert((record.position(), id))
        {
            return Err(reader.damaged("its id is in the file twice"));
        }
        Ok(())
    }

    /// Reads everything in front of the first chat and saves it with `tx`. Without `tx`,
    /// it only finds out what would happen.
    pub(super) fn run_setup(
        &mut self,
        reader: &mut LibraryReader<'_>,
        tx: Option<&Transaction<'_>>,
    ) -> StoreResult<()> {
        loop {
            let read = reader.next()?;
            if matches!(
                read.record,
                Record::Chat(_) | Record::Message(_) | Record::ArenaRun(_) | Record::End(_)
            ) {
                self.next_record = Some(read);
                if let Some(tx) = tx
                    && !self.added_servers.is_empty()
                {
                    let ids = serde_json::to_string(&self.imported_servers)?;
                    set_setting_tx(tx, IMPORTED_SERVERS_SETTING_KEY, &ids)?;
                }
                return Ok(());
            }
            self.count(reader, &read.record)?;
            match read.record {
                Record::Folder(folder) => self.add_folder(tx, folder)?,
                Record::McpServer(server) => self.add_server(tx, server)?,
                Record::Preset(preset) => self.add_preset(tx, *preset)?,
                Record::Prompt(prompt) => self.add_prompt(tx, prompt)?,
                Record::Provider(provider) => self.add_provider(tx, provider)?,
                Record::KnowledgeFolder(folder) => self.add_knowledge_folder(folder),
                Record::Settings(settings) => {
                    if !self.seen.insert((7, String::new())) {
                        return Err(reader.damaged("there are settings already"));
                    }
                    self.add_settings(*settings);
                }
                Record::Chat(_) | Record::Message(_) | Record::ArenaRun(_) | Record::End(_) => {}
            }
        }
    }

    /// Reads the rest of the file, after [`Self::run_setup`]. If this fails, everything
    /// that was added before stays, and importing the file again adds the rest.
    pub(super) fn run_items(
        &mut self,
        reader: &mut LibraryReader<'_>,
        target: Target<'_>,
    ) -> StoreResult<()> {
        let mut open_chat: Option<OpenChat> = None;
        loop {
            let ReadRecord {
                record,
                bytes,
                structure,
            } = match self.next_record.take() {
                Some(read) => read,
                None => reader.next()?,
            };
            self.count(reader, &record)?;
            if let Record::Message(message) = record {
                let chat = open_chat
                    .as_mut()
                    .ok_or_else(|| reader.damaged("it is a message without a chat"))?;
                chat.size.add_message(bytes, structure).map_err(|reason| {
                    reader.damaged(&format!("the chat is too large, {reason}"))
                })?;
                chat.messages.push(*message);
                continue;
            }
            if let Some(chat) = open_chat.take() {
                self.add_chat(target, chat)?;
            }
            match record {
                Record::Chat(chat) => {
                    open_chat = Some(OpenChat {
                        conversation: chat.conversation,
                        local_only: chat.local_only,
                        messages: Vec::new(),
                        size: ChatSize::default(),
                    });
                }
                Record::ArenaRun(run) => self.add_arena_run(target, run)?,
                Record::End(expected) => {
                    if expected != self.counts {
                        return Err(reader.damaged("the number of items is not what it says"));
                    }
                    return reader.expect_end();
                }
                // The reader accepts these only in front of the first chat.
                Record::Folder(_)
                | Record::McpServer(_)
                | Record::Preset(_)
                | Record::Prompt(_)
                | Record::Provider(_)
                | Record::KnowledgeFolder(_)
                | Record::Settings(_)
                | Record::Message(_) => {}
            }
        }
    }

    /// Replaces the settings if the user agreed. This is the last step, because Shale then
    /// has to load them again before the user changes one: a change saves all of them.
    pub(super) fn replace_settings(
        &mut self,
        steps: &Steps<'_>,
        cancel: &AtomicBool,
    ) -> StoreResult<()> {
        let Some(settings) = self.new_settings.take() else {
            return Ok(());
        };
        if cancel.load(Ordering::Acquire) {
            return Err(StoreError::Stopped);
        }
        steps.run(|tx| {
            // The user can have changed others since the import began.
            let mut preferences: AppPreferences = match get_setting_tx(tx, PREFERENCES_SETTING_KEY)?
            {
                // Saving would lose what cannot be read.
                Some(json) => readable_preferences(&json).ok_or_else(|| {
                    StoreError::Import(
                        "the settings here cannot be read, so they were not replaced".to_owned(),
                    )
                })?,
                None => AppPreferences::for_new_profile(),
            };
            settings.apply_to(&mut preferences);
            let json = serde_json::to_string(&preferences)?;
            set_setting_tx(tx, PREFERENCES_SETTING_KEY, &json)
        })?;
        self.replaced.push("settings".to_owned());
        Ok(())
    }

    /// Whether anything has been saved so far.
    pub(super) fn has_changed_anything(&self) -> bool {
        self.report.added != LibraryCounts::default()
            || self.report.chats_extended > 0
            || !self.replaced.is_empty()
    }

    /// Notes that the import ended early, and why.
    pub(super) fn set_unfinished(&mut self, reason: String) {
        self.report.unfinished = Some(reason);
    }

    pub(super) fn has_new_messages(&self) -> bool {
        self.report.added.messages + self.report.messages_added_to_chats > 0
    }

    pub(super) fn finish(mut self) -> LibraryImportOutcome {
        let mut notes = Vec::new();
        if !self.replaced.is_empty() {
            notes.push(format!(
                "Replaced: {}",
                short_list(&self.replaced, MAX_LIST_LENGTH)
            ));
        }
        if !self.kept.is_empty() {
            notes.push(format!(
                "Set up differently here and kept: {}",
                short_list(&self.kept, MAX_LIST_LENGTH)
            ));
        }
        if self.chats_without_folder > 0 {
            notes.push(format!(
                "Chats whose folder is not in the file, added without one: {}",
                self.chats_without_folder
            ));
        }
        // The report has a line of its own for these.
        self.chat_notes.already_stored = 0;
        self.chat_notes.add_to(&mut self.chat_report);
        notes.append(&mut self.chat_report.warnings);
        notes.append(&mut self.report.notes);
        self.report.notes = notes;
        LibraryImportOutcome {
            report: self.report,
            extended_chats: self.chat_report.merged_conversations,
            added_servers: self.added_servers,
        }
    }

    fn note(&mut self, note: String) {
        if self.report.notes.len() < MAX_NOTES {
            self.report.notes.push(note);
        }
    }

    fn add_folder(&mut self, tx: Option<&Transaction<'_>>, folder: Folder) -> StoreResult<()> {
        let name = name_or(&folder.name, "Untitled folder");
        // A folder of the same name is the same place for the user. Only folders that were
        // here before count, so that two folders of one name in the file stay two.
        let existing = self
            .rows
            .folders
            .iter()
            .find(|here| here.id == folder.id)
            .or_else(|| {
                self.rows
                    .folders
                    .iter()
                    .find(|here| here.name.trim() == name)
            });
        if let Some(existing) = existing {
            self.folder_ids.insert(folder.id, existing.id);
            self.report.already_here.folders += 1;
            return Ok(());
        }
        self.folder_ids.insert(folder.id, folder.id);
        self.report.added.folders += 1;
        if let Some(tx) = tx {
            tx.execute(
                "INSERT INTO folders (id, name, sort_order) VALUES (?1, ?2, ?3)",
                params![folder.id.to_string(), name, folder.sort_order],
            )?;
        }
        Ok(())
    }

    fn add_server(
        &mut self,
        tx: Option<&Transaction<'_>>,
        server: LibraryServer,
    ) -> StoreResult<()> {
        let name = name_or(&server.name, "MCP server");
        if let Some(reason) = excess_parts(&server.transport) {
            self.note(format!(
                "Skipped MCP server {}: {reason}",
                quoted_title(&name)
            ));
            return Ok(());
        }
        let Some(mut transport) =
            portable_transport(&server.transport).filter(|_| server.id.len() <= MAX_ID_BYTES)
        else {
            self.note(format!(
                "Skipped MCP server {}: its address or id cannot be used",
                quoted_title(&name)
            ));
            return Ok(());
        };
        let known_as = self.imported_servers.get(&server.id);
        let existing = self
            .rows
            .servers
            .iter()
            .find(|here| here.id == server.id || Some(&here.id) == known_as)
            .or_else(|| {
                self.rows.servers.iter().find(|here| {
                    here.name == name
                        && portable_transport(&here.transport).as_ref() == Some(&transport)
                })
            });
        if let Some(existing) = existing {
            // Never replaced, not even with a yes: the stored values of its variables would
            // then go to the command or address in the file.
            let here = portable_transport(&existing.transport);
            if here.as_ref() != Some(&transport) {
                self.report.kept_addresses.push(format!(
                    "MCP server {}: {} here, {} in the file",
                    quoted_title(&name),
                    here.map_or_else(
                        || "no valid address".to_owned(),
                        |here| describe_transport(&here)
                    ),
                    describe_transport(&transport)
                ));
            }
            self.server_ids.insert(server.id, existing.id.clone());
            self.report.already_here.mcp_servers += 1;
            return Ok(());
        }

        // The keychain can still hold values under the id in the file, from a deleted server
        // or from another profile. A new id makes sure that none of them reach this server.
        let id = new_server_id(&server.id);
        mark_missing_values(&mut transport);
        let missing = transport.missing_parts();
        if !missing.is_empty() {
            self.report.servers_to_complete.push(format!(
                "{}: {}",
                quoted_title(&name),
                short_list(&missing, MAX_LIST_LENGTH)
            ));
        }
        let config = McpServerConfig {
            id: id.clone(),
            name,
            transport,
            enabled: false,
            tool_timeout_secs: server
                .tool_timeout_secs
                .map(|secs| secs.clamp(MIN_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS)),
        };
        self.report.added.mcp_servers += 1;
        if let Some(tx) = tx {
            tx.execute(
                "INSERT INTO mcp_servers
                     (id, name, transport_json, enabled, sort_order, tool_timeout_secs)
                 VALUES (?1, ?2, ?3, 0, ?4, ?5)",
                params![
                    config.id,
                    config.name,
                    serde_json::to_string(&config.transport)?,
                    next_sort(tx, "mcp_servers")?,
                    config
                        .tool_timeout_secs
                        .and_then(|secs| i64::try_from(secs).ok()),
                ],
            )?;
            // Saved by `run_setup` once for all servers.
            self.imported_servers.insert(server.id.clone(), id.clone());
            // Not in a preview, which would only hold them in memory.
            self.added_servers.push(config);
        }
        self.server_ids.insert(server.id, id);
        Ok(())
    }

    fn add_preset(
        &mut self,
        tx: Option<&Transaction<'_>>,
        mut preset: AssistantPreset,
    ) -> StoreResult<()> {
        let original = preset.clone();
        preset.name = name_or(&preset.name, "Untitled preset");
        preset.description = clean_name(&preset.description, 1000);
        preset.icon = clean_name(&preset.icon, 60);
        preset.system_prompt = clean_text(&preset.system_prompt).into_owned();
        preset.default_model = preset
            .default_model
            .map(|model| clean_name(&model, 200))
            .filter(|model| !model.is_empty());
        clean_params(&mut preset.default_params);
        redact_preset(&mut preset);
        preset.hotkey_slot = preset.hotkey_slot.filter(|slot| (1..=9).contains(slot));
        // Only servers of this file, so that it cannot refer to others that are set up here.
        let mut seen = HashSet::new();
        let servers: Vec<&str> = preset
            .enabled_mcp_servers
            .iter()
            .filter_map(|id| self.server_ids.get(id).map(String::as_str))
            .filter(|id| seen.insert(*id))
            .collect();
        let has_too_many_servers = servers.len() > MAX_PRESET_SERVERS;
        preset.enabled_mcp_servers = servers
            .into_iter()
            .take(MAX_PRESET_SERVERS)
            .map(str::to_owned)
            .collect();
        if preset.enabled_mcp_servers.is_empty() && !original.enabled_mcp_servers.is_empty() {
            preset.enabled_mcp_servers.push(LEFT_OUT_SERVER.to_owned());
        }
        if has_too_many_servers {
            self.note(format!(
                "Preset {} turns on only the first {MAX_PRESET_SERVERS} of its MCP servers",
                quoted_title(&preset.name)
            ));
        }

        let existing = self.rows.presets.iter().find(|here| here.id == preset.id);
        if let Some(existing) = existing {
            // A key that was taken when the preset was imported is no difference in content.
            let comparable = |preset: &AssistantPreset| {
                let mut preset = preset.clone();
                preset.hotkey_slot = None;
                redact_preset(&mut preset);
                preset
            };
            let here = comparable(existing);
            if here == comparable(&preset) || here == comparable(&original) {
                self.report.already_here.presets += 1;
                return Ok(());
            }
            let label = format!("preset {}", quoted_title(&preset.name));
            self.report.differing.push(label.clone());
            if !self.choices.replace_presets_and_prompts {
                self.kept.push(label);
                return Ok(());
            }
            self.replaced.push(label);
            // The key here stays, because another preset may use the one in the file.
            preset.hotkey_slot = existing.hotkey_slot;
        } else {
            self.report.added.presets += 1;
            preset.hotkey_slot = preset
                .hotkey_slot
                .filter(|slot| self.used_hotkeys.insert(*slot));
        }
        if let Some(tx) = tx {
            upsert_preset_tx(tx, &preset, next_sort(tx, "presets")?)?;
        }
        Ok(())
    }

    fn add_prompt(
        &mut self,
        tx: Option<&Transaction<'_>>,
        mut prompt: PromptTemplate,
    ) -> StoreResult<()> {
        prompt.command = format!(
            "/{}",
            prompt
                .command
                .trim()
                .trim_start_matches('/')
                .to_ascii_lowercase()
        );
        prompt.title = clean_name(&prompt.title, 200);
        prompt.description = clean_name(&prompt.description, 1000);
        prompt.body = clean_text(&prompt.body).into_owned();
        prompt.tags = prompt
            .tags
            .iter()
            .take(100)
            .map(|tag| clean_name(tag, 100))
            .filter(|tag| !tag.is_empty())
            .collect();
        if prompt.validate().is_err()
            || prompt.id.len() > MAX_ID_BYTES
            || prompt.command.len() > MAX_ID_BYTES
        {
            self.note(format!(
                "Skipped prompt {}: its command, title or text cannot be used",
                quoted_title(&clean_name(&prompt.command, 60))
            ));
            return Ok(());
        }

        // A command can exist only once, so it decides before the id.
        let existing = self
            .rows
            .prompts
            .iter()
            .position(|here| here.command == prompt.command)
            .or_else(|| {
                self.rows
                    .prompts
                    .iter()
                    .position(|here| here.id == prompt.id)
            });
        if let Some(index) = existing {
            let existing = &self.rows.prompts[index];
            let content = |prompt: &PromptTemplate| {
                (
                    prompt.command.clone(),
                    clean_name(&prompt.title, 200),
                    clean_name(&prompt.description, 1000),
                    prompt.category,
                    clean_text(&prompt.body).into_owned(),
                    prompt.tags.clone(),
                    prompt.is_global,
                )
            };
            if content(existing) == content(&prompt) {
                self.report.already_here.prompts += 1;
                return Ok(());
            }
            let label = format!("prompt {}", prompt.command);
            self.report.differing.push(label.clone());
            if !self.choices.replace_presets_and_prompts {
                self.kept.push(label);
                return Ok(());
            }
            self.replaced.push(label);
            prompt.id = existing.id.clone();
            prompt.use_count = existing.use_count;
            prompt.is_builtin = existing.is_builtin;
            prompt.updated_at = 0;
            self.rows.prompts[index] = prompt.clone();
        } else {
            prompt.is_builtin = builtin_prompt_templates()
                .iter()
                .any(|builtin| builtin.id == prompt.id);
            if prompt.id.trim().is_empty() || prompt.id.chars().any(char::is_control) {
                prompt.id = format!("custom:{}", prompt.slug());
            }
            self.report.added.prompts += 1;
            // Later prompts of the file must not use the same command or id.
            self.rows.prompts.push(prompt.clone());
        }
        if let Some(tx) = tx {
            upsert_prompt_template_tx(tx, &prompt)?;
        }
        Ok(())
    }

    fn add_provider(
        &mut self,
        tx: Option<&Transaction<'_>>,
        provider: LibraryProvider,
    ) -> StoreResult<()> {
        let name = name_or(&provider.display_name, provider.kind.display_name());
        let Some(base_url) = portable_provider_address(&provider.base_url) else {
            self.note(format!(
                "Skipped provider {}: its address cannot be used",
                quoted_title(&name)
            ));
            return Ok(());
        };
        let address_here =
            |here: &LibraryProvider| portable_provider_address(&here.base_url).unwrap_or_default();
        let existing = self
            .rows
            .providers
            .iter()
            .find(|here| here.id == provider.id)
            .or_else(|| {
                self.rows.providers.iter().find(|here| {
                    here.kind == provider.kind
                        && here.display_name == name
                        && address_here(here) == base_url
                })
            });
        if let Some(existing) = existing {
            // Never replaced, not even with a yes: its key would then go to the address in
            // the file.
            if existing.kind != provider.kind || address_here(existing) != base_url {
                let shown = |address: &str| {
                    if address.is_empty() {
                        "the default address".to_owned()
                    } else {
                        clean_name(address, MAX_NAME_LENGTH)
                    }
                };
                self.report.kept_addresses.push(format!(
                    "Provider {}: {} here, {} in the file",
                    quoted_title(&name),
                    shown(&address_here(existing)),
                    shown(&base_url)
                ));
            }
            self.report.already_here.providers += 1;
            return Ok(());
        }
        self.report.added.providers += 1;
        if let Some(tx) = tx {
            let config = ProviderConfig {
                id: provider.id,
                kind: provider.kind,
                display_name: name,
                base_url,
                enabled: false,
                keychain_account: (self.new_keychain_account)(provider.kind),
            };
            upsert_provider_config_tx(tx, &config, next_sort(tx, "provider_configs")?)?;
        }
        Ok(())
    }

    /// Only passes the folder on. The user has to choose it again, because an indexed folder
    /// is sent to models, and the file could name any folder.
    fn add_knowledge_folder(&mut self, folder: LibraryKnowledgeFolder) {
        let is_here = |here: &LibraryKnowledgeFolder| here.path == folder.path;
        if self.rows.knowledge_folders.iter().any(is_here) {
            self.report.already_here.knowledge_folders += 1;
        } else {
            self.report.knowledge_folders.push(LibraryKnowledgeFolder {
                name: name_or(&folder.name, "Unnamed folder"),
                path: clean_name(&folder.path, 1000),
            });
        }
    }

    /// Only compares the settings. [`Self::replace_settings`] saves them at the end.
    fn add_settings(&mut self, settings: LibrarySettings) {
        let Some(here) = &self.rows.preferences else {
            self.note(
                "The settings here cannot be read, so the ones in the file were not compared"
                    .to_owned(),
            );
            return;
        };
        let mut after: AppPreferences = here.clone();
        settings.apply_to(&mut after);
        self.report.differing_settings = LibrarySettings::differences(here, &after);
        if let Some(address) = settings.incomplete_embeddings_address() {
            self.note(format!(
                "The embeddings address in the file is not used, because a part of it was left out: {}",
                clean_name(&address, MAX_NAME_LENGTH)
            ));
        }
        if self.report.differing_settings.is_empty() {
            return;
        }
        if self.choices.apply_settings {
            self.new_settings = Some(settings);
        } else {
            self.kept.push("settings".to_owned());
        }
    }

    fn add_chat(&mut self, target: Target<'_>, chat: OpenChat) -> StoreResult<()> {
        let mut conversation = chat.conversation;
        conversation.title = name_or(&conversation.title, "Untitled chat");
        let folder_in_file = conversation.folder_id;
        conversation.folder_id = folder_in_file.and_then(|id| self.folder_ids.get(&id).copied());
        let lost_folder = folder_in_file.is_some() && conversation.folder_id.is_none();
        // A file must not choose the prompt, the model or the server of a chat. It can only say
        // that the chat stays local.
        conversation.model_binding = None;
        conversation.model_params = None;
        if matches!(target, Target::Preview(_)) {
            // A new folder is not stored yet, which would cause a wrong remark.
            conversation.folder_id = None;
        }
        let title = quoted_title(&conversation.title);
        let id_in_file = conversation.id;
        let tree = match ConversationTree::from_messages(conversation, chat.messages) {
            Ok(tree) => tree,
            Err(error) => {
                self.note(format!("Skipped chat {title}: {}", chat_problem(&error)));
                return Ok(());
            }
        };
        // The answer changes with the import, so it comes first.
        let was_local = |conn: &Connection| match stored_conversation_id(conn, id_in_file)? {
            Some(id) => is_local_chat_tx(conn, id),
            None => Ok(false),
        };
        let becomes_local = chat.local_only
            && !match target {
                Target::Preview(store) => store.with_read_conn(was_local)?,
                Target::Import(steps) => steps.run(|tx| was_local(tx))?,
            };
        let written = match target {
            Target::Preview(store) => self.preview_chat(store, tree)?,
            Target::Import(steps) => self.write_chat(steps, tree, becomes_local, &title)?,
        };
        if becomes_local && !written.is_new && written.messages > 0 {
            self.note(format!(
                "Chat {title} may only be sent to this computer or the local network, because the file says so"
            ));
        }
        self.count_chat(&written);
        self.chats_without_folder +=
            u64::from(written.is_new && lost_folder && !written.is_deleted);
        Ok(())
    }

    fn count_chat(&mut self, written: &WrittenChat) {
        if written.is_deleted {
            // A remark says so.
        } else if written.is_new {
            self.report.added.chats += 1;
            self.report.added.messages += written.messages;
        } else if written.messages > 0 {
            self.report.chats_extended += 1;
            self.report.messages_added_to_chats += written.messages;
        } else {
            self.report.already_here.chats += 1;
        }
    }

    fn preview_chat(&mut self, store: &Store, tree: ConversationTree) -> StoreResult<WrittenChat> {
        let messages = tree.len() as u64;
        let id = tree.conversation().id;
        let is_new = store
            .with_read_conn(|conn| stored_conversation_id(conn, id))?
            .is_none();
        if is_new && tree.conversation().folder_context.is_none() {
            // Nothing to compare or to say, so the counts are known.
            return Ok(WrittenChat {
                is_new: true,
                messages,
                is_deleted: false,
            });
        }
        // Runs the real merge without the messages and takes it back, so that the preview
        // cannot differ.
        self.chat_notes.unwritten = Some(Vec::new());
        store.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            persist_tree_tx(
                &tx,
                ImportSourceFormat::ShaleJson,
                tree,
                Vec::new(),
                true,
                &mut self.chat_report,
                &mut self.chat_notes,
            )?;
            Ok(tx.rollback()?)
        })?;
        self.chat_notes.merged_position = None;
        Ok(WrittenChat {
            is_new,
            messages: self
                .chat_notes
                .unwritten
                .take()
                .map_or(0, |m| m.len() as u64),
            is_deleted: false,
        })
    }

    /// Saves a chat, or the messages that a stored one lacks. All but very long chats fit
    /// into one step.
    fn write_chat(
        &mut self,
        steps: &Steps<'_>,
        tree: ConversationTree,
        becomes_local: bool,
        title: &str,
    ) -> StoreResult<WrittenChat> {
        let id_in_file = tree.conversation().id;
        let some_message = tree
            .all_messages()
            .next()
            .map(|message| message.id.to_foreign());
        self.chat_notes.unwritten = Some(Vec::new());
        let (id, mut written, mut unwritten, unfinished) = steps.run(|tx| {
            let started = Instant::now();
            let stored_id = stored_conversation_id(tx, id_in_file)?;
            let id = stored_id.unwrap_or(id_in_file.to_foreign());
            let is_new = stored_id.is_none();
            persist_tree_tx(
                tx,
                ImportSourceFormat::ShaleJson,
                tree,
                Vec::new(),
                true,
                &mut self.chat_report,
                &mut self.chat_notes,
            )?;
            let mut unwritten = self
                .chat_notes
                .unwritten
                .take()
                .unwrap_or_default()
                .into_iter();
            // Before the first message. A chat here that gains nothing stays as the user has it.
            if becomes_local && (is_new || !unwritten.as_slice().is_empty()) {
                set_local_only_tx(tx, id, true)?;
            }
            let merged_position = self.chat_notes.merged_position.take();
            // A chat whose message ids belong to another chat gets new ones. Another import
            // does not find those and could not add the rest, so such a chat is never split.
            let has_new_ids = is_new
                && !unwritten
                    .as_slice()
                    .iter()
                    .any(|message| Some(message.id) == some_message);
            let mut written = WrittenChat {
                is_new,
                messages: insert_some_messages(tx, started, &mut unwritten)?,
                is_deleted: false,
            };
            while has_new_ids && !unwritten.as_slice().is_empty() {
                written.messages += insert_some_messages(tx, started, &mut unwritten)?;
            }
            // Until the last message is there, the chat stays where it was.
            let unfinished = if unwritten.as_slice().is_empty() {
                if let Some(position) = merged_position {
                    position.apply(tx)?;
                }
                None
            } else if let Some(position) = merged_position {
                Some(LastStep::Extend(Box::new(position)))
            } else if let Some(after) = ChatPosition::load(tx, id)? {
                ChatPosition::UNFINISHED.replace(tx, id, &after)?;
                Some(LastStep::Complete(after))
            } else {
                None
            };
            Ok((id, written, unwritten, unfinished))
        })?;

        let Some(last_step) = unfinished else {
            return Ok(written);
        };
        while !unwritten.as_slice().is_empty() {
            let step = steps.run(|tx| {
                if ChatPosition::load(tx, id)?.is_none() {
                    return Ok(None);
                }
                let inserted = insert_some_messages(tx, Instant::now(), &mut unwritten)?;
                if unwritten.as_slice().is_empty() {
                    match &last_step {
                        LastStep::Complete(after) => {
                            after.replace(tx, id, &ChatPosition::UNFINISHED)?;
                        }
                        LastStep::Extend(position) => position.apply(tx)?,
                    }
                }
                Ok(Some(inserted))
            });
            match step {
                Ok(Some(inserted)) => written.messages += inserted,
                Ok(None) => {
                    self.note(format!(
                        "Chat {title} was deleted here during the import and was not added again"
                    ));
                    // No window can load it again.
                    self.chat_report
                        .merged_conversations
                        .retain(|other| *other != id);
                    written.is_deleted = true;
                    return Ok(written);
                }
                Err(error) => {
                    self.note(format!(
                        "Chat {title} is not complete. Importing the file again adds the rest"
                    ));
                    self.count_chat(&written);
                    return Err(error);
                }
            }
        }
        // A window can have opened it before it was complete.
        if written.is_new {
            self.chat_report.merged_conversations.push(id);
        }
        Ok(written)
    }

    fn add_arena_run(&mut self, target: Target<'_>, mut run: ArenaSession) -> StoreResult<()> {
        if let Err(reason) = clean_arena_run(&mut run) {
            self.note(format!("Skipped an Arena run: {reason}"));
            return Ok(());
        }
        let is_new = match target {
            Target::Preview(store) => {
                !store.with_read_conn(|conn| arena_run_exists(conn, run.id))?
            }
            Target::Import(steps) => steps.run(|tx| {
                if arena_run_exists(tx, run.id)? {
                    return Ok(false);
                }
                mark_arena_run(tx, &mut run)?;
                insert_arena_session_tx(tx, &run)
            })?,
        };
        if is_new {
            self.report.added.arena_runs += 1;
        } else {
            self.report.already_here.arena_runs += 1;
        }
        Ok(())
    }
}

/// The id under which conversation `id` of the file is stored here, if it is.
fn stored_conversation_id(
    conn: &Connection,
    id: ConversationId,
) -> StoreResult<Option<ConversationId>> {
    for form in id.known_forms() {
        if conversation_exists_tx(conn, form)? {
            return Ok(Some(form));
        }
    }
    Ok(None)
}

fn arena_run_exists(conn: &Connection, id: ArenaSessionId) -> StoreResult<bool> {
    let [own, imported] = id.known_forms();
    Ok(conn
        .prepare_cached("SELECT 1 FROM arena_sessions WHERE id IN (?1, ?2)")?
        .exists(params![own.to_string(), imported.to_string()])?)
}

/// Marks a run as imported, and connects it to its chat as that is stored here. The answers
/// that it can still add to the chat count as text from outside.
fn mark_arena_run(conn: &Connection, run: &mut ArenaSession) -> StoreResult<()> {
    let stored_message = |id: MessageId| -> StoreResult<MessageId> {
        let [own, imported] = id.known_forms();
        let stored: Option<String> = conn
            .prepare_cached("SELECT id FROM messages WHERE id IN (?1, ?2)")?
            .query_row(params![own.to_string(), imported.to_string()], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(stored
            .and_then(|stored| stored.parse().ok())
            .unwrap_or(id.to_foreign()))
    };
    run.id = run.id.to_foreign();
    if let Some(context) = &mut run.context {
        context.conversation_id = stored_conversation_id(conn, context.conversation_id)?
            .unwrap_or(context.conversation_id.to_foreign());
        context.leaf_id = stored_message(context.leaf_id)?;
        context.user_message_id = stored_message(context.user_message_id)?;
    }
    for column in &mut run.columns {
        column.message_id = column.message_id.map(stored_message).transpose()?;
    }
    Ok(())
}

/// The id by which a record is found again, for the kinds that have one.
fn record_id(record: &Record) -> Option<String> {
    Some(match record {
        Record::Folder(folder) => folder.id.to_string(),
        Record::McpServer(server) => server.id.clone(),
        Record::Preset(preset) => preset.id.to_string(),
        Record::Prompt(prompt) => prompt.id.clone(),
        Record::Provider(provider) => provider.id.to_string(),
        Record::Chat(chat) => chat.conversation.id.to_string(),
        Record::ArenaRun(run) => run.id.to_string(),
        Record::KnowledgeFolder(_) | Record::Settings(_) | Record::Message(_) | Record::End(_) => {
            return None;
        }
    })
}

fn chat_problem(error: &CoreError) -> String {
    format!("its messages do not fit together ({error})")
}

/// Returns an id that nobody can predict and that starts like the one in the file.
fn new_server_id(id_in_file: &str) -> String {
    let start: String = id_in_file
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .take(40)
        .collect();
    let start = if start.is_empty() { "server" } else { &start };
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("{}-{}", start.to_ascii_lowercase(), &random[..16])
}
