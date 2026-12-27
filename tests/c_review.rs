//! C and C++ through the query layer and the edit, and what their presence must not change.

use symdex::edit::replace_symbol;
use symdex::index::index_repo;
use symdex::lang::Languages;
use symdex::model::EdgeKind;
use symdex::query::call_chain::{Direction, call_chain};
use symdex::query::callers::callers;
use symdex::query::editing::neighbours;
use symdex::query::outline::outline;
use symdex::query::search::search;
use symdex::query::symbol_source::SymbolSelector;
use symdex::query::usages::usages;
use symdex::query::{Page, find_symbol};
use symdex::savings::tokenizer::CharsDiv4;
use symdex::store::{SnapshotStore, Store};

fn indexed(files: &[(&str, &str)]) -> (tempfile::TempDir, SnapshotStore) {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let mut store = SnapshotStore::open_in_memory(dir.path()).unwrap();
    index_repo(dir.path(), &mut store, &Languages::all()).unwrap();
    (dir, store)
}

/// A function declared in a header, defined in one source file and called from another.
fn pair(header: &str, source: &str) -> (tempfile::TempDir, SnapshotStore) {
    indexed(&[
        (header, "typedef struct P { int x; } P;\nint get(P *p);\n"),
        (source, &format!("#include \"{header}\"\nint get(P *p) {{ return p->x; }}\n")),
        (
            &format!("main_{source}"),
            &format!("#include \"{header}\"\nstatic int run(P *p) {{ return get(p); }}\nint start(P *p) {{ return run(p); }}\n"),
        ),
    ])
}

#[test]
fn queries_reach_the_definition_behind_a_header() {
    for (header, source) in [("p.h", "p.c"), ("p.hpp", "p.cpp")] {
        let (_dir, store) = pair(header, source);
        let get = find_symbol(&store, &SymbolSelector { id: None, name: Some("get".into()), file: None }).unwrap();
        assert_eq!(get.id, format!("{source}::get"));
        let (run, start) = (format!("main_{source}::run"), format!("main_{source}::start"));
        let page = Page::default();

        let found = callers(&store, &CharsDiv4, &get.id, &page).unwrap();
        let from: Vec<_> = found.items.iter().map(|r| (r.edge.from.as_str(), r.line)).collect();
        assert_eq!(from, [(run.as_str(), 2)]);
        let found = usages(&store, &CharsDiv4, &get.id, &page).unwrap();
        assert!(found.items.iter().any(|r| r.edge.from == run));
        // The type is declared in the header and used by the definition.
        let found = usages(&store, &CharsDiv4, &format!("{header}::P"), &page).unwrap();
        assert!(found.items.iter().any(|r| r.edge.from == get.id), "{header}");

        let chain = call_chain(&store, &CharsDiv4, &start, Direction::Callees, 3, &page).unwrap();
        let steps: Vec<_> = chain.items.iter().map(|s| (s.edge.from.as_str(), s.edge.to.as_str())).collect();
        assert_eq!(steps, [(start.as_str(), run.as_str()), (run.as_str(), get.id.as_str())]);

        let near = neighbours(&store, &get).unwrap();
        let near: Vec<_> = near.iter().map(|(relation, _, n)| (*relation, n.id.clone())).collect();
        assert!(near.contains(&("caller", run.clone())), "{near:?}");
        assert!(near.contains(&("type", format!("{header}::P"))), "{near:?}");
        assert!(store.edges_to(&format!("{header}::get"), Some(EdgeKind::Calls), 10).unwrap().is_empty());

        // Search lists both, the prototype and the definition.
        let found = search(&store, &CharsDiv4, "get", None, None, &page).unwrap();
        let ids: Vec<_> = found.items.iter().map(|n| n.id.clone()).collect();
        assert!(ids.contains(&get.id) && ids.contains(&format!("{header}::get")), "{ids:?}");

        let files = outline(&store, &CharsDiv4, None, &page).unwrap().items;
        let top = |path: &str| files.iter().find(|f| f.file.path == path).unwrap().top_level.clone();
        assert!(top(header).contains(&"get".to_string()) && top(header).contains(&"P".to_string()));
        assert_eq!(top(source), ["get"]);
    }
}

