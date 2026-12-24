//! The slash and mention menus of the composer.

use shale_core::{
    IndexedFileEntry, KnowledgePreviewHit, McpPromptSpec, McpResourceSpec, McpResourceTemplateSpec,
    MentionCategory, PromptTemplate, fold_for_match,
};

use super::ShaleUiState;

/// Built-in inline slash command surfaced in the Composer `/` menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: &'static str,
    pub description: &'static str,
    pub category: &'static str,
    pub is_action: bool,
    pub template: &'static str,
}

/// Actionable item shown in the Composer inline `@` context mention popover.
#[derive(Debug, Clone, PartialEq)]
pub enum MentionEntry {
    /// Expands the mention query into a category (`@file `, `@folder `, `@knowledge `, `@url `, `@mcp `).
    SelectCategory(MentionCategory),
    /// Attaches an indexed local file via [`AppCommand::AttachFiles`].
    AttachIndexedFile(IndexedFileEntry),
    /// Opens the native OS file picker to attach local files.
    BrowseFile,
    /// Enables a local [`KnowledgeFolder`] to ground this turn with cited RAG passages.
    AttachKnowledgeFolder {
        folder_id: String,
        name: String,
        indexed_files: usize,
        enabled: bool,
    },
    /// Opens Settings / folder picker to register and index a new local folder.
    AddLocalFolder,
    /// Attaches a specific retrieved passage (`path:start-end`) as a `TextSnippet` chip.
    AttachKnowledgePassage(KnowledgePreviewHit),
    /// Fetches and attaches a public `https://` URL off-thread.
    FetchUrl(String),
    /// Reads and attaches a resource listed by a connected MCP server.
    AttachMcpResource(McpResourceSpec),
    /// Opens the URI variable form of an MCP resource template.
    FillMcpResourceTemplate(McpResourceTemplateSpec),
}

/// Maximum MCP prompts listed in the `/` menu at once; typing narrows the list.
const MAX_MCP_PROMPT_MENU_ITEMS: usize = 50;

/// Ordered catalog of built-in Composer `/` slash commands.
pub const BUILTIN_SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "/summarize",
        description: "Summarize the conversation or pasted content concisely",
        category: "PROMPT",
        is_action: false,
        template: "Summarize the key points, decisions, and next steps concisely:\n\n",
    },
    SlashCommand {
        name: "/explain",
        description: "Explain code, systems, or trade-offs step by step",
        category: "PROMPT",
        is_action: false,
        template: "Explain how this works step by step, including edge cases:\n\n",
    },
    SlashCommand {
        name: "/review",
        description: "Review code for correctness, security, and performance",
        category: "PROMPT",
        is_action: false,
        template: "Review this code for bugs, security risks, and performance issues:\n\n",
    },
    SlashCommand {
        name: "/fix",
        description: "Diagnose root cause and propose a clean fix",
        category: "PROMPT",
        is_action: false,
        template: "Diagnose the root cause and fix the following issue:\n\n",
    },
    SlashCommand {
        name: "/refactor",
        description: "Simplify structure without changing external behavior",
        category: "PROMPT",
        is_action: false,
        template: "Refactor this code for clarity, maintainability, and zero regressions:\n\n",
    },
    SlashCommand {
        name: "/tests",
        description: "Write thorough unit and edge-case tests",
        category: "PROMPT",
        is_action: false,
        template: "Write comprehensive unit and edge-case tests for:\n\n",
    },
    SlashCommand {
        name: "/arena",
        description: "Open 4-model side-by-side Arena comparison",
        category: "ACTION",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/theme",
        description: "Cycle to the next built-in color theme",
        category: "ACTION",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/clear",
        description: "Start a fresh empty conversation",
        category: "ACTION",
        is_action: true,
        template: "",
    },
];

