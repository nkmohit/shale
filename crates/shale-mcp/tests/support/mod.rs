//! Shared helpers for integration tests.

#![allow(dead_code)]

pub mod http_server;
pub mod modern_http_server;
pub mod tools;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use shale_core::{McpServerConfig, McpTransport};

pub fn reference_server_bin() -> &'static str {
    env!("CARGO_BIN_EXE_shale-mcp-reference-server")
}

pub struct StdioFixture {
    pub dir: tempfile::TempDir,
    pub root: PathBuf,
    pub log: PathBuf,
}

impl StdioFixture {
    /// Creates a sandbox containing `hello.txt` and a `sub/` directory.
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sandbox");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("hello.txt"), "hello from the sandbox").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "outside the sandbox").unwrap();
        let log = dir.path().join("server.log");
        Self { dir, root, log }
    }

    pub fn config(&self, id: &str, extra_args: &[&str]) -> McpServerConfig {
        self.config_with_env(id, extra_args, BTreeMap::new())
    }

    pub fn config_with_env(
        &self,
        id: &str,
        extra_args: &[&str],
        env: BTreeMap<String, String>,
    ) -> McpServerConfig {
        let mut args = vec![
            "--root".to_owned(),
            self.root.display().to_string(),
            "--log".to_owned(),
            self.log.display().to_string(),
        ];
        args.extend(extra_args.iter().map(|s| (*s).to_owned()));
        McpServerConfig {
            id: id.to_owned(),
            name: id.to_owned(),
            transport: McpTransport::Stdio {
                command: reference_server_bin().to_owned(),
                args,
                env,
            },
            enabled: true,
            tool_timeout_secs: None,
        }
    }

    pub fn log_lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub fn log_contains(&self, needle: &str) -> bool {
        self.log_lines().iter().any(|l| l.contains(needle))
    }

    pub fn tool_call_count(&self) -> usize {
        self.log_lines()
            .iter()
            .filter(|l| l.starts_with("tools/call"))
            .count()
    }
}

pub fn http_config(id: &str, url: &str, headers: BTreeMap<String, String>) -> McpServerConfig {
    McpServerConfig {
        id: id.to_owned(),
        name: id.to_owned(),
        transport: McpTransport::Http {
            url: url.to_owned(),
            headers,
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

/// Polls `condition` until it holds or `timeout` elapses.
pub async fn eventually(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub fn path_str(p: &Path) -> String {
    p.display().to_string()
}
