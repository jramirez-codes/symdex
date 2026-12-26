//! `symdex setup`: register symdex with Claude Code for every project of this user, as an MCP
//! server and, unless told not to, as the [`guard`](super::guard) hook. Running it again changes
//! only what is out of date; `--remove` undoes it.

use std::io::Write;
use std::path::Path;
use std::process::Command;

use serde_json::{Map, Value, json};

use super::{ConfigPaths, SERVER};
use crate::edit::write_atomic;
use crate::{Error, Result};

/// The tools the hook looks at.
const MATCHER: &str = "Bash|Read";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Options {
    /// Register the MCP server only (and take the hook out, if it is there).
    pub no_guard: bool,
    /// Undo the setup.
    pub remove: bool,
}

/// Set up the program at `exe`, or undo it.
pub fn run(opts: &Options, config: &ConfigPaths, exe: &Path, out: &mut dyn Write) -> Result<()> {
    let exe = exe.to_string_lossy().replace('\\', "/");
    // Settings that can't be edited are an error before anything is changed.
    let mut settings = read_settings(&config.settings)?;
    let hook = (!opts.remove && !opts.no_guard).then(|| hook_command(&exe));
    let changed = set_hook(&mut settings, hook.as_deref())?;

    let registered = config.read_state()["mcpServers"][SERVER].is_object();
    match (opts.remove, registered) {
        (false, true) => writeln!(out, "MCP server: already registered")?,
        (false, false) => {
            claude(&["mcp", "add", "--scope", "user", SERVER, "--", &exe, "serve"])?;
            writeln!(out, "MCP server: registered for all your projects")?;
        }
        (true, true) => {
            claude(&["mcp", "remove", "--scope", "user", SERVER])?;
            writeln!(out, "MCP server: removed")?;
        }
        (true, false) => writeln!(out, "MCP server: not registered")?,
    }

    if changed {
        write_settings(&config.settings, &settings)?;
    }
    let state = match (hook.is_some(), changed) {
        (true, true) => "installed",
        (true, false) => "already installed",
        (false, true) => "removed",
        (false, false) => "not installed",
    };
    writeln!(out, "Guard hook: {state} ({})", config.settings.display())?;
    writeln!(out, "Restart Claude Code sessions that are already open.")?;
    Ok(())
}

/// The hook's shell command. `|| true`: a missing or older symdex must not block every call (a
/// hook that exits with 2, as for an unknown command, does).
fn hook_command(exe: &str) -> String {
    format!("\"{}\" guard || true", exe.replace(['"', '$', '`'], ""))
}

/// Whether `hook` is one [`hook_command`] made, for any path.
fn is_ours(hook: &Value) -> bool {
    hook["command"].as_str().is_some_and(|command| {
        let program = command.strip_suffix(" guard || true").map(|exe| exe.trim_matches('"'));
        program.and_then(|exe| exe.rsplit('/').next()).is_some_and(|name| matches!(name, "symdex" | "symdex.exe"))
    })
}

/// Make `command` the one guard hook in `settings`, or take it out for None. True if that changed
/// anything.
fn set_hook(settings: &mut Map<String, Value>, command: Option<&str>) -> Result<bool> {
    let bad = |what: &str| Error::InvalidArgs(format!("{what} in the Claude Code settings has an unexpected shape; nothing was changed"));
    let before = settings.clone();
    if command.is_none() && settings.get("hooks").is_none_or(|hooks| hooks.get("PreToolUse").is_none()) {
        return Ok(false);
    }
    let hooks = settings.entry("hooks").or_insert_with(|| json!({})).as_object_mut().ok_or_else(|| bad("hooks"))?;
    let groups = hooks.entry("PreToolUse").or_insert_with(|| json!([])).as_array_mut().ok_or_else(|| bad("hooks.PreToolUse"))?;

    let wanted = command.map(|command| json!({"matcher": MATCHER, "hooks": [{"type": "command", "command": command, "timeout": 10}]}));
    if wanted.as_ref().is_some_and(|wanted| groups.contains(wanted)) {
        return Ok(false);
    }
    groups.retain_mut(|group| {
        let Some(list) = group.get_mut("hooks").and_then(Value::as_array_mut) else { return true };
        let len = list.len();
        list.retain(|hook| !is_ours(hook));
        list.len() == len || !list.is_empty()
    });
    groups.extend(wanted);
    if groups.is_empty() {
        hooks.shift_remove("PreToolUse");
        if hooks.is_empty() {
            settings.shift_remove("hooks");
        }
    }
    Ok(*settings != before)
}

