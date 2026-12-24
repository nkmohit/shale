//! State of the model management section on the Ollama and LM Studio cards in Settings.

use shale_core::{
    InstalledLocalModel, LocalModelPullOutcome, LocalModelPullProgress, LocalModelPullStage,
    ProviderConfig, ProviderKind,
};

/// A running download, as last reported by the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalModelDownload {
    pub model: String,
    pub progress: LocalModelPullProgress,
}

/// Model management for one local provider.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalModelsPanel {
    /// Base URL the section was opened for, `None` while it is closed. The list belongs to
    /// that server only, so another URL closes the section.
    opened_for: Option<String>,
    /// `None` until the server has answered.
    pub installed: Option<Vec<InstalledLocalModel>>,
    pub list_error: Option<String>,
    pub download: Option<LocalModelDownload>,
    /// Model and error of the last download, if it failed.
    pub failed_download: Option<(String, String)>,
    confirm_delete: Option<String>,
}

impl LocalModelsPanel {
    #[must_use]
    pub fn is_open_for(&self, config: &ProviderConfig) -> bool {
        self.opened_for.as_deref() == Some(config.base_url.as_str())
    }

    /// Opens the section. The caller asks the engine for the list.
    pub fn open_for(&mut self, config: &ProviderConfig) {
        self.opened_for = Some(config.base_url.clone());
        self.installed = None;
        self.list_error = None;
        self.confirm_delete = None;
    }

    pub fn close(&mut self) {
        self.opened_for = None;
        self.confirm_delete = None;
    }

    pub(crate) fn set_installed(&mut self, models: Vec<InstalledLocalModel>) {
        self.installed = Some(models);
        self.list_error = None;
    }

    pub(crate) fn set_list_error(&mut self, error: String) {
        self.installed = None;
        self.list_error = Some(error);
    }

    pub(crate) fn set_download(&mut self, model: String, progress: LocalModelPullProgress) {
        self.failed_download = None;
        self.download = Some(LocalModelDownload { model, progress });
    }

    pub(crate) fn end_download(&mut self, model: String, outcome: LocalModelPullOutcome) {
        self.download = None;
        self.failed_download = match outcome {
            LocalModelPullOutcome::Failed { error } => Some((model, error)),
            LocalModelPullOutcome::Completed | LocalModelPullOutcome::Stopped => None,
        };
    }

    pub fn ask_to_delete(&mut self, model: &str) {
        self.confirm_delete = Some(model.to_owned());
    }

    pub fn cancel_delete(&mut self) {
        self.confirm_delete = None;
    }

    /// The model the user is being asked about, with its newest size and use. `None` when
    /// it is no longer installed.
    #[must_use]
    pub fn delete_candidate(&self) -> Option<&InstalledLocalModel> {
        let name = self.confirm_delete.as_deref()?;
        self.installed.as_ref()?.iter().find(|m| m.name == name)
    }
}

/// Formats a model size in decimal units, as Ollama and LM Studio do.
#[must_use]
pub fn format_model_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else if bytes >= 1_000_000 {
        format!("{:.0} MB", bytes as f64 / 1e6)
    } else if bytes >= 1_000 {
        format!("{:.0} KB", bytes as f64 / 1e3)
    } else {
        format!("{bytes} B")
    }
}

/// Size and use of an installed model for its row in the list.
#[must_use]
pub fn installed_model_detail(model: &InstalledLocalModel) -> String {
    if model.hosted {
        return "Runs on Ollama's servers".to_owned();
    }
    let size = model
        .size_bytes
        .map_or_else(|| "Size unknown".to_owned(), format_model_size);
    if model.in_use == Some(true) {
        format!("{size} · In use")
    } else {
        size
    }
}

/// Question asked before an installed Ollama model is deleted.
#[must_use]
pub fn delete_question(model: &InstalledLocalModel) -> String {
    let size = model
        .size_bytes
        .map_or_else(|| "size unknown".to_owned(), format_model_size);
    let name = &model.name;
    let in_use = match model.in_use {
        Some(true) => {
            " This model is in use: Ollama has it loaded in memory now, and chats that use it will stop working."
        }
        Some(false) => "",
        None => " Ollama did not say whether this model is in use.",
    };
    format!("Delete {name} ({size}) from Ollama?{in_use} To use it again, you have to download it.")
}

