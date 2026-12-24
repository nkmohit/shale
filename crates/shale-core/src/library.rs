//! Export and import of the whole library: what a library file holds, what an import
//! would do, and what the user decides about it.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::save::FileIdentity;

/// File name extension of a library file, without the dot.
pub const LIBRARY_FILE_EXTENSION: &str = "shalelibrary";

/// Shown before an export, so that the user knows what the file will hold.
pub const LIBRARY_FILE_CONTENTS: &str = "The file holds all chats with their folders and attachments, Arena runs, presets, prompts, the addresses of providers, MCP servers, the names and locations of knowledge folders, and display, sending, title, budget and knowledge settings. Replies keep their sources with short excerpts of your files and of web pages, and the price they were billed at. Anyone who has the file can read them.";

/// Shown before an export, so that the user knows what has to be entered again.
pub const LIBRARY_FILE_OMISSIONS: &str = "Left out are API keys, tokens and the values of variables and headers, unknown parts of addresses, almost all arguments and all program paths of MCP servers, and tool permissions. Also left out are the instructions and presets of folders (a chat that uses them keeps its own copy), the system prompts of Arena runs, and the model, system prompt, parameters, knowledge folders and unsent draft of each chat (a chat that must stay on your computer or local network stays so), your ratings and their notes, and the prices that you entered. So are the system prompt and other parameters from the model settings, the selected provider, model and preset, the response timeout, the web search service, the global shortcut, the tray, notification, voice, local model, performance display and side panel settings, imported themes, the record of past spending (imported chats and Arena runs do not count as spending here), the search index and the files in knowledge folders. A key that somebody typed into a chat, a preset or a prompt is part of that text and is in the file.";

/// How many items of each kind a library file or an import holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryCounts {
    pub folders: u64,
    pub chats: u64,
    pub messages: u64,
    pub arena_runs: u64,
    pub presets: u64,
    pub prompts: u64,
    pub providers: u64,
    pub mcp_servers: u64,
    pub knowledge_folders: u64,
}

impl LibraryCounts {
    /// Lists every kind that is present, such as `3 chats, 1 folder`, or `None` if there
    /// is nothing.
    #[must_use]
    pub fn describe(&self) -> Option<String> {
        let parts: Vec<String> = [
            (self.chats, "chat", "chats"),
            (self.messages, "message", "messages"),
            (self.folders, "folder", "folders"),
            (self.arena_runs, "Arena run", "Arena runs"),
            (self.presets, "preset", "presets"),
            (self.prompts, "prompt", "prompts"),
            (self.providers, "provider", "providers"),
            (self.mcp_servers, "MCP server", "MCP servers"),
            (
                self.knowledge_folders,
                "knowledge folder",
                "knowledge folders",
            ),
        ]
        .into_iter()
        .filter(|(count, _, _)| *count > 0)
        .map(|(count, one, many)| counted(count, one, many))
        .collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

fn counted(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// A finished library export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryExportReport {
    pub path: PathBuf,
    pub bytes: u64,
    pub contents: LibraryCounts,
    /// One line for each item that could not be exported.
    pub left_out: Vec<String>,
}

/// What an import may replace. Both are off until the user says yes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryImportChoices {
    /// Replace presets and prompts that exist here in another version.
    pub replace_presets_and_prompts: bool,
    /// Use the display, budget and knowledge settings of the file.
    pub apply_settings: bool,
}

/// A knowledge folder named by a library file. Never registered by the import itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryKnowledgeFolder {
    pub name: String,
    /// Where the folder was on the computer that wrote the file.
    pub path: String,
}

/// Joins `items` with commas, up to about `max_length` characters, and then says how many
/// more there are. For text whose items can come from a file.
#[must_use]
pub fn short_list(items: &[String], max_length: usize) -> String {
    let mut list = String::new();
    let mut length = 0;
    for (index, item) in items.iter().enumerate() {
        length += item.chars().take(max_length).count() + 2;
        if index > 0 {
            if length > max_length {
                list.push_str(&format!(" and {} more", items.len() - index));
                break;
            }
            list.push_str(", ");
        }
        list.extend(item.chars().take(max_length));
    }
    list
}

/// What an import will do, or has done.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryImportReport {
    /// Items that are new here.
    pub added: LibraryCounts,
    /// Items that are here already and stay as they are.
    pub already_here: LibraryCounts,
    /// Stored chats that gain messages, and how many.
    pub chats_extended: u64,
    pub messages_added_to_chats: u64,
    /// Names of presets and prompts that exist here in another version.
    pub differing: Vec<String>,
    /// Settings that the file has with another value, as `name: here → file`.
    pub differing_settings: Vec<String>,
    /// New MCP servers with the parts that the file leaves out, as `"name": argument 2`.
    /// The user has to enter them before the server can be started.
    pub servers_to_complete: Vec<String>,
    /// Providers and MCP servers that stay as they are here although the file has another
    /// address or command, with both.
    pub kept_addresses: Vec<String>,
    /// Why an import ended early. What it had added until then stays.
    pub unfinished: Option<String>,
    /// Knowledge folders that are not set up here.
    pub knowledge_folders: Vec<LibraryKnowledgeFolder>,
    /// Other remarks, such as why a chat is skipped.
    pub notes: Vec<String>,
}

impl LibraryImportReport {
    /// Whether an import would change anything with these choices.
    #[must_use]
    pub fn has_changes(&self, choices: LibraryImportChoices) -> bool {
        self.added != LibraryCounts::default()
            || self.chats_extended > 0
            || (choices.replace_presets_and_prompts && !self.differing.is_empty())
            || (choices.apply_settings && !self.differing_settings.is_empty())
    }