/// Built-in slash action commands shown in the **COMMANDS** group of the Composer `/` menu.
pub const BUILTIN_SLASH_ACTIONS: &[SlashCommand] = &[
    SlashCommand {
        name: "/fork",
        description: "Fork the active conversation from the current branch",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/arena",
        description: "Open 4-model side-by-side Arena comparison",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/image",
        description: "Generate an image from a text description",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/system",
        description: "Edit this chat's system prompt (or the default for new chats when none is open)",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/export",
        description: "Open conversation export in Settings → Data",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/theme",
        description: "Cycle to the next built-in color theme",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
    SlashCommand {
        name: "/clear",
        description: "Start a fresh empty conversation",
        category: "COMMAND",
        is_action: true,
        template: "",
    },
];

/// Unified entry in the Composer `/` slash-command popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashMenuItem {
    /// Reusable prompt template from [`PromptLibrary`].
    Prompt(PromptTemplate),
    /// Prompt offered by a connected MCP server.
    McpPrompt(McpPromptMenuItem),
    /// Built-in workspace command (`/fork`, `/arena`, `/image`, `/system`, `/export`, `/theme`, `/clear`).
    Action(SlashCommand),
}

/// MCP server prompt as listed in the Composer `/` menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpPromptMenuItem {
    /// `/server:prompt`, without whitespace so that it can be typed in full.
    pub command: String,
    pub server_name: String,
    pub prompt: McpPromptSpec,
}

impl SlashMenuItem {
    /// Display command name (including leading `/`).
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Prompt(tpl) => &tpl.command,
            Self::McpPrompt(item) => &item.command,
            Self::Action(cmd) => cmd.name,
        }
    }
}

/// Names of one indexed file, folded with [`fold_for_match`] for `@` mention filtering.
#[derive(Debug, Clone)]
pub(super) struct IndexedFileMatchKeys {
    pub(super) relative_path: String,
    pub(super) folder_name: String,
}

impl ShaleUiState {
    /// MCP resources, then templates, matching a filter folded with [`fold_for_match`].
    fn mcp_mention_entries(
        &self,
        filter_key: &str,
        max_resources: usize,
        max_templates: usize,
    ) -> Vec<MentionEntry> {
        let matches = |server_id: &str, name: &str, title: Option<&str>, uri: &str| {
            [name, title.unwrap_or(""), uri]
                .iter()
                .any(|text| fold_for_match(text).contains(filter_key))
                || fold_for_match(&self.mcp_server_name(server_id)).contains(filter_key)
        };
        let resources = self
            .mcp_catalog
            .resources
            .iter()
            .filter(|r| matches(&r.server_id, &r.name, r.title.as_deref(), &r.uri))
            .take(max_resources)
            .cloned()
            .map(MentionEntry::AttachMcpResource);
        let templates = self
            .mcp_catalog
            .resource_templates
            .iter()
            .filter(|t| matches(&t.server_id, &t.name, t.title.as_deref(), &t.uri_template))
            .take(max_templates)
            .cloned()
            .map(MentionEntry::FillMcpResourceTemplate);
        resources.chain(templates).collect()
    }

