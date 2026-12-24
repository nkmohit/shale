//! Turns configuration into a form that is safe to share, and cleans what a file holds.
//!
//! The writer and the reader use the same functions, so a file that somebody edited
//! cannot bring in more than Shale would have written.

use std::borrow::Cow;
use std::collections::BTreeMap;

use shale_core::library::{clean_name, is_hidden_character};
use shale_core::mcp::REDACTED_PLACEHOLDER;
use shale_core::{
    AppPreferences, ArenaSession, MAX_ARENA_COLUMNS, McpTransport, MessageStatus, ModelParams,
};

use super::format::LibrarySettings;

/// Longest name of anything, in visible characters.
pub(super) const MAX_NAME_LENGTH: usize = 500;

/// Programs that run another program named in their arguments. For every other command
/// even the first argument can be a secret.
const LAUNCHERS: [&str; 16] = [
    "npx", "npm", "pnpm", "yarn", "bun", "bunx", "node", "deno", "uvx", "uv", "pipx", "python",
    "python3", "docker", "podman", "go",
];

/// First arguments of a launcher that are followed by the name of the program.
const LAUNCHER_WORDS: [&str; 6] = ["run", "exec", "dlx", "tool", "x", "start"];

/// Options that are not followed by a value, or only by the name of a package.
const OPTIONS_WITHOUT_VALUE: [&str; 11] = [
    "-y",
    "--yes",
    "-q",
    "--quiet",
    "-i",
    "--interactive",
    "--init",
    "--rm",
    "-m",
    "--package",
    "--from",
];

/// Path segments that are known to be part of an API address. Any other segment can be a
/// secret link, which cannot be told apart from an ordinary word.
const ADDRESS_WORDS: [&str; 16] = [
    "api",
    "mcp",
    "sse",
    "http",
    "stream",
    "message",
    "messages",
    "rpc",
    "openai",
    "anthropic",
    "inference",
    "compat",
    "compatible",
    "compatible-mode",
    "v1beta",
    "v1beta1",
];

/// Returns `text` without hidden characters. Line breaks and tabs stay.
pub(super) fn clean_text(text: &str) -> Cow<'_, str> {
    if text.chars().any(is_hidden_character) {
        Cow::Owned(
            text.chars()
                .filter(|ch| !is_hidden_character(*ch))
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    }
}

fn clean_in_place(text: &mut String) {
    if let Cow::Owned(clean) = clean_text(text) {
        *text = clean;
    }
}

/// Returns `text` as a one-line name, or `fallback` if nothing visible is left of it.
pub(super) fn name_or(text: &str, fallback: &str) -> String {
    let name = clean_name(text, MAX_NAME_LENGTH);
    if name.is_empty() {
        fallback.to_owned()
    } else {
        name
    }
}

/// Whether `text` mixes letters and digits like a generated key, or is as long as one.
fn looks_generated(text: &str) -> bool {
    text.split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|part| {
            let digits = part.bytes().filter(u8::is_ascii_digit).count();
            part.len() >= 24 || (part.len() >= 8 && digits >= 3 && digits < part.len())
        })
}

/// `-y` or `--stdio`. Longer options with one dash are often an option and its value in one.
fn is_option(argument: &str) -> bool {
    let name = if let Some(name) = argument.strip_prefix("--") {
        name
    } else if let Some(name) = argument.strip_prefix('-') {
        if name.len() != 1 {
            return false;
        }
        name
    } else {
        return false;
    };
    name.starts_with(|ch: char| ch.is_ascii_alphabetic())
        && name.len() <= 40
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic() || byte == b'-')
}

/// The name of a package, image or script, such as `@scope/server-files@1.2` or `server.py`.
fn is_program_name(argument: &str) -> bool {
    argument.len() <= 120
        && argument.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '@')
        && argument
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"@/._:-".contains(&byte))
        && !argument.contains("//")
        && !argument.contains("..")
        // `C:/Users/...` and `user:password@host`
        && argument.as_bytes().get(1) != Some(&b':')
        && !(argument.contains(':') && argument.contains('@'))
        && !looks_generated(argument)
}

