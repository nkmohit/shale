//! Combines a library file with what is stored. The preview and the import run the same
//! code, so what the user agreed to is what happens.

use std::collections::{HashMap, HashSet};

use rusqlite::{Transaction, TransactionBehavior, params};
use shale_core::library::{
    LibraryCounts, LibraryImportChoices, LibraryImportReport, LibraryKnowledgeFolder, clean_name,
};
use shale_core::mcp::{MAX_MCP_TOOL_TIMEOUT_SECS, MIN_MCP_TOOL_TIMEOUT_SECS};
use shale_core::{
    AppPreferences, ArenaSession, AssistantPreset, Conversation, ConversationTree, CoreError,
    Folder, FolderId, McpServerConfig, Message, PromptTemplate, ProviderConfig, ProviderKind,
    builtin_prompt_templates,
};

use crate::db::{PREFERENCES_SETTING_KEY, Store};
use crate::error::{StoreError, StoreResult};
use crate::importers::{
    ImportReport, ImportSourceFormat, PersistNotes, persist_tree_tx, quoted_title,
};
use crate::repo::{
    conversation_exists_tx, get_setting_tx, insert_arena_session_tx, next_sort, set_setting_tx,
    upsert_preset_tx, upsert_prompt_template_tx, upsert_provider_config_tx,
};

use super::LibraryImportOutcome;
use super::format::{ChatSize, LibraryProvider, LibraryServer, LibrarySettings, Record};
use super::portable::{
    clean_arena_run, clean_params, clean_text, name_or, portable_provider_address,
    portable_transport,
};
use super::read::{LibraryReader, ReadRecord};
use super::rows::LibraryRows;

/// Setting that remembers under which id each imported MCP server is stored here, so that
/// importing the same library again finds the server, also after the user has edited it.
const IMPORTED_SERVERS_SETTING_KEY: &str = "library.imported_mcp_servers.v1";

/// Most remarks in a report. Every chat of a hostile file could cause one.
const MAX_NOTES: usize = 200;

/// Longest id of an MCP server or a prompt in a file.
const MAX_ID_BYTES: usize = 200;

pub(super) enum Target<'a> {
    /// Change nothing.
    Preview(&'a Store),
    Import(&'a Transaction<'a>),
}

/// A chat whose messages are still being read.
struct OpenChat {
    conversation: Conversation,
    messages: Vec<Message>,
    size: ChatSize,
}

pub(super) struct Importer<'a> {
    target: Target<'a>,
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
}

impl<'a> Importer<'a> {
    pub(super) fn new(
        target: Target<'a>,
        rows: LibraryRows,
        choices: LibraryImportChoices,
        new_keychain_account: &'a dyn Fn(ProviderKind) -> String,
    ) -> StoreResult<Self> {
        let imported_servers = match &target {
            Target::Preview(store) => store.get_setting(IMPORTED_SERVERS_SETTING_KEY)?,
            Target::Import(tx) => get_setting_tx(tx, IMPORTED_SERVERS_SETTING_KEY)?,
        }
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
        Ok(Self {
            used_hotkeys: rows.presets.iter().filter_map(|p| p.hotkey_slot).collect(),
            target,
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
        })
    }

