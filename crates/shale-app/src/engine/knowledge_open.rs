//! Safe opening and revealing of cited local knowledge source files.
//!
//! Resolves each `(folder_id, relative_path)` against its registered knowledge
//! root using `shale_store`'s indexing containment and symlink checks, then
//! launches either a configured GUI editor (at the cited line when supported)
//! or the OS default handler. Paths are always passed as argv data — never
//! through a shell — and shell interpreters or terminal-only editors are
//! skipped in favor of the OS default handler.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use shale_core::NotificationLevel;
use shale_store::{KnowledgeSourceError, simplify_windows_path};

use super::EngineState;

/// Action requested for a validated local knowledge source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgeSourceAction<'a> {
    /// Open `path` in a configured GUI editor (at `line` when `line > 0`) or
    /// the OS default application.
    Open { path: &'a Path, line: usize },
    /// Reveal `path` (or open its containing directory) in the OS file manager.
    Reveal { path: &'a Path },
}

type SourceLauncher = dyn Fn(KnowledgeSourceAction<'_>) -> io::Result<()> + Send + Sync;

/// Opens or reveals validated knowledge source files. Defaults to the user's
/// GUI `$VISUAL`/`$EDITOR` (for text files) and the OS launcher (`open`,
/// `xdg-open`, `ShellExecuteW`).
#[derive(Clone)]
pub struct KnowledgeSourceOpener(Arc<SourceLauncher>);

impl KnowledgeSourceOpener {
    /// Uses `launcher` instead of invoking editors or OS handlers. Runs on a
    /// blocking thread.
    pub fn new(
        launcher: impl Fn(KnowledgeSourceAction<'_>) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(launcher))
    }

    pub(super) fn launch(&self, action: KnowledgeSourceAction<'_>) -> io::Result<()> {
        (self.0)(action)
    }
}

impl Default for KnowledgeSourceOpener {
    fn default() -> Self {
        Self::new(|action| match action {
            KnowledgeSourceAction::Open { path, line } => open_with_editor_or_system(path, line),
            KnowledgeSourceAction::Reveal { path } => reveal_in_file_manager(path),
        })
    }
}

impl std::fmt::Debug for KnowledgeSourceOpener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KnowledgeSourceOpener")
    }
}

/// Resolved command invocation passed straight to `Command::new` (no shell).
#[derive(Debug, Clone, PartialEq, Eq)]
struct EditorCommand {
    program: String,
    args: Vec<String>,
}

/// Resolves and opens a cited knowledge file, reporting any failure as an error
/// notification scoped to the issuing window.
pub(super) async fn handle_open_knowledge_source(
    state: &Arc<EngineState>,
    folder_id: String,
    relative_path: String,
    line: usize,
) {
    let store = Arc::clone(&state.store);
    let opener = state.config.knowledge_source_opener.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let canonical = store.resolve_knowledge_source_path(&folder_id, &relative_path)?;
        let display_path =
            PathBuf::from(simplify_windows_path(&canonical.to_string_lossy()).into_owned());
        opener
            .launch(KnowledgeSourceAction::Open {
                path: &display_path,
                line,
            })
            .map_err(|err| KnowledgeSourceError::Io(err.to_string()))
    })
    .await;

    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Could not open source",
                err.to_string(),
            );
        }
        Err(err) => {
            tracing::error!(error = %err, "open knowledge source task panicked");
            state.notify(
                NotificationLevel::Error,
                "Could not open source",
                "An internal error occurred while opening the cited file.",
            );
        }
    }
}

/// Resolves and reveals a cited knowledge file in the OS file manager,
/// reporting any failure as an error notification scoped to the issuing window.
pub(super) async fn handle_reveal_knowledge_source(
    state: &Arc<EngineState>,
    folder_id: String,
    relative_path: String,
) {
    let store = Arc::clone(&state.store);
    let opener = state.config.knowledge_source_opener.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let canonical = store.resolve_knowledge_source_path(&folder_id, &relative_path)?;
        let display_path =
            PathBuf::from(simplify_windows_path(&canonical.to_string_lossy()).into_owned());
        opener
            .launch(KnowledgeSourceAction::Reveal {
                path: &display_path,
            })
            .map_err(|err| KnowledgeSourceError::Io(err.to_string()))
    })
    .await;

    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Could not reveal source",
                err.to_string(),
            );
        }
        Err(err) => {
            tracing::error!(error = %err, "reveal knowledge source task panicked");
            state.notify(
                NotificationLevel::Error,
                "Could not reveal source",
                "An internal error occurred while revealing the cited file.",
            );
        }
    }
}