    /// Lines that say what comes in and what is skipped. `finished` selects the tense.
    #[must_use]
    pub fn lines(&self, finished: bool) -> Vec<String> {
        let mut lines = Vec::new();
        let (added, skipped) = if finished {
            ("Added", "Already here and left as they were")
        } else {
            ("Will be added", "Already here and will be skipped")
        };
        if let Some(reason) = &self.unfinished {
            lines.push(format!("The import did not finish: {reason}. What it had added stays. Import the same file again to add the rest."));
        }
        lines.push(format!(
            "{added}: {}.",
            self.added.describe().unwrap_or_else(|| "nothing".into())
        ));
        if self.chats_extended > 0 {
            lines.push(format!(
                "{}: {} to {} that {} here already.",
                added,
                counted(self.messages_added_to_chats, "message", "messages"),
                counted(self.chats_extended, "chat", "chats"),
                if self.chats_extended == 1 {
                    "is"
                } else {
                    "are"
                },
            ));
        }
        if let Some(already_here) = self.already_here.describe() {
            lines.push(format!("{skipped}: {already_here}."));
        }
        if self.added.mcp_servers > 0 {
            lines.push("MCP servers are added turned off. Check the command or address before you turn one on.".into());
        }
        if self.added.providers > 0 {
            lines.push("Providers are added turned off and without a key.".into());
        }
        lines
    }
}

/// How a library export, preview or import went. Meant for the window that asked for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LibraryTransferUpdate {
    /// Nothing was written, because the user has not agreed to replace this file.
    NeedsReplaceConfirmation {
        destination: PathBuf,
        existing: FileIdentity,
    },
    Exported(LibraryExportReport),
    /// What an import of `source` would do. Nothing has been changed.
    Previewed {
        source: PathBuf,
        /// The file that was read. An import of any other file is refused.
        file: FileIdentity,
        report: LibraryImportReport,
    },
    Imported(LibraryImportReport),
    /// The user stopped it before anything was written or changed.
    Stopped,
    /// It failed. Nothing was written or changed.
    Failed {
        reason: String,
    },
    /// An internal error ended it, so nobody knows how far it came.
    Interrupted {
        reason: String,
    },
}

/// Returns `true` for characters that change how text reads without being visible:
/// control characters other than line breaks and tabs, direction overrides, zero-width spaces and Unicode tags.
///
/// Joiners and direction marks are not included, because emoji and several scripts
/// need them.
#[must_use]
pub fn is_hidden_character(ch: char) -> bool {
    (ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
        || matches!(
            ch,
            '\u{00AD}'
                | '\u{061C}'
                | '\u{115F}'..='\u{1160}'
                | '\u{180E}'
                | '\u{200B}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{3164}'
                | '\u{FEFF}'
                | '\u{FFA0}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{E0000}'..='\u{E007F}'
        )
}

/// Returns `text` from a file as a name for one line: without hidden characters, with
/// single spaces, and with at most `max_length` visible characters. Empty if nothing
/// visible is left.
#[must_use]
pub fn clean_name(text: &str, max_length: usize) -> String {
    // Bounds the work for a name of any size. The cut below decides the length.
    let visible: String = text
        .chars()
        .take(max_length.saturating_mul(16))
        .map(|ch| {
            if ch.is_whitespace() || matches!(ch, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                ch
            }
        })
        .filter(|ch| !is_hidden_character(*ch))
        .collect();
    let joined = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().all(
        |ch| matches!(ch, ' ' | '\u{200C}'..='\u{200F}' | '\u{FE00}'..='\u{FE0F}' | '\u{2800}'),
    ) {
        return String::new();
    }
    crate::text::truncate_graphemes(&joined, max_length, "…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_a_file_lose_hidden_characters_but_keep_emoji() {
        assert_eq!(clean_name("Work\u{202E}\u{200B}\n plan ", 60), "Work plan");
        assert_eq!(clean_name("a\u{E0041}b", 60), "ab");
        assert_eq!(clean_name("👩\u{200D}💻 Büro", 60), "👩\u{200D}💻 Büro");
        assert_eq!(clean_name("\u{200B}\u{200D} \u{2800}", 60), "");
        assert_eq!(clean_name(&"x".repeat(1_000_000), 5), "xxxx…");
    }

    #[test]
    fn long_lists_are_cut_and_say_how_much_is_missing() {
        let items: Vec<String> = (1..=1_000).map(|n| format!("argument {n}")).collect();
        assert_eq!(short_list(&items[..2], 100), "argument 1, argument 2");
        assert_eq!(
            short_list(&items, 40),
            "argument 1, argument 2, argument 3 and 997 more"
        );
        assert_eq!(short_list(&["x".repeat(1_000)], 40).len(), 40);
        assert_eq!(short_list(&[], 40), "");
    }

    #[test]
    fn report_says_what_comes_in_and_what_is_skipped() {
        let mut report = LibraryImportReport {
            added: LibraryCounts {
                chats: 2,
                messages: 9,
                mcp_servers: 1,
                ..Default::default()
            },
            already_here: LibraryCounts {
                chats: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let lines = report.lines(false);
        assert_eq!(
            lines[0],
            "Will be added: 2 chats, 9 messages, 1 MCP server."
        );
        assert_eq!(lines[1], "Already here and will be skipped: 1 chat.");
        assert!(lines[2].contains("turned off"));
        assert!(report.has_changes(LibraryImportChoices::default()));

        report.added = LibraryCounts::default();
        report.differing = vec!["Preset \"Mine\"".into()];
        assert_eq!(report.lines(true)[0], "Added: nothing.");
        assert!(!report.has_changes(LibraryImportChoices::default()));
        assert!(report.has_changes(LibraryImportChoices {
            replace_presets_and_prompts: true,
            apply_settings: false,
        }));
    }
}
