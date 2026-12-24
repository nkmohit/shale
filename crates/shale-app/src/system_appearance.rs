//! The system's light or dark setting, known in time for the first frame.
//!
//! macOS and Windows tell GPUI at once. On Linux GPUI asks the desktop portal in the background
//! and says light until the answer comes, so the first frame on a dark desktop would be light.
//! Shale therefore asks the portal itself while it starts.

/// The question to the desktop portal, see [`Self::is_dark`].
pub struct StartupAppearance {
    #[cfg(target_os = "linux")]
    answer: std::sync::mpsc::Receiver<bool>,
    #[cfg(target_os = "linux")]
    deadline: std::time::Instant,
}

#[cfg(target_os = "linux")]
impl StartupAppearance {
    /// How long the first window may wait for the answer, counted from the request. The rest of
    /// the start takes up part of it.
    const TIME_LIMIT: std::time::Duration = std::time::Duration::from_millis(100);

    /// Asks the portal on a thread of its own, which nothing waits for if the portal hangs.
    #[must_use]
    pub fn request() -> Self {
        Self::ask(|| {
            futures::executor::block_on(async {
                use ashpd::desktop::settings::{ColorScheme, Settings};

                let scheme = Settings::new().await?.color_scheme().await?;
                // Like GPUI, which treats "no preference" as light.
                Ok::<_, ashpd::Error>(matches!(scheme, ColorScheme::PreferDark))
            })
            .inspect_err(|err| {
                tracing::debug!(error = %err, "the desktop portal did not tell the color scheme");
            })
            .ok()
        })
    }

    fn ask(question: impl FnOnce() -> Option<bool> + Send + 'static) -> Self {
        let deadline = std::time::Instant::now() + Self::TIME_LIMIT;
        let (sender, answer) = std::sync::mpsc::channel();
        let asked = std::thread::Builder::new()
            .name("startup-appearance".into())
            .spawn(move || {
                if let Some(is_dark) = question() {
                    let _ = sender.send(is_dark);
                }
            });
        if let Err(err) = asked {
            tracing::debug!(error = %err, "could not ask the desktop portal for the color scheme");
        }
        Self { answer, deadline }
    }

    /// Whether the system is dark, or `None` if the portal gave no answer in time. GPUI then
    /// switches the theme as soon as it has one.
    #[must_use]
    pub fn is_dark(&self) -> Option<bool> {
        let time_left = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        self.answer.recv_timeout(time_left).ok()
    }
}

#[cfg(not(target_os = "linux"))]
impl StartupAppearance {
    /// GPUI knows the setting from the start on this system, so there is nothing to ask.
    #[must_use]
    pub fn request() -> Self {
        Self {}
    }

    #[must_use]
    pub fn is_dark(&self) -> Option<bool> {
        None
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn an_answer_in_time_is_used_and_a_missing_one_does_not_block() {
        let mut answered = StartupAppearance::ask(|| Some(true));
        // A busy test machine may take longer than the time limit to start the thread.
        answered.deadline += Duration::from_secs(10);
        assert_eq!(answered.is_dark(), Some(true));

        let refused = StartupAppearance::ask(|| None);
        assert_eq!(refused.is_dark(), None);

        let (hold, release) = std::sync::mpsc::channel::<()>();
        let hanging = StartupAppearance::ask(move || {
            let _ = release.recv();
            Some(true)
        });
        let started = Instant::now();
        assert_eq!(hanging.is_dark(), None);
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(hold);
    }
}