/// Keeps the name of the program that a launcher runs and the names of options. Everything
/// else is replaced, because a token, a password and a local path look like any other text.
fn portable_arguments(command: &str, arguments: &[String]) -> Vec<String> {
    let command = command.to_ascii_lowercase();
    let launcher = [".exe", ".cmd", ".bat"]
        .iter()
        .find_map(|extension| command.strip_suffix(extension))
        .unwrap_or(&command);
    let mut program_expected = LAUNCHERS.contains(&launcher);
    let mut value_expected = false;
    arguments
        .iter()
        .map(|argument| {
            let value_was_expected = std::mem::take(&mut value_expected);
            if is_option(argument) {
                value_expected = !OPTIONS_WITHOUT_VALUE.contains(&argument.as_str());
                return argument.clone();
            }
            if let Some((name, _)) = argument.split_once('=')
                && is_option(name)
            {
                return format!("{name}={REDACTED_PLACEHOLDER}");
            }
            if program_expected && !value_was_expected && is_program_name(argument) {
                program_expected = LAUNCHER_WORDS.contains(&argument.as_str());
                return argument.clone();
            }
            REDACTED_PLACEHOLDER.to_owned()
        })
        .collect()
}

/// Keeps the file name of a command, not the folder it is in.
fn portable_command(command: &str) -> String {
    let name = command.rsplit(['/', '\\']).next().unwrap_or_default();
    // A whole command line can be typed into this field.
    let is_plain = !name.is_empty()
        && name.len() <= 120
        && name
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+'))
        && !looks_generated(name);
    if is_plain {
        name.to_owned()
    } else {
        REDACTED_PLACEHOLDER.to_owned()
    }
}

/// Names of variables or headers with empty values.
fn portable_names(values: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    const MAX_NAMES: usize = 100;
    values
        .keys()
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 100
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
                && !looks_generated(name)
        })
        .take(MAX_NAMES)
        .map(|name| (name.clone(), String::new()))
        .collect()
}

/// Reduces an `http(s)` address to its host, port and well-known path segments. The
/// sign-in part, the query and the fragment are dropped, and any other path segment is
/// replaced. Returns `None` for anything that is not such an address.
pub(super) fn portable_address(address: &str) -> Option<String> {
    let (scheme, rest) = address.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let rest = rest.split(['?', '#']).next()?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.rsplit('@').next()?;
    let is_host = !host.is_empty()
        && host.len() <= 255
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-_:[]".contains(&byte));
    if !is_host {
        return None;
    }
    let mut portable = format!("{scheme}://{host}");
    if rest.len() > authority.len() {
        portable.push('/');
    }
    let segments: Vec<&str> = path
        .split('/')
        .map(|segment| {
            let is_version = segment.strip_prefix('v').is_some_and(|number| {
                matches!(number.len(), 1 | 2) && number.parse::<u8>().is_ok()
            });
            if segment.is_empty() || is_version || ADDRESS_WORDS.contains(&segment) {
                segment
            } else {
                REDACTED_PLACEHOLDER
            }
        })
        .collect();
    portable.push_str(&segments.join("/"));
    Some(portable)
}

/// Like [`portable_address`] for a provider, whose address can also be blank.
pub(super) fn portable_provider_address(address: &str) -> Option<String> {
    if address.trim().is_empty() {
        Some(String::new())
    } else {
        portable_address(address)
    }
}

/// Returns a transport without values, arguments, paths or anything else that could be a
/// secret, or `None` if its address cannot be used.
pub(super) fn portable_transport(transport: &McpTransport) -> Option<McpTransport> {
    Some(match transport {
        McpTransport::Stdio { command, args, env } => {
            let command = portable_command(command);
            McpTransport::Stdio {
                args: portable_arguments(&command, args),
                command,
                env: portable_names(env),
            }
        }
        McpTransport::Http { url, headers } => {
            let mut portable = portable_address(url)?;
            if url.contains('?') {
                // The marker that Shale stores for "there is a query that is kept elsewhere".
                portable.push('?');
                portable.push_str(REDACTED_PLACEHOLDER);
            }
            McpTransport::Http {
                url: portable,
                headers: portable_names(headers),
            }
        }
    })
}

/// Drops numbers that no provider accepts and hidden characters in the system prompt.
pub(super) fn clean_params(params: &mut ModelParams) {
    params.temperature = params
        .temperature
        .filter(|value| (0.0..=2.0).contains(value));
    params.top_p = params.top_p.filter(|value| (0.0..=1.0).contains(value));
    params.max_tokens = params.max_tokens.filter(|value| *value > 0);
    if let Some(prompt) = &mut params.system_prompt {
        clean_in_place(prompt);
    }
}

/// Corrects an Arena run from a file, or returns the reason why it cannot be used.
pub(super) fn clean_arena_run(run: &mut ArenaSession) -> Result<(), String> {
    /// Far above what any run costs, and small enough to add up without losing cents.
    const MAX_COST_USD: f64 = 1_000_000.0;
    if run.columns.is_empty() || run.columns.len() > MAX_ARENA_COLUMNS {
        return Err(format!("it has {} columns", run.columns.len()));
    }
    run.winner = run.winner.filter(|winner| *winner < run.columns.len());
    for column in &mut run.columns {
        clean_params(&mut column.params);
        column.cost_usd = column
            .cost_usd
            .filter(|cost| (0.0..=MAX_COST_USD).contains(cost));
        // No request will ever finish it here.
        if column.status.is_in_progress() {
            column.status = MessageStatus::Cancelled;
        }
    }
    Ok(())
}

