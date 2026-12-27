//! The write path edit tools share: find the symbol, check its file on disk is still what was
//! indexed, splice new text over the symbol's byte range, write the file atomically, and reindex
//! it at once, so the next call sees the edit.
//!
//! Every step is its own function, so later edit tools (insert before/after a symbol, delete
//! one, …) reuse the checks and the write and only change the splice.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::index::extract::content_hash;
use crate::lang::Languages;
use crate::model::{Node, NodeKind, Span};
use crate::query::symbol_source::SymbolSelector;
use crate::query::{disk_path, find_symbol};
use crate::store::Store;
use crate::{Error, Result};

/// What [`replace_symbol`] did.
#[derive(Debug, Clone, PartialEq)]
pub struct Replaced {
    /// The symbol as it was indexed before the edit (its old id, span and signature).
    pub old: Node,
    /// The symbol found at the edited place after reindexing (see [`node_at`]); `None` when no
    /// symbol starts there any more (the new text isn't one the language's query recognises).
    pub new: Option<Node>,
    /// The qualified names of the other symbols the replaced source held (`b`, replacing `a` of
    /// `int a, b;`) that the file no longer has there. Symbols nested in the replaced one don't
    /// count. The edit did what was asked; this is not a failure.
    pub removed: Vec<String>,
    /// Set when the file WAS written but something after the write failed (reindexing it, or
    /// reading its symbols back): says so, with the error. `new` is then `None`; the next call
    /// that finds the file stale reindexes it.
    pub note: Option<String>,
}

/// A file read for editing: where it is on disk and its bytes, which are what was indexed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditFile {
    /// The repository-relative path, as the index spells it.
    pub file: String,
    /// Its canonical path on disk (symlinks resolved), inside the canonical root.
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}

/// Replace the whole source of the one symbol `selector` names with `text`, write the file and
/// reindex it. Once the file is written the result is `Ok`: a later failure is in
/// [`Replaced::note`].
pub fn replace_symbol(store: &mut dyn Store, langs: &Languages, selector: &SymbolSelector, text: &str) -> Result<Replaced> {
    let old = match find_symbol(store, selector) {
        Ok(node) => node,
        Err(err) => return Err(not_found(store, langs, selector, err)),
    };
    let target = read_for_edit(store, &old.file)?;
    let new_bytes = splice(&target.bytes, &old.span, text)?;
    let range = old.span.start_byte as usize..old.span.end_byte as usize;
    let doubt = langs.for_path(Path::new(&old.file)).and_then(|lang| lang.range_doubt(&target.bytes, range, &old.name, old.kind));
    if let Some(why) = doubt {
        let lines = (old.span.start_line, old.span.end_line);
        return Err(Error::UnsafeEdit { symbol: old.id, file: old.file, lines, why });
    }
    let held = held_beside(store, langs, &old)?;
    write_atomic(&target.path, &new_bytes)?;
    // `splice` accepted the span, so it lies within the old bytes.
    let old_len = (old.span.end_byte - old.span.start_byte) as usize;
    let new_len = new_bytes.len() - (target.bytes.len() - old_len);
    let new_end = old.span.start_byte + new_len as u32;
    let outcome = after_write(store, langs, &old, new_end);
    // A failed reindex leaves nothing to compare with; `note` says that it failed. The file is
    // written by now, so failing to compare must not make the edit look undone.
    let removed = if outcome.is_ok() { gone(store, &old, new_end, held).unwrap_or_default() } else { Vec::new() };
    Ok(Replaced { removed, ..written(old, &target.file, outcome) })
}