fn open_with_editor_or_system(path: &Path, line: usize) -> io::Result<()> {
    let candidates: Vec<String> = if should_prefer_system_handler(path) {
        Vec::new()
    } else {
        configured_editor_candidates()
    };
    open_with_candidates(path, line, &candidates, spawn_editor_command, |target| {
        open::that_detached(target)
    })
}

fn should_prefer_system_handler(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

fn configured_editor_candidates() -> Vec<String> {
    let mut candidates = Vec::new();
    for var in ["VISUAL", "EDITOR"] {
        if let Some(value) = std::env::var_os(var)
            && let Some(text) = value.to_str()
        {
            let trimmed = text.trim();
            if !trimmed.is_empty() && !candidates.iter().any(|existing| existing == trimmed) {
                candidates.push(trimmed.to_owned());
            }
        }
    }
    candidates
}

fn open_with_candidates(
    path: &Path,
    line: usize,
    editor_candidates: &[String],
    spawn_editor: impl Fn(&EditorCommand) -> io::Result<()>,
    open_system: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let path_str = path.to_string_lossy();
    for raw in editor_candidates {
        let Some(cmd) = build_editor_command(raw, &path_str, line) else {
            continue;
        };
        match spawn_editor(&cmd) {
            Ok(()) => return Ok(()),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "configured editor could not be launched; falling back"
                );
            }
        }
    }
    open_system(path)
}

fn spawn_editor_command(cmd: &EditorCommand) -> io::Result<()> {
    Command::new(&cmd.program)
        .args(&cmd.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

fn reveal_in_file_manager(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        if Command::new("/usr/bin/open")
            .arg("-R")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
        {
            return Ok(());
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "file has no parent directory"))?;
    open::that_detached(parent)
}

/// Splits an editor command string into argv words without invoking a shell.
fn split_command_words(raw: &str) -> Option<Vec<String>> {
    if raw.contains('\0') {
        return None;
    }
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if !cfg!(windows) && ch == '\\' {
                    let escaped = chars.next()?;
                    current.push(escaped);
                } else {
                    current.push(ch);
                }
            }
            Some(_) => return None,
            None => {
                if ch.is_whitespace() {
                    if in_word {
                        words.push(std::mem::take(&mut current));
                        in_word = false;
                    }
                } else if matches!(ch, '\'' | '"') {
                    in_word = true;
                    quote = Some(ch);
                } else if !cfg!(windows) && ch == '\\' {
                    let escaped = chars.next()?;
                    in_word = true;
                    current.push(escaped);
                } else {
                    in_word = true;
                    current.push(ch);
                }
            }
        }
    }

    if quote.is_some() {
        return None;
    }
    if in_word {
        words.push(current);
    }
    (!words.is_empty()).then_some(words)
}

fn is_disallowed_program(stem: &str) -> bool {
    matches!(
        stem,
        // Shell interpreters and command trampolines.
        "sh" | "bash"
            | "zsh"
            | "dash"
            | "fish"
            | "ksh"
            | "csh"
            | "tcsh"
            | "ash"
            | "cmd"
            | "powershell"
            | "pwsh"
            | "osascript"
            | "wscript"
            | "cscript"
            | "env"
            | "sudo"
            | "doas"
            | "xargs"
            | "python"
            | "python3"
            | "perl"
            | "ruby"
            | "node"
            // Terminal-only editors that cannot interact without a TTY.
            | "vi"
            | "vim"
            | "nvim"
            | "view"
            | "nano"
            | "emacs"
            | "pico"
            | "ed"
            | "ex"
            | "less"
            | "more"
            | "hx"
            | "helix"
            | "kak"
            | "micro"
            | "joe"
            | "ne"
            | "mcedit"
    )
}

