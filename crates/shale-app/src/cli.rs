//! Lightweight zero-dependency command-line argument parser for the `shale` binary.

use std::path::PathBuf;

/// Application version string reported by `--version`.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Parsed runtime options when launching Shale.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CliConfig {
    /// Custom SQLite database path (`--db <path>`). When `None`, uses
    /// [`default_db_path`].
    pub db_path: Option<PathBuf>,
    /// Launch in borderless centered 680 px Quick-Ask floating window mode (`--quick-ask`).
    pub quick_ask: bool,
    /// Populate showcase demo conversations when starting up (`--demo-seed`).
    pub demo_seed: bool,
}

impl CliConfig {
    /// Resolves the effective database path (`--db` override or OS local data directory).
    #[must_use]
    pub fn resolved_db_path(&self) -> PathBuf {
        self.db_path
            .clone()
            .or_else(default_db_path)
            .unwrap_or_else(|| PathBuf::from("shale.db"))
    }
}

/// Top-level action produced by parsing CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    Run(CliConfig),
    PrintHelp,
    PrintVersion,
}

/// Returns the default OS database path (`<data_local_dir>/shale/shale.db`).
#[must_use]
pub fn default_db_path() -> Option<PathBuf> {
    dirs::data_local_dir()
        .map(|dir| dir.join("shale").join("shale.db"))
        .or_else(shale_store::db::default_db_path)
}

/// Formatted CLI usage help text.
#[must_use]
pub fn help_text() -> String {
    format!(
        "Shale {APP_VERSION} — GPU-native, local-first AI desktop client\n\
         \n\
         USAGE:\n\
             shale [OPTIONS]\n\
         \n\
         OPTIONS:\n\
             --db <PATH>     Use a custom SQLite database file (or :memory:)\n\
             --quick-ask     Launch the centered 680px Quick-Ask floating window\n\
             --demo-seed     Seed showcase conversations if the database is empty\n\
             -h, --help      Print this help message and exit\n\
             -V, --version   Print version information and exit\n"
    )
}

/// Formatted version line.
#[must_use]
pub fn version_text() -> String {
    format!("shale {APP_VERSION}")
}

/// Parses command-line arguments (excluding `argv[0]`).
pub fn parse_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut cfg = CliConfig::default();
    let mut iter = args.into_iter();

    while let Some(raw) = iter.next() {
        let arg = raw.as_ref();
        match arg {
            "-h" | "--help" => return Ok(CliAction::PrintHelp),
            "-V" | "--version" => return Ok(CliAction::PrintVersion),
            "--quick-ask" => cfg.quick_ask = true,
            "--demo-seed" => cfg.demo_seed = true,
            "--db" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing path value after --db".to_owned())?;
                let path = value.as_ref();
                if path.is_empty() {
                    return Err("empty path provided to --db".to_owned());
                }
                cfg.db_path = Some(PathBuf::from(path));
            }
            other if other.starts_with("--db=") => {
                let path = &other["--db=".len()..];
                if path.is_empty() {
                    return Err("empty path provided to --db=".to_owned());
                }
                cfg.db_path = Some(PathBuf::from(path));
            }
            unknown => {
                return Err(format!(
                    "unknown argument `{unknown}` (run `shale --help` for usage)"
                ));
            }
        }
    }

    Ok(CliAction::Run(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_and_all_flags() {
        assert_eq!(
            parse_args(Vec::<&str>::new()),
            Ok(CliAction::Run(CliConfig::default()))
        );
        assert_eq!(parse_args(["--help"]), Ok(CliAction::PrintHelp));
        assert_eq!(parse_args(["-h"]), Ok(CliAction::PrintHelp));
        assert_eq!(parse_args(["--version"]), Ok(CliAction::PrintVersion));
        assert_eq!(parse_args(["-V"]), Ok(CliAction::PrintVersion));

        let parsed = parse_args(["--db", "/tmp/test.db", "--quick-ask", "--demo-seed"]).unwrap();
        assert_eq!(
            parsed,
            CliAction::Run(CliConfig {
                db_path: Some(PathBuf::from("/tmp/test.db")),
                quick_ask: true,
                demo_seed: true,
            })
        );

        let eq = parse_args(["--db=:memory:"]).unwrap();
        assert_eq!(
            eq,
            CliAction::Run(CliConfig {
                db_path: Some(PathBuf::from(":memory:")),
                quick_ask: false,
                demo_seed: false,
            })
        );
    }

    #[test]
    fn rejects_invalid_arguments() {
        assert!(parse_args(["--db"]).is_err());
        assert!(parse_args(["--db="]).is_err());
        assert!(parse_args(["--unknown-flag"]).is_err());
    }
}
