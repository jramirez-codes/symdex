//! Languages: each is a tree-sitter grammar plus a tags query (`queries/<id>.scm`) and a small
//! [`Language`] implementation, not a hand-written AST walker, so adding one is a grammar, a
//! query file and a few lines.
//!
//! ```text
//! lang/
//!   mod.rs      trait Language and the registry (Languages)
//!   common.rs   the default signature and doc-comment extraction the trait's hooks use, and
//!               the node and test helpers the language files share
//!   ancestry.rs what encloses each node of a syntax tree, for the C and C++ hooks
//!   modules.rs  FileSet (with the Go modules) and path helpers, for the module_files hook
//!   rust.rs     Rust
//!   ts.rs       TypeScript, TSX, JavaScript (one type, JsLike)
//!   python.rs   Python
//!   go.rs       Go
//!   c.rs        C and C++ (one type, CFamily)
//!   blood.rs    Blood (its grammar is in vendor/, compiled by build.rs)
//!   queries/    the tags queries, one per language
//! ```
//!
//! A tags query names definitions `@definition.<kind>` (a [`NodeKind`](crate::model::NodeKind)
//! name such as `function` or `type_alias`) with their name captured as `@name`, and references
//! `@reference.<kind>` (`call`, `type`, `implementation`) with the referenced name as `@name`
//! and, optionally, its qualifier as `@qualifier`.
//!
//! A qualifier is what the reference is reached through, as written: a path (`util` in
//! `util::helper()`, `parser::Parser` in `parser::Parser::new()`), an imported module (`os.path`
//! in `os.path.join()`), a receiver (`self`, `this`, `p` in `p.parse()`) or a type
//! (`Parser.create()`). The resolver looks it up in the file's imports first (see
//! `index::resolve`).
//!
//! Imports are not in the tags query: the [`Language::imports`] hook reads them from the syntax
//! tree, and [`Language::module_files`] says which files an import's module is.
//!
//! C and C++ declarators nest to any depth (`char *(*f(int))[3]`), which a query can't follow. For
//! them the query captures whole declarators and expressions, and two more hooks,
//! [`Language::definitions`] and [`Language::reference`], find the names inside.
//!
//! The language is chosen by a file's extension alone. A `.h` file may be either C or C++ and is
//! parsed as C++, whose grammar reads most C headers too.

pub mod ancestry;
pub mod blood;
pub mod c;
pub mod common;
pub mod go;
pub mod modules;
pub mod python;
pub mod rust;
pub mod ts;

use std::borrow::Cow;
use std::ops::Range;
use std::path::Path;

use crate::index::extract::definition_name;
use crate::model::{Import, Marks, NodeKind};
pub use ancestry::Ancestry;
pub use modules::FileSet;

/// One symbol a definition capture declares (see [`Language::definitions`]).
pub struct Declared<'t> {
    pub kind: NodeKind,
    /// The bare name: `bar` for `void ns::Foo::bar() {}`.
    pub name: String,
    /// The bytes of the name, which are then not a reference.
    pub name_bytes: Range<usize>,
    /// The whole definition: its span, and what the `signature` and `doc` hooks are given. May be
    /// wider than the captured node (a C++ template's `template <...>` line).
    pub node: tree_sitter::Node<'t>,
    /// See [`Language::receiver`].
    pub receiver: Option<String>,
    pub marks: Marks,
    /// Whether definitions inside its span are named under it.
    pub is_scope: bool,
    /// Which of the definitions around it it is named under.
    pub place: Place,
    /// Whether `receiver` is a namespace, so that a function declared on it is no method.
    pub on_namespace: bool,
    /// Where several symbols share `node`, the bytes that are this one's alone: `b = g()` in
    /// `int a = f(), b = g();`. A reference there is this symbol's; one in the shared part is
    /// every such symbol's.
    pub own: Option<Range<usize>>,
}

/// Which definition around it a definition is named under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// The one it is written in.
    Nested,
    /// The nearest module: a C++ `friend` function belongs to the namespace, not the class.
    Module,
    /// None: a macro has no scope.
    File,
}

/// What a reference capture names (see [`Language::reference`]).
pub struct Named {
    pub name: String,
    pub name_bytes: Range<usize>,
    pub qualifier: Option<String>,
}

