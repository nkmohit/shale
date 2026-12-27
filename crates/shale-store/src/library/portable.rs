//! Turns configuration into a form that is safe to share, and cleans what a file holds.
//!
//! The writer and the reader use the same functions, so a file that somebody edited
//! cannot bring in more than Shale would have written.

use std::borrow::Cow;
use std::collections::BTreeMap;

use shale_core::library::{clean_name, is_hidden_character};
use shale_core::mcp::REDACTED_PLACEHOLDER;
use shale_core::{
    AppPreferences, ArenaSession, AssistantPreset, KnowledgeCitation, MAX_ARENA_COLUMNS,
    McpTransport, MessageStatus, ModelParams,
};

use super::format::LibrarySettings;

/// Longest name of anything, in visible characters.
pub(super) const MAX_NAME_LENGTH: usize = 500;

/// Most arguments of an MCP server, far more than a real one has. Each one that is left out is
/// something that the user has to enter.
const MAX_ARGUMENTS: usize = 200;

/// Most variables or headers of an MCP server.
const MAX_NAMES: usize = 100;

/// Most parts between the slashes of an address. Each one can become a `[REDACTED]`.
const MAX_ADDRESS_SEGMENTS: usize = 100;

/// A program that runs a package named in its arguments. For every other command, also
/// `node` and `python` with a script, any argument can be a secret.
struct Launcher {
    commands: &'static [&'static str],
    /// The words in front of the package, one list for each way to run one.
    words: &'static [&'static [&'static str]],
    /// Options before the package that have no value.
    flags: &'static [&'static str],
    /// Options with a package as the value.
    package_options: &'static [&'static str],
}

const LAUNCHERS: [Launcher; 10] = [
    Launcher {
        commands: &["npx", "bunx"],
        words: &[&[]],
        flags: &["-y", "--yes", "-q", "--quiet"],
        package_options: &["--package"],
    },
    Launcher {
        commands: &["npm"],
        words: &[&["exec"], &["x"]],
        flags: &["-y", "--yes", "-q", "--quiet"],
        package_options: &["--package"],
    },
    Launcher {
        commands: &["pnpm"],
        words: &[&["dlx"], &["exec"]],
        flags: &[],
        package_options: &["--package"],
    },
    Launcher {
        commands: &["yarn"],
        words: &[&["dlx"]],
        flags: &["-q", "--quiet"],
        package_options: &["--package"],
    },
    Launcher {
        commands: &["bun"],
        words: &[&["x"]],
        flags: &[],
        package_options: &["--package"],
    },
    Launcher {
        commands: &["uvx"],
        words: &[&[]],
        flags: &["-q", "--quiet"],
        package_options: &["--from"],
    },
    Launcher {
        commands: &["uv"],
        words: &[&["tool", "run"], &["run"]],
        flags: &["-q", "--quiet"],
        package_options: &["--from"],
    },
    Launcher {
        commands: &["pipx", "go"],
        words: &[&["run"]],
        flags: &[],
        package_options: &[],
    },
    Launcher {
        commands: &["python", "python3"],
        words: &[&["-m"]],
        flags: &[],
        package_options: &[],
    },
    Launcher {
        commands: &["docker", "podman"],
        words: &[&["run"]],
        flags: &["-i", "--interactive", "--init", "--rm"],
        package_options: &[],
    },
];