#[test]
fn the_outline_lists_every_symbol_of_one_declaration() {
    let (_dir, store) =
        indexed(&[("a.c", "int a, b;\nstruct S { int x; } s;\ntypedef struct { int y; } T, *PT;\n"), ("a.go", "package a\n\nvar c, d int\n")]);
    let files = outline(&store, &CharsDiv4, None, &Page::default()).unwrap().items;
    assert_eq!(files[0].top_level, ["a", "b", "S", "s", "PT", "T"]);
    // Other languages list the first of a shared range, as before.
    assert_eq!(files[1].top_level, ["c"]);
}

fn removed(file: &str, before: &str, name: &str, text: &str) -> Vec<String> {
    let (_dir, mut store) = indexed(&[(file, before)]);
    let selector = SymbolSelector { id: Some(format!("{file}::{name}")), ..SymbolSelector::default() };
    replace_symbol(&mut store, &Languages::all(), &selector, text).unwrap().removed
}

#[test]
fn replacing_one_of_several_says_which_are_gone() {
    assert_eq!(removed("a.c", "int a, b, c;\n", "a", "int a;"), ["b", "c"]);
    assert_eq!(removed("a.c", "int a, b;\n", "a", "long a, b;"), Vec::<String>::new());
    assert_eq!(removed("a.c", "int a, b;\n", "a", "int a;\nint b;"), Vec::<String>::new());
    assert_eq!(removed("a.c", "struct S { int x; } s;\n", "s", "int s;"), ["S"]);
    assert_eq!(removed("a.c", "typedef struct { int y; } T, *PT;\n", "T", "typedef int T;"), ["PT"]);
    // What is nested in the replaced symbol is part of it.
    assert_eq!(removed("a.cpp", "struct S { void f() {} };\n", "S", "struct S {};"), Vec::<String>::new());
    assert_eq!(removed("a.rs", "fn outer() { fn inner() {} }\n", "outer", "fn outer() {}"), Vec::<String>::new());
}

#[test]
fn c_files_do_not_change_go_or_typescript_imports() {
    let (_dir, store) = indexed(&[
        ("main.go", "package main\n\nimport \"example.com/m/native/util\"\n\nfunc main() { util.Do() }\n"),
        ("util/util.go", "package util\n\nfunc Do() {}\n"),
        ("native/util/x.c", "int x(void) { return 0; }\n"),
        ("web/a.ts", "import { x } from \"./x.c\";\nexport function run() { x(); }\n"),
        ("web/x.c", "int y(void) { return 0; }\n"),
    ]);
    let calls = |from: &str| -> Vec<String> { store.edges_from(from, Some(EdgeKind::Calls), 10).unwrap().into_iter().map(|e| e.to).collect() };
    assert_eq!(calls("main.go::main"), ["util/util.go::Do"]);
    let imports = Languages::all();
    let ts = imports.get("typescript").unwrap();
    let files = symdex::lang::modules::FileSet::new(["web/a.ts", "web/x.c"]);
    assert!(ts.module_files("web/a.ts", "./x.c", &files).is_empty());
}

#[test]
fn a_define_in_a_body_is_not_at_the_outlines_top_level() {
    let (_dir, store) = indexed(&[
        ("a.c", "int f(void) {\n#define IN_F 1\n    return IN_F;\n}\n#define TOP 2\n"),
        ("b.cpp", "namespace n {\nstruct S { void g() {\n#define IN_G 1\n} };\n}\nTEST(Foo, Bar) {\n#define IN_TEST 1\n}\n"),
    ]);
    let files = outline(&store, &CharsDiv4, None, &Page::default()).unwrap().items;
    assert_eq!(files[0].top_level, ["f", "TOP"]);
    for name in ["IN_F", "IN_G", "IN_TEST"] {
        assert!(files.iter().all(|f| !f.top_level.iter().any(|t| t == name)), "{name}: {:?}", files[1].top_level);
    }
}

