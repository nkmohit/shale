//! Models installed on a local runtime (Ollama, LM Studio) and downloads to it.

use serde::{Deserialize, Serialize};

/// A model that a local runtime reports as installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledLocalModel {
    /// Name to pass back to the runtime, such as `llama3.2:3b`.
    pub name: String,
    /// Size on disk, when the runtime reports one.
    pub size_bytes: Option<u64>,
    /// Whether the model is loaded in memory now. `None` when that is unknown.
    pub in_use: Option<bool>,
    /// The entry only points to a model that runs on the vendor's servers.
    pub hosted: bool,
}

/// What a download is doing at the moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalModelPullStage {
    /// The runtime is looking the model up; its size is not known yet.
    #[default]
    Preparing,
    Downloading,
    /// Everything has arrived and is being checked and stored.
    Finishing,
    /// The connection was lost. The download goes on when it is back.
    Reconnecting,
    /// Paused in the runtime's own app.
    Paused,
}

/// Progress of a model download.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalModelPullProgress {
    pub stage: LocalModelPullStage,
    pub completed_bytes: u64,
    /// Total size, once the runtime has reported it.
    pub total_bytes: Option<u64>,
}

impl LocalModelPullProgress {
    /// Downloaded share from `0.0` to `100.0`, or `None` while the size is unknown.
    #[must_use]
    pub fn percent(&self) -> Option<f32> {
        let total = self.total_bytes.filter(|total| *total > 0)?;
        Some((self.completed_bytes as f64 / total as f64 * 100.0).clamp(0.0, 100.0) as f32)
    }
}

/// How a model download ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalModelPullOutcome {
    Completed,
    /// Stopped by the user, or because its provider was removed.
    Stopped,
    Failed {
        error: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_needs_a_known_size_and_stays_in_range() {
        let progress = |completed_bytes, total_bytes| LocalModelPullProgress {
            completed_bytes,
            total_bytes,
            ..LocalModelPullProgress::default()
        };
        assert_eq!(progress(5, None).percent(), None);
        assert_eq!(progress(0, Some(0)).percent(), None);
        assert_eq!(progress(1, Some(4)).percent(), Some(25.0));
        assert_eq!(progress(9, Some(4)).percent(), Some(100.0));
    }
}
