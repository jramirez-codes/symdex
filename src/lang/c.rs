//! C and C++: one type, [`CFamily`], over two grammars.
//!
//! What the [`imports`](Language::imports) hook makes of a file's lines, for the resolver
//! (`index::resolve::c`) to read:
//!
//! | Line | `local` | `module` | `symbol` |
//! | --- | --- | --- | --- |
//! | `#include "a/b.h"` | `*` | `"a/b.h"`, quotes kept | |
//! | `#include <a/b.h>` | `*` | `<a/b.h>`, brackets kept | |
//! | `using namespace a::b;` | `*` | `a::b` | |
//! | `using a::b::f;` | `f` | `a::b` | `f` |
//! | `namespace fs = a::b;` | `fs` | `a::b` | |
//!
//! The quotes and brackets are what tell a file from a namespace:
//! [`module_files`](Language::module_files) gives files only for the first two.

use super::modules::{join, parent};
use super::{FileSet, Language};

/// One of the two languages.
pub struct CFamily {
    id: &'static str,
    extensions: &'static [&'static str],
    grammar: fn() -> tree_sitter::Language,
    tags_query: &'static str,
}

/// C.
pub const C: CFamily = CFamily { id: "c", extensions: &["c"], grammar: || tree_sitter_c::LANGUAGE.into(), tags_query: include_str!("queries/c.scm") };

/// C++, and `.h` headers: which of the two a header is can't be told from its extension, and this
/// grammar reads most C headers.
pub const CPP: CFamily = CFamily {
    id: "cpp",
    extensions: &["cc", "cpp", "cxx", "c++", "hh", "hpp", "hxx", "h++", "h", "ipp", "tpp", "inl"],
    grammar: || tree_sitter_cpp::LANGUAGE.into(),
    tags_query: include_str!("queries/cpp.scm"),
};

/// This file's languages, for the registry.
pub fn languages() -> Vec<Box<dyn Language>> {
    vec![Box::new(C), Box::new(CPP)]
}

impl Language for CFamily {
    fn id(&self) -> &'static str {
        self.id
    }

    fn extensions(&self) -> &'static [&'static str] {
        self.extensions
    }

    fn grammar(&self) -> tree_sitter::Language {
        (self.grammar)()
    }

    fn tags_query(&self) -> &'static str {
        self.tags_query
    }

    /// The file a quoted include names from the including file's directory; else, as for an angle
    /// include, those whose path ends in what is written, nearest to the including file (there
    /// is no build configuration to say which directories are searched).
    fn module_files(&self, from: &str, module: &str, files: &FileSet) -> Vec<String> {
        let quoted = module.strip_prefix('"').and_then(|m| m.strip_suffix('"'));
        let Some(path) = quoted.or_else(|| module.strip_prefix('<')?.strip_suffix('>')) else {
            return Vec::new();
        };
        if quoted.is_some()
            && let Some(beside) = join(parent(from), path).filter(|p| files.contains(p))
        {
            return vec![beside];
        }
        let mut tail = path;
        while let Some(rest) = tail.strip_prefix("./").or_else(|| tail.strip_prefix("../")) {
            tail = rest;
        }
        let mut found = files.ending_with(tail);
        let shared = |file: &str| parent(file).split('/').zip(parent(from).split('/')).take_while(|(a, b)| a == b).count();
        let nearest = found.iter().map(|f| shared(f)).max();
        found.retain(|f| Some(shared(f)) == nearest);
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn includes_name_files_and_namespaces_do_not() {
        let files = FileSet::new(["src/a.c", "src/util.h", "include/util.h", "include/net/sock.h", "lib/x/conf.h", "lib/y/conf.h", "ns/f.h"]);
        let found = |from: &str, module: &str| C.module_files(from, module, &files);
        assert_eq!(found("src/a.c", "\"util.h\""), ["src/util.h"]);
        assert_eq!(found("lib/x/b.c", "\"../../include/util.h\""), ["include/util.h"]);
        assert_eq!(found("src/a.c", "<net/sock.h>"), ["include/net/sock.h"]);
        assert_eq!(found("src/a.c", "\"../../gone/../net/sock.h\""), Vec::<String>::new());
        assert_eq!(found("lib/y/z.c", "<conf.h>"), ["lib/y/conf.h"]);
        assert_eq!(found("src/a.c", "<conf.h>"), ["lib/x/conf.h", "lib/y/conf.h"]);
        assert!(found("src/a.c", "<stdio.h>").is_empty());
        assert!(found("src/a.c", "ns").is_empty());
        assert!(found("src/a.c", "ns::f").is_empty());
    }
}
