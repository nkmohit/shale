//! What a chat takes over from its folder, and the order in which instructions apply.
//!
//! A folder can carry instructions and a default preset. A chat keeps its own copy of
//! them ([`FolderContext`]), taken when it starts in the folder or is moved into it.
//! Editing or deleting the folder therefore never changes what an existing chat is told.

use std::hash::{DefaultHasher, Hash as _, Hasher as _};

use serde::{Deserialize, Serialize};

use crate::ids::PresetId;
use crate::preset::AssistantPreset;
use crate::tree::{Conversation, Folder};

/// What a folder gives to its chats, as shown and edited in the folder dialog.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderSettings {
    pub instructions: Option<String>,
    pub default_preset_id: Option<PresetId>,
}

impl FolderSettings {
    /// Trims the instructions. Blank ones count as none.
    #[must_use]
    pub fn new(instructions: Option<&str>, default_preset_id: Option<PresetId>) -> Self {
        Self {
            instructions: non_blank(instructions).map(|text| text.trim().to_owned()),
            default_preset_id,
        }
    }

    #[must_use]
    pub fn of(folder: &Folder) -> Self {
        Self::new(folder.instructions.as_deref(), folder.default_preset_id)
    }
}

/// How saving [`FolderSettings`] ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FolderSaveOutcome {
    Saved,
    /// Nothing was saved, because the folder no longer has the settings the dialog loaded.
    ChangedMeanwhile {
        current: FolderSettings,
    },
    /// Nothing was saved. A notification says why.
    Failed,
}

/// What an imported chat offered when the user chose "Use them".
///
/// An export names its preset only by ID, so the ID stands for whatever preset has it
/// here. That preset can be edited, deleted or created between the moment it was shown and
/// the click. The fingerprint covers the text and the whole preset, so that nothing is
/// accepted that the user was not shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportedSetupOffer {
    pub preset_id: Option<PresetId>,
    /// Only compared within one run of the app, never stored.
    fingerprint: u64,
}

impl ImportedSetupOffer {
    /// `preset` is the preset that has the ID named by `context` here, if there is one.
    #[must_use]
    pub fn new(context: &FolderContext, preset: Option<&AssistantPreset>) -> Self {
        let mut hasher = DefaultHasher::new();
        context.folder_name.hash(&mut hasher);
        context.instructions.hash(&mut hasher);
        // Parameters contain floats, which have no `Hash`.
        let preset = preset.map(|preset| serde_json::json!(preset).to_string());
        preset.hash(&mut hasher);
        Self {
            preset_id: context.preset_id,
            fingerprint: hasher.finish(),
        }
    }
}

/// Copy of a folder's instructions and default preset, stored on a chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderContext {
    /// Name of the folder when the copy was made. Still shown after the folder is deleted.
    pub folder_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<PresetId>,
    /// The copy came with an imported chat, and the user has not accepted it yet. Nothing
    /// of it is used until then, because someone else may have written it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub imported: bool,
}

impl FolderContext {
    /// Copies what `folder` gives to its chats, or `None` if it gives them nothing.
    #[must_use]
    pub fn of(folder: &Folder) -> Option<Self> {
        let context = Self {
            folder_name: folder.name.clone(),
            instructions: non_blank(folder.instructions.as_deref()).map(str::to_owned),
            preset_id: folder.default_preset_id,
            imported: false,
        };
        (context.instructions.is_some() || context.preset_id.is_some()).then_some(context)
    }

    /// Whether both copies tell a chat the same, whatever the folder is called.
    #[must_use]
    pub fn same_setup(&self, other: &Self) -> bool {
        self.instructions == other.instructions && self.preset_id == other.preset_id
    }
}

impl Conversation {
    /// Puts the chat into `folder` (or into none) and takes over that folder's setup.
    ///
    /// The previous folder's instructions and preset leave with it. A preset the user
    /// picked for this chat stays, unless the new folder has a default preset. With another
    /// preset, the model and parameters saved for the old one go too, so that the new preset
    /// decides.
    pub fn join_folder(&mut self, folder: Option<&Folder>) {
        let preset_before = self.preset_id;
        let old_preset = self.folder_context.as_ref().and_then(|c| c.preset_id);
        if old_preset.is_some() && self.preset_id == old_preset {
            self.preset_id = None;
        }
        self.folder_id = folder.map(|folder| folder.id);
        self.folder_context = folder.and_then(FolderContext::of);
        if let Some(preset_id) = self.folder_context.as_ref().and_then(|c| c.preset_id) {
            self.preset_id = Some(preset_id);
        }
        if self.preset_id != preset_before {
            self.model_binding = None;
            self.model_params = None;
        }
    }