/// The symbols within `old`'s range that are not nested in it, outermost only: those sharing
/// its declaration.
fn held_beside(store: &dyn Store, langs: &Languages, old: &Node) -> Result<Vec<Node>> {
    let lang = langs.for_path(Path::new(&old.file));
    let separator = lang.map_or("::", |l| l.scope_separator());
    let child = |n: &Node, of: &Node| n.qual_name.strip_prefix(&of.qual_name).is_some_and(|rest| rest.starts_with(separator));
    // In C and C++ a variable or alias holds the type declared with it: `S` of `struct S {} s;`.
    let declares = lang.is_some_and(|l| matches!(l.id(), "c" | "cpp"))
        && matches!(old.kind, NodeKind::Variable | NodeKind::Constant | NodeKind::Static | NodeKind::TypeAlias);
    let whole = (old.span.start_byte, old.span.end_byte);
    let mut held = store.nodes_in_file(&old.file)?;
    held.retain(|n| {
        let inside = whole.0 <= n.span.start_byte && n.span.end_byte <= whole.1;
        let same = (n.span.start_byte, n.span.end_byte) == whole;
        n.id != old.id && inside && (same || declares) && !child(n, old)
    });
    let outer: Vec<Node> = held.iter().filter(|n| !held.iter().any(|of| child(n, of))).cloned().collect();
    Ok(outer)
}

/// The names of the `held` symbols that the reindexed file no longer has between `old`'s start
/// and `new_end`. None when the file is no longer indexed: nothing is known of it then.
fn gone(store: &dyn Store, old: &Node, new_end: u32, held: Vec<Node>) -> Result<Vec<String>> {
    if held.is_empty() || store.file(&old.file)?.is_none() {
        return Ok(Vec::new());
    }
    let mut new = store.nodes_in_file(&old.file)?;
    new.retain(|n| old.span.start_byte <= n.span.start_byte && n.span.end_byte <= new_end);
    let kept = |was: &Node| new.iter().any(|n| n.qual_name == was.qual_name && n.kind.is_type() == was.kind.is_type());
    Ok(held.into_iter().filter(|n| !kept(n)).map(|n| n.qual_name).collect())
}

/// Reindex `old`'s file, now written, and find the symbol whose new source ends at `new_end`.
fn after_write(store: &mut dyn Store, langs: &Languages, old: &Node, new_end: u32) -> Result<Option<Node>> {
    reindex(store, langs, &old.file)?;
    Ok(node_at(&store.nodes_in_file(&old.file)?, old.span.start_byte, new_end))
}

/// The result of an edit that wrote `file`, noting what went wrong afterwards, if anything.
fn written(old: Node, file: &str, outcome: Result<Option<Node>>) -> Replaced {
    let (new, note) = match outcome {
        Ok(Some(node)) => (Some(node), None),
        Ok(None) => (
            None,
            Some(format!(
                "{file} was written, but no symbol starts where the new source went: it may not be a symbol the index recognises, \
                 or the file is no longer indexed (too large, say)"
            )),
        ),
        Err(e) => (None, Some(format!("{file} was written, but reindexing it failed: {e}. The edit is on disk; the next call reindexes the file"))),
    };
    Replaced { old, new, removed: Vec::new(), note }
}

/// `err` from [`find_symbol`], made `EditStale` when it is a `NotFound` only because the file the
/// caller meant isn't as indexed: changed since, or on disk, not indexed, and a file symdex would
/// index. When both are given, the id's file wins over `file`.
fn not_found(store: &dyn Store, langs: &Languages, selector: &SymbolSelector, err: Error) -> Error {
    if !matches!(err, Error::NotFound(_)) {
        return err;
    }
    let from_id = selector.id.as_deref().and_then(|id| id.split_once("::")).map(|(file, _)| file);
    let Some(file) = from_id.or(selector.file.as_deref()) else {
        return err;
    };
    let stale = match store.file(file) {
        Ok(None) => crate::index::walk::source_file_at(store.root(), file, langs).is_some(),
        Ok(Some(_)) => matches!(read_for_edit(store, file), Err(Error::EditStale { .. })),
        Err(_) => false,
    };
    if stale { Error::EditStale { file: file.to_string() } } else { err }
}

