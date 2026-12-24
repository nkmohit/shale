//! The environment of a server process and the lookup of its command.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::error::{McpError, McpResult};

/// Host variables forwarded to MCP servers. Together with
/// [`WINDOWS_ALLOWED_ENV_NAMES`] this covers the default set that the official
/// MCP SDKs forward on each platform, which servers are written against.
const ALLOWED_ENV_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "TERM",
    "TMPDIR",
    // Linux and BSD desktop session, which `XDG_*` alone describes only in part.
    // These hold addresses and paths, never key material. Name each one here:
    // forwarding more of the host environment could expose secrets.
    #[cfg(all(unix, not(target_os = "macos")))]
    "DISPLAY",
    #[cfg(all(unix, not(target_os = "macos")))]
    "WAYLAND_DISPLAY",
    #[cfg(all(unix, not(target_os = "macos")))]
    "XAUTHORITY",
    #[cfg(all(unix, not(target_os = "macos")))]
    "DBUS_SESSION_BUS_ADDRESS",
    #[cfg(all(unix, not(target_os = "macos")))]
    "SSH_AUTH_SOCK",
    // Windows equivalents required for processes to start at all.
    "SYSTEMROOT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "PATHEXT",
    "COMSPEC",
];
/// Additional names forwarded on Windows only, in upper case.
const WINDOWS_ALLOWED_ENV_NAMES: &[&str] = &[
    "HOMEDRIVE",
    "HOMEPATH",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "SYSTEMDRIVE",
    "USERNAME",
    "WINDIR",
];
const ALLOWED_ENV_PREFIXES: &[&str] = &["LC_", "XDG_"];

/// Extensions that `CreateProcessW` (or, for batch files, the Rust standard
/// library through `cmd.exe`) can launch, in the default `PATHEXT` order.
pub(super) const WINDOWS_EXECUTABLE_EXTENSIONS: &[&str] = &[".com", ".exe", ".bat", ".cmd"];

/// Compares environment variable names. Windows treats them as
/// case-insensitive and usually spells the search path `Path`.
///
/// This and the other helpers taking `windows` receive the platform as an
/// argument, so the Windows rules are unit tested on every host.
pub(super) fn env_names_match(a: &str, b: &str, windows: bool) -> bool {
    if windows {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

pub(super) fn is_allowed_host_var(name: &str, windows: bool) -> bool {
    let name = if windows {
        name.to_ascii_uppercase()
    } else {
        name.to_owned()
    };
    ALLOWED_ENV_NAMES.contains(&name.as_str())
        || (windows && WINDOWS_ALLOWED_ENV_NAMES.contains(&name.as_str()))
        || ALLOWED_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Directories appended to `PATH` so GUI-launched apps (which inherit a
/// minimal `PATH`) can still find common toolchains such as `npx` or `uvx`.
fn standard_user_bins(home: Option<&Path>, windows: bool) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if !windows {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from));
    }
    if let Some(home) = home {
        for rel in [".cargo/bin", ".local/bin", ".volta/bin", ".bun/bin"] {
            dirs.push(home.join(rel));
        }
    }
    dirs
}

/// Builds the `PATH` value for the child: host entries first, then any
/// standard user bin directories that are not already present.
#[must_use]
pub fn augmented_path(host_path: Option<&OsStr>, home: Option<&Path>) -> OsString {
    augmented_path_for(host_path, home, cfg!(windows))
}

fn augmented_path_for(host_path: Option<&OsStr>, home: Option<&Path>, windows: bool) -> OsString {
    let mut entries: Vec<PathBuf> = host_path
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    for dir in standard_user_bins(home, windows) {
        if !entries.contains(&dir) {
            entries.push(dir);
        }
    }
    std::env::join_paths(entries).unwrap_or_else(|_| host_path.unwrap_or_default().to_owned())
}

/// Computes the complete environment for an MCP subprocess.
///
/// Only allow-listed host variables are forwarded; `config_env` is applied
/// on top. Everything else (notably `*_API_KEY` variables) is dropped. The
/// search path is always stored under the key `PATH`, whatever its spelling
/// on Windows.
pub fn build_child_env<I>(
    host: I,
    config_env: &BTreeMap<String, String>,
) -> McpResult<BTreeMap<OsString, OsString>>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    build_child_env_for(host, config_env, cfg!(windows))
}