/// One line about a running download.
#[must_use]
pub fn download_status(progress: &LocalModelPullProgress) -> String {
    let amount = progress
        .total_bytes
        .zip(progress.percent())
        .map(|(total, percent)| {
            format!(
                "{} of {} ({percent:.0}%)",
                format_model_size(progress.completed_bytes),
                format_model_size(total)
            )
        });
    let with_amount = |text: &str| match &amount {
        Some(amount) => format!("{text} {amount}"),
        None => text.to_owned(),
    };
    match progress.stage {
        LocalModelPullStage::Preparing => "Preparing...".to_owned(),
        LocalModelPullStage::Downloading => amount.unwrap_or_else(|| "Downloading...".to_owned()),
        LocalModelPullStage::Finishing => "Checking and storing the model...".to_owned(),
        LocalModelPullStage::Reconnecting => with_amount("Connection lost, trying again."),
        LocalModelPullStage::Paused => with_amount("Paused in LM Studio."),
    }
}

/// What the user should know before starting a download, including what the server's own
/// app has to be used for.
#[must_use]
pub fn download_note(kind: ProviderKind) -> &'static str {
    if kind == ProviderKind::LmStudio {
        "LM Studio reports the size once the download has started, and never the free disk space. Pausing or cancelling a download and deleting a model only work in LM Studio itself."
    } else {
        "Ollama reports the size once the download has started, and never the free disk space. Sizes are listed on ollama.com/library. You can stop at any time, and downloading the same model again goes on from there."
    }
}

/// Whether two base URLs mean the same local server, however its API path or loopback
/// address is written.
pub(crate) fn is_same_local_server(a: &str, b: &str) -> bool {
    let normalize = |url: &str| {
        let url = url.trim().trim_end_matches('/').to_ascii_lowercase();
        url.strip_suffix("/v1")
            .unwrap_or(&url)
            .replace("://localhost", "://127.0.0.1")
    };
    normalize(a) == normalize(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(name: &str, in_use: Option<bool>) -> InstalledLocalModel {
        InstalledLocalModel {
            name: name.to_owned(),
            size_bytes: Some(5_200_000_000),
            in_use,
            hosted: false,
        }
    }

    #[test]
    fn delete_question_names_model_size_and_use() {
        let idle = delete_question(&model("qwen3:8b", Some(false)));
        assert!(idle.contains("qwen3:8b (5.2 GB)"), "{idle}");
        assert!(!idle.contains("in use"), "{idle}");
        assert!(delete_question(&model("qwen3:8b", Some(true))).contains("This model is in use"));
        assert!(delete_question(&model("qwen3:8b", None)).contains("did not say"));
    }

    #[test]
    fn download_status_shows_progress_and_size() {
        let mut progress = LocalModelPullProgress {
            stage: LocalModelPullStage::Downloading,
            completed_bytes: 1_300_000_000,
            total_bytes: Some(5_200_000_000),
        };
        assert_eq!(download_status(&progress), "1.3 GB of 5.2 GB (25%)");
        progress.stage = LocalModelPullStage::Reconnecting;
        assert_eq!(
            download_status(&progress),
            "Connection lost, trying again. 1.3 GB of 5.2 GB (25%)"
        );
        progress.stage = LocalModelPullStage::Downloading;
        progress.total_bytes = None;
        assert_eq!(download_status(&progress), "Downloading...");
    }

    #[test]
    fn a_new_base_url_closes_the_section_of_the_old_server() {
        let mut config = ProviderConfig::for_kind(ProviderKind::Ollama);
        let mut panel = LocalModelsPanel::default();
        panel.open_for(&config);
        assert!(panel.is_open_for(&config));
        config.base_url = "http://192.168.1.20:11434".into();
        assert!(!panel.is_open_for(&config));
    }

    #[test]
    fn a_model_that_is_gone_is_no_longer_asked_about() {
        let mut panel = LocalModelsPanel::default();
        panel.set_installed(vec![model("a", None)]);
        panel.ask_to_delete("a");
        // The question uses what the server said last.
        panel.set_installed(vec![model("a", Some(true))]);
        assert_eq!(panel.delete_candidate(), Some(&model("a", Some(true))));
        panel.set_installed(Vec::new());
        assert_eq!(panel.delete_candidate(), None);
    }

    #[test]
    fn same_server_ignores_api_path_and_loopback_spelling() {
        assert!(is_same_local_server(
            "http://localhost:1234/v1/",
            "http://127.0.0.1:1234"
        ));
        assert!(!is_same_local_server(
            "http://localhost:11434",
            "http://192.168.1.20:11434"
        ));
    }
}