/// Parses a `$VISUAL`/`$EDITOR` value (optionally with `{file}`/`{path}`/`{line}`
/// placeholders) into a safe direct `Command` invocation with no shell.
///
/// Returns `None` when the entry is empty, malformed, points to a shell
/// interpreter or batch wrapper (`.bat`/`.cmd`), or names a terminal-only editor.
fn build_editor_command(raw: &str, file_path: &str, line: usize) -> Option<EditorCommand> {
    let mut words = split_command_words(raw)?;
    let program = words.remove(0);
    // Never substitute placeholders into the executable path itself.
    if program.is_empty() || program.contains('{') {
        return None;
    }

    let file_name = Path::new(&program)
        .file_name()
        .and_then(|name| name.to_str())?
        .to_ascii_lowercase();
    // Skip Windows batch wrappers so `Command::new` never routes through `cmd.exe`.
    if file_name.ends_with(".cmd") || file_name.ends_with(".bat") {
        return None;
    }
    let stem = file_name.strip_suffix(".exe").unwrap_or(&file_name);
    if is_disallowed_program(stem) {
        return None;
    }
    if stem == "emacsclient"
        && words
            .iter()
            .any(|arg| matches!(arg.as_str(), "-t" | "--tty" | "-nw"))
    {
        return None;
    }

    let has_file_placeholder = words
        .iter()
        .any(|arg| arg.contains("{file}") || arg.contains("{path}"));
    let has_line_placeholder = words.iter().any(|arg| arg.contains("{line}"));
    if has_file_placeholder || has_line_placeholder {
        let line_text = line.max(1).to_string();
        let mut args: Vec<String> = words
            .into_iter()
            .map(|arg| expand_placeholders(&arg, file_path, &line_text))
            .collect();
        if !has_file_placeholder {
            args.push(file_path.to_owned());
        }
        return Some(EditorCommand { program, args });
    }

    let mut args = words;
    if line > 0 {
        match stem {
            "code" | "code-insiders" | "codium" | "vscodium" | "cursor" | "windsurf" | "trae" => {
                args.push("--goto".to_owned());
                args.push(format!("{file_path}:{line}"));
            }
            "zed" | "zed-preview" | "subl" | "sublime_text" | "fleet" | "atom" | "pulsar" => {
                args.push(format!("{file_path}:{line}"));
            }
            "kate" => {
                args.push("-l".to_owned());
                args.push(line.to_string());
                args.push(file_path.to_owned());
            }
            "gedit" | "gnome-text-editor" | "bbedit" | "mate" | "textmate" | "emacsclient" => {
                args.push(format!("+{line}"));
                args.push(file_path.to_owned());
            }
            "notepad++" => {
                args.push(format!("-n{line}"));
                args.push(file_path.to_owned());
            }
            "goland" | "idea" | "pycharm" | "clion" | "rustrover" | "webstorm" | "rider"
            | "phpstorm" | "rubymine" => {
                args.push("--line".to_owned());
                args.push(line.to_string());
                args.push(file_path.to_owned());
            }
            _ => args.push(file_path.to_owned()),
        }
    } else {
        args.push(file_path.to_owned());
    }

    Some(EditorCommand { program, args })
}

