//! C on its fixture repository (`tests/fixtures/c`): symbols, header/source pairs and cross-file
//! edges.

mod common;

use symdex::index::index_repo;
use symdex::index::resolve::{CONFIDENCE_GLOB_IMPORT, CONFIDENCE_SAME_FILE, CONFIDENCE_UNIQUE};
use symdex::lang::Languages;
use symdex::model::{EdgeKind, NodeKind};
use symdex::query::find_symbol;
use symdex::query::symbol_source::SymbolSelector;
use symdex::store::{SnapshotStore, Store};

#[test]
fn symbols_have_kinds_signatures_and_docs() {
    use NodeKind::*;
    let ix = common::index_fixture("c");
    for (id, kind, signature, doc) in [
        ("include/util.h::MAX_ITEMS", Macro, "#define MAX_ITEMS 16", Some("The most items a list holds.")),
        ("include/util.h::MAX", Macro, "#define MAX(a, b)", Some("The larger of two values.")),
        ("include/util.h::List", Struct, "typedef struct List, *ListPtr", Some("A growable list.")),
        ("include/util.h::point", Struct, "struct point", Some("A point with a name.")),
        ("include/util.h::compare_fn", TypeAlias, "typedef int (*compare_fn)(const void *, const void *)", None),
        ("include/util.h::color", Enum, "enum color", None),
        ("include/util.h::number", Union, "union number", None),
        ("include/util.h::verbose", Variable, "extern int verbose", None),
        ("include/util.h::add", Function, "int add(int a, int b)", Some("Adds two numbers.")),
        ("include/util.h::describe", Function, "char *describe(const struct buffer *buf)", None),
        ("include/util.h::twice", Function, "static inline int twice(int a)", None),
        ("src/util.c::verbose", Variable, "int verbose = 0", None),
        ("src/util.c::NAMES", Constant, "static const char *const NAMES[]", None),
        ("src/util.c::buffer", Struct, "struct buffer", None),
        ("src/util.c::helper", Function, "static int helper(int a)", Some("Only this file's.")),
        ("src/util.c::add", Function, "int add(int a, int b)", Some("Adds, for real.")),
        ("src/util.c::describe", Function, "char *describe(const struct buffer *buf)", None),
    ] {
        let n = ix.node(id);
        assert_eq!((n.kind, n.signature.as_str(), n.doc.as_deref()), (kind, signature, doc), "{id}");
    }
    for id in ["include/util.h::ListPtr", "include/util.h::point_t"] {
        assert_eq!(ix.node(id).kind, TypeAlias, "{id}");
    }
    // Not symbols: include guards, enumerators, fields, locals.
    for id in ["include/util.h::UTIL_H", "include/util.h::RED", "include/util.h::color::RED", "include/util.h::List::len", "src/main.c::sum"] {
        assert!(!ix.has_node(id), "{id}");
    }
    // Both branches of an `#ifdef` are indexed.
    assert!(ix.has_node("src/util.c::list_push") && ix.has_node("src/util.c::list_push#2"));
}

#[test]
fn a_macros_source_ends_with_its_line() {
    let ix = common::index_fixture("c");
    let n = ix.node("include/util.h::MAX_ITEMS");
    assert_eq!(n.span.start_line, n.span.end_line);
}

#[test]
fn calls_through_a_header_reach_the_definition() {
    let ix = common::index_fixture("c");
    // Declared in util.h, defined in util.c, called from main.c: one edge, to the definition.
    assert_eq!(ix.calls_from("src/main.c::total"), [("src/util.c::add", CONFIDENCE_GLOB_IMPORT)]);
    assert_eq!(
        ix.calls_from("src/main.c::main"),
        [
            ("include/util.h::twice", CONFIDENCE_GLOB_IMPORT),
            ("src/main.c::helper", CONFIDENCE_SAME_FILE),
            ("src/main.c::total", CONFIDENCE_SAME_FILE),
            ("src/util.c::list_push", CONFIDENCE_GLOB_IMPORT),
        ]
    );
    // Even from the header that only declares it.
    ix.assert_call("include/util.h::twice", "src/util.c::add", CONFIDENCE_SAME_FILE);
    // Same-named static functions: each file's own.
    assert_eq!(ix.calls_from("src/util.c::add"), [("src/util.c::helper", CONFIDENCE_SAME_FILE)]);
    // A function-like macro.
    ix.assert_call("src/util.c::list_push#2", "include/util.h::MAX", CONFIDENCE_GLOB_IMPORT);
}

#[test]
fn types_resolve_to_their_definitions() {
    let ix = common::index_fixture("c");
    let uses = |from: &str, to: &str| ix.edge(EdgeKind::References, from, to);
    // `struct buffer;` in the header stands for the one in util.c.
    assert_eq!(uses("include/util.h::describe", "src/util.c::buffer"), Some(CONFIDENCE_SAME_FILE));
    assert_eq!(uses("include/util.h::describe", "include/util.h::buffer"), None);
    assert_eq!(uses("src/main.c::total", "include/util.h::List"), Some(CONFIDENCE_GLOB_IMPORT));
    assert_eq!(uses("src/main.c::main", "include/util.h::point_t"), Some(CONFIDENCE_GLOB_IMPORT));
}

