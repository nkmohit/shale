//! Voice dictation (speech-to-text) and read-aloud (text-to-speech) domain types.
//!
//! This module is pure: it holds the persisted configuration, the session states
//! exchanged over [`crate::events::AppCommand`] / [`crate::events::CoreEvent`],
//! and the text preparation applied before a message is spoken. Audio devices and
//! HTTP live in `shale-app` and `shale-providers`.

use serde::{Deserialize, Serialize};

/// Default speech-to-text model, accepted by OpenAI and ignored by whisper.cpp.
pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "whisper-1";

/// Default text-to-speech model for the optional `/audio/speech` backend.
pub const DEFAULT_SPEECH_MODEL: &str = "gpt-4o-mini-tts";

/// Default voice for the optional `/audio/speech` backend.
pub const DEFAULT_SPEECH_VOICE: &str = "alloy";

/// Largest text sent to a speech engine in one piece. OpenAI rejects inputs over
/// 4,096 characters, and smaller pieces also make stopping more responsive.
pub const MAX_SPEECH_CHUNK_CHARS: usize = 3_500;

/// Paths a user may paste as part of an audio endpoint URL.
const AUDIO_ENDPOINT_SUFFIXES: [&str; 2] = ["/audio/transcriptions", "/audio/speech"];

/// Engine that turns a message into audible speech.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechEngine {
    /// Operating system voices. Text never leaves the device.
    #[default]
    System,
    /// An OpenAI-compatible `/v1/audio/speech` endpoint.
    Endpoint,
}

/// Persisted dictation and read-aloud settings.
///
/// Endpoints are empty by default, so audio is never uploaded until the user
/// chooses where it goes. API keys are not stored here: the engine reuses the
/// keychain credential of the provider with the same base URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    /// Base URL of an OpenAI-compatible server (e.g. `https://api.openai.com/v1`).
    pub transcription_endpoint_url: String,
    /// Speech-to-text model identifier.
    pub transcription_model: String,
    /// Optional ISO 639-1 language hint (e.g. `en`). Empty means auto-detect.
    pub transcription_language: String,
    /// Which engine reads messages aloud.
    pub speech_engine: SpeechEngine,
    /// Base URL used when [`Self::speech_engine`] is [`SpeechEngine::Endpoint`].
    pub speech_endpoint_url: String,
    /// Text-to-speech model identifier for the endpoint engine.
    pub speech_model: String,
    /// Voice name for the endpoint engine.
    pub speech_voice: String,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            transcription_endpoint_url: String::new(),
            transcription_model: DEFAULT_TRANSCRIPTION_MODEL.into(),
            transcription_language: String::new(),
            speech_engine: SpeechEngine::System,
            speech_endpoint_url: String::new(),
            speech_model: DEFAULT_SPEECH_MODEL.into(),
            speech_voice: DEFAULT_SPEECH_VOICE.into(),
        }
    }
}

impl VoiceConfig {
    /// Returns `true` when dictation has somewhere to send recorded audio.
    #[must_use]
    pub fn can_transcribe(&self) -> bool {
        !self.transcription_endpoint_url.trim().is_empty()
    }

    /// Trims every field, strips control characters, and restores the default
    /// model and voice names when they are blank.
    pub fn sanitize(&mut self) {
        for field in [
            &mut self.transcription_endpoint_url,
            &mut self.transcription_model,
            &mut self.transcription_language,
            &mut self.speech_endpoint_url,
            &mut self.speech_model,
            &mut self.speech_voice,
        ] {
            *field = field.trim().chars().filter(|c| !c.is_control()).collect();
        }
        for (field, default) in [
            (&mut self.transcription_model, DEFAULT_TRANSCRIPTION_MODEL),
            (&mut self.speech_model, DEFAULT_SPEECH_MODEL),
            (&mut self.speech_voice, DEFAULT_SPEECH_VOICE),
        ] {
            if field.is_empty() {
                *field = default.into();
            }
        }
    }
}

/// What an audio model does. Audio models are kept apart from the chat catalog
/// because they cannot serve `/chat/completions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCapability {
    /// Speech-to-text (`/audio/transcriptions`).
    Transcription,
    /// Text-to-speech (`/audio/speech`).
    Speech,
}

/// Lifecycle of one dictation session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DictationStatus {
    /// The microphone is open.
    Recording,
    /// The dictation needs a decision, for example because the microphone was
    /// unplugged, the endpoint changed or the transcription failed. The audio is
    /// kept in memory and goes nowhere until the user finishes the dictation or
    /// discards it.
    Interrupted { reason: String },
    /// Recording ended and the audio is being transcribed.
    Transcribing,
    /// Transcription succeeded. The text belongs in the draft and is never sent
    /// on the user's behalf.
    Completed { text: String },
    /// The session was discarded before producing text.
    Cancelled,
    /// The session failed with an actionable, secret-free message.
    Failed { error: String },
}