pub(super) fn build_child_env_for<I>(
    host: I,
    config_env: &BTreeMap<String, String>,
    windows: bool,
) -> McpResult<BTreeMap<OsString, OsString>>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut env = BTreeMap::new();
    let mut host_path = None;
    let mut home = None;
    for (key, value) in host {
        let Some(name) = key.to_str() else { continue };
        if !is_allowed_host_var(name, windows) {
            continue;
        }
        if env_names_match(name, "PATH", windows) {
            // Inserted below under the canonical key, once it is known
            // whether the server configuration replaces it.
            host_path = Some(value);
            continue;
        }
        if env_names_match(name, "HOME", windows) || env_names_match(name, "USERPROFILE", windows) {
            home = Some(PathBuf::from(&value));
        }
        env.insert(key, value);
    }
    let mut configured_path = None;
    for (key, value) in config_env {
        if key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0') {
            return Err(McpError::InvalidConfig(format!(
                "invalid environment variable `{key}`"
            )));
        }
        if env_names_match(key, "PATH", windows) {
            configured_path = Some(OsString::from(value));
            continue;
        }
        if windows {
            // Drop a host variable that differs only in case, so that the map
            // holds one entry per variable and the configured value wins.
            env.retain(|existing: &OsString, _| !existing.eq_ignore_ascii_case(key));
        }
        env.insert(OsString::from(key), OsString::from(value));
    }
    env.insert(
        OsString::from("PATH"),
        configured_path
            .unwrap_or_else(|| augmented_path_for(host_path.as_deref(), home.as_deref(), windows)),
    );
    Ok(env)
}

/// Lists the suffixes to try, in order, when looking for `command`.
///
/// On Windows an extensionless file is normally a POSIX shell script (Node.js
/// installs `npx` next to `npx.cmd`) that `CreateProcessW` rejects, so the bare
/// name is skipped in favour of the `PATHEXT` extensions. `PATHEXT` entries that
/// cannot be launched directly, such as `.JS`, are ignored.
pub(super) fn executable_suffixes(
    command: &str,
    pathext: Option<&OsStr>,
    windows: bool,
) -> Vec<String> {
    if !windows {
        return vec![String::new()];
    }
    let is_launchable = |ext: &str| WINDOWS_EXECUTABLE_EXTENSIONS.contains(&ext);
    let mut suffixes: Vec<String> = pathext
        .unwrap_or_default()
        .to_string_lossy()
        .split(';')
        .map(|ext| ext.trim().to_ascii_lowercase())
        .filter(|ext| is_launchable(ext))
        .collect();
    if suffixes.is_empty() {
        suffixes.extend(WINDOWS_EXECUTABLE_EXTENSIONS.iter().map(|&ext| ext.into()));
    }
    if let Some(ext) = Path::new(command).extension() {
        let ext = format!(".{}", ext.to_string_lossy().to_ascii_lowercase());
        if is_launchable(&ext) {
            suffixes.insert(0, String::new());
        } else {
            // The dot may belong to the name (`python3.11`), so look for
            // `python3.11.exe` before the literal file.
            suffixes.push(String::new());
        }
    }
    suffixes
}

/// Resolves `command` against the `PATH` (and, on Windows, `PATHEXT`) of the
/// child environment `env`, so a missing executable produces an actionable
/// error instead of an opaque spawn failure.
pub(super) fn resolve_command(
    command: &str,
    env: &BTreeMap<OsString, OsString>,
    windows: bool,
) -> McpResult<PathBuf> {
    let pathext = env
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATHEXT"))
        .map(|(_, value)| value.as_os_str());
    let suffixes = executable_suffixes(command, pathext, windows);
    let candidate = Path::new(command);
    if candidate.components().count() > 1 || candidate.is_absolute() {
        return suffixes
            .iter()
            .map(|suffix| PathBuf::from(format!("{command}{suffix}")))
            // An explicit path to an extensionless file is still honoured when
            // there is no launchable sibling.
            .chain([candidate.to_path_buf()])
            .find(|path| path.is_file())
            .ok_or_else(|| McpError::Spawn {
                command: command.to_owned(),
                message: "command not found: no such file".into(),
            });
    }
    let path = env.get(OsStr::new("PATH")).cloned().unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        for suffix in &suffixes {
            let full = dir.join(format!("{command}{suffix}"));
            if full.is_file() {
                return Ok(full);
            }
        }
    }
    Err(McpError::Spawn {
        command: command.to_owned(),
        message: format!(
            "command not found: `{command}` is not on PATH. Install it or use an absolute path"
        ),
    })
}
