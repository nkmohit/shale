//! Choices and results of the shareable HTML export.

use serde::{Deserialize, Serialize};

use crate::ids::ConversationId;

/// What the sender puts into a shareable HTML file.
///
/// The message text is always included. The defaults share as little else as possible,
/// because the file is meant for other people.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct HtmlExportOptions {
    /// Includes every branch, not only the active one.
    pub all_branches: bool,
    /// Includes tool calls with their arguments and results.
    pub tool_calls: bool,
    pub reasoning: bool,
    pub system_prompt: bool,
    /// Includes attached pictures and text, and the names of other attachments.
    pub attachments: bool,
    /// Includes model names, token counts, and estimated cost.
    pub model_and_cost: bool,
    /// Replaces the private details listed in [`REDACTION_FINDS`].
    pub redact: bool,
}

impl Default for HtmlExportOptions {
    fn default() -> Self {
        Self {
            all_branches: false,
            tool_calls: false,
            reasoning: false,
            system_prompt: false,
            attachments: false,
            model_and_cost: true,
            redact: true,
        }
    }
}

/// What redaction looks for, in words for the user.
pub const REDACTION_FINDS: &str = "Finds keys and tokens in known forms (such as sk-…, ghp_…, \
AKIA…, Bearer …, and private key blocks), home folder and Windows drive paths, mail addresses, \
and the part of a web address after “?”.";

/// What redaction cannot find, in words for the user.
pub const REDACTION_MISSES: &str = "Cannot find names, passwords, keys in other forms, other \
folder paths, encoded text, or anything that a picture shows. Read the file before you share it.";

/// How many private details redaction replaced, by kind.
///
/// A detail that appears twice counts twice. Zero means that no known form was found, not that
/// the text is free of private details.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RedactionCounts {
    /// API keys, access tokens, private key blocks, and logins inside web addresses.
    pub keys: usize,
    pub folder_paths: usize,
    pub mail_addresses: usize,
    /// Query strings and token-like fragments of web addresses.
    pub web_address_details: usize,
}

impl RedactionCounts {
    #[must_use]
    pub const fn total(&self) -> usize {
        self.keys + self.folder_paths + self.mail_addresses + self.web_address_details
    }

    /// Lists the counts, such as `2 keys or tokens, 1 mail address`.
    #[must_use]
    pub fn summary(&self) -> String {
        let parts: Vec<String> = [
            (self.keys, "key or token", "keys or tokens"),
            (self.folder_paths, "folder path", "folder paths"),
            (self.mail_addresses, "mail address", "mail addresses"),
            (
                self.web_address_details,
                "web address detail",
                "web address details",
            ),
        ]
        .into_iter()
        .filter(|(count, ..)| *count > 0)
        .map(|(count, one, many)| format!("{count} {}", if count == 1 { one } else { many }))
        .collect();
        if parts.is_empty() {
            "nothing in a known form".to_owned()
        } else {
            parts.join(", ")
        }
    }
}

/// The result of an HTML export, or of a trial run that only counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HtmlExportReport {
    pub conversation_id: ConversationId,
    pub options: HtmlExportOptions,
    pub redactions: RedactionCounts,
    /// The file that was written. `None` for a trial run.
    pub saved_path: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_names_each_kind_and_never_claims_a_clean_file() {
        let counts = RedactionCounts {
            keys: 2,
            mail_addresses: 1,
            ..RedactionCounts::default()
        };
        assert_eq!(counts.summary(), "2 keys or tokens, 1 mail address");
        assert_eq!(counts.total(), 3);
        assert_eq!(
            RedactionCounts::default().summary(),
            "nothing in a known form"
        );
    }

    #[test]
    fn defaults_share_only_messages_with_redaction() {
        let options = HtmlExportOptions::default();
        assert!(options.redact);
        assert!(!options.tool_calls && !options.reasoning);
        assert!(!options.system_prompt && !options.attachments && !options.all_branches);
    }
}