    /// Computes the ordered list of entries to display in the composer `@` context
    /// mention popover for the currently active [`MentionTrigger`].
    #[must_use]
    pub fn mention_entries(&self) -> Vec<MentionEntry> {
        let Some(trigger) = self.mention_trigger.as_ref() else {
            return Vec::new();
        };
        let filter_key = fold_for_match(trigger.filter.trim());

        match trigger.category {
            None => {
                let mut entries: Vec<MentionEntry> = MentionCategory::ALL
                    .into_iter()
                    .filter(|cat| *cat != MentionCategory::Mcp || self.mcp_catalog.has_resources())
                    .filter(|cat| {
                        filter_key.is_empty()
                            || cat.keyword().contains(&filter_key)
                            || cat.description().to_ascii_lowercase().contains(&filter_key)
                    })
                    .map(MentionEntry::SelectCategory)
                    .collect();

                if !filter_key.is_empty() {
                    for file in self.indexed_files_matching(&filter_key).take(6) {
                        entries.push(MentionEntry::AttachIndexedFile(file.clone()));
                    }
                    for folder in self
                        .knowledge_folders
                        .iter()
                        .filter(|f| fold_for_match(&f.name).contains(&filter_key))
                        .take(4)
                    {
                        entries.push(MentionEntry::AttachKnowledgeFolder {
                            folder_id: folder.id.clone(),
                            name: folder.name.clone(),
                            indexed_files: folder.indexed_files,
                            enabled: self.is_knowledge_folder_active(folder),
                        });
                    }
                    entries.extend(self.mcp_mention_entries(&filter_key, 4, 2));
                }
                entries
            }
            Some(MentionCategory::File) => {
                let mut entries: Vec<MentionEntry> = self
                    .indexed_files_matching(&filter_key)
                    .take(8)
                    .cloned()
                    .map(MentionEntry::AttachIndexedFile)
                    .collect();
                entries.push(MentionEntry::BrowseFile);
                entries
            }
            Some(MentionCategory::Folder) => {
                let mut entries: Vec<MentionEntry> = self
                    .knowledge_folders
                    .iter()
                    .filter(|f| {
                        filter_key.is_empty()
                            || fold_for_match(&f.name).contains(&filter_key)
                            || fold_for_match(&f.path).contains(&filter_key)
                    })
                    .take(8)
                    .map(|f| MentionEntry::AttachKnowledgeFolder {
                        folder_id: f.id.clone(),
                        name: f.name.clone(),
                        indexed_files: f.indexed_files,
                        enabled: self.is_knowledge_folder_active(f),
                    })
                    .collect();
                entries.push(MentionEntry::AddLocalFolder);
                entries
            }
            Some(MentionCategory::Knowledge) => self
                .knowledge_preview_hits
                .iter()
                .take(8)
                .cloned()
                .map(MentionEntry::AttachKnowledgePassage)
                .collect(),
            Some(MentionCategory::Url) => {
                let raw = trigger.filter.trim();
                let url = if raw.is_empty() {
                    String::new()
                } else if raw.starts_with("http://") || raw.starts_with("https://") {
                    raw.to_owned()
                } else {
                    format!("https://{raw}")
                };
                vec![MentionEntry::FetchUrl(url)]
            }
            Some(MentionCategory::Mcp) => self.mcp_mention_entries(&filter_key, 6, 4),
        }
    }

