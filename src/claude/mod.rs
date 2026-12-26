//! Claude Code integration: [`setup`] registers the MCP server and installs a `PreToolUse` hook,
//! and [`guard`] is that hook, which sends Claude to the symdex tools when it would otherwise
//! read whole source files. [`shell`] is the little shell parsing the guard needs.

pub mod guard;
pub mod setup;
pub mod shell;

use std::path::{Path, PathBuf};

use serde_json::Value;

/// The name the MCP server is registered under; the hook's hint names its tools by it.
pub const SERVER: &str = "symdex";

/// Where Claude Code keeps its user-level configuration.
#[derive(Debug, Clone)]
pub struct ConfigPaths {
    /// The user settings, with the hooks.
    pub settings: PathBuf,
    /// The state file, with the MCP servers of user and local scope.
    pub state: PathBuf,
}

impl ConfigPaths {
    /// From `CLAUDE_CONFIG_DIR`, else the home directory.
    pub fn from_env() -> Option<Self> {
        if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
            let dir = PathBuf::from(dir);
            return Some(ConfigPaths { settings: dir.join("settings.json"), state: dir.join(".claude.json") });
        }
        let home = std::env::home_dir()?;
        Some(ConfigPaths { settings: home.join(".claude").join("settings.json"), state: home.join(".claude.json") })
    }

    /// The state file as JSON; null when it is missing or unreadable.
    fn read_state(&self) -> Value {
        read_json(&self.state)
    }
}

/// The JSON in `path`; null when it is missing or invalid.
fn read_json(path: &Path) -> Value {
    std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or(Value::Null)
}