/// Lifecycle of one read-aloud session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReadAloudStatus {
    /// The message is being spoken, or its first audio is being fetched.
    Speaking,
    /// Playback reached the end or was stopped.
    Finished,
    /// Playback failed with an actionable, secret-free message.
    Failed { error: String },
}

/// Normalizes an audio endpoint to its API base URL by trimming whitespace and
/// trailing slashes and removing a pasted `/audio/...` operation path.
#[must_use]
pub fn audio_api_base_url(raw: &str) -> &str {
    let trimmed = raw.trim().trim_end_matches('/');
    for suffix in AUDIO_ENDPOINT_SUFFIXES {
        if let Some(split) = trimmed.len().checked_sub(suffix.len())
            && trimmed.is_char_boundary(split)
            && trimmed[split..].eq_ignore_ascii_case(suffix)
        {
            return trimmed[..split].trim_end_matches('/');
        }
    }
    trimmed
}

/// Joins a transcript onto the draft text before the cursor, adding a space only
/// when the two would otherwise run together.
#[must_use]
pub fn dictation_insertion(text_before_cursor: &str, transcript: &str) -> String {
    let transcript = transcript.trim();
    let needs_space = text_before_cursor
        .chars()
        .next_back()
        .is_some_and(|c| !c.is_whitespace() && !matches!(c, '(' | '[' | '{' | '"' | '\''));
    if needs_space && !transcript.is_empty() {
        format!(" {transcript}")
    } else {
        transcript.to_owned()
    }
}

/// Converts Markdown to text worth listening to.
///
/// Fenced code is replaced by a short notice, table rules and heading, quote and
/// list markers are dropped, and links are reduced to their visible label.
#[must_use]
pub fn speakable_text(markdown: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut open_fence: Option<(char, usize)> = None;

    for line in markdown.lines() {
        let trimmed = line.trim();
        if let Some((marker, length)) = open_fence {
            // A fence closes with at least as many markers and nothing after them.
            if trimmed.len() >= length && trimmed.chars().all(|c| c == marker) {
                open_fence = None;
            }
            continue;
        }
        if let Some(marker) = trimmed.chars().next().filter(|c| matches!(c, '`' | '~')) {
            let length = trimmed.chars().take_while(|c| *c == marker).count();
            // Backticks later on the line mean inline code, not a fence.
            if length >= 3 && !(marker == '`' && trimmed[length..].contains('`')) {
                open_fence = Some((marker, length));
                lines.push("Code block omitted.".into());
                continue;
            }
        }

        let is_rule = !trimmed.is_empty()
            && trimmed
                .chars()
                .all(|c| matches!(c, '|' | '-' | ':' | '*' | '_' | '=' | ' '));
        if is_rule {
            continue;
        }

        let text = strip_block_markers(trimmed);
        let text = if text.starts_with('|') {
            text.trim_matches('|')
                .split('|')
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            text.to_owned()
        };
        let text = strip_inline_markup(&text);
        if !text.trim().is_empty() {
            lines.push(text.trim().to_owned());
        }
    }
    lines.join("\n")
}

/// Removes leading heading, quote, list and task-list markers from one line.
fn strip_block_markers(line: &str) -> &str {
    let mut rest = line;
    while let Some(quoted) = rest.strip_prefix('>') {
        rest = quoted.trim_start();
    }
    let unheaded = rest.trim_start_matches('#');
    if unheaded.starts_with(' ') {
        rest = unheaded.trim_start();
    }
    for marker in ["- ", "* ", "+ ", "[ ] ", "[x] ", "[X] "] {
        rest = rest.strip_prefix(marker).map_or(rest, str::trim_start);
    }
    rest
}