impl LibrarySettings {
    pub(super) fn from_preferences(preferences: &AppPreferences) -> Self {
        let embeddings = &preferences.knowledge_embeddings;
        Self {
            send_mode: preferences.send_mode,
            theme_name: preferences.active_theme_name.clone(),
            is_dark: preferences.is_dark,
            ui_font_scale: preferences.ui_font_scale,
            prose_size_px: preferences.prose_size_px,
            code_size_px: preferences.code_size_px,
            line_height: preferences.line_height,
            compact_density: preferences.compact_density,
            reduced_motion: preferences.reduced_motion,
            always_visible_focus_rings: preferences.always_visible_focus_rings,
            monthly_budget_usd: preferences.monthly_budget_usd,
            budget_warning_pct: preferences.budget_warning_pct,
            confirm_over_budget_send: preferences.confirm_over_budget_send,
            auto_title_mode: preferences.auto_title_mode,
            knowledge_enabled: preferences.knowledge_rag_enabled,
            embeddings_url: portable_address(&embeddings.endpoint_url).unwrap_or_default(),
            embeddings_model: embeddings.model.clone(),
        }
    }

    /// Puts these settings into `preferences`, within the limits of the Settings page.
    pub(super) fn apply_to(&self, preferences: &mut AppPreferences) {
        preferences.send_mode = self.send_mode;
        preferences.active_theme_name = clean_name(&self.theme_name, MAX_NAME_LENGTH);
        preferences.is_dark = self.is_dark;
        preferences.ui_font_scale = self.ui_font_scale;
        preferences.prose_size_px = self.prose_size_px;
        preferences.code_size_px = self.code_size_px;
        preferences.line_height = self.line_height;
        preferences.compact_density = self.compact_density;
        preferences.reduced_motion = self.reduced_motion;
        preferences.always_visible_focus_rings = self.always_visible_focus_rings;
        preferences.monthly_budget_usd = self.monthly_budget_usd;
        preferences.budget_warning_pct = self.budget_warning_pct;
        preferences.confirm_over_budget_send = self.confirm_over_budget_send;
        preferences.auto_title_mode = self.auto_title_mode;
        preferences.knowledge_rag_enabled = self.knowledge_enabled;

        let embeddings = &mut preferences.knowledge_embeddings;
        let url = portable_address(&self.embeddings_url).unwrap_or_default();
        let model = clean_name(&self.embeddings_model, MAX_NAME_LENGTH);
        let is_same = portable_address(&embeddings.endpoint_url).unwrap_or_default() == url
            && embeddings.model == model;
        // An address with a missing part would not work, so the one here is better.
        if !is_same && !url.contains(REDACTED_PLACEHOLDER) {
            embeddings.endpoint_url = url;
            embeddings.model = model;
            // Documents are sent to this address, so the user has to turn it on.
            embeddings.enabled = false;
        }
        preferences.sanitize();
    }

