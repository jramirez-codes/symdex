//! C++ on its fixture repository (`tests/fixtures/cpp`): symbols, scopes and cross-file edges,
//! also into C.

mod common;

use symdex::index::index_repo;
use symdex::index::resolve::{CONFIDENCE_GLOB_IMPORT, CONFIDENCE_IMPORT, CONFIDENCE_SAME_FILE};
use symdex::lang::Languages;
use symdex::model::{EdgeKind, NodeKind};
use symdex::query::find_symbol;
use symdex::query::symbol_source::SymbolSelector;
use symdex::store::{SnapshotStore, Store};

const HPP: &str = "include/geo/shape.hpp";

#[test]
fn symbols_have_kinds_signatures_and_docs() {
    use NodeKind::*;
    let ix = common::index_fixture("cpp");
    for (name, kind, signature, doc) in [
        ("geo", Module, "namespace geo", None),
        ("geo::Shape", Class, "class Shape", Some("Anything with an area.")),
        ("geo::Shape::Shape", Method, "explicit Shape(std::string name)", None),
        ("geo::Shape::~Shape", Method, "virtual ~Shape()", None),
        ("geo::Shape::area", Method, "virtual double area() const = 0", Some("The area, in square units.")),
        ("geo::Shape::name", Method, "const std::string &name() const", None),
        ("geo::Shape::operator<", Method, "bool operator<(const Shape &other) const", None),
        ("geo::Square", Struct, "struct Square : public Shape", None),
        ("geo::Square::draw", Method, "void draw(Canvas &canvas) const", None),
        ("geo::scale", Function, "double scale(double length, int by = 2)", Some("Scales a length.")),
        ("geo::detail::math", Module, "namespace detail::math", None),
        ("geo::detail::math::kUnit", Constant, "constexpr double kUnit = 1.0", None),
        ("geo::detail::math::square", Function, "double square(double x)", None),
        ("geo::Box", Class, "template <typename T> class Box", Some("Holds one value.")),
        ("geo::Box::get", Method, "T get() const", None),
        ("geo::largest", Function, "template <typename T> T largest(T a, T b)", Some("The larger one.")),
        ("geo::Pair", TypeAlias, "using Pair = Box<Square>", None),
    ] {
        let id = format!("{HPP}::{name}");
        let n = ix.node(&id);
        assert_eq!((n.kind, n.signature.as_str(), n.doc.as_deref()), (kind, signature, doc), "{id}");
    }
    assert_eq!(ix.node(&format!("{HPP}::geo::Sized")).kind, Trait);
    for (id, kind, signature) in [
        ("include/geo/shape.inl::geo::Box::get", Method, "template <typename T> T Box<T>::get() const"),
        // Never the initializer list.
        ("src/shape.cpp::geo::Shape::Shape", Method, "Shape::Shape(std::string name)"),
        ("src/shape.cpp::geo::Shape::operator<", Method, "bool Shape::operator<(const Shape &other) const"),
        ("src/shape.cpp::geo::Canvas::line#2", Method, "void geo::Canvas::line(double)"),
        ("src/shape.cpp::operator<<", Function, "std::string &operator<<(std::string &out, const geo::Shape &shape)"),
        // An anonymous namespace adds no scope.
        ("src/shape.cpp::count", Function, "int count()"),
        ("src/legacy.h::legacy_init", Function, "int legacy_init(int level)"),
    ] {
        let n = ix.node(id);
        assert_eq!((n.kind, n.signature.as_str()), (kind, signature), "{id}");
    }
    assert_eq!(ix.node("include/geo/shape.inl::geo::Box::get").doc.as_deref(), Some("The value inside."));
    // Data members and guards are not symbols.
    assert!(!ix.nodes.iter().any(|n| ["name_", "value_", "LEGACY_H"].contains(&n.name.as_str())));
}