    /// Starts using the imported copy, if it still is what the user was shown. `preset` is
    /// the preset that has the ID named by the copy. Returns `false` if anything differs.
    ///
    /// The file can name another preset for the chat itself, which the user was not shown,
    /// so the one from the copy replaces it.
    #[must_use]
    pub fn accept_imported_setup(
        &mut self,
        shown: ImportedSetupOffer,
        preset: Option<&AssistantPreset>,
    ) -> bool {
        let Some(context) = self.folder_context.as_mut().filter(|copy| copy.imported) else {
            // Accepted or removed in another window, which this must not undo.
            return true;
        };
        if ImportedSetupOffer::new(context, preset) != shown {
            return false;
        }
        context.imported = false;
        if context.preset_id.is_some() {
            self.preset_id = context.preset_id;
            // The user was shown the model of this preset.
            self.model_binding = None;
            self.model_params = None;
        }
        true
    }

    /// The chat's copy of its folder's setup, unless it was imported and not accepted yet.
    #[must_use]
    pub fn active_folder_context(&self) -> Option<&FolderContext> {
        self.folder_context.as_ref().filter(|copy| !copy.imported)
    }

    /// The preset this chat has from its folder, or `None` once the user picked another.
    #[must_use]
    pub fn folder_preset_id(&self) -> Option<PresetId> {
        let from_folder = self.active_folder_context()?.preset_id?;
        (self.preset_id == Some(from_folder)).then_some(from_folder)
    }

    /// The preset of this chat that replaces the workspace preset: the one from its folder,
    /// or the one the user picked in its place.
    ///
    /// If that preset no longer exists, nothing may be sent until the user chooses. The
    /// workspace preset can belong to another provider, so it must not take over unseen.
    #[must_use]
    pub fn preset_over_workspace(&self) -> Option<PresetId> {
        self.active_folder_context()?.preset_id?;
        self.preset_id
    }
}

/// Everything that can put text into the system prompt of a request.
///
/// Requests outside a chat (Quick Ask, Arena) have no `chat_prompt` and no `folder`.
#[derive(Debug, Clone, Copy, Default)]
pub struct InstructionLayers<'a> {
    /// System prompt chosen for this chat.
    pub chat_prompt: Option<&'a str>,
    /// What the chat has from its folder.
    pub folder: Option<&'a FolderContext>,
    /// The preset named by `folder`, if it still exists and applies to the chat.
    pub folder_preset: Option<&'a AssistantPreset>,
    /// The preset selected in the workspace.
    pub preset: Option<&'a AssistantPreset>,
}

/// Layer that supplied [`ResolvedInstructions::prompt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptSource {
    Chat,
    Folder,
    Preset,
    /// No layer has a prompt, so the provider's default applies.
    Default,
}

/// Outcome of [`resolve_instructions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedInstructions<'a> {
    pub folder_instructions: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub source: PromptSource,
}

impl ResolvedInstructions<'_> {
    /// The system prompt to send: folder instructions first, then the prompt.
    #[must_use]
    pub fn system_prompt(&self) -> Option<String> {
        match (self.folder_instructions, self.prompt) {
            (Some(folder), Some(prompt)) => Some(format!("{folder}\n\n{prompt}")),
            (Some(text), None) | (None, Some(text)) => Some(text.to_owned()),
            (None, None) => None,
        }
    }
}

/// Decides which instructions apply to a request.
///
/// The prompt comes from the first layer that has one: chat, folder preset, workspace
/// preset, default. Folder instructions are added in front of it in every case. Blank
/// text counts as missing.
#[must_use]
pub fn resolve_instructions<'a>(layers: InstructionLayers<'a>) -> ResolvedInstructions<'a> {
    let preset_prompt =
        |preset: Option<&'a AssistantPreset>| preset.and_then(AssistantPreset::effective_prompt);
    let (prompt, source) = if let Some(prompt) = non_blank(layers.chat_prompt) {
        (Some(prompt), PromptSource::Chat)
    } else if let Some(prompt) = preset_prompt(layers.folder_preset) {
        (Some(prompt), PromptSource::Folder)
    } else if let Some(prompt) = preset_prompt(layers.preset) {
        (Some(prompt), PromptSource::Preset)
    } else {
        (None, PromptSource::Default)
    };
    ResolvedInstructions {
        folder_instructions: layers
            .folder
            .filter(|folder| !folder.imported)
            .and_then(|folder| non_blank(folder.instructions.as_deref())),
        prompt,
        source,
    }
}