/// One programming language the indexer understands.
pub trait Language: Send + Sync {
    /// A short stable id, stored in the index: `"rust"`.
    fn id(&self) -> &'static str;
    /// File extensions without the dot: `["rs"]`.
    fn extensions(&self) -> &'static [&'static str];
    /// The tree-sitter grammar.
    fn grammar(&self) -> tree_sitter::Language;
    /// The tags query (see the module docs for its captures).
    fn tags_query(&self) -> &'static str;

    /// What joins scopes in a qualified name: `Parser::new` in Rust, `Parser.new` in Python.
    fn scope_separator(&self) -> &'static str {
        "::"
    }

    /// The declaration of definition node `def` without its body.
    fn signature(&self, def: tree_sitter::Node<'_>, src: &[u8]) -> String {
        common::signature(def, src)
    }

    /// The doc comment of definition node `def`, comment markers stripped.
    fn doc(&self, def: tree_sitter::Node<'_>, src: &[u8]) -> Option<String> {
        common::doc_comment(def, src)
    }

    /// The type definition node `def` is declared on when it is not nested inside it, which
    /// goes before its name in its qualified name: `Parser` for Go's
    /// `func (p *Parser) Parse()`, so it is `Parser.Parse`, a method. Default: none.
    fn receiver(&self, _def: tree_sitter::Node<'_>, _src: &[u8]) -> Option<String> {
        None
    }

    /// The source to parse in place of `src`, the same length so that every byte keeps its place
    /// (names, signatures and docs are still read from `src`). C and C++ blank out macros the
    /// grammar can't read past. Default: `src` itself.
    fn prepare<'s>(&self, src: &'s [u8]) -> Cow<'s, [u8]> {
        Cow::Borrowed(src)
    }

    /// Why `range` of `src`, indexed as the whole source of the symbol `name`, may hold other code
    /// or only a part of it, so that it must not be overwritten; `None` if it is safe. For
    /// languages whose grammar can get a range wrong. Default: none.
    fn range_doubt(&self, _src: &[u8], _range: Range<usize>, _name: &str, _kind: NodeKind) -> Option<&'static str> {
        None
    }

    /// Definitions that `prepared`, what [`Language::prepare`] made of `src`, has lost, in a source
    /// of their own of the same length, to be parsed by itself. Default: none.
    fn set_aside(&self, _src: &[u8], _prepared: &[u8]) -> Option<Vec<u8>> {
        None
    }

    /// The symbols that definition node `def`, captured as `kind` with `name` as its name,
    /// declares: none if it is not a symbol after all, several for C's `int a, b;`. Called once
    /// for each node and kind. Default: the one the query says.
    fn definitions<'t>(
        &self,
        def: tree_sitter::Node<'t>,
        name: tree_sitter::Node<'t>,
        kind: NodeKind,
        src: &[u8],
        _ancestry: &Ancestry<'t>,
    ) -> Vec<Declared<'t>> {
        vec![Declared {
            kind,
            name: definition_name(&common::node_text(name, src)),
            name_bytes: name.byte_range(),
            node: def,
            receiver: self.receiver(def, src),
            marks: Marks::default(),
            is_scope: true,
            place: Place::Nested,
            on_namespace: false,
            own: None,
        }]
    }

    /// What a reference captured as `name`, reached through `qualifier`, names; `None` if it is
    /// no reference after all. Default: the text of both.
    fn reference<'t>(
        &self,
        name: tree_sitter::Node<'t>,
        qualifier: Option<tree_sitter::Node<'t>>,
        src: &[u8],
        _ancestry: &Ancestry<'t>,
    ) -> Option<Named> {
        Some(Named { name: common::node_text(name, src), name_bytes: name.byte_range(), qualifier: qualifier.map(|q| common::node_text(q, src)) })
    }

    /// Every import in the file whose syntax tree is `root` (see [`Import`] for what each field
    /// holds), in source order. Default: none.
    fn imports(&self, _root: tree_sitter::Node<'_>, _src: &[u8]) -> Vec<Import> {
        Vec::new()
    }

    /// The files, among `files`, that module `module` names when file `from` writes it: an
    /// [`Import::module`], or a qualifier's leading segments (`util` of `util::helper()`), joined
    /// with [`Language::scope_separator`]. `from` and the results are repository-relative and
    /// `/`-separated. Empty when it names nothing in the index (a standard-library or
    /// third-party module). Default: none.
    fn module_files(&self, _from: &str, _module: &str, _files: &FileSet) -> Vec<String> {
        Vec::new()
    }

    /// Whether the files in one directory share one scope, so they call each other's
    /// definitions without importing them (a Go package). Default: no.
    fn directory_is_module(&self) -> bool {
        false
    }
}

/// The registry of languages. Each language file exports `languages()`; this lists them.
pub struct Languages {
    langs: Vec<Box<dyn Language>>,
}

impl Languages {
    /// Every language symdex knows.
    pub fn all() -> Self {
        let mut langs = Vec::new();
        langs.extend(rust::languages());
        langs.extend(ts::languages());
        langs.extend(python::languages());
        langs.extend(go::languages());
        langs.extend(c::languages());
        langs.extend(blood::languages());
        Languages { langs }
    }

    /// Only the given languages (for tests).
    pub fn from_vec(langs: Vec<Box<dyn Language>>) -> Self {
        Languages { langs }
    }

    /// The language for a file, by its extension.
    pub fn for_path(&self, path: &Path) -> Option<&dyn Language> {
        let ext = path.extension()?.to_str()?;
        self.langs.iter().map(|l| l.as_ref()).find(|l| l.extensions().contains(&ext))
    }

    /// The language with id `id`.
    pub fn get(&self, id: &str) -> Option<&dyn Language> {
        self.langs.iter().map(|l| l.as_ref()).find(|l| l.id() == id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &dyn Language> {
        self.langs.iter().map(|l| l.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_registered_query_compiles() {
        for lang in Languages::all().iter() {
            let grammar = lang.grammar();
            if let Err(e) = tree_sitter::Query::new(&grammar, lang.tags_query()) {
                panic!("{}: {e}", lang.id());
            }
        }
    }

    #[test]
    fn languages_are_found_by_extension() {
        let langs = Languages::all();
        assert_eq!(langs.for_path(Path::new("src/main.rs")).map(|l| l.id()), Some("rust"));
        assert!(langs.for_path(Path::new("README.md")).is_none());
        assert!(langs.for_path(Path::new("Makefile")).is_none());
    }

    #[test]
    fn c_and_cpp_take_all_their_extensions() {
        let langs = Languages::all();
        let all = |id: &str| langs.get(id).unwrap().extensions().to_vec();
        assert_eq!(all("c"), ["c"]);
        assert_eq!(all("cpp"), ["cc", "cpp", "cxx", "c++", "hh", "hpp", "hxx", "h++", "h", "ipp", "tpp", "inl"]);
        for (id, ext) in [("c", "c"), ("cpp", "h")].into_iter().chain(all("cpp").into_iter().map(|ext| ("cpp", ext))) {
            assert_eq!(langs.for_path(Path::new(&format!("a.{ext}"))).map(|l| l.id()), Some(id), "{ext}");
        }
    }
}