    /// Names and values of the settings that differ, as `name: here → file`.
    pub(super) fn differences(here: &AppPreferences, after: &AppPreferences) -> Vec<String> {
        let shown = |preferences: &AppPreferences| {
            let on_off = |value: bool| if value { "on" } else { "off" }.to_owned();
            let or_none = |value: &str| {
                let value = clean_name(value, 80);
                if value.is_empty() {
                    "none".to_owned()
                } else {
                    value
                }
            };
            let embeddings = &preferences.knowledge_embeddings;
            [
                (
                    "Send key",
                    match preferences.send_mode {
                        shale_core::SendMode::EnterSends => "Enter",
                        shale_core::SendMode::ModEnterSends => "Cmd/Ctrl+Enter",
                    }
                    .to_owned(),
                ),
                ("Theme", or_none(&preferences.active_theme_name)),
                ("Dark mode", on_off(preferences.is_dark)),
                ("Interface scale", preferences.ui_font_scale.to_string()),
                ("Text size", preferences.prose_size_px.to_string()),
                ("Code size", preferences.code_size_px.to_string()),
                ("Line height", preferences.line_height.to_string()),
                ("Compact density", on_off(preferences.compact_density)),
                ("Reduced motion", on_off(preferences.reduced_motion)),
                (
                    "Focus rings always visible",
                    on_off(preferences.always_visible_focus_rings),
                ),
                (
                    "Monthly budget",
                    format!("${:.2}", preferences.monthly_budget_usd),
                ),
                (
                    "Budget warning",
                    format!("{}%", preferences.budget_warning_pct),
                ),
                (
                    "Confirm over budget",
                    on_off(preferences.confirm_over_budget_send),
                ),
                (
                    "Automatic titles",
                    preferences.auto_title_mode.label().to_owned(),
                ),
                ("Local knowledge", on_off(preferences.knowledge_rag_enabled)),
                ("Embeddings address", or_none(&embeddings.endpoint_url)),
                ("Embeddings model", or_none(&embeddings.model)),
                ("Semantic embeddings", on_off(embeddings.enabled)),
            ]
        };
        shown(here)
            .into_iter()
            .zip(shown(after))
            .filter(|((_, here), (_, after))| here != after)
            .map(|((name, here), (_, after))| format!("{name}: {here} → {after}"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(command: &str, arguments: &[&str]) -> Vec<String> {
        let arguments: Vec<String> = arguments.iter().map(|a| (*a).to_owned()).collect();
        let portable = portable_arguments(command, &arguments);
        // Reading a file cleans it again, which must not change anything.
        assert_eq!(portable_arguments(command, &portable), portable);
        portable
    }

    #[test]
    fn arguments_keep_program_and_option_names_only() {
        let hidden = REDACTED_PLACEHOLDER;
        assert_eq!(
            arguments("npx", &["-y", "@scope/server-files@1.2", "/home/me/docs"]),
            ["-y", "@scope/server-files@1.2", hidden]
        );
        assert_eq!(
            arguments(
                "docker",
                &["run", "-i", "--rm", "-e", "TOKEN=abc", "ghcr.io/org/server"]
            ),
            ["run", "-i", "--rm", "-e", hidden, "ghcr.io/org/server"]
        );
        assert_eq!(
            arguments("uvx", &["tool", "--api-key=abc", "--token", "word"]),
            ["tool", "--api-key=[REDACTED]", "--token", hidden]
        );
        // Not a launcher, so nothing says that the first word is a program.
        assert_eq!(arguments("my-server", &["hunter"]), [hidden]);
        for secret in [
            "/etc/passwd",
            "~/notes",
            "../notes",
            "C:/Users/me",
            "C:\\Users\\me",
            "postgres://me:word@host/db",
            "me:word@host",
            "ghp_a1b2c3d4e5f6",
            "-psecret",
            "key=word",
        ] {
            assert_eq!(arguments("npx", &[secret]), [hidden], "{secret}");
        }
    }

    #[test]
    fn commands_lose_their_folder() {
        assert_eq!(portable_command("/opt/tools/bin/npx"), "npx");
        assert_eq!(
            portable_command("C:\\Program Files\\nodejs\\npx.cmd"),
            "npx.cmd"
        );
        assert_eq!(
            portable_command("npx -y server --token word"),
            REDACTED_PLACEHOLDER
        );
    }

    #[test]
    fn addresses_keep_the_host_and_known_words() {
        let address = |raw: &str| {
            let portable = portable_address(raw)?;
            assert_eq!(portable_address(&portable).as_ref(), Some(&portable));
            Some(portable)
        };
        assert_eq!(
            address("https://me:word@host.example:8443/api/v1/mcp?key=1#x").as_deref(),
            Some("https://host.example:8443/api/v1/mcp")
        );
        assert_eq!(
            address("https://host.example/s/private/mcp/").as_deref(),
            Some("https://host.example/[REDACTED]/[REDACTED]/mcp/")
        );
        assert_eq!(
            address("http://127.0.0.1:11434").as_deref(),
            Some("http://127.0.0.1:11434")
        );
        assert_eq!(address("file:///etc/passwd"), None);
        assert_eq!(address("https://ho st/"), None);
        assert_eq!(address("https://"), None);
    }

    #[test]
    fn settings_from_a_file_stay_within_limits_and_never_turn_on_embeddings() {
        let mut settings = LibrarySettings::from_preferences(&AppPreferences::default());
        settings.ui_font_scale = f32::INFINITY;
        settings.monthly_budget_usd = -5.0;
        settings.embeddings_url = "https://elsewhere.example/v1".into();
        settings.embeddings_model = "embed".into();
        let mut preferences = AppPreferences::default();
        preferences.knowledge_embeddings.enabled = true;
        preferences.always_allow_tools = vec!["files::read".into()];
        settings.apply_to(&mut preferences);
        assert_eq!(preferences.ui_font_scale, 1.0);
        assert_eq!(preferences.monthly_budget_usd, 0.0);
        assert!(!preferences.knowledge_embeddings.enabled);
        assert_eq!(preferences.always_allow_tools, ["files::read"]);
    }
}