/// How a chat's copy relates to the folder it is in now. Carries the name to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderSetup<'a> {
    /// Neither the chat nor its folder has a setup.
    None,
    /// The chat uses the folder's current setup.
    Current(&'a str),
    /// The folder was edited after the chat took its copy.
    Outdated(&'a str),
    /// The folder has a setup that this chat never took over.
    NotUsed(&'a str),
    /// The folder was deleted.
    Kept(&'a str),
    /// The copy came with an imported chat and is not used until the user accepts it.
    Imported(&'a str),
}

/// Compares a chat's copy with the folder it is in.
#[must_use]
pub fn folder_setup<'a>(conversation: &'a Conversation, folders: &'a [Folder]) -> FolderSetup<'a> {
    let folder = conversation
        .folder_id
        .and_then(|id| folders.iter().find(|folder| folder.id == id));
    match (&conversation.folder_context, folder) {
        (Some(copy), _) if copy.imported => FolderSetup::Imported(&copy.folder_name),
        (None, None) => FolderSetup::None,
        (Some(used), None) => FolderSetup::Kept(&used.folder_name),
        (used, Some(folder)) => match (used, FolderContext::of(folder)) {
            (None, None) => FolderSetup::None,
            (None, Some(_)) => FolderSetup::NotUsed(&folder.name),
            (Some(used), Some(now)) if used.same_setup(&now) => FolderSetup::Current(&folder.name),
            (Some(_), _) => FolderSetup::Outdated(&folder.name),
        },
    }
}

fn non_blank(text: Option<&str>) -> Option<&str> {
    text.filter(|text| !text.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preset::builtin_presets;

    fn preset(prompt: &str) -> AssistantPreset {
        let mut preset = builtin_presets().remove(0);
        preset.id = PresetId::new();
        preset.system_prompt = prompt.into();
        preset.default_params.system_prompt = None;
        preset
    }

    fn folder(instructions: Option<&str>, default_preset_id: Option<PresetId>) -> Folder {
        let mut folder = Folder::new("Client X", 0);
        folder.instructions = instructions.map(str::to_owned);
        folder.default_preset_id = default_preset_id;
        folder
    }

    #[test]
    fn instructions_follow_chat_folder_preset_default_order() {
        use PromptSource::{Chat, Default, Folder as FromFolder, Preset};
        let folder_preset = preset("folder preset");
        let blank_preset = preset("  ");
        let workspace = preset("workspace preset");
        let with_text = FolderContext::of(&folder(Some("rules"), None));
        let without_text = FolderContext::of(&folder(None, Some(folder_preset.id)));
        let (text, no_text) = (with_text.as_ref(), without_text.as_ref());
        let (own, base) = (Some(&folder_preset), Some(&workspace));
        let blank = Some(&blank_preset);

        // chat prompt, folder, folder preset, workspace preset => source, system prompt
        #[rustfmt::skip]
        let table = [
            (Some("chat"), text,    own,   base,  Chat,       Some("rules\n\nchat")),
            (Some("chat"), no_text, own,   base,  Chat,       Some("chat")),
            (Some("chat"), None,    None,  base,  Chat,       Some("chat")),
            (Some(" \n"),  text,    own,   base,  FromFolder, Some("rules\n\nfolder preset")),
            (None,         text,    own,   base,  FromFolder, Some("rules\n\nfolder preset")),
            (None,         no_text, own,   base,  FromFolder, Some("folder preset")),
            (None,         text,    blank, base,  Preset,     Some("rules\n\nworkspace preset")),
            (None,         text,    None,  base,  Preset,     Some("rules\n\nworkspace preset")),
            (None,         None,    None,  base,  Preset,     Some("workspace preset")),
            (None,         text,    None,  None,  Default,    Some("rules")),
            (None,         None,    None,  blank, Default,    None),
            (None,         None,    None,  None,  Default,    None),
        ];
        for (row, (chat_prompt, folder, folder_preset, preset, source, sent)) in
            table.into_iter().enumerate()
        {
            let resolved = resolve_instructions(InstructionLayers {
                chat_prompt,
                folder,
                folder_preset,
                preset,
            });
            assert_eq!(resolved.source, source, "row {row}");
            assert_eq!(resolved.system_prompt().as_deref(), sent, "row {row}");
        }
    }

    #[test]
    fn joining_a_folder_replaces_only_what_came_from_a_folder() {
        let (first, second, picked) = (PresetId::new(), PresetId::new(), PresetId::new());
        let mut chat = Conversation::new("chat");
        chat.join_folder(Some(&folder(Some("a"), Some(first))));
        assert_eq!(chat.folder_preset_id(), Some(first));

        chat.join_folder(Some(&folder(Some("b"), Some(second))));
        assert_eq!(chat.preset_id, Some(second));

        // The folder's preset leaves with the folder.
        chat.join_folder(None);
        assert_eq!((chat.preset_id, &chat.folder_context), (None, &None));

        // A picked preset stays when the next folder has none, and yields when it has one.
        chat.preset_id = Some(picked);
        chat.join_folder(Some(&folder(Some("c"), None)));
        assert_eq!(chat.preset_id, Some(picked));
        assert_eq!(chat.folder_preset_id(), None);
        chat.join_folder(Some(&folder(None, Some(first))));
        assert_eq!(chat.preset_id, Some(first));
    }

    #[test]
    fn imported_copy_is_not_used_until_accepted() {
        let (from_folder, picked) = (PresetId::new(), PresetId::new());
        let shared = folder(Some("rules"), Some(from_folder));
        let mut chat = Conversation::new("chat");
        chat.join_folder(Some(&shared));
        assert_eq!(chat.preset_over_workspace(), Some(from_folder));
        chat.folder_context.as_mut().unwrap().imported = true;

        assert_eq!(chat.folder_preset_id(), None);
        assert_eq!(chat.preset_over_workspace(), None);
        let resolved = resolve_instructions(InstructionLayers {
            folder: chat.folder_context.as_ref(),
            ..InstructionLayers::default()
        });
        assert_eq!(resolved.system_prompt(), None);
        assert_eq!(
            folder_setup(&chat, &[shared]),
            FolderSetup::Imported("Client X")
        );

        let mut accepted = chat.clone();
        accepted.folder_context.as_mut().unwrap().imported = false;
        accepted.preset_id = Some(picked);
        assert_eq!(accepted.preset_over_workspace(), Some(picked));

        // Dropping the copy also drops the preset that came with it.
        chat.join_folder(None);
        assert_eq!((chat.preset_id, chat.folder_context), (None, None));
    }

    #[test]
    fn accepting_an_import_applies_only_what_was_shown() {
        let local = preset("local");
        let mut chat = Conversation::new("chat");
        chat.join_folder(Some(&folder(Some("rules"), Some(local.id))));
        chat.folder_context.as_mut().unwrap().imported = true;
        // The file names another preset for the chat than the copy, which is what is shown.
        chat.preset_id = Some(PresetId::new());
        let shown = ImportedSetupOffer::new(chat.folder_context.as_ref().unwrap(), Some(&local));

        let mut hosted = local.clone();
        hosted.default_provider = Some(crate::provider::ProviderKind::OpenAi);
        let mut other_text = chat.clone();
        other_text.folder_context.as_mut().unwrap().instructions = Some("other".into());
        for (chat, preset) in [
            (&chat, Some(&hosted)),
            (&chat, None),
            (&other_text, Some(&local)),
        ] {
            let mut refused = chat.clone();
            assert!(!refused.accept_imported_setup(shown, preset));
            assert_eq!(&refused, chat);
        }

        assert!(chat.accept_imported_setup(shown, Some(&local)));
        assert_eq!(chat.preset_over_workspace(), Some(local.id));
        // A second click, for example in another window, keeps a preset picked since.
        chat.preset_id = Some(hosted.id);
        let accepted = chat.clone();
        assert!(chat.accept_imported_setup(shown, None));
        assert_eq!(chat, accepted);
    }

    #[test]
    fn folder_setup_reports_edits_and_deletion() {
        let mut shared = folder(None, None);
        let mut chat = Conversation::new("chat");
        assert_eq!(folder_setup(&chat, &[]), FolderSetup::None);
        chat.join_folder(Some(&shared));
        let state = |chat: &Conversation, folder: &Folder| {
            format!("{:?}", folder_setup(chat, std::slice::from_ref(folder)))
        };
        assert_eq!(state(&chat, &shared), "None");

        shared.instructions = Some("rules".into());
        assert_eq!(state(&chat, &shared), "NotUsed(\"Client X\")");
        chat.join_folder(Some(&shared));
        assert_eq!(state(&chat, &shared), "Current(\"Client X\")");
        shared.name = "Client Y".into();
        assert_eq!(state(&chat, &shared), "Current(\"Client Y\")");
        shared.instructions = None;
        assert_eq!(state(&chat, &shared), "Outdated(\"Client Y\")");

        assert_eq!(folder_setup(&chat, &[]), FolderSetup::Kept("Client X"));
    }
}