#[test]
fn search_lists_the_definition_a_lookup_by_name_finds() {
    let header = "namespace ns { namespace in { class Foo { public: void bar(); }; } }\n";
    let ways = [
        ("using namespace ns::in;\n", "void Foo::bar() {}"),
        ("using ns::in::Foo;\n", "void Foo::bar() {}"),
        ("namespace L = ns::in;\n", "void L::Foo::bar() {}"),
        ("namespace ns {\n", "void in::Foo::bar() {}\n}"),
    ];
    for (using, definition) in ways {
        let (_dir, store) = indexed(&[("foo.h", header), ("foo.cpp", &format!("#include \"foo.h\"\n{using}{definition}\n"))]);
        let found = find_symbol(&store, &SymbolSelector { id: None, name: Some("ns::in::Foo::bar".into()), file: None }).unwrap();
        assert_eq!(found.file, "foo.cpp", "{using}{definition}");
        for pattern in ["ns::in::Foo::bar", "in::Foo::bar", "Foo::bar", "bar"] {
            let page = search(&store, &CharsDiv4, pattern, None, None, &Page::default()).unwrap();
            let ids: Vec<_> = page.items.iter().map(|n| n.id.as_str()).collect();
            assert!(ids.contains(&found.id.as_str()), "{using}{definition}: {pattern}: {ids:?}");
        }
        // The kind and path filters still hold.
        let only = search(&store, &CharsDiv4, "ns::in::Foo::bar", None, Some("foo.h"), &Page::default()).unwrap();
        assert!(only.items.iter().all(|n| n.file == "foo.h"));
    }
}

#[test]
fn search_ranks_a_partial_path_no_higher_than_other_substrings() {
    // Longer names, found only by their ends, stay behind shorter ones of any language.
    let (_dir, store) = indexed(&[
        ("x.rs", "pub mod x { pub struct Token; impl Token { pub fn make() {} } }\npub fn free_make() {}\n"),
        (
            "a.hpp",
            "namespace deeply { namespace nested { namespace space {\nstruct Token { static void make(); };\nstruct Box {\n  void\n  open() {}\n};\n}}}\n",
        ),
        ("a.cpp", "#include \"a.hpp\"\nusing namespace deeply::nested;\nvoid space::Token::make() {}\n"),
        ("y.rs", "pub mod y { pub struct Box; impl Box { pub fn open() {} } }\n"),
    ]);
    let ids = |pattern: &str| -> Vec<String> {
        search(&store, &CharsDiv4, pattern, None, None, &Page::default()).unwrap().items.into_iter().map(|n| n.id).collect()
    };
    for (pattern, rust) in [("Token::make", "x.rs::x::Token::make"), ("Box::open", "y.rs::y::Box::open")] {
        let found = ids(pattern);
        assert_eq!(found[0], rust, "{pattern}: {found:?}");
    }
    // The definition written under `using` is still listed, by the whole name and by its end.
    let whole = ids("deeply::nested::space::Token::make");
    assert!(whole.contains(&"a.cpp::space::Token::make".to_string()), "{whole:?}");
    for pattern in ["nested::space::Token::make", "Token::make"] {
        assert!(ids(pattern).contains(&"a.cpp::space::Token::make".to_string()), "{pattern}");
    }
}

#[test]
fn search_ranks_a_partial_path_to_a_member_of_a_nested_class_the_same_way() {
    // A class in a class, a template and a free function, declared in a .h and defined in a .cpp.
    let (_dir, store) = indexed(&[
        ("k.rs", "pub mod k { pub struct Key; impl Key { pub fn get() {} } }\n"),
        ("l.rs", "pub mod l { pub fn sort() {} }\npub fn pad_to_make_the_name_long_enough() {}\n"),
        (
            "b.h",
            "namespace outermost { namespace middle {\nclass Wrap {\n public:\n  template <class T>\n  struct Key { void get(); };\n};\nnamespace l { void sort(); }\n}}\n",
        ),
        (
            "b.cpp",
            "#include \"b.h\"\nusing namespace outermost;\nusing namespace outermost::middle;\ntemplate <class T>\nvoid\nWrap::Key<T>::get() {}\nvoid middle::l::sort() {}\n",
        ),
    ]);
    let first = |pattern: &str| search(&store, &CharsDiv4, pattern, None, None, &Page::default()).unwrap().items[0].id.clone();
    assert_eq!(first("Key::get"), "k.rs::k::Key::get");
    assert_eq!(first("l::sort"), "l.rs::l::sort");
    // Paired to exactly the pattern, the definition is an exact match.
    let whole = first("outermost::middle::Wrap::Key::get");
    assert!(whole.starts_with("b."), "{whole}");
}