/// Expands `{file}`, `{path}`, and `{line}` in a single pass so literal
/// placeholder text inside `file_path` is never re-scanned.
fn expand_placeholders(template: &str, file_path: &str, line_text: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(pos) = rest.find('{') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        if let Some(tail) = after.strip_prefix("{file}") {
            out.push_str(file_path);
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("{path}") {
            out.push_str(file_path);
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("{line}") {
            out.push_str(line_text);
            rest = tail;
        } else {
            out.push('{');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Mutex;
    use std::time::Duration;

    use shale_core::{AppCommand, NoticeScope, WindowId};

    use super::super::dispatch::dispatch_command;
    use super::super::tests::test_engine_state_with_config;
    use super::super::{EngineConfig, WindowCommand};
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum RecordedAction {
        Open { path: PathBuf, line: usize },
        Reveal { path: PathBuf },
    }

    fn recording_opener() -> (KnowledgeSourceOpener, Arc<Mutex<Vec<RecordedAction>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        let opener = KnowledgeSourceOpener::new(move |action| {
            let entry = match action {
                KnowledgeSourceAction::Open { path, line } => RecordedAction::Open {
                    path: path.to_path_buf(),
                    line,
                },
                KnowledgeSourceAction::Reveal { path } => RecordedAction::Reveal {
                    path: path.to_path_buf(),
                },
            };
            recorded.lock().expect("calls lock").push(entry);
            Ok(())
        });
        (opener, calls)
    }

    async fn next_notice(
        notices: &mut tokio::sync::mpsc::Receiver<shale_core::Notice>,
    ) -> shale_core::Notice {
        tokio::time::timeout(Duration::from_secs(5), notices.recv())
            .await
            .expect("notice timed out")
            .expect("notice channel open")
    }

    #[test]
    fn builds_gui_editor_line_flags_and_handles_zero_line() {
        let file = "/tmp/docs/guide.md";
        assert_eq!(
            build_editor_command("code --reuse-window", file, 42),
            Some(EditorCommand {
                program: "code".into(),
                args: vec![
                    "--reuse-window".into(),
                    "--goto".into(),
                    format!("{file}:42")
                ],
            })
        );
        assert_eq!(
            build_editor_command("code", file, 0),
            Some(EditorCommand {
                program: "code".into(),
                args: vec![file.into()],
            })
        );
        assert_eq!(
            build_editor_command("zed", file, 7),
            Some(EditorCommand {
                program: "zed".into(),
                args: vec![format!("{file}:7")],
            })
        );
        assert_eq!(
            build_editor_command("kate", file, 12),
            Some(EditorCommand {
                program: "kate".into(),
                args: vec!["-l".into(), "12".into(), file.into()],
            })
        );
        assert_eq!(
            build_editor_command("gedit", file, 9),
            Some(EditorCommand {
                program: "gedit".into(),
                args: vec!["+9".into(), file.into()],
            })
        );
        assert_eq!(
            build_editor_command("idea", file, 15),
            Some(EditorCommand {
                program: "idea".into(),
                args: vec!["--line".into(), "15".into(), file.into()],
            })
        );
        assert_eq!(
            build_editor_command("notepad++", file, 5),
            Some(EditorCommand {
                program: "notepad++".into(),
                args: vec!["-n5".into(), file.into()],
            })
        );
        assert_eq!(
            build_editor_command(
                "\"/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code\"",
                file,
                3
            ),
            Some(EditorCommand {
                program: "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code"
                    .into(),
                args: vec!["--goto".into(), format!("{file}:3")],
            })
        );
    }

    #[test]
    fn template_substitution_keeps_shell_metacharacters_literal_in_argv() {
        let nasty = "/tmp/docs/a; rm -rf / && $(id) `uname`.md";
        let cmd = build_editor_command("my-editor --open {file}:{line}", nasty, 42)
            .expect("custom template should parse");
        assert_eq!(cmd.program, "my-editor");
        assert_eq!(cmd.args, vec!["--open", &format!("{nasty}:42")]);

        // Template specifying `{line}` without `{file}` still passes the file as its own arg.
        let cmd = build_editor_command("my-editor --line={line}", nasty, 8)
            .expect("line-only template should parse");
        assert_eq!(cmd.args, vec!["--line=8", nasty]);
    }

    #[test]
    fn template_substitution_does_not_corrupt_literal_placeholders_in_filename() {
        let with_line = "/tmp/docs/report-{line}.md";
        let cmd = build_editor_command("my-editor --open {file}:{line}", with_line, 42)
            .expect("template should parse");
        assert_eq!(cmd.args, vec!["--open", &format!("{with_line}:42")]);

        let with_path_and_line = "/tmp/docs/{path}-{line}-{file}.md";
        let cmd = build_editor_command(
            "my-editor --file={file} --line={line}",
            with_path_and_line,
            7,
        )
        .expect("template should parse");
        assert_eq!(
            cmd.args,
            vec![
                format!("--file={with_path_and_line}"),
                "--line=7".to_owned()
            ]
        );

        let cmd = build_editor_command("my-editor {path} {line}", with_path_and_line, 9)
            .expect("path template should parse");
        assert_eq!(cmd.args, vec![with_path_and_line, "9"]);
    }

    #[test]
    fn rejects_shells_batch_wrappers_terminal_editors_and_bad_templates() {
        for raw in [
            "",
            "   ",
            "\"unterminated",
            "sh -c 'open {file}'",
            "bash -lc {file}",
            "zsh",
            "cmd /c start {file}",
            "powershell -Command {file}",
            "pwsh",
            "env code",
            "python3 script.py {file}",
            "code.cmd --goto {file}:{line}",
            "editor.bat {file}",
            "{file} --line {line}",
            "vi",
            "vim",
            "nvim",
            "nano",
            "emacs",
            "hx",
            "helix",
            "less",
            "emacsclient -t",
            "emacsclient --tty",
            "emacsclient -nw",
            "code\0bad",
        ] {
            assert_eq!(
                build_editor_command(raw, "/tmp/a.md", 10),
                None,
                "expected `{raw}` to be refused or skipped"
            );
        }
    }

    #[test]
    fn falls_back_to_system_opener_when_editor_skipped_or_fails() {
        let file = Path::new("/tmp/docs/guide.md");
        let spawned = RefCell::new(Vec::new());
        let opened_system = RefCell::new(Vec::new());

        // Terminal editor skipped, failing GUI editor falls back to system handler.
        open_with_candidates(
            file,
            42,
            &["vim".to_owned(), "missing-code".to_owned()],
            |cmd| {
                spawned.borrow_mut().push(cmd.clone());
                Err(io::Error::new(io::ErrorKind::NotFound, "not found"))
            },
            |target| {
                opened_system.borrow_mut().push(target.to_path_buf());
                Ok(())
            },
        )
        .expect("fallback succeeds");
        assert_eq!(spawned.borrow().len(), 1);
        assert_eq!(spawned.borrow()[0].program, "missing-code");
        assert_eq!(*opened_system.borrow(), vec![file.to_path_buf()]);

        // First working editor stops before calling system handler.
        spawned.borrow_mut().clear();
        opened_system.borrow_mut().clear();
        open_with_candidates(
            file,
            42,
            &["code".to_owned(), "zed".to_owned()],
            |cmd| {
                spawned.borrow_mut().push(cmd.clone());
                Ok(())
            },
            |target| {
                opened_system.borrow_mut().push(target.to_path_buf());
                Ok(())
            },
        )
        .expect("editor succeeds");
        assert_eq!(spawned.borrow().len(), 1);
        assert_eq!(spawned.borrow()[0].program, "code");
        assert!(opened_system.borrow().is_empty());

        // PDFs prefer system handler over editors.
        assert!(should_prefer_system_handler(Path::new("/tmp/paper.PDF")));
        assert!(!should_prefer_system_handler(Path::new("/tmp/guide.md")));
    }

    #[tokio::test]
    async fn engine_opens_and_reveals_valid_source_file_inside_registered_folder() {
        let (opener, calls) = recording_opener();
        let config = EngineConfig {
            knowledge_source_opener: opener,
            ..EngineConfig::default()
        };
        let (state, _events, mut notices) = test_engine_state_with_config(config);
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("docs")).expect("mkdir");
        let target = dir.path().join("docs/guide.md");
        std::fs::write(&target, "hello\nworld\n").expect("write");
        let canonical = PathBuf::from(
            simplify_windows_path(
                &std::fs::canonicalize(&target)
                    .expect("canonical")
                    .to_string_lossy(),
            )
            .into_owned(),
        );
        let folder = state
            .store
            .add_knowledge_folder("docs", dir.path())
            .expect("add folder");

        dispatch_command(
            &state,
            WindowCommand {
                window_id: Some(WindowId::new()),
                command: AppCommand::OpenKnowledgeSource {
                    folder_id: folder.id.clone(),
                    relative_path: "docs/guide.md".into(),
                    line: 42,
                },
            },
        );
        dispatch_command(
            &state,
            WindowCommand {
                window_id: Some(WindowId::new()),
                command: AppCommand::RevealKnowledgeSource {
                    folder_id: folder.id,
                    relative_path: "docs/guide.md".into(),
                },
            },
        );

        tokio::time::timeout(Duration::from_secs(5), async {
            while calls.lock().expect("lock").len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("opener called twice");
        let recorded = calls.lock().expect("lock").clone();
        assert!(recorded.contains(&RecordedAction::Open {
            path: canonical.clone(),
            line: 42,
        }));
        assert!(recorded.contains(&RecordedAction::Reveal { path: canonical }));
        assert!(notices.try_recv().is_err(), "no error notice expected");
    }

    #[tokio::test]
    async fn engine_rejects_traversal_missing_removed_and_directory_paths() {
        let (opener, calls) = recording_opener();
        let config = EngineConfig {
            knowledge_source_opener: opener,
            ..EngineConfig::default()
        };
        let (state, _events, mut notices) = test_engine_state_with_config(config);
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("docs")).expect("mkdir");
        let outside = tempfile::tempdir().expect("outside tempdir");
        std::fs::write(outside.path().join("secret.txt"), "nope").expect("write outside");
        let folder = state
            .store
            .add_knowledge_folder("docs", dir.path())
            .expect("add folder");
        let asking = WindowId::new();

        for (folder_id, rel, expected_fragment) in [
            (folder.id.as_str(), "../secret.txt", "invalid"),
            (folder.id.as_str(), "docs/../../secret.txt", "invalid"),
            (folder.id.as_str(), "/etc/passwd", "invalid"),
            (folder.id.as_str(), r"..\secret.txt", "invalid"),
            (folder.id.as_str(), "C:/Windows/win.ini", "invalid"),
            (folder.id.as_str(), "docs/a\0b.md", "invalid"),
            (folder.id.as_str(), "docs/missing.md", "could not be found"),
            (folder.id.as_str(), "docs", "not a regular file"),
            ("missing-folder", "docs/guide.md", "no longer registered"),
        ] {
            dispatch_command(
                &state,
                WindowCommand {
                    window_id: Some(asking),
                    command: AppCommand::OpenKnowledgeSource {
                        folder_id: folder_id.into(),
                        relative_path: rel.into(),
                        line: 1,
                    },
                },
            );
            let notice = next_notice(&mut notices).await;
            assert_eq!(notice.level, NotificationLevel::Error);
            assert_eq!(notice.scope, NoticeScope::Window(asking));
            assert!(
                notice.message.contains(expected_fragment),
                "for `{rel}`, expected `{expected_fragment}` in `{}`",
                notice.message
            );
        }

        // Removing the registered root directory reports missing cleanly.
        let gone_dir = tempfile::tempdir().expect("gone tempdir");
        let gone_folder = state
            .store
            .add_knowledge_folder("gone", gone_dir.path())
            .expect("add gone folder");
        drop(gone_dir);
        dispatch_command(
            &state,
            WindowCommand {
                window_id: Some(asking),
                command: AppCommand::RevealKnowledgeSource {
                    folder_id: gone_folder.id,
                    relative_path: "guide.md".into(),
                },
            },
        );
        let notice = next_notice(&mut notices).await;
        assert_eq!(notice.level, NotificationLevel::Error);
        assert_eq!(notice.scope, NoticeScope::Window(asking));
        assert!(notice.message.contains("could not be found"));
        assert!(calls.lock().expect("lock").is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn engine_rejects_symlink_escapes_and_internal_symlinks() {
        use std::os::unix::fs::symlink;

        let (opener, calls) = recording_opener();
        let config = EngineConfig {
            knowledge_source_opener: opener,
            ..EngineConfig::default()
        };
        let (state, _events, mut notices) = test_engine_state_with_config(config);
        let root = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        let real_inside = root.path().join("real.md");
        let secret_outside = outside.path().join("secret.md");
        std::fs::write(&real_inside, "inside").expect("write inside");
        std::fs::write(&secret_outside, "secret").expect("write outside");
        symlink(&secret_outside, root.path().join("escape_file.md")).expect("link file");
        symlink(outside.path(), root.path().join("escape_dir")).expect("link dir");
        symlink(
            outside.path().join("nonexistent.md"),
            root.path().join("dangling.md"),
        )
        .expect("dangling link");
        symlink(&real_inside, root.path().join("inside_link.md")).expect("inside link");

        let folder = state
            .store
            .add_knowledge_folder("docs", root.path())
            .expect("add folder");
        let asking = WindowId::new();

        for rel in [
            "escape_file.md",
            "escape_dir/secret.md",
            "dangling.md",
            "inside_link.md",
        ] {
            dispatch_command(
                &state,
                WindowCommand {
                    window_id: Some(asking),
                    command: AppCommand::OpenKnowledgeSource {
                        folder_id: folder.id.clone(),
                        relative_path: rel.into(),
                        line: 1,
                    },
                },
            );
            let notice = next_notice(&mut notices).await;
            assert_eq!(notice.level, NotificationLevel::Error);
            assert!(
                notice.message.contains("symbolic link"),
                "for `{rel}`, expected symlink refusal in `{}`",
                notice.message
            );
        }
        assert!(calls.lock().expect("lock").is_empty());
    }
}
