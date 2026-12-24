//! Safe file names for saved artifacts.

use crate::diff::ArtifactKind;
use crate::filename::{is_portable_filename_char, portable_file_name, trim_file_name};

/// Extensions a saved artifact may keep, in lowercase: text that desktop systems open in an
/// editor or viewer, not run. Any other extension gets `.txt` appended, because the list of
/// extensions that some system runs or resolves (`.bat`, `.hta`, `.url`, `.desktop`,
/// `.command`, and many more) is open-ended.
const PASSIVE_EXTENSIONS: &[&str] = &[
    "adoc",
    "astro",
    "bib",
    "c",
    "cc",
    "cfg",
    "clj",
    "cmake",
    "conf",
    "cpp",
    "cs",
    "css",
    "csv",
    "cxx",
    "dart",
    "diff",
    "ex",
    "exs",
    "example",
    "fs",
    "glsl",
    "go",
    "gql",
    "gradle",
    "graphql",
    "h",
    "hcl",
    "hh",
    "hpp",
    "hrl",
    "hs",
    "hxx",
    "ini",
    "ipynb",
    "java",
    "json",
    "json5",
    "jsonc",
    "jsonl",
    "jsx",
    "kt",
    "kts",
    "less",
    "lock",
    "log",
    "m",
    "markdown",
    "md",
    "mdx",
    "mermaid",
    "metal",
    "ml",
    "mli",
    "mm",
    "mmd",
    "nim",
    "nix",
    "patch",
    "properties",
    "proto",
    "r",
    "rs",
    "rst",
    "sass",
    "scala",
    "scss",
    "sol",
    "sql",
    "sv",
    "svelte",
    "swift",
    "tex",
    "tf",
    "tfvars",
    "toml",
    "ts",
    "tsv",
    "tsx",
    "txt",
    "typ",
    "v",
    "vert",
    "vhd",
    "vue",
    "wgsl",
    "xml",
    "yaml",
    "yml",
    "zig",
];

/// Extensions of common source and web formats that some systems do run or render on a
/// double-click (`.js` and `.py` on Windows, for example). Saving such code is ordinary use, so
/// they are kept, except in a name such as `Invoice.pdf.js`: see [`SOURCE_NAME_PARTS`].
const ACTIVE_SOURCE_EXTENSIONS: &[&str] = &[
    "bash", "cjs", "fish", "htm", "html", "js", "lua", "mjs", "php", "pl", "py", "rb", "sh", "svg",
    "zsh",
];

/// What may stand between the name and an active extension, besides numbers: `app.test.js`.
/// Anything else could pose as the real extension where the system hides the last one, as
/// Windows does by default, and a list of extensions to refuse would never be complete.
const SOURCE_NAME_PARTS: &[&str] = &[
    "bundle", "client", "config", "dev", "e2e", "esm", "global", "min", "mock", "module", "prod",
    "server", "setup", "spec", "stories", "test", "umd", "worker",
];

/// Derives a safe, path-traversal-free filename for saving an artifact to disk.
///
/// The model chooses `raw`, so extensions that are not known to be text or source code get
/// `.txt` appended. Script and web extensions such as `.js`, which some systems do run, are kept
/// only where no other extension comes before them. Applying this function to its own result
/// changes nothing.
///
/// The result is valid on every desktop OS: letters of every script are kept, Windows
/// device names such as `con.py` are renamed, and overlong names are shortened.
#[must_use]
pub fn sanitize_artifact_filename(raw: &str, language: Option<&str>, kind: ArtifactKind) -> String {
    // The name is already shortened when its extension is checked, because shortening can turn
    // `.pdfxxxx.js` into `.pdf.js`. An added `.txt` can make it too long again.
    portable_file_name(&neutralize_extension(&clean_artifact_filename(
        raw, language, kind,
    )))
}

/// Reduces `raw` to a file name without a path, with a default extension if it has none.
pub(super) fn clean_artifact_filename(
    raw: &str,
    language: Option<&str>,
    kind: ArtifactKind,
) -> String {
    // Take only the basename after any '/' or '\' separator.
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();

    let mut clean = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_whitespace() {
            clean.push('-');
        } else if ch.is_ascii_alphanumeric()
            || matches!(ch, '.' | '-' | '_')
            || (!ch.is_ascii() && is_portable_filename_char(ch))
        {
            clean.push(ch);
        }
    }

    let trimmed = trim_file_name(&clean);
    if !trimmed.is_empty() && trimmed.contains('.') {
        return portable_file_name(trimmed);
    }

    let stem = if trimmed.is_empty() {
        "artifact"
    } else {
        trimmed
    };
    let ext = default_extension(language, kind);
    portable_file_name(&format!("{stem}.{ext}"))
}

/// Appends `.txt` to `name` unless its last extension is safe to keep.
pub(super) fn neutralize_extension(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    let mut parts = lower.split('.').skip(1).collect::<Vec<_>>();
    let extension = parts.pop().unwrap_or_default();
    let is_source_name = || {
        parts.iter().all(|part| {
            SOURCE_NAME_PARTS.contains(part) || part.bytes().all(|byte| byte.is_ascii_digit())
        })
    };
    if PASSIVE_EXTENSIONS.contains(&extension)
        || (ACTIVE_SOURCE_EXTENSIONS.contains(&extension) && is_source_name())
    {
        name.to_owned()
    } else {
        format!("{name}.txt")
    }
}

pub(super) fn default_extension(language: Option<&str>, kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Html => return "html",
        ArtifactKind::Svg => return "svg",
        ArtifactKind::Mermaid => return "mmd",
        ArtifactKind::Diff => return "diff",
        ArtifactKind::Code => {}
    }
    match language.map(str::to_ascii_lowercase).as_deref() {
        Some("rs" | "rust") => "rs",
        Some("ts" | "typescript") => "ts",
        Some("tsx") => "tsx",
        Some("js" | "javascript") => "js",
        Some("jsx") => "jsx",
        Some("py" | "python") => "py",
        Some("go" | "golang") => "go",
        Some("json" | "jsonc") => "json",
        Some("toml") => "toml",
        Some("yaml" | "yml") => "yaml",
        Some("md" | "markdown") => "md",
        Some("sql") => "sql",
        Some("sh" | "bash" | "zsh") => "sh",
        Some("css") => "css",
        Some("c") => "c",
        Some("cpp" | "cc" | "cxx" | "c++") => "cpp",
        Some("java") => "java",
        Some("rb" | "ruby") => "rb",
        Some("xml") => "xml",
        _ => "txt",
    }
}
