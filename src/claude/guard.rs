//! `symdex guard`: a Claude Code `PreToolUse` hook for `Bash` and `Read`. It refuses shell reads
//! (`cat`, `sed`, `grep`, …) and whole-file `Read`s of source code, and names the symdex tools to
//! use instead.
//!
//! It only speaks up when symdex can do the job: the project is a git repository, the symdex MCP
//! server is configured for it, and the file is one symdex indexes. On anything else, and on any
//! error, it says nothing, which lets the call through.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::shell::{self, Segment};
use super::{ConfigPaths, SERVER, read_json};
use crate::index::walk;
use crate::lang::Languages;

/// Programs that search for a pattern, their first argument.
const SEARCHERS: [&str; 6] = ["grep", "egrep", "fgrep", "rg", "ag", "ack"];
/// Programs that take a script as their first argument.
const SCRIPTED: [&str; 2] = ["sed", "awk"];
/// Other programs that print files.
const PRINTERS: [&str; 8] = ["cat", "head", "tail", "less", "more", "nl", "bat", "batcat"];

/// Run the hook: read the call from `input` and write the refusal, if any, to `out`.
pub fn run(input: &mut dyn Read, out: &mut dyn Write) -> std::io::Result<()> {
    if std::env::var("SYMDEX_GUARD").is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "off" | "0" | "false")) {
        return Ok(());
    }
    let mut text = Vec::new();
    input.read_to_end(&mut text)?;
    let (Ok(call), Some(config)) = (serde_json::from_slice::<Value>(&text), ConfigPaths::from_env()) else {
        return Ok(());
    };
    // The project Claude Code was started in is the one its symdex server serves; the call's
    // cwd moves with `cd`.
    let project = std::env::var_os("CLAUDE_PROJECT_DIR").filter(|dir| !dir.is_empty()).map(PathBuf::from);
    if let Some(what) = refusal(&call, project.as_deref(), &config) {
        let reply = json!({ "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": hint(&what),
        } });
        writeln!(out, "{reply}")?;
    }
    Ok(())
}

/// What Claude is told instead of getting its `what`.
fn hint(what: &str) -> String {
    let tools = ["get_file_summary", "get_symbol_source", "search_symbols", "find_usages", "get_callers", "get_repo_outline", "get_editing_context"]
        .map(|tool| format!("mcp__{SERVER}__{tool}"))
        .join(",");
    format!(
        "Read source code through symdex, not {what}. If its tools are deferred, load them first: ToolSearch \"select:{tools}\". \
         Then: get_file_summary for a file's signatures, get_symbol_source for a symbol's code, search_symbols / find_usages / \
         get_callers instead of grep, get_repo_outline with a prefix to find files. Before an Edit, Read just the lines you \
         change (offset and limit). For text that is not a symbol (a string, a comment), use `git grep`."
    )
}

/// What to refuse about `call`, if anything.
fn refusal(call: &Value, project: Option<&Path>, config: &ConfigPaths) -> Option<String> {
    let cwd = PathBuf::from(call["cwd"].as_str()?);
    let project = project.unwrap_or(&cwd);
    let repo = Repo::containing(project)?;
    let input = &call["tool_input"];
    let what = match call["tool_name"].as_str()? {
        "Bash" => repo.check_bash(input["command"].as_str()?, cwd.clone()),
        "Read" => {
            let partial = !input["offset"].is_null() && !input["limit"].is_null();
            let path = cwd.join(input["file_path"].as_str()?);
            (!partial && repo.serves_file(&path)).then(|| "a whole-file Read".to_string())
        }
        _ => None,
    }?;
    is_configured(project, &repo.root, config).then_some(what)
}

/// Whether the symdex MCP server is configured, and not disabled, for `project` in the repository
/// `root`: at user scope, at local scope, or in a `.mcp.json`.
fn is_configured(project: &Path, root: &Path, config: &ConfigPaths) -> bool {
    let state = config.read_state();
    let real = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let mut dirs: Vec<&Path> = vec![project];
    dirs.extend(real.ancestors().take_while(|dir| dir.starts_with(root)));
    let entries: Vec<&Value> = dirs.iter().map(|dir| &state["projects"][project_key(dir)]).collect();
    let listed = |key: &str| entries.iter().any(|e| e[key].as_array().is_some_and(|names| names.iter().any(|n| n == SERVER)));
    if listed("disabledMcpServers") {
        return false;
    }
    let has = |servers: &Value| servers["mcpServers"][SERVER].is_object();
    has(&state)
        || entries.iter().any(|e| has(e))
        || (!listed("disabledMcpjsonServers") && dirs.iter().any(|dir| has(&read_json(&dir.join(".mcp.json")))))
}