/// The settings in `path`; empty when there is no such file.
fn read_settings(path: &Path) -> Result<Map<String, Value>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e.into()),
    };
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    serde_json::from_str(&text).map_err(|e| Error::InvalidArgs(format!("{} is not a JSON object ({e}); nothing was changed", path.display())))
}

/// Write the settings, keeping the old ones beside them in `settings.json.before-symdex`.
fn write_settings(path: &Path, settings: &Map<String, Value>) -> Result<()> {
    // Through a symlink (dotfiles), not over it.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if path.exists() {
        std::fs::copy(&path, path.with_extension("json.before-symdex"))?;
    } else if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_atomic(&path, format!("{}\n", serde_json::to_string_pretty(settings)?).as_bytes())
}

/// Run the `claude` command line.
fn claude(args: &[&str]) -> Result<()> {
    // On Windows an npm install is a `claude.cmd`, which only cmd finds by name.
    let mut command = if cfg!(windows) { Command::new("cmd") } else { Command::new("claude") };
    if cfg!(windows) {
        command.args(["/C", "claude"]);
    }
    let by_hand = || format!("run it yourself, then `symdex setup` again: claude {}", args.join(" "));
    let output = command.args(args).output().map_err(|e| Error::NotFound(format!("the claude command ({e}); {}", by_hand())))?;
    if output.status.success() {
        return Ok(());
    }
    let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(Error::InvalidArgs(format!("claude failed ({message}); {}", by_hand())))
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMAND: &str = "\"/bin/symdex\" guard || true";

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn ours(command: &str) -> Value {
        json!({"matcher": MATCHER, "hooks": [{"type": "command", "command": command, "timeout": 10}]})
    }

    #[test]
    fn the_hook_is_added_once_and_removed_cleanly() {
        let mut settings = Map::new();
        assert!(set_hook(&mut settings, Some(COMMAND)).unwrap());
        assert_eq!(Value::Object(settings.clone()), json!({"hooks": {"PreToolUse": [ours(COMMAND)]}}));
        assert!(!set_hook(&mut settings, Some(COMMAND)).unwrap());
        assert!(set_hook(&mut settings, None).unwrap());
        assert!(settings.is_empty());
        assert!(!set_hook(&mut settings, None).unwrap());
    }

    #[test]
    fn a_moved_program_replaces_the_old_hook() {
        let mut settings = object(json!({"hooks": {"PreToolUse": [ours("\"C:/old/symdex.exe\" guard || true")]}}));
        assert!(set_hook(&mut settings, Some(COMMAND)).unwrap());
        assert_eq!(settings["hooks"]["PreToolUse"], json!([ours(COMMAND)]));
    }

    #[test]
    fn other_settings_and_their_order_are_kept() {
        let other = json!({"matcher": "Bash", "hooks": [{"type": "command", "command": "python3 symdex-guard.py"}]});
        let before = json!({"zeta": 1, "hooks": {"Stop": [], "PreToolUse": [other]}, "alpha": 2});
        let mut settings = object(before.clone());
        assert!(set_hook(&mut settings, Some(COMMAND)).unwrap());
        assert_eq!(settings["hooks"]["PreToolUse"], json!([other, ours(COMMAND)]));
        assert_eq!(settings.keys().collect::<Vec<_>>(), ["zeta", "hooks", "alpha"]);
        assert!(set_hook(&mut settings, None).unwrap());
        assert_eq!(serde_json::to_string(&settings).unwrap(), before.to_string());
    }

    #[test]
    fn settings_of_an_unexpected_shape_are_refused() {
        for settings in [json!({"hooks": []}), json!({"hooks": {"PreToolUse": {}}})] {
            assert!(set_hook(&mut object(settings.clone()), Some(COMMAND)).is_err(), "{settings}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{ // comment\n}").unwrap();
        assert!(read_settings(&path).is_err());
    }

    #[test]
    fn a_registered_server_needs_no_claude_and_the_old_settings_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let config = ConfigPaths { settings: dir.path().join("settings.json"), state: dir.path().join("state.json") };
        std::fs::write(&config.state, r#"{"mcpServers": {"symdex": {}}}"#).unwrap();
        std::fs::write(&config.settings, r#"{"model": "opus"}"#).unwrap();
        let mut out = Vec::new();
        run(&Options::default(), &config, Path::new("/bin/symdex"), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("already registered") && out.contains("Guard hook: installed"), "{out}");
        assert_eq!(read_settings(&config.settings).unwrap()["hooks"]["PreToolUse"], json!([ours(COMMAND)]));
        assert_eq!(std::fs::read_to_string(dir.path().join("settings.json.before-symdex")).unwrap(), r#"{"model": "opus"}"#);
    }
}
