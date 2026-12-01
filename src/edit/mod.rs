//! The write path edit tools share: find the symbol, check its file on disk is still what was
//! indexed, splice new text over the symbol's byte range, write the file atomically, and reindex
//! it at once, so the next call sees the edit.
//!
//! Every step is its own function, so later edit tools (insert before/after a symbol, delete
//! one, …) reuse the checks and the write and only change the splice.

use std::path::{Path, PathBuf};

use crate::lang::Languages;
use crate::model::{Node, Span};
use crate::query::symbol_source::SymbolSelector;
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
/// reindex it.
pub fn replace_symbol(_store: &mut dyn Store, _langs: &Languages, _selector: &SymbolSelector, _text: &str) -> Result<Replaced> {
    Err(Error::InvalidArgs("replace_symbol is not built yet".into()))
}

/// Read indexed `file` for an edit.
pub fn read_for_edit(_store: &dyn Store, _file: &str) -> Result<EditFile> {
    Err(Error::InvalidArgs("read_for_edit is not built yet".into()))
}

/// `src` with the bytes of `span` replaced by `text`.
pub fn splice(_src: &[u8], _span: &Span, _text: &str) -> Result<Vec<u8>> {
    Err(Error::InvalidArgs("splice is not built yet".into()))
}

/// Write `bytes` to `path` atomically.
pub fn write_atomic(_path: &Path, _bytes: &[u8]) -> Result<()> {
    Err(Error::InvalidArgs("write_atomic is not built yet".into()))
}

/// Bring the index of `file` up to date.
pub fn reindex(_store: &mut dyn Store, _langs: &Languages, _file: &str) -> Result<()> {
    Err(Error::InvalidArgs("reindex is not built yet".into()))
}

/// The symbol in `nodes` that the edit at `start` produced.
pub fn node_at(_nodes: &[Node], _start: u32, _end: u32) -> Option<Node> {
    None
}