/// Read indexed `file` for an edit.
pub fn read_for_edit(store: &dyn Store, file: &str) -> Result<EditFile> {
    let Some(record) = store.file(file)? else {
        return Err(Error::NotFound(format!("file {file} is not indexed")));
    };
    // Never `Error::Stale` here: the dispatcher would refresh and retry the write.
    let stale = || Error::EditStale { file: file.to_string() };
    let root = std::fs::canonicalize(store.root())?;
    let path = std::fs::canonicalize(disk_path(store, file)).map_err(|_| stale())?;
    if !path.starts_with(&root) {
        return Err(Error::InvalidArgs(format!("{file} is outside the repository {}", store.root().display())));
    }
    let bytes = std::fs::read(&path).map_err(|_| stale())?;
    if bytes.len() as u64 != record.bytes || content_hash(&bytes) != record.hash {
        return Err(stale());
    }
    Ok(EditFile { file: file.to_string(), path, bytes })
}

/// `src` with the bytes of `span` replaced by `text`, which is made to end as the replaced bytes
/// do: when they don't end with a newline, `text`'s trailing newlines are dropped; when they do
/// and `text` doesn't, one is added, `\r\n` when the old span ended so. Empty (or all-whitespace)
/// text is refused, as is a span whose bytes aren't valid UTF-8.
pub fn splice(src: &[u8], span: &Span, text: &str) -> Result<Vec<u8>> {
    let (start, end) = (span.start_byte as usize, span.end_byte as usize);
    let Some(old) = src.get(start..end) else {
        return Err(Error::InvalidArgs(format!("span {start}..{end} is outside the file ({} bytes)", src.len())));
    };
    // Such bytes are shown as U+FFFD, and writing that back would corrupt them.
    if std::str::from_utf8(old).is_err() {
        return Err(Error::InvalidArgs(format!("bytes {start}..{end} are not valid UTF-8: replace_symbol only edits UTF-8 source")));
    }
    let newline = old.ends_with(b"\n");
    let text = if newline { text } else { text.trim_end_matches(['\n', '\r']) };
    if text.trim().is_empty() {
        return Err(Error::InvalidArgs("the new source is empty: replace_symbol does not delete symbols".into()));
    }
    let ending: &[u8] = if old.ends_with(b"\r\n") { b"\r\n" } else { b"\n" };
    let added: &[u8] = if newline && !text.ends_with('\n') { ending } else { b"" };
    Ok([&src[..start], text.as_bytes(), added, &src[end..]].concat())
}

/// Write `bytes` to `path` atomically: to a temporary file beside it, which is then renamed over
/// it. An existing file's permissions are kept. The rename makes a new file: hard links to the old
/// one are broken (they keep the old contents), and its owner, group and xattrs aren't kept. On
/// Unix a read-only file is replaced all the same, since only the directory's permissions are
/// checked; on Windows the rename over a read-only file fails.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let (tmp, file) = create_temp(path)?;
    let written = fill_and_rename(file, &tmp, path, bytes);
    if written.is_err() {
        // The first error is the one worth reporting.
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(written?)
}

/// The temporary file [`write_atomic`] writes before renaming it to `path`.
fn temp_path(path: &Path, attempt: u32) -> Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let Some(name) = path.file_name() else {
        return Err(Error::InvalidArgs(format!("{} is not a file path", path.display())));
    };
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let unique = format!("{}-{}-{nanos}-{attempt}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
    Ok(path.with_file_name(format!(".{}.symdex-{unique}.tmp", name.to_string_lossy())))
}

/// How many temporary names [`create_temp`] tries before giving up.
const TEMP_ATTEMPTS: u32 = 16;

/// Create a new temporary file beside `path`. `create_new`: a file or link already at the name is
/// never followed or truncated; a name left behind by a crash is skipped for the next one. On Unix
/// it is created owner-only, and gets `path`'s permissions just before the rename.
fn create_temp(path: &Path) -> Result<(PathBuf, std::fs::File)> {
    let names = (0..TEMP_ATTEMPTS).map(|attempt| temp_path(path, attempt)).collect::<Result<Vec<_>>>()?;
    create_first(names)
}

/// Create the first of `names` that doesn't exist yet (see [`create_temp`]).
fn create_first(names: Vec<PathBuf>) -> Result<(PathBuf, std::fs::File)> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut last = None;
    for tmp in names {
        match options.open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e.into()),
        }
    }
    Err(last.map_or_else(|| Error::InvalidArgs("no temporary file name to try".into()), Error::from))
}