#[test]
fn a_templates_source_starts_at_its_template_line() {
    let ix = common::index_fixture("cpp");
    let n = ix.node(&format!("{HPP}::geo::largest"));
    let src = std::fs::read(common::fixture_dir("cpp").join(HPP)).unwrap();
    assert!(src[n.span.start_byte as usize..].starts_with(b"template <typename T>"));
}

#[test]
fn calls_through_a_header_reach_the_definition() {
    let ix = common::index_fixture("cpp");
    let run = "src/main.cpp::run";
    // Under `using namespace geo`, and declared in the header only.
    ix.assert_call(run, "src/shape.cpp::geo::Shape::parse", CONFIDENCE_IMPORT);
    // `new geo::Square(…)` is the class, not its constructor.
    ix.assert_call(run, &format!("{HPP}::geo::Square"), CONFIDENCE_IMPORT);
    // A template call, and a method defined in an included .inl.
    ix.assert_call(run, &format!("{HPP}::geo::largest"), CONFIDENCE_GLOB_IMPORT);
    ix.assert_call(run, "include/geo/shape.inl::geo::Box::get", CONFIDENCE_GLOB_IMPORT);
    ix.assert_call(run, "src/main.cpp::qualified", CONFIDENCE_IMPORT);
    // C++ calls C.
    ix.assert_call(run, "src/legacy.c::legacy_init", CONFIDENCE_GLOB_IMPORT);
    // `std::move` is not this file's `move`.
    assert_eq!(ix.edge(EdgeKind::Calls, run, "src/main.cpp::move"), None);
    assert_eq!(ix.calls_from(run).len(), 6, "{:?}", ix.calls_from(run));

    let qualified = "src/main.cpp::qualified";
    // Through the alias `g`.
    ix.assert_call(qualified, "src/shape.cpp::geo::detail::math::square", CONFIDENCE_IMPORT);
    ix.assert_call(qualified, "src/shape.cpp::geo::scale", CONFIDENCE_IMPORT);
}

#[test]
fn names_are_looked_up_from_the_scope_they_are_written_in() {
    let ix = common::index_fixture("cpp");
    // `detail::math::square` and `scale`, written inside `geo`.
    ix.assert_call("src/shape.cpp::geo::Square::area", "src/shape.cpp::geo::detail::math::square", CONFIDENCE_IMPORT);
    ix.assert_call("src/shape.cpp::geo::Square::draw", "src/shape.cpp::geo::scale", CONFIDENCE_SAME_FILE);
    ix.assert_call("src/shape.cpp::geo::Square::draw", "src/shape.cpp::geo::Canvas::line#2", CONFIDENCE_SAME_FILE);
    ix.assert_call("src/shape.cpp::geo::Shape::parse", "src/shape.cpp::count", CONFIDENCE_SAME_FILE);
}

#[test]
fn bases_and_types_resolve() {
    let ix = common::index_fixture("cpp");
    let square = format!("{HPP}::geo::Square");
    assert_eq!(ix.edge(EdgeKind::Implements, &square, &format!("{HPP}::geo::Shape")), Some(CONFIDENCE_SAME_FILE));
    // The forward-declared `Canvas` stands for the class in shape.cpp.
    assert_eq!(ix.edge(EdgeKind::References, &format!("{square}::draw"), "src/shape.cpp::geo::Canvas"), Some(CONFIDENCE_SAME_FILE));
}

fn write(root: &std::path::Path, path: &str, text: &str) {
    std::fs::write(root.join(path), text).unwrap();
}

#[test]
fn a_name_means_its_definition_and_a_class_not_its_constructor() {
    let mut store = SnapshotStore::open_in_memory(&common::fixture_dir("cpp")).unwrap();
    index_repo(&common::fixture_dir("cpp"), &mut store, &Languages::all()).unwrap();
    let find = |name: &str| find_symbol(&store, &SymbolSelector { id: None, name: Some(name.into()), file: None }).map(|n| n.id).unwrap();
    assert_eq!(find("Shape"), format!("{HPP}::geo::Shape"));
    assert_eq!(find("geo::Shape::Shape"), "src/shape.cpp::geo::Shape::Shape");
    assert_eq!(find("parse"), "src/shape.cpp::geo::Shape::parse");
    // Without its namespace.
    assert_eq!(find("Shape::parse"), "src/shape.cpp::geo::Shape::parse");
    assert_eq!(find("Canvas"), "src/shape.cpp::geo::Canvas");
}