fn indexed(files: &[(&str, &str)]) -> (tempfile::TempDir, SnapshotStore) {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files {
        write(dir.path(), path, text);
    }
    let mut store = SnapshotStore::open_in_memory(dir.path()).unwrap();
    index_repo(dir.path(), &mut store, &Languages::all()).unwrap();
    (dir, store)
}

fn write(root: &std::path::Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn calls(store: &dyn Store, from: &str) -> Vec<(String, f32)> {
    store.edges_from(from, Some(EdgeKind::Calls), 100).unwrap().into_iter().map(|e| (e.to, e.confidence)).collect()
}

#[test]
fn a_name_means_its_definition() {
    let (_dir, store) = indexed(&[
        ("foo.h", "struct foo;\nint run(struct foo *f);\n"),
        ("foo.c", "#include \"foo.h\"\nstruct foo { int a; };\nint run(struct foo *f) { return f->a; }\n"),
    ]);
    let find = |name: &str, file: Option<&str>| {
        find_symbol(&store, &SymbolSelector { id: None, name: Some(name.into()), file: file.map(str::to_string) }).map(|n| n.id).unwrap()
    };
    assert_eq!(find("run", None), "foo.c::run");
    assert_eq!(find("foo", None), "foo.c::foo");
    assert_eq!(find("run", Some("foo.h")), "foo.h::run");
}

#[test]
fn a_macro_around_a_function_does_not_hide_it() {
    let (_dir, store) = indexed(&[
        ("set.h", "#define setopt(a, b) setopt(a, b)\nint setopt(int a, ...);\n"),
        ("set.c", "#include \"set.h\"\n#undef setopt\nint setopt(int a, ...) { return a; }\n"),
        ("main.c", "#include \"set.h\"\nint main(void) { return setopt(1, 2); }\n"),
    ]);
    assert_eq!(calls(&store, "main.c::main"), [("set.c::setopt".to_string(), CONFIDENCE_GLOB_IMPORT)]);
}

#[test]
fn an_include_outside_the_repository_stops_nothing() {
    let (_dir, store) = indexed(&[
        ("a.c", "#include <stdio.h>\n#include \"gone.h\"\nint f(void) { puts(\"\"); return g(); }\n"),
        ("b.c", "int g(void) { return 1; }\n"),
        ("c.c", "static int h(void) { return 1; }\n"),
        ("d.c", "int k(void) { return h(); }\n"),
    ]);
    assert_eq!(calls(&store, "a.c::f"), [("b.c::g".to_string(), CONFIDENCE_UNIQUE)]);
    // Another file's static function can't be meant.
    assert_eq!(calls(&store, "d.c::k"), []);
}

/// After each edit, the incremental index has the edges a fresh one has.
#[test]
fn incremental_edits_match_a_full_index() {
    let (dir, mut store) = indexed(&[
        ("include/a.h", "int f(void);\n"),
        ("include/b.h", "static int g(void) { return 1; }\n"),
        ("src/a.c", "#include \"a.h\"\nint f(void) { return 1; }\n"),
        ("src/main.c", "#include \"a.h\"\nint main(void) { return f() + g(); }\n"),
    ]);
    let root = dir.path();
    let langs = Languages::all();
    assert_eq!(calls(&store, "src/main.c::main"), [("src/a.c::f".to_string(), CONFIDENCE_GLOB_IMPORT)]);
    let edits = [
        // main.c now sees b.h, though neither it nor any name in a.h changed.
        ("include/a.h", "#include \"b.h\"\nint f(void);\n", vec!["include/b.h::g", "src/a.c::f"]),
        ("src/a.c", "#include \"a.h\"\n", vec!["include/a.h::f", "include/b.h::g"]),
        ("src/a.c", "#include \"a.h\"\nint f(void) { return 2; }\n", vec!["include/b.h::g", "src/a.c::f"]),
        ("src/a.c", "#include \"a.h\"\nstatic int f(void) { return 2; }\n", vec!["include/a.h::f", "include/b.h::g"]),
        ("include/a.h", "int f(void);\n", vec!["include/a.h::f"]),
    ];
    for (file, text, expected) in edits {
        write(root, file, text);
        index_repo(root, &mut store, &langs).unwrap();
        let mut fresh = SnapshotStore::open_in_memory(root).unwrap();
        index_repo(root, &mut fresh, &langs).unwrap();
        for id in ["src/main.c::main", "src/a.c::f", "include/a.h::f", "include/b.h::g"] {
            assert_eq!(store.edges_from(id, None, 100).unwrap(), fresh.edges_from(id, None, 100).unwrap(), "{file}: {text}");
        }
        let mut found: Vec<String> = calls(&store, "src/main.c::main").into_iter().map(|(to, _)| to).collect();
        found.sort();
        assert_eq!(found, expected, "{file}: {text}");
    }
}