/// Write `bytes` to the new `file` at `tmp`, give it `path`'s permissions and rename it to `path`.
fn fill_and_rename(mut file: std::fs::File, tmp: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    match std::fs::metadata(path) {
        Ok(meta) => std::fs::set_permissions(tmp, meta.permissions())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::rename(tmp, path)
}

/// Bring the index of `file` up to date.
pub fn reindex(store: &mut dyn Store, langs: &Languages, file: &str) -> Result<()> {
    let root = store.root().to_path_buf();
    crate::index::update_files(&root, store, langs, &[file.to_string()])?;
    Ok(())
}

/// The symbol in `nodes` that the edit at `start` produced, its new text ending at `end`: the
/// outermost one starting at `start`, else (the text began with an attribute or comment) the
/// largest one inside `start..end`. Of equals, the first.
pub fn node_at(nodes: &[Node], start: u32, end: u32) -> Option<Node> {
    // `max_by_key` keeps the last of equals, so both searches run backwards.
    let at_start = nodes.iter().rev().filter(|n| n.span.start_byte == start).max_by_key(|n| n.span.end_byte);
    let inside =
        || nodes.iter().rev().filter(|n| start <= n.span.start_byte && n.span.end_byte <= end).max_by_key(|n| n.span.end_byte - n.span.start_byte);
    at_start.or_else(inside).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NodeKind;
    use crate::query::test_support::{repo, write_files};

    const TWO_FNS: &str = "pub fn one() -> u32 {\n    1\n}\n\npub fn two() -> u32 {\n    2\n}\n";

    fn by_id(id: &str) -> SymbolSelector {
        SymbolSelector { id: Some(id.into()), name: None, file: None }
    }

    fn replace(store: &mut dyn Store, selector: &SymbolSelector, text: &str) -> Result<Replaced> {
        replace_symbol(store, &Languages::all(), selector, text)
    }

    fn read(dir: &Path, file: &str) -> String {
        std::fs::read_to_string(dir.join(file)).unwrap()
    }

    #[test]
    fn replaces_a_symbol_and_reindexes() {
        let (dir, mut store) = repo(&[("src/a.rs", TWO_FNS)]);
        let replaced = replace(&mut store, &by_id("src/a.rs::one"), "pub fn one(x: u32) -> u32 {\n    x\n}\n").unwrap();
        assert_eq!(read(dir.path(), "src/a.rs"), "pub fn one(x: u32) -> u32 {\n    x\n}\n\npub fn two() -> u32 {\n    2\n}\n");
        assert_eq!(replaced.old.id, "src/a.rs::one");
        let new = replaced.new.unwrap();
        assert_eq!((new.id.as_str(), new.signature.as_str()), ("src/a.rs::one", "pub fn one(x: u32) -> u32"));
        assert_eq!((new.span.start_line, new.span.end_line), (1, 3));
        assert_eq!(store.node("src/a.rs::two").unwrap().unwrap().span.start_line, 5);
        read_for_edit(&store, "src/a.rs").unwrap();
        let names: Vec<_> = std::fs::read_dir(dir.path().join("src")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["a.rs"]);
    }

    #[test]
    fn renaming_returns_the_new_id() {
        let (_dir, mut store) = repo(&[("src/a.rs", TWO_FNS)]);
        let replaced = replace(&mut store, &by_id("src/a.rs::one"), "pub fn uno() {}").unwrap();
        assert_eq!(replaced.new.unwrap().id, "src/a.rs::uno");
        assert!(store.node("src/a.rs::one").unwrap().is_none());
    }

    #[test]
    fn refuses_a_stale_file() {
        let (dir, mut store) = repo(&[("src/a.rs", TWO_FNS)]);
        let is_stale = |r: Result<Replaced>| matches!(r, Err(Error::EditStale { file }) if file == "src/a.rs");
        let external = "pub fn one() -> u32 {\n    100\n}\n";
        write_files(dir.path(), &[("src/a.rs", external)]);
        assert!(is_stale(replace(&mut store, &by_id("src/a.rs::one"), "pub fn uno() {}")));
        assert_eq!(read(dir.path(), "src/a.rs"), external);
        // The same length, so only the hash tells.
        let same_length = TWO_FNS.replace('1', "9");
        write_files(dir.path(), &[("src/a.rs", &same_length)]);
        assert!(is_stale(replace(&mut store, &by_id("src/a.rs::one"), "pub fn uno() {}")));
        assert_eq!(read(dir.path(), "src/a.rs"), same_length);
        std::fs::remove_file(dir.path().join("src/a.rs")).unwrap();
        assert!(is_stale(replace(&mut store, &by_id("src/a.rs::one"), "pub fn uno() {}")));
        assert!(!dir.path().join("src/a.rs").exists());
    }

    fn a_node(name: &str, start: u32, end: u32) -> Node {
        Node {
            id: name.into(),
            kind: NodeKind::Function,
            name: name.into(),
            qual_name: name.into(),
            file: "a.rs".into(),
            span: span(start, end),
            signature: String::new(),
            doc: None,
        }
    }

    #[test]
    fn written_reports_a_failed_reindex() {
        let done = |outcome| written(a_node("old", 0, 1), "src/a.rs", outcome);
        let failed = done(Err(Error::NotFound("x".into())));
        let note = failed.note.unwrap();
        assert!(failed.new.is_none());
        assert!(note.contains("src/a.rs was written") && note.contains("reindexing it failed"), "{note}");
        let none = done(Ok(None));
        assert!(none.new.is_none());
        assert!(none.note.unwrap().contains("was written"));
        let found = done(Ok(Some(a_node("new", 0, 1))));
        assert_eq!((found.new.unwrap().id.as_str(), found.note), ("new", None));
    }

    #[test]
    fn replacing_with_no_symbol_notes_it() {
        let (dir, mut store) = repo(&[("src/a.rs", TWO_FNS)]);
        let replaced = replace(&mut store, &by_id("src/a.rs::one"), "// nothing here").unwrap();
        assert!(read(dir.path(), "src/a.rs").contains("// nothing here"));
        assert!(replaced.new.is_none());
        let note = replaced.note.unwrap();
        assert!(note.contains("src/a.rs was written"), "{note}");
    }

    #[test]
    fn a_symbol_added_since_indexing_is_stale() {
        let (dir, mut store) = repo(&[("src/a.rs", TWO_FNS)]);
        let changed = format!("{TWO_FNS}\npub fn three() {{}}\n");
        write_files(dir.path(), &[("src/a.rs", &changed)]);
        let by_name = SymbolSelector { id: None, name: Some("three".into()), file: Some("src/a.rs".into()) };
        for selector in [by_id("src/a.rs::three"), by_name] {
            let result = replace(&mut store, &selector, "pub fn uno() {}");
            assert!(matches!(result, Err(Error::EditStale { file }) if file == "src/a.rs"));
        }
        assert_eq!(read(dir.path(), "src/a.rs"), changed);
    }

    #[test]
    fn a_new_unindexed_file_is_stale() {
        let (dir, mut store) = repo(&[("src/a.rs", TWO_FNS)]);
        write_files(dir.path(), &[("src/new.rs", "pub fn fresh() {}\n")]);
        let result = replace(&mut store, &by_id("src/new.rs::fresh"), "pub fn uno() {}");
        assert!(matches!(result, Err(Error::EditStale { file }) if file == "src/new.rs"));
    }

    #[test]
    fn a_file_symdex_never_indexes_is_not_found() {
        let (dir, mut store) = repo(&[("src/a.rs", TWO_FNS)]);
        write_files(dir.path(), &[("notes.txt", "hello\n")]);
        let result = replace(&mut store, &by_id("notes.txt::x"), "pub fn uno() {}");
        assert!(matches!(result, Err(Error::NotFound(_))));
        assert_eq!(read(dir.path(), "notes.txt"), "hello\n");
    }

    #[test]
    fn the_id_file_wins_over_file() {
        let (dir, mut store) = repo(&[("src/a.rs", TWO_FNS)]);
        let changed = format!("{TWO_FNS}\npub fn three() {{}}\n");
        write_files(dir.path(), &[("src/a.rs", &changed)]);
        let selector = SymbolSelector { id: Some("src/a.rs::three".into()), name: None, file: Some("src/other.rs".into()) };
        let result = replace(&mut store, &selector, "pub fn uno() {}");
        assert!(matches!(result, Err(Error::EditStale { file }) if file == "src/a.rs"));
        assert_eq!(read(dir.path(), "src/a.rs"), changed);
    }

    #[test]
    fn unknown_id() {
        let (dir, mut store) = repo(&[("src/a.rs", TWO_FNS)]);
        let result = replace(&mut store, &by_id("src/a.rs::nope"), "pub fn uno() {}");
        assert!(matches!(result, Err(Error::NotFound(_))));
        let no_file = replace(&mut store, &by_id("src/none.rs::x"), "pub fn uno() {}");
        assert!(matches!(no_file, Err(Error::NotFound(_))));
        assert_eq!(read(dir.path(), "src/a.rs"), TWO_FNS);
    }

    #[test]
    fn ambiguous_name() {
        let dup = "pub fn dup() {}\n";
        let (dir, mut store) = repo(&[("src/a.rs", dup), ("src/b.rs", dup)]);
        let mut selector = SymbolSelector { id: None, name: Some("dup".into()), file: None };
        let Err(Error::InvalidArgs(msg)) = replace(&mut store, &selector, "pub fn dup() { }") else { panic!() };
        assert!(msg.contains("src/a.rs::dup") && msg.contains("src/b.rs::dup"), "{msg}");
        selector.file = Some("src/b.rs".into());
        replace(&mut store, &selector, "pub fn dup() { }").unwrap();
        assert_eq!(read(dir.path(), "src/a.rs"), dup);
        assert_eq!(read(dir.path(), "src/b.rs"), "pub fn dup() { }\n");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_file_outside_the_root() {
        let outside = tempfile::tempdir().unwrap();
        let far = "pub fn far() {}\n";
        write_files(outside.path(), &[("outside.rs", far)]);
        let (dir, mut store) = repo(&[("src/a.rs", TWO_FNS)]);
        std::os::unix::fs::symlink(outside.path().join("outside.rs"), dir.path().join("src/link.rs")).unwrap();
        crate::index::index_repo(dir.path(), &mut store, &Languages::all()).unwrap();
        if store.file("src/link.rs").unwrap().is_some() {
            let result = replace(&mut store, &by_id("src/link.rs::far"), "pub fn near() {}");
            assert!(matches!(result, Err(Error::InvalidArgs(_))));
            assert!(matches!(read_for_edit(&store, "src/link.rs"), Err(Error::InvalidArgs(_))));
        } else {
            assert!(matches!(read_for_edit(&store, "src/link.rs"), Err(Error::NotFound(_))));
        }
        assert_eq!(read(outside.path(), "outside.rs"), far);
    }

    /// A file indexed as a regular file and since swapped for a link out of the repository.
    #[cfg(unix)]
    #[test]
    fn refuses_a_file_swapped_for_a_link_out_of_the_root() {
        let outside = tempfile::tempdir().unwrap();
        write_files(outside.path(), &[("outside.rs", TWO_FNS)]);
        let (dir, mut store) = repo(&[("src/a.rs", TWO_FNS)]);
        std::fs::remove_file(dir.path().join("src/a.rs")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("outside.rs"), dir.path().join("src/a.rs")).unwrap();
        let result = replace(&mut store, &by_id("src/a.rs::one"), "pub fn uno() {}");
        assert!(matches!(result, Err(Error::InvalidArgs(_))));
        assert_eq!(read(outside.path(), "outside.rs"), TWO_FNS);
    }

    /// The new text is what a person would write for that symbol alone.
    #[test]
    fn a_c_edit_keeps_the_neighbours() {
        let prototype = "static LONG __stdcall fn(EXCEPTION_POINTERS* p);\nint next(int c)\n{\n  return 0;\n}\n";
        let class = "struct S {\n  void a() {\n    TRY {\n      f();\n    }\n    CATCH(E, e) {\n      g();\n    }\n    END_CATCH\n  }\n  void b() { }\n  void c();\n};\n";
        let logger = "class API logger {\n    void log_(int a) {\n        TRY_ {\n            f();\n        }\n        CATCH_(loc)\n    }\n#ifdef W\n    void log_(long b) {\n        if (b) {\n        }\n    }\n#endif\n    void tail();\n};\n";
        let doc = "/** What it does. */\ntemplate <class T>\nEXPORT T add(T a) {\n#if A\n  if (a) {\n#else\n  {\n#endif\n  }\n}\nint after;\n";
        for (src, id, old, new) in [
            (prototype, "a.h::next", "int next(int c)\n{\n  return 0;\n}", "int next(int c)\n{\n  return 1;\n}"),
            (class, "a.h::S::b", "void b() { }", "void b() { h(); }"),
            (logger, "a.h::logger::tail", "void tail();", "void tail(int);"),
            (
                doc,
                "a.h::add",
                &doc[doc.find("template").unwrap()..doc.find("\nint after").unwrap()],
                "template <class T>\nEXPORT T add(T a) { return a; }",
            ),
            ("int a, b;\nint c;\n", "a.h::a", "int a, b;", "int a, b, d;"),
        ] {
            for crlf in [false, true] {
                let line = |text: &str| if crlf { text.replace('\n', "\r\n") } else { text.to_string() };
                let (dir, mut store) = repo(&[("a.h", &line(src))]);
                replace(&mut store, &by_id(id), &line(new)).unwrap();
                assert_eq!(read(dir.path(), "a.h"), line(&src.replacen(old, new, 1)));
            }
        }
    }

    /// A range the parser still gets wrong: a macro above an access label is read into the constructor.
    #[test]
    fn a_c_edit_whose_range_holds_more_is_refused() {
        let src = "class Foo {\n  Q_OBJECT\n  QML_UNCREATABLE(\"\")\n  Q_PROPERTY(int x READ x)\npublic:\n  explicit Foo(int a);\n  void g();\n};\n";
        let (dir, mut store) = repo(&[("a.h", src)]);
        let old = store.node("a.h::Foo::Foo").unwrap().unwrap();
        assert!(old.span.start_line < 6, "the parser reads this now: find another case");
        let err = replace(&mut store, &by_id("a.h::Foo::Foo"), "explicit Foo(int a, int b);").unwrap_err();
        assert!(matches!(&err, Error::UnsafeEdit { file, .. } if file == "a.h"), "{err}");
        assert!(err.to_string().contains("edit the file directly"), "{err}");
        assert_eq!(read(dir.path(), "a.h"), src);
        // Its neighbour is still to be edited.
        replace(&mut store, &by_id("a.h::Foo::g"), "void g(int);").unwrap();
    }

    #[test]
    fn edits_a_file_with_syntax_errors() {
        let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/broken/broken.rs")).unwrap();
        let (dir, mut store) = repo(&[("broken.rs", &src)]);
        let old = store.node("broken.rs::before").unwrap().unwrap();
        let text = "pub fn before() -> u8 {\n    7\n}";
        let replaced = replace(&mut store, &by_id("broken.rs::before"), text).unwrap();
        let (start, end) = (old.span.start_byte as usize, old.span.end_byte as usize);
        assert_eq!(read(dir.path(), "broken.rs"), format!("{}{text}{}", &src[..start], &src[end..]));
        assert_eq!(replaced.new.unwrap().id, "broken.rs::before");
        assert!(store.node("broken.rs::After").unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sh");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o751)).unwrap();
        write_atomic(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o751);
    }

    #[test]
    fn write_atomic_removes_the_temp_file_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        // A directory can't be renamed over by a file.
        let path = dir.path().join("taken");
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(write_atomic(&path, b"new"), Err(Error::Io(_))));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn create_first_skips_a_link_or_leftover_at_a_temp_name() {
        let dir = tempfile::tempdir().unwrap();
        write_files(dir.path(), &[("victim", "keep"), ("leftover.tmp", "crash")]);
        let names = ["link.tmp", "leftover.tmp", "free.tmp"].map(|n| dir.path().join(n)).to_vec();
        std::os::unix::fs::symlink(dir.path().join("victim"), &names[0]).unwrap();
        let (tmp, mut file) = create_first(names.clone()).unwrap();
        assert_eq!(tmp, names[2]);
        file.write_all(b"x").unwrap();
        assert_eq!(read(dir.path(), "victim"), "keep");
        assert_eq!(read(dir.path(), "leftover.tmp"), "crash");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&tmp).unwrap().permissions().mode() & 0o777, 0o600);
        let taken = create_first(names[..2].to_vec());
        assert!(matches!(taken, Err(Error::Io(ref e)) if e.kind() == std::io::ErrorKind::AlreadyExists), "{taken:?}");
    }

    #[test]
    fn leftover_temp_files_do_not_block_a_write() {
        let dir = tempfile::tempdir().unwrap();
        write_files(dir.path(), &[("target.rs", "old")]);
        let pid = std::process::id();
        for leftover in [format!(".target.rs.symdex-{pid}.tmp"), format!(".target.rs.symdex-{pid}-0-0-0.tmp")] {
            write_files(dir.path(), &[(leftover.as_str(), "crash")]);
        }
        write_atomic(&dir.path().join("target.rs"), b"new").unwrap();
        write_atomic(&dir.path().join("target.rs"), b"newer").unwrap();
        assert_eq!(read(dir.path(), "target.rs"), "newer");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    fn span(start_byte: u32, end_byte: u32) -> Span {
        Span { start_line: 1, end_line: 1, start_byte, end_byte }
    }

    #[test]
    fn splice_refuses_bad_spans_and_empty_text() {
        for bad in [span(0, 4), span(2, 1), span(4, 4)] {
            assert!(matches!(splice(b"abc", &bad, "x"), Err(Error::InvalidArgs(_))), "{bad:?}");
        }
        for empty in ["", "  ", "\n\r\n", " \t\n"] {
            assert!(matches!(splice(b"abc", &span(0, 1), empty), Err(Error::InvalidArgs(_))), "{empty:?}");
            assert!(matches!(splice(b"a\nc", &span(0, 2), empty), Err(Error::InvalidArgs(_))), "{empty:?}");
        }
    }

    #[test]
    fn splice_matches_the_old_trailing_newline() {
        assert_eq!(splice(b"ab\ncd", &span(0, 3), "x\n").unwrap(), b"x\ncd");
        assert_eq!(splice(b"ab\ncd", &span(0, 3), "x").unwrap(), b"x\ncd");
        assert_eq!(splice(b"ab\ncd", &span(0, 2), "x\n\n").unwrap(), b"x\ncd");
        assert_eq!(splice(b"ab\ncd", &span(0, 2), "x\r\n").unwrap(), b"x\ncd");
    }

    #[test]
    fn splice_refuses_non_utf8_old_bytes() {
        assert!(matches!(splice(b"\xffab\ncd", &span(0, 3), "x"), Err(Error::InvalidArgs(_))));
        // Only the span's bytes matter.
        splice(b"ok\xff", &span(0, 2), "x").unwrap();
    }

    #[test]
    fn splice_keeps_crlf_when_adding_the_newline() {
        assert_eq!(splice(b"ab\r\ncd", &span(0, 4), "x").unwrap(), b"x\r\ncd");
        assert_eq!(splice(b"ab\ncd", &span(0, 3), "x").unwrap(), b"x\ncd");
    }

    #[test]
    fn node_at_prefers_the_exact_start_then_what_is_inside() {
        let nodes = [a_node("before", 0, 5), a_node("method", 10, 20), a_node("impl", 10, 40), a_node("small", 50, 55), a_node("big", 60, 80)];
        let found = |start, end| node_at(&nodes, start, end).map(|n| n.id);
        assert_eq!(found(10, 40).as_deref(), Some("impl"));
        assert_eq!(found(45, 90).as_deref(), Some("big"));
        assert_eq!(found(45, 58).as_deref(), Some("small"));
        assert_eq!(found(81, 90), None);
        assert_eq!(found(1, 4), None);
    }
}