/// The key of `dir` in the state file's `projects`: `/`-separated, without Windows' `\\?\`.
fn project_key(dir: &Path) -> String {
    let dir = dir.to_string_lossy();
    if cfg!(windows) { dir.trim_start_matches(r"\\?\").replace('\\', "/") } else { dir.into_owned() }
}

/// The repository symdex serves.
struct Repo {
    /// Canonical.
    root: PathBuf,
    langs: Languages,
}

impl Repo {
    /// The git work tree `dir` is in.
    fn containing(dir: &Path) -> Option<Self> {
        let dir = std::fs::canonicalize(dir).ok()?;
        let root = dir.ancestors().find(|dir| dir.join(".git").exists())?.to_path_buf();
        Some(Repo { root, langs: Languages::all() })
    }

    /// `path` relative to the root, `/`-separated ("" for the root); None outside it or missing.
    fn relative(&self, path: &Path) -> Option<String> {
        let path = std::fs::canonicalize(path).ok()?;
        let parts: Vec<_> = path.strip_prefix(&self.root).ok()?.iter().map(|part| part.to_string_lossy()).collect();
        Some(parts.join("/"))
    }

    /// Whether `path` is a file symdex indexes.
    fn serves_file(&self, path: &Path) -> bool {
        self.langs.for_path(path).is_some() && self.relative(path).is_some_and(|rel| walk::source_file_at(&self.root, &rel, &self.langs).is_some())
    }

    /// Whether `path` is a directory with files symdex indexes.
    fn serves_dir(&self, path: &Path) -> bool {
        path.is_dir() && self.relative(path).is_some_and(|rel| walk::has_source_under(&self.root, &rel, &self.langs))
    }

    /// Whether the argument `arg` names a file symdex indexes, itself or as a glob.
    fn serves_arg(&self, cwd: &Path, arg: &str) -> bool {
        let Some(glob) = arg.find(['*', '?', '[', '{']) else {
            return self.serves_file(&resolve(cwd, arg));
        };
        let dir = arg[..glob].rfind('/').map_or("", |slash| &arg[..=slash]);
        self.langs.for_path(Path::new(arg)).is_some() && self.serves_dir(&resolve(cwd, dir))
    }

    /// The first read of source code in `command`, run in `cwd`.
    fn check_bash(&self, command: &str, mut cwd: PathBuf) -> Option<String> {
        for segment in shell::segments(command) {
            if segment.words[0] == "cd" {
                cwd = resolve(&cwd, segment.words.get(1).map_or("~", String::as_str));
            } else if let Some(what) = self.check_segment(&segment, &cwd) {
                return Some(what);
            }
        }
        None
    }

    fn check_segment(&self, segment: &Segment, cwd: &Path) -> Option<String> {
        let (program, args) = segment.words.split_first()?;
        let program = program.rsplit('/').next()?;
        let searches = SEARCHERS.contains(&program);
        let scripted = SCRIPTED.contains(&program);
        if segment.piped || !(searches || scripted || PRINTERS.contains(&program)) {
            return None;
        }
        // An edit, not a read.
        if program == "sed" && args.iter().any(|a| a.starts_with("-i") || a.starts_with("--in-place")) {
            return None;
        }
        let operands: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).skip(usize::from(searches || scripted)).collect();
        if operands.iter().any(|arg| self.serves_arg(cwd, arg)) {
            return Some(format!("`{program}` on source files"));
        }
        if searches && is_recursive(program, args) && self.globs_allow_source(args) {
            // What names no path is a flag's value or the pattern (`rg -g '*.rs' foo`).
            let dirs: Vec<PathBuf> = operands.iter().map(|arg| resolve(cwd, arg)).filter(|path| path.exists()).collect();
            let found = if dirs.is_empty() { self.serves_dir(cwd) } else { dirs.iter().any(|dir| self.serves_dir(dir)) };
            return found.then(|| format!("a recursive `{program}` over source files"));
        }
        None
    }

    /// Whether a search limited by the file globs in `args` (`--include=*.md`, `-g '*.md'`) can
    /// still reach source files.
    fn globs_allow_source(&self, args: &[String]) -> bool {
        let mut globs = Vec::new();
        for (i, arg) in args.iter().enumerate() {
            if let Some(glob) = arg.strip_prefix("--include=").or_else(|| arg.strip_prefix("--glob=")) {
                globs.push(glob);
            } else if matches!(arg.as_str(), "--include" | "--glob" | "-g") {
                globs.extend(args.get(i + 1).map(String::as_str));
            }
        }
        globs.retain(|glob| !glob.starts_with('!'));
        // A glob without a plain extension (`src/**`, `*.{rs,md}`) may match anything.
        let plain = |glob: &str| Path::new(glob).extension().is_some_and(|ext| ext.to_string_lossy().chars().all(|c| c.is_ascii_alphanumeric()));
        globs.is_empty() || globs.iter().any(|glob| !plain(glob) || self.langs.for_path(Path::new(glob)).is_some())
    }
}

/// Whether the searcher `program` goes into directories, and prints what is in the files.
fn is_recursive(program: &str, args: &[String]) -> bool {
    if program.ends_with("grep") {
        return args.iter().any(|a| match a.strip_prefix("--") {
            Some(long) => matches!(long, "recursive" | "dereference-recursive"),
            None => a.starts_with('-') && a.contains(['r', 'R']),
        });
    }
    !args.iter().any(|a| a == "--files")
}

/// The path `arg` names from `cwd`, with a leading `~` expanded.
fn resolve(cwd: &Path, arg: &str) -> PathBuf {
    let home = || std::env::home_dir().unwrap_or_default();
    match arg.strip_prefix('~') {
        Some("") => home(),
        Some(rest) if rest.starts_with('/') => home().join(&rest[1..]),
        _ => cwd.join(arg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
        config: ConfigPaths,
    }

    impl Fixture {
        /// A repository in `repo/`, with symdex configured at user scope.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            for (path, text) in [
                ("repo/.git/HEAD", ""),
                ("repo/.gitignore", "gen/\n"),
                ("repo/README.md", ""),
                ("repo/src/a.rs", "fn a() {}\n"),
                ("repo/src/notes.txt", ""),
                ("repo/gen/g.rs", ""),
                ("repo/docs/d.md", ""),
                ("repo/app/Main.kt", ""),
                ("repo/native/z.c", "int z;\n"),
                ("repo/src/m.c", "int m;\n"),
                ("repo/src/m.h", "extern int m;\n"),
                ("repo/src/n.cpp", "int n;\n"),
                ("repo/src/o.c++", "int o;\n"),
                ("other/src/b.rs", ""),
            ] {
                let path = dir.path().join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
            let config = ConfigPaths { settings: dir.path().join("settings.json"), state: dir.path().join("state.json") };
            let fixture = Fixture { dir, config };
            fixture.state(json!({"mcpServers": {"symdex": {"command": "symdex"}}}));
            fixture
        }

        fn state(&self, state: Value) {
            std::fs::write(&self.config.state, state.to_string()).unwrap();
        }

        fn repo(&self) -> PathBuf {
            self.dir.path().join("repo")
        }

        fn call(&self, cwd: &Path, tool: &str, input: Value) -> Option<String> {
            refusal(&json!({"cwd": cwd, "tool_name": tool, "tool_input": input}), None, &self.config)
        }

        fn bash(&self, command: &str) -> bool {
            self.call(&self.repo(), "Bash", json!({"command": command})).is_some()
        }

        fn read(&self, input: Value) -> bool {
            self.call(&self.repo(), "Read", input).is_some()
        }
    }

    #[test]
    fn shell_reads_of_source_are_refused() {
        let f = Fixture::new();
        for command in [
            "cat src/a.rs",
            "cd src && cat a.rs",
            "FOO=1 /bin/cat ./src/a.rs 2>/dev/null",
            "sed -n '1,20p' src/a.rs",
            "grep -n foo src/a.rs",
            "cat src/*.rs",
            "head -50 README.md src/a.rs",
            "grep -rn foo src",
            "grep -rn foo",
            "grep -r --include=*.rs foo .",
            "rg foo",
            "rg -g '*.{rs,md}' foo",
            "rg -A 3 foo",
            "git status; cat src/a.rs | head",
        ] {
            assert!(f.bash(command), "{command}");
        }
    }

    #[test]
    fn everything_else_passes() {
        let f = Fixture::new();
        for command in [
            "",
            "cat README.md",
            "cat src/notes.txt",
            "cat gen/g.rs",
            "cat app/Main.kt",
            "cat src/missing.rs",
            "cat ../other/src/b.rs",
            "cd ../other && cat src/b.rs",
            "cargo test | tail -5",
            "git diff | grep src/a.rs",
            "git grep foo",
            "sed -i s/a/b/ src/a.rs",
            "cat > src/a.rs <<'EOF'\ncat src/a.rs\nEOF",
            "grep -rn foo docs",
            "grep -rn foo app",
            "grep -r --include=*.md foo .",
            "rg -g '*.md' foo",
            "rg --files",
            "ls src",
        ] {
            assert!(!f.bash(command), "{command}");
        }
    }

    #[test]
    fn shell_reads_of_c_and_cpp_are_refused() {
        let f = Fixture::new();
        for command in [
            "cat src/m.h",
            "sed -n '1,20p' src/n.cpp",
            "cat src/*.h",
            "cat src/*.c++",
            "grep -r --include=*.h x .",
            "grep -r --include=*.cpp x .",
            "grep -r --include=*.c++ x .",
            "grep -rn x native",
            "rg x native",
            "rg -t c x native",
        ] {
            assert!(f.bash(command), "{command}");
        }
        for file in ["src/m.c", "src/m.h"] {
            assert!(f.read(json!({"file_path": f.repo().join(file)})), "{file}");
        }
    }

    #[test]
    fn whole_file_reads_are_refused_and_partial_ones_pass() {
        let f = Fixture::new();
        let source = f.repo().join("src/a.rs");
        assert!(f.read(json!({"file_path": source})));
        assert!(f.read(json!({"file_path": source, "limit": 10})));
        assert!(!f.read(json!({"file_path": source, "offset": 1, "limit": 10})));
        assert!(!f.read(json!({"file_path": f.repo().join("README.md")})));
        assert!(!f.read(json!({"file_path": f.repo().join("gen/g.rs")})));
        assert!(!f.read(json!({"file_path": f.dir.path().join("other/src/b.rs")})));
    }

    #[test]
    fn it_is_silent_outside_a_repository() {
        let f = Fixture::new();
        assert_eq!(f.call(&f.dir.path().join("other"), "Bash", json!({"command": "cat src/b.rs"})), None);
    }

    #[test]
    fn it_is_silent_unless_symdex_is_configured() {
        let f = Fixture::new();
        let cat = || f.bash("cat src/a.rs");
        let server = json!({"symdex": {"command": "symdex"}});
        let key = project_key(&f.repo());

        f.state(json!({"mcpServers": {"other": {}}}));
        assert!(!cat());
        f.state(json!({"projects": {&key: {"mcpServers": server}}}));
        assert!(cat());
        f.state(json!({"mcpServers": server, "projects": {&key: {"disabledMcpServers": ["symdex"]}}}));
        assert!(!cat());

        std::fs::remove_file(&f.config.state).unwrap();
        assert!(!cat());
        std::fs::write(f.repo().join(".mcp.json"), json!({"mcpServers": server}).to_string()).unwrap();
        assert!(cat());
        f.state(json!({"projects": {&key: {"disabledMcpjsonServers": ["symdex"]}}}));
        assert!(!cat());
    }

    #[test]
    fn malformed_calls_pass() {
        let f = Fixture::new();
        for call in
            [json!(null), json!({}), json!({"cwd": f.repo(), "tool_name": "Bash"}), json!({"cwd": f.repo(), "tool_name": "Read", "tool_input": 1})]
        {
            assert_eq!(refusal(&call, None, &f.config), None, "{call}");
        }
        let mut out = Vec::new();
        run(&mut "not json".as_bytes(), &mut out).unwrap();
        assert!(out.is_empty());
    }
}
