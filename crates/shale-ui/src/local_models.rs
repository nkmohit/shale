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
    }

    pub fn close(&mut self) {
        self.opened_for = None;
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

/// Text of the dialog shown before an installed model is deleted from the Ollama server at
/// `base_url`. The address tells two Ollama cards apart.
#[must_use]
pub fn delete_question(model: &InstalledLocalModel, base_url: &str) -> String {
    let name = &model.name;
    if model.hosted {
        return format!(
            "Delete {name} from Ollama ({base_url})? Chats that use it will stop working until you choose another model. It runs on Ollama's servers, so to use it again, you have to add it in Ollama itself."
        );
    }
    let size = model
        .size_bytes
        .map_or_else(|| "size unknown".to_owned(), format_model_size);
    let in_use = match model.in_use {
        Some(true) => " It is in use: Ollama has it loaded in memory now.",
        Some(false) => "",
        None => " Ollama did not say whether it is in use now.",
    };
    format!(
        "Delete {name} ({size}) from Ollama ({base_url})?{in_use} Chats that use it will stop working until you download it again or choose another model."
    )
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
        "Ollama reports the size once the download has started, and never the free disk space. Sizes are listed on ollama.com/library. You can stop at any time. Downloading the same model again goes on where it stopped, as long as Ollama still has the unfinished part. Ollama can remove it when it starts."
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

    const SERVER: &str = "http://192.168.1.20:11434";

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
        let idle = delete_question(&model("qwen3:8b", Some(false)), SERVER);
        assert!(
            idle.contains("qwen3:8b (5.2 GB) from Ollama (http://192.168.1.20:11434)?"),
            "{idle}"
        );
        assert!(!idle.contains("in use"), "{idle}");
        assert!(delete_question(&model("qwen3:8b", Some(true)), SERVER).contains("It is in use"));
        assert!(delete_question(&model("qwen3:8b", None), SERVER).contains("did not say"));
        // Chats are affected whether or not the model is in memory at the moment.
        for in_use in [Some(true), Some(false), None] {
            let question = delete_question(&model("qwen3:8b", in_use), SERVER);
            assert!(question.contains("Chats that use it"), "{question}");
            assert!(question.contains("download it again"), "{question}");
        }
    }

    #[test]
    fn deleting_a_cloud_entry_does_not_promise_a_download() {
        let question = delete_question(
            &InstalledLocalModel {
                hosted: true,
                ..model("gpt-oss:120b-cloud", Some(false))
            },
            SERVER,
        );
        assert!(question.contains("Chats that use it"), "{question}");
        assert!(question.contains("add it in Ollama itself"), "{question}");
        assert!(!question.contains("download"), "{question}");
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