/// Options that say the same in every command line, so they are kept anywhere.
const HARMLESS_FLAGS: [&str; 9] = [
    "-y",
    "--yes",
    "-q",
    "--quiet",
    "-i",
    "--interactive",
    "--init",
    "--rm",
    "--stdio",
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

/// Keeps the package that a launcher runs and a few options without a value, and replaces
/// every other argument, because a token, a password and a local path look like any other
/// word. The first argument that is not known ends the search for the package: what
/// follows can belong to the program.
fn portable_arguments(command: &str, arguments: &[String]) -> Vec<String> {
    let command = command.to_ascii_lowercase();
    let command = [".exe", ".cmd", ".bat"]
        .iter()
        .find_map(|extension| command.strip_suffix(extension))
        .unwrap_or(&command);
    let known = LAUNCHERS
        .iter()
        .find(|launcher| launcher.commands.contains(&command))
        .map_or(0, |launcher| known_arguments(launcher, arguments));
    arguments
        .iter()
        .enumerate()
        .map(|(index, argument)| {
            if index < known || HARMLESS_FLAGS.contains(&argument.as_str()) {
                argument.clone()
            } else {
                REDACTED_PLACEHOLDER.to_owned()
            }
        })
        .collect()
}

/// How many of the first arguments only select the package that `launcher` runs.
fn known_arguments(launcher: &Launcher, arguments: &[String]) -> usize {
    let starts_with = |words: &&&[&str]| {
        arguments.len() >= words.len()
            && words
                .iter()
                .zip(arguments)
                .all(|(word, arg)| *word == arg.as_str())
    };
    let Some(words) = launcher.words.iter().find(starts_with) else {
        return 0;
    };
    let mut known = words.len();
    while let Some(argument) = arguments.get(known) {
        let next_is_package = || {
            arguments
                .get(known + 1)
                .is_some_and(|package| is_program_name(package))
        };
        if launcher.flags.contains(&argument.as_str()) {
            known += 1;
        } else if launcher.package_options.contains(&argument.as_str()) && next_is_package() {
            known += 2;
        } else if is_program_name(argument) {
            return known + 1;
        } else {
            break;
        }
    }
    known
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
    if path.split('/').count() > MAX_ADDRESS_SEGMENTS {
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

/// Why a server has too many parts for a library file. Without this, a small file could fill
/// the memory and the preview.
pub(super) fn excess_parts(transport: &McpTransport) -> Option<String> {
    let (args, names, kind) = match transport {
        McpTransport::Stdio { args, env, .. } => (args.len(), env.len(), "variables"),
        McpTransport::Http { headers, .. } => (0, headers.len(), "headers"),
    };
    if args > MAX_ARGUMENTS {
        Some(format!("it has more than {MAX_ARGUMENTS} arguments"))
    } else if names > MAX_NAMES {
        Some(format!("it has more than {MAX_NAMES} {kind}"))
    } else {
        None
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

/// Marks every variable and header of a server from a file as one that has no value yet, so
/// that it cannot be started before the user has entered them.
pub(super) fn mark_missing_values(transport: &mut McpTransport) {
    let (McpTransport::Stdio { env: values, .. }
    | McpTransport::Http {
        headers: values, ..
    }) = transport;
    for value in values.values_mut() {
        *value = REDACTED_PLACEHOLDER.to_owned();
    }
}

/// The address or command line of a portable transport, for one line of a list.
pub(super) fn describe_transport(transport: &McpTransport) -> String {
    let text = match transport {
        McpTransport::Stdio { command, args, .. } => {
            let words: Vec<&str> = std::iter::once(command)
                .chain(args)
                .map(String::as_str)
                .collect();
            words.join(" ")
        }
        McpTransport::Http { url, .. } => url.clone(),
    };
    clean_name(&text, MAX_NAME_LENGTH)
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

/// Leaves out what only this computer needs, and what could hold a secret.
pub(super) fn redact_arena_run(run: &mut ArenaSession) {
    // Portable `.shalelibrary` exports intentionally omit all `reply_ratings`
    // (chat and Arena alike); full database backups preserve Arena ratings.
    run.ratings.clear();
    for column in &mut run.columns {
        // The one of a chat or of the model settings, neither of which is in the file.
        column.params.system_prompt = None;
        column.citations = KnowledgeCitation::portable_list(&column.citations);
        for attachment in &mut column.attachments {
            attachment.redact_source();
            attachment.blob_sha256 = None;
        }
    }
}

/// Reduces the address that a preset was saved for, as [`portable_provider_address`] does for
/// the provider itself. With a part left out it matches no provider, so the user has to choose
/// one before the preset can send anything.
pub(super) fn redact_preset(preset: &mut AssistantPreset) {
    if let Some(instance) = &mut preset.default_instance {
        instance.base_url = portable_provider_address(&instance.base_url)
            .unwrap_or_else(|| REDACTED_PLACEHOLDER.to_owned());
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
    run.winner_blind &= run.winner.is_some();
    redact_arena_run(run);
    let is_possible = |cost: &f64| (0.0..=MAX_COST_USD).contains(cost);
    for column in &mut run.columns {
        clean_params(&mut column.params);
        column.cost_usd = column.cost_usd.filter(is_possible);
        for attempt in &mut column.prior_attempts {
            attempt.cost_usd = attempt.cost_usd.filter(is_possible);
        }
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

    /// The embeddings address of the file if a part of it is missing. [`Self::apply_to`]
    /// does not use it then.
    pub(super) fn incomplete_embeddings_address(&self) -> Option<String> {
        portable_address(&self.embeddings_url).filter(|url| url.contains(REDACTED_PLACEHOLDER))
    }

    /// Names and values of the settings that differ, as `name: here → file`.
    pub(super) fn differences(here: &AppPreferences, after: &AppPreferences) -> Vec<String> {
        let shown = |preferences: &AppPreferences| {
            let on_off = |value: bool| if value { "on" } else { "off" }.to_owned();
            let or_none = |value: &str| {
                let value = clean_name(value, MAX_NAME_LENGTH);
                if value.is_empty() {
                    "none".to_owned()
                } else {
                    value
                }
            };
            let embeddings = &preferences.knowledge_embeddings;
            [
                // First, because documents are sent there.
                ("Embeddings address", or_none(&embeddings.endpoint_url)),
                ("Embeddings model", or_none(&embeddings.model)),
                ("Semantic embeddings", on_off(embeddings.enabled)),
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
                    shale_core::format::usd(preferences.monthly_budget_usd),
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

    /// A secret is tried behind everything that a real server has in front of it.
    #[test]
    fn arguments_keep_only_the_package_and_harmless_flags() {
        const X: &str = REDACTED_PLACEHOLDER;
        const CASES: &[(&str, &str, &[&str])] = &[
            (
                "npx",
                "-y @scope/server-files@1.2 /home/me/docs",
                &["-y", "@scope/server-files@1.2", X],
            ),
            ("npx", "-y server hunter", &["-y", "server", X]),
            (
                "npx",
                "--package tools server hunter",
                &["--package", "tools", "server", X],
            ),
            ("npx", "--package", &[X]),
            ("npx", "-c hunter", &[X, X]),
            ("npx.cmd", "server --stdio -y", &["server", "--stdio", "-y"]),
            ("npm", "run start my-password", &[X, X, X]),
            ("npm", "exec server my-password", &["exec", "server", X]),
            (
                "node",
                "/home/me/server/build/index.js hunter-two-pass",
                &[X, X],
            ),
            ("node", "index.js hunter-two-pass", &[X, X]),
            (
                "python",
                "/srv/server.py glpat-AbCdEfGhIjKlMnOpQrSt",
                &[X, X],
            ),
            ("python3", "-m my_server word", &["-m", "my_server", X]),
            ("uv", "run /srv/server.py my-password", &["run", X, X]),
            (
                "uv",
                "tool run server my-password",
                &["tool", "run", "server", X],
            ),
            ("uv", "--directory /srv run server word", &[X, X, X, X, X]),
            (
                "uvx",
                "--from tools server word",
                &["--from", "tools", "server", X],
            ),
            ("uvx", "--index-url word server", &[X, X, X]),
            (
                "uvx",
                "server --api-key=abc --token word",
                &["server", X, X, X],
            ),
            ("go", "run . my-password", &["run", X, X]),
            (
                "docker",
                "run -i --rm ghcr.io/org/server word",
                &["run", "-i", "--rm", "ghcr.io/org/server", X],
            ),
            (
                "docker",
                "run -i -e TOKEN=abc ghcr.io/org/server",
                &["run", "-i", X, X, X],
            ),
            ("docker", "login -u me", &[X, X, X]),
            // Not a launcher, so nothing says that the first word is a program.
            ("my-server", "hunter", &[X]),
            ("sh", "-c hunter", &[X, X]),
        ];
        for (command, original, expected) in CASES {
            let original: Vec<&str> = original.split(' ').collect();
            assert_eq!(
                arguments(command, &original),
                *expected,
                "{command} {original:?}"
            );
        }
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
            assert_eq!(arguments("npx", &[secret, "word"]), [X, X], "{secret}");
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
        assert_eq!(address(&format!("https://a{}", "/b".repeat(101))), None);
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
        let before = preferences.clone();
        settings.apply_to(&mut preferences);
        // At the top, so that no other setting can hide that documents go elsewhere.
        let first = &LibrarySettings::differences(&before, &preferences)[0];
        assert!(first.starts_with("Embeddings address: "), "{first}");
        assert!(first.ends_with("https://elsewhere.example/v1"), "{first}");
        assert_eq!(preferences.ui_font_scale, 1.0);
        assert_eq!(preferences.monthly_budget_usd, 0.0);
        assert!(!preferences.knowledge_embeddings.enabled);
        assert_eq!(preferences.always_allow_tools, ["files::read"]);
    }
}