/// A symbol's whole source is replaced: its `template` line, its export macro, and for a
/// `#define` not the newline after it.
#[test]
fn symbols_are_replaced_whole() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let langs = Languages::all();
    write(root, "a.hpp", "#define LIMIT 1\nAPI(int) run(int a);\ntemplate <class T>\nT id(T t) { return t; }\n");
    write(root, "a.cpp", "#include \"a.hpp\"\nAPI(int) run(int a) { return a; }\n");
    let mut store = SnapshotStore::open_in_memory(root).unwrap();
    index_repo(root, &mut store, &langs).unwrap();
    for (name, text) in [
        ("LIMIT", "#define LIMIT 2"),
        ("id", "template <class T>\nT id(T t) { return T(t); }"),
        // The definition, not the prototype.
        ("run", "API(int) run(int a) { return a + LIMIT; }"),
    ] {
        let selector = SymbolSelector { id: None, name: Some(name.into()), file: None };
        symdex::edit::replace_symbol(&mut store, &langs, &selector, text).unwrap();
    }
    let read = |path: &str| std::fs::read_to_string(root.join(path)).unwrap();
    assert_eq!(read("a.hpp"), "#define LIMIT 2\nAPI(int) run(int a);\ntemplate <class T>\nT id(T t) { return T(t); }\n");
    assert_eq!(read("a.cpp"), "#include \"a.hpp\"\nAPI(int) run(int a) { return a + LIMIT; }\n");
}

/// After each edit, the incremental index has the edges a fresh one has.
#[test]
fn incremental_edits_match_a_full_index() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let langs = Languages::all();
    write(root, "foo.hpp", "namespace a { class Foo { public: void go(); }; void f(); }\nnamespace b { void f(); }\nusing namespace a;\n");
    write(root, "foo.cpp", "#include \"foo.hpp\"\nvoid a::Foo::go() { f(); }\nvoid a::f() {}\nvoid b::f() {}\n");
    write(root, "main.cpp", "#include \"foo.hpp\"\nint main() { Foo x; x.go(); f(); }\n");
    let mut store = SnapshotStore::open_in_memory(root).unwrap();
    index_repo(root, &mut store, &langs).unwrap();
    let edits = [
        ("foo.hpp", "namespace a { class Foo { public: void go(); }; void f(); }\nnamespace b { void f(); }\nusing namespace b;\n", "foo.cpp::b::f"),
        ("foo.cpp", "#include \"foo.hpp\"\nvoid a::Foo::go() { f(); }\nvoid a::f() {}\n", "foo.hpp::b::f"),
        (
            "foo.hpp",
            "namespace a { class Foo { public: void go() {} }; void f(); }\nnamespace b { void f(); }\nusing namespace a;\n",
            "foo.cpp::a::f",
        ),
    ];
    for (file, text, f) in edits {
        write(root, file, text);
        index_repo(root, &mut store, &langs).unwrap();
        let mut fresh = SnapshotStore::open_in_memory(root).unwrap();
        index_repo(root, &mut fresh, &langs).unwrap();
        assert_eq!(store.counts().unwrap(), fresh.counts().unwrap());
        for path in ["foo.hpp", "foo.cpp", "main.cpp"] {
            for node in store.nodes_in_file(path).unwrap() {
                assert_eq!(store.edges_from(&node.id, None, 100).unwrap(), fresh.edges_from(&node.id, None, 100).unwrap(), "{}: {text}", node.id);
            }
        }
        let edges = store.edges_from("main.cpp::main", Some(EdgeKind::Calls), 100).unwrap();
        assert!(edges.iter().any(|e| e.to == f && e.confidence == CONFIDENCE_GLOB_IMPORT), "{text}: {edges:?}");
    }
}