/// Reduces links and images to their label and drops emphasis and code markers.
/// Underscores inside words are kept so identifiers stay intact.
fn strip_inline_markup(line: &str) -> String {
    let mut unlinked = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let label_and_tail = &rest[open + 1..];
        let link = label_and_tail.find("](").and_then(|label_end| {
            let target = &label_and_tail[label_end + 2..];
            // A nested `[` means this bracket is not the start of the link.
            if label_and_tail[..label_end].contains('[') {
                return None;
            }
            target
                .find(')')
                .map(|target_end| (&label_and_tail[..label_end], &target[target_end + 1..]))
        });
        let before = &rest[..open];
        if let Some((label, tail)) = link {
            unlinked.push_str(before.strip_suffix('!').unwrap_or(before));
            unlinked.push_str(label);
            rest = tail;
        } else {
            unlinked.push_str(&rest[..=open]);
            rest = label_and_tail;
        }
    }
    unlinked.push_str(rest);

    unlinked
        .replace("**", "")
        .replace("__", "")
        .replace("~~", "")
        .replace('`', "")
        .split(' ')
        .map(|word| {
            // `*word*` is emphasis; a lone `*` is multiplication.
            if word.chars().count() > 1 {
                word.trim_matches('*')
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Splits `text` into pieces of at most `max_chars` characters, preferring line,
/// then sentence, then word boundaries. Never returns blank pieces.
#[must_use]
pub fn split_speech_chunks(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    let mut chunks = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        // Byte offset just past the last character that fits.
        let Some((limit, _)) = rest.char_indices().nth(max_chars) else {
            chunks.push(rest.to_owned());
            break;
        };
        let window = &rest[..limit];
        let split = window
            .rfind('\n')
            .or_else(|| {
                [". ", "! ", "? "]
                    .iter()
                    .filter_map(|end| window.rfind(end).map(|at| at + 1))
                    .max()
            })
            .or_else(|| window.rfind(' '))
            .filter(|at| *at > 0)
            .unwrap_or(limit);
        let piece = rest[..split].trim();
        if !piece.is_empty() {
            chunks.push(piece.to_owned());
        }
        rest = rest[split..].trim_start();
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_never_upload_audio_and_sanitize_restores_blank_names() {
        let mut config = VoiceConfig::default();
        assert!(!config.can_transcribe());
        assert_eq!(config.speech_engine, SpeechEngine::System);

        config.transcription_endpoint_url = "  http://127.0.0.1:8080/v1\n".into();
        config.transcription_model = "  ".into();
        config.speech_voice = "\u{7}".into();
        config.sanitize();
        assert!(config.can_transcribe());
        assert_eq!(
            config.transcription_endpoint_url,
            "http://127.0.0.1:8080/v1"
        );
        assert_eq!(config.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(config.speech_voice, DEFAULT_SPEECH_VOICE);
    }

    #[test]
    fn config_reads_older_partial_json() {
        let config: VoiceConfig =
            serde_json::from_str(r#"{"transcription_endpoint_url":"https://x.test/v1"}"#)
                .expect("partial config");
        assert_eq!(config.transcription_model, DEFAULT_TRANSCRIPTION_MODEL);
        assert!(config.can_transcribe());
    }

    #[test]
    fn audio_base_url_drops_operation_paths() {
        for raw in [
            "https://api.openai.com/v1",
            " https://api.openai.com/v1/ ",
            "https://api.openai.com/v1/audio/transcriptions",
            "https://api.openai.com/v1/Audio/Speech/",
        ] {
            assert_eq!(audio_api_base_url(raw), "https://api.openai.com/v1");
        }
        assert_eq!(audio_api_base_url("é"), "é");
    }

    #[test]
    fn dictation_insertion_only_adds_a_needed_space() {
        assert_eq!(dictation_insertion("", " hello "), "hello");
        assert_eq!(dictation_insertion("Hi ", "there"), "there");
        assert_eq!(dictation_insertion("Hi", "there"), " there");
        assert_eq!(dictation_insertion("(", "there"), "there");
        assert_eq!(dictation_insertion("Hi", "  "), "");
    }

    #[test]
    fn speakable_text_drops_markup_and_code() {
        let markdown = "## Plan\n\n> - **Read** the [guide](https://x.test/a) and `run_all`\n\n```rust\nfn main() {}\n```\n\n| Key | Value |\n| --- | --- |\n| a | 2 * 3 |\n\n---\n1. *Done* ![logo](l.png)";
        assert_eq!(
            speakable_text(markdown),
            "Plan\nRead the guide and run_all\nCode block omitted.\nKey, Value\na, 2 * 3\n1. Done logo"
        );
    }

    #[test]
    fn speakable_text_handles_unclosed_and_nested_fences() {
        assert_eq!(speakable_text("Hi\n```\ncode"), "Hi\nCode block omitted.");
        assert_eq!(
            speakable_text("````md\n```\ninner\n```\n````\nafter"),
            "Code block omitted.\nafter"
        );
        assert_eq!(speakable_text("array[0] and [1]"), "array[0] and [1]");
        assert_eq!(speakable_text("```\n```"), "Code block omitted.");
        assert_eq!(speakable_text("  \n"), "");
    }

    #[test]
    fn speech_chunks_respect_limit_and_keep_all_words() {
        let text = "One two. Three four five.\nSix séven eight nine ten";
        let chunks = split_speech_chunks(text, 12);
        assert!(chunks.iter().all(|c| c.chars().count() <= 12), "{chunks:?}");
        assert!(chunks.iter().all(|c| !c.trim().is_empty()));
        let words = |s: &str| {
            s.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<String>>()
        };
        assert_eq!(words(&chunks.join(" ")), words(text));
        assert_eq!(chunks[0], "One two.");

        assert_eq!(split_speech_chunks("ééééé", 2), ["éé", "éé", "é"]);
        assert!(split_speech_chunks(" \n ", 10).is_empty());
    }
}