    /// Iterates indexed files whose relative path or folder name contains `filter_key`,
    /// which must already be folded with [`fold_for_match`]. An empty key matches every file.
    fn indexed_files_matching<'a>(
        &'a self,
        filter_key: &'a str,
    ) -> impl Iterator<Item = &'a IndexedFileEntry> {
        self.indexed_files
            .iter()
            .zip(&self.indexed_file_match_keys)
            .filter(move |(_, keys)| {
                keys.relative_path.contains(filter_key) || keys.folder_name.contains(filter_key)
            })
            .map(|(file, _)| file)
    }

    /// Returns whether Enter runs the highlighted picker entry instead of sending `draft`.
    ///
    /// The picker also matches titles, tags and descriptions, so a message such as `/api` can
    /// keep it open without naming a command. Enter runs an entry only when `draft` starts a
    /// command name or the user moved the highlight; otherwise nothing is highlighted. The name
    /// of a server prompt may be typed without its server, if nothing else comes first.
    #[must_use]
    pub fn slash_menu_enter_applies(&self, draft: &str) -> bool {
        let typed = draft.trim_start().to_ascii_lowercase();
        let items = self.filtered_slash_menu_items(draft);
        let starts_prompt_name = |item: &SlashMenuItem| {
            let SlashMenuItem::McpPrompt(prompt) = item else {
                return false;
            };
            let name = prompt.command.split_once(':').map_or("", |(_, name)| name);
            let typed = typed.trim_start_matches('/');
            !typed.is_empty() && name.to_ascii_lowercase().starts_with(typed)
        };
        self.slash_menu_navigated
            || items
                .iter()
                .any(|item| item.name().to_ascii_lowercase().starts_with(&typed))
            || items.first().is_some_and(starts_prompt_name)
    }

    /// Lists everything the Composer `/` menu offers for `draft`.
    ///
    /// The order decides what `Enter` runs, so nothing an MCP server supplies may
    /// come before Shale's own entries:
    /// 1. the built-in action (`/fork`, `/arena`, `/image`, `/system`, `/export`, `/theme`,
    ///    `/clear`) whose name was typed in full,
    /// 2. saved [`PromptTemplate`]s (sorted by fuzzy relevance & `use_count`),
    /// 3. other matching built-in actions,
    /// 4. MCP server prompts, always named `/server:prompt`: first the one whose
    ///    name was typed in full, then the others grouped by server.
    ///
    /// Returns matches only when `draft` starts with `/` and contains no whitespace yet.
    #[must_use]
    pub fn filtered_slash_menu_items(&self, draft: &str) -> Vec<SlashMenuItem> {
        let trimmed = draft.trim_start();
        if !trimmed.starts_with('/') || trimmed.contains(char::is_whitespace) {
            return Vec::new();
        }
        let needle = trimmed.to_ascii_lowercase();
        let rest = needle.trim_start_matches('/');
        let exact_action = BUILTIN_SLASH_ACTIONS.iter().find(|cmd| cmd.name == needle);
        let mut items: Vec<SlashMenuItem> = exact_action
            .into_iter()
            .map(|cmd| SlashMenuItem::Action(*cmd))
            .collect();
        items.extend(
            self.prompt_library
                .search(trimmed)
                .into_iter()
                .map(|m| SlashMenuItem::Prompt(m.template.clone())),
        );
        items.extend(
            BUILTIN_SLASH_ACTIONS
                .iter()
                .filter(|cmd| exact_action.is_none_or(|exact| exact.name != cmd.name))
                .filter(|cmd| {
                    needle == "/"
                        || cmd.name.to_ascii_lowercase().starts_with(&needle)
                        || cmd.description.to_ascii_lowercase().contains(rest)
                })
                .map(|cmd| SlashMenuItem::Action(*cmd)),
        );
        // The catalog lists one server after another, so order gives the groups.
        let prompts = &self.mcp_catalog.prompts;
        let exact_prompt = needle
            .contains(':')
            .then(|| {
                prompts.iter().position(|prompt| {
                    self.mcp_prompt_command(prompt)
                        .eq_ignore_ascii_case(&needle)
                })
            })
            .flatten();
        items.extend(
            exact_prompt
                .into_iter()
                .chain((0..prompts.len()).filter(|idx| Some(*idx) != exact_prompt))
                .filter_map(|idx| {
                    let prompt = &prompts[idx];
                    let command = self.mcp_prompt_command(prompt);
                    let matched = [
                        command.as_str(),
                        prompt.title.as_deref().unwrap_or(""),
                        prompt.description.as_str(),
                    ]
                    .iter()
                    .any(|text| text.to_ascii_lowercase().contains(rest));
                    matched.then(|| {
                        SlashMenuItem::McpPrompt(McpPromptMenuItem {
                            command,
                            server_name: self.mcp_server_name(&prompt.server_id),
                            prompt: prompt.clone(),
                        })
                    })
                })
                .take(MAX_MCP_PROMPT_MENU_ITEMS),
        );
        items
    }

    /// Name under which a server prompt is shown and typed: `/server:prompt`.
    ///
    /// The prefix is always there, so no prompt name can pass for a built-in
    /// command, whatever letters or case it uses. Spaces and invisible characters
    /// become `-`, so a name can neither look blank nor hide a part of itself.
    #[must_use]
    pub fn mcp_prompt_command(&self, prompt: &McpPromptSpec) -> String {
        format!(
            "/{}:{}",
            self.mcp_server_name(&prompt.server_id),
            prompt.name
        )
        .replace(
            |c: char| c.is_whitespace() || c.is_control() || shale_core::is_invisible_char(c),
            "-",
        )
    }
}

/// Filters built-in Composer `/` slash commands for a composer input value.
///
/// Returns matching commands only when `draft` begins with `/` and has no whitespace yet.
#[must_use]
pub fn filtered_slash_commands(draft: &str) -> Vec<&'static SlashCommand> {
    let trimmed = draft.trim_start();
    if !trimmed.starts_with('/') || trimmed.contains(char::is_whitespace) {
        return Vec::new();
    }
    let needle = trimmed.to_lowercase();
    BUILTIN_SLASH_COMMANDS
        .iter()
        .filter(|cmd| {
            needle == "/"
                || cmd.name.to_lowercase().starts_with(&needle)
                || cmd.description.to_lowercase().contains(&needle[1..])
        })
        .collect()
}