    /// Reads the file to its end. If this fails, the caller must drop the transaction.
    pub(super) fn run(&mut self, reader: &mut LibraryReader<'_>) -> StoreResult<()> {
        let mut counts = LibraryCounts::default();
        let mut open_chat: Option<OpenChat> = None;
        loop {
            let ReadRecord {
                record,
                bytes,
                structure,
            } = reader.next()?;
            record.count_into(&mut counts)?;
            if let Some(id) = record_id(&record)
                && !self.seen.insert((record.position(), id))
            {
                return Err(reader.damaged("its id is in the file twice"));
            }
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
                self.add_chat(chat)?;
            }
            match record {
                Record::Folder(folder) => self.add_folder(folder)?,
                Record::McpServer(server) => self.add_server(server)?,
                Record::Preset(preset) => self.add_preset(*preset)?,
                Record::Prompt(prompt) => self.add_prompt(prompt)?,
                Record::Provider(provider) => self.add_provider(provider)?,
                Record::KnowledgeFolder(folder) => self.add_knowledge_folder(folder),
                Record::Settings(settings) => {
                    if !self.seen.insert((7, String::new())) {
                        return Err(reader.damaged("there are settings already"));
                    }
                    self.add_settings(&settings)?;
                }
                Record::Chat(conversation) => {
                    open_chat = Some(OpenChat {
                        conversation,
                        messages: Vec::new(),
                        size: ChatSize::default(),
                    });
                }
                Record::ArenaRun(run) => self.add_arena_run(run)?,
                Record::End(expected) => {
                    if expected != counts {
                        return Err(reader.damaged("the number of items is not what it says"));
                    }
                    return reader.expect_end();
                }
                Record::Message(_) => {}
            }
        }
    }

    /// Returns the outcome, and whether messages were added.
    pub(super) fn finish(mut self) -> (LibraryImportOutcome, bool) {
        let mut notes = Vec::new();
        if !self.replaced.is_empty() {
            notes.push(format!("Replaced: {}", self.replaced.join(", ")));
        }
        if !self.kept.is_empty() {
            notes.push(format!(
                "Set up differently here and kept: {}",
                self.kept.join(", ")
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
        let has_new_messages = self.report.added.messages + self.report.messages_added_to_chats > 0;
        (
            LibraryImportOutcome {
                report: self.report,
                extended_chats: self.chat_report.merged_conversations,
                added_servers: self.added_servers,
            },
            has_new_messages,
        )
    }

    fn note(&mut self, note: String) {
        if self.report.notes.len() < MAX_NOTES {
            self.report.notes.push(note);
        }
    }

    fn add_folder(&mut self, folder: Folder) -> StoreResult<()> {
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
        if let Target::Import(tx) = self.target {
            tx.execute(
                "INSERT INTO folders (id, name, sort_order) VALUES (?1, ?2, ?3)",
                params![folder.id.to_string(), name, folder.sort_order],
            )?;
        }
        Ok(())
    }

    fn add_server(&mut self, server: LibraryServer) -> StoreResult<()> {
        let name = name_or(&server.name, "MCP server");
        let Some(transport) =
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
            if portable_transport(&existing.transport).as_ref() != Some(&transport) {
                self.kept
                    .push(format!("MCP server {}", quoted_title(&name)));
            }
            self.server_ids.insert(server.id, existing.id.clone());
            self.report.already_here.mcp_servers += 1;
            return Ok(());
        }

        // The keychain can still hold values under the id in the file, from a deleted server
        // or from another profile. A new id makes sure that none of them reach this server.
        let id = new_server_id(&server.id);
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
        if let Target::Import(tx) = self.target {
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
            self.imported_servers.insert(server.id.clone(), id.clone());
            set_setting_tx(
                tx,
                IMPORTED_SERVERS_SETTING_KEY,
                &serde_json::to_string(&self.imported_servers)?,
            )?;
        }
        self.server_ids.insert(server.id, id);
        self.added_servers.push(config);
        Ok(())
    }

    fn add_preset(&mut self, mut preset: AssistantPreset) -> StoreResult<()> {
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
        preset.hotkey_slot = preset.hotkey_slot.filter(|slot| (1..=9).contains(slot));
        // Only servers of this file, so that it cannot refer to others that are set up here.
        preset.enabled_mcp_servers = preset
            .enabled_mcp_servers
            .iter()
            .filter_map(|id| self.server_ids.get(id).cloned())
            .collect();

        let existing = self.rows.presets.iter().find(|here| here.id == preset.id);
        if let Some(existing) = existing {
            // A key that was taken when the preset was imported is no difference in content.
            let comparable = |preset: &AssistantPreset| {
                let mut preset = preset.clone();
                preset.hotkey_slot = None;
                preset
                    .enabled_mcp_servers
                    .retain(|id| self.rows.servers.iter().any(|server| server.id == *id));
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
        if let Target::Import(tx) = self.target {
            upsert_preset_tx(tx, &preset, next_sort(tx, "presets")?)?;
        }
        Ok(())
    }

    fn add_prompt(&mut self, mut prompt: PromptTemplate) -> StoreResult<()> {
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
        if prompt.validate().is_err() || prompt.id.len() > MAX_ID_BYTES {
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
        if let Target::Import(tx) = self.target {
            upsert_prompt_template_tx(tx, &prompt)?;
        }
        Ok(())
    }

    fn add_provider(&mut self, provider: LibraryProvider) -> StoreResult<()> {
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
                self.kept.push(format!("provider {}", quoted_title(&name)));
            }
            self.report.already_here.providers += 1;
            return Ok(());
        }
        self.report.added.providers += 1;
        if let Target::Import(tx) = self.target {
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

    fn add_settings(&mut self, settings: &LibrarySettings) -> StoreResult<()> {
        let Some(here) = &self.rows.preferences else {
            self.note(
                "The settings here cannot be read, so the ones in the file were not compared"
                    .to_owned(),
            );
            return Ok(());
        };
        let mut after: AppPreferences = here.clone();
        settings.apply_to(&mut after);
        self.report.differing_settings = LibrarySettings::differences(here, &after);
        if self.report.differing_settings.is_empty() {
            return Ok(());
        }
        if !self.choices.apply_settings {
            self.kept.push("settings".to_owned());
            return Ok(());
        }
        self.replaced.push("settings".to_owned());
        if let Target::Import(tx) = self.target {
            set_setting_tx(tx, PREFERENCES_SETTING_KEY, &serde_json::to_string(&after)?)?;
        }
        Ok(())
    }

    fn add_chat(&mut self, chat: OpenChat) -> StoreResult<()> {
        let mut conversation = chat.conversation;
        conversation.title = name_or(&conversation.title, "Untitled chat");
        let folder_in_file = conversation.folder_id;
        conversation.folder_id = folder_in_file.and_then(|id| self.folder_ids.get(&id).copied());
        let lost_folder = folder_in_file.is_some() && conversation.folder_id.is_none();
        let id = conversation.id;
        let title = quoted_title(&conversation.title);
        let message_count = chat.messages.len() as u64;
        let tree = match ConversationTree::from_messages(conversation, chat.messages) {
            Ok(tree) => tree,
            Err(error) => {
                self.note(format!("Skipped chat {title}: {}", chat_problem(&error)));
                return Ok(());
            }
        };

        let is_new = match self.target {
            Target::Preview(store) => !store.conversation_exists(id)?,
            Target::Import(tx) => !conversation_exists_tx(tx, id)?,
        };
        let merged_before = self.chat_report.messages_merged;
        match self.target {
            // Nothing to compare, so the counts are known.
            Target::Preview(_) if is_new => {}
            // Runs the real merge and takes it back, so that the preview cannot differ.
            Target::Preview(store) => store.with_conn(|conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                persist_tree_tx(
                    &tx,
                    ImportSourceFormat::ShaleJson,
                    tree,
                    true,
                    &mut self.chat_report,
                    &mut self.chat_notes,
                )?;
                Ok(tx.rollback()?)
            })?,
            Target::Import(tx) => persist_tree_tx(
                tx,
                ImportSourceFormat::ShaleJson,
                tree,
                true,
                &mut self.chat_report,
                &mut self.chat_notes,
            )?,
        }
        let merged = self.chat_report.messages_merged - merged_before;
        if is_new {
            self.report.added.chats += 1;
            self.report.added.messages += message_count;
            self.chats_without_folder += u64::from(lost_folder);
        } else if merged > 0 {
            self.report.chats_extended += 1;
            self.report.messages_added_to_chats += merged;
        } else {
            self.report.already_here.chats += 1;
        }
        Ok(())
    }

    fn add_arena_run(&mut self, mut run: ArenaSession) -> StoreResult<()> {
        if let Err(reason) = clean_arena_run(&mut run) {
            self.note(format!("Skipped an Arena run: {reason}"));
            return Ok(());
        }
        let is_new = match self.target {
            Target::Preview(store) => match store.load_arena_session(run.id) {
                Err(StoreError::NotFound { .. }) => true,
                Ok(_) | Err(StoreError::Corrupt { .. }) => false,
                Err(error) => return Err(error),
            },
            Target::Import(tx) => insert_arena_session_tx(tx, &run)?,
        };
        if is_new {
            self.report.added.arena_runs += 1;
        } else {
            self.report.already_here.arena_runs += 1;
        }
        Ok(())
    }
}

/// The id by which a record is found again, for the kinds that have one.
fn record_id(record: &Record) -> Option<String> {
    Some(match record {
        Record::Folder(folder) => folder.id.to_string(),
        Record::McpServer(server) => server.id.clone(),
        Record::Preset(preset) => preset.id.to_string(),
        Record::Prompt(prompt) => prompt.id.clone(),
        Record::Provider(provider) => provider.id.to_string(),
        Record::Chat(conversation) => conversation.id.to_string(),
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
