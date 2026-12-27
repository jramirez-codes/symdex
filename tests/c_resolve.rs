//! C and C++ resolution from real source: out-of-line definitions, using-declarations, method
//! calls and includes.

use std::path::Path;

use symdex::index::index_repo;
use symdex::lang::Languages;
use symdex::model::{EdgeKind, NodeKind};
use symdex::query::find_symbol;
use symdex::query::symbol_source::SymbolSelector;
use symdex::store::Store;
use symdex::store::snapshot::SnapshotStore;

/// A repository of `files`, and its index.
struct Repo {
    dir: tempfile::TempDir,
    store: SnapshotStore,
}

impl Repo {
    fn new(files: &[(&str, &str)]) -> Repo {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            write(dir.path(), path, text);
        }
        let store = fresh(dir.path());
        Repo { dir, store }
    }

    /// Write `text` to `path`, index again, and check every edge against a fresh index.
    fn edit(&mut self, path: &str, text: &str) {
        write(self.dir.path(), path, text);
        index_repo(self.dir.path(), &mut self.store, &Languages::all()).unwrap();
        let fresh = fresh(self.dir.path());
        assert_eq!(edges(&self.store), edges(&fresh), "after writing {path}: {text}");
    }

    /// Where the calls from `from` go.
    fn calls(&self, from: &str) -> Vec<String> {
        let mut to: Vec<String> = self.store.edges_from(from, Some(EdgeKind::Calls), 100).unwrap().into_iter().map(|e| e.to).collect();
        to.sort();
        to
    }

    fn find(&self, name: &str) -> String {
        let selector = SymbolSelector { id: None, name: Some(name.into()), file: None };
        find_symbol(&self.store, &selector).map_or_else(|e| e.to_string(), |n| n.id)
    }
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn fresh(root: &Path) -> SnapshotStore {
    let mut store = SnapshotStore::open_in_memory(root).unwrap();
    index_repo(root, &mut store, &Languages::all()).unwrap();
    store
}

/// Every edge, and every symbol's kind, as text.
fn edges(store: &SnapshotStore) -> Vec<String> {
    let mut all = Vec::new();
    for file in store.files(None, 0, 1000).unwrap() {
        for node in store.nodes_in_file(&file.path).unwrap() {
            all.push(format!("{} {:?}", node.id, node.kind));
            all.extend(store.edges_from(&node.id, None, 100).unwrap().iter().map(|e| format!("{e:?}")));
        }
    }
    all.sort();
    all
}

const HEADER: &str = "namespace ns {\nclass Foo {\n public:\n  Foo();\n  ~Foo();\n  void bar();\n  bool operator==(const Foo& o) const;\n  static int count;\n  class Inner;\n};\nvoid loose();\n}\n";
const MAIN: &str = "#include \"foo.h\"\nvoid go() { ns::Foo::bar(); }\n";

#[test]
fn a_definition_pairs_with_its_declaration_however_it_reaches_the_namespace() {
    for (opening, scope) in [("using namespace ns;", "Foo"), ("using ns::Foo;", "Foo"), ("namespace L = ns;", "L::Foo")] {
        let source = format!("#include \"foo.h\"\n{opening}\nvoid {scope}::bar() {{}}\n");
        let repo = Repo::new(&[("foo.h", HEADER), ("foo.cpp", &source), ("main.cpp", MAIN)]);
        let definition = format!("foo.cpp::{scope}::bar");
        assert_eq!(repo.calls("main.cpp::go"), [definition.as_str()], "{opening}");
        for name in ["ns::Foo::bar".to_string(), format!("{scope}::bar"), "bar".to_string()] {
            assert_eq!(repo.find(&name), definition, "{opening} {name}");
        }
    }
}

#[test]
fn members_of_every_kind_pair() {
    let source = "#include \"foo.h\"\nusing namespace ns;\nFoo::Foo() {}\nFoo::~Foo() {}\n\
                  bool Foo::operator==(const Foo& o) const { return true; }\nint Foo::count = 0;\n\
                  class Foo::Inner { public: void poke(); };\nvoid Foo::Inner::poke() {}\nvoid loose() {}\n";
    let repo = Repo::new(&[("foo.h", HEADER), ("foo.cpp", source)]);
    assert_eq!(repo.find("ns::Foo::Foo"), "foo.cpp::Foo::Foo");
    assert_eq!(repo.find("ns::Foo::~Foo"), "foo.cpp::Foo::~Foo");
    assert_eq!(repo.find("ns::Foo::operator=="), "foo.cpp::Foo::operator==");
    assert_eq!(repo.find("ns::Foo::count"), "foo.cpp::Foo::count");
    assert_eq!(repo.find("ns::Foo::Inner"), "foo.cpp::Foo::Inner");
    // The second of its name: the class body declares it first.
    assert_eq!(repo.find("ns::Foo::Inner::poke"), "foo.cpp::Foo::Inner::poke#2");
    // Written without a qualifier, it is a new `::loose`.
    assert_eq!(repo.find("ns::loose"), "foo.h::ns::loose");
}

#[test]
fn a_definition_that_could_be_two_things_is_not_paired() {
    let header = "namespace a { void f(); struct S { void g(); }; }\nnamespace b { struct S { void g(); }; }\n";
    let source = "#include \"h.h\"\nusing namespace a;\nusing namespace b;\nvoid S::g() {}\n";
    let repo = Repo::new(&[("h.h", header), ("s.cpp", source), ("m.cpp", "#include \"h.h\"\nvoid go() { a::S::g(); }\n")]);
    assert_eq!(repo.calls("m.cpp::go"), ["h.h::a::S::g"]);
    // Nor one whose declaration the file doesn't see.
    let repo = Repo::new(&[("h.h", header), ("s.cpp", "using namespace a;\nvoid S::g() {}\n")]);
    assert_eq!(repo.find("a::S::g"), "h.h::a::S::g");
}

#[test]
fn pairing_follows_edits() {
    let source = "#include \"foo.h\"\nusing namespace ns;\nvoid Foo::bar() { loose(); }\n";
    let mut repo = Repo::new(&[("foo.h", HEADER), ("foo.cpp", source), ("main.cpp", MAIN), ("l.cpp", "namespace other { void loose() {} }\n")]);
    assert_eq!(repo.calls("main.cpp::go"), ["foo.cpp::Foo::bar"]);
    // The `using` line.
    repo.edit("foo.cpp", "#include \"foo.h\"\nvoid Foo::bar() { loose(); }\n");
    assert_eq!(repo.calls("main.cpp::go"), ["foo.h::ns::Foo::bar"]);
    repo.edit("foo.cpp", source);
    assert_eq!(repo.calls("main.cpp::go"), ["foo.cpp::Foo::bar"]);
    // The header's declaration.
    repo.edit("foo.h", &HEADER.replace("  void bar();\n", ""));
    assert!(repo.calls("main.cpp::go").is_empty());
    repo.edit("foo.h", HEADER);
    assert_eq!(repo.calls("main.cpp::go"), ["foo.cpp::Foo::bar"]);
    // The definition.
    repo.edit("foo.cpp", "#include \"foo.h\"\nusing namespace ns;\nvoid Foo::baz() { loose(); }\n");
    assert_eq!(repo.calls("main.cpp::go"), ["foo.h::ns::Foo::bar"]);
    repo.edit("foo.cpp", source);
    assert_eq!(repo.calls("main.cpp::go"), ["foo.cpp::Foo::bar"]);
}

#[test]
fn a_using_declaration_of_something_unindexed_means_nothing_else() {
    let source = "using std::swap;\nusing std::string;\nnamespace my { class string {}; void swap(int, int) {} }\n\
                  void go() { int a, b; swap(a, b); string s; }\n";
    let repo = Repo::new(&[("a.cpp", source)]);
    assert!(repo.store.edges_from("a.cpp::go", None, 100).unwrap().is_empty(), "{:?}", edges(&repo.store));
}

#[test]
fn a_bare_call_means_a_method_only_inside_a_class() {
    let db = "namespace lib { class Db { public: void close(int); }; }\n";
    let run = "namespace app { void run(int fd) { close(fd); } }\n";
    let repo = Repo::new(&[("db.h", db), ("run.cpp", run)]);
    assert!(repo.calls("run.cpp::app::run").is_empty());
    // The class is declared in another file than the method that calls.
    let mut repo = Repo::new(&[("db.h", db), ("foo.h", "class Foo { void go(); };\n"), ("foo.cpp", "void Foo::go() { close(1); }\n")]);
    assert_eq!(repo.calls("foo.cpp::Foo::go"), ["db.h::lib::Db::close"]);
    // With `Foo` a namespace, `go` is a free function.
    repo.edit("foo.h", "namespace Foo { void go(); }\n");
    assert!(repo.calls("foo.cpp::Foo::go").is_empty());
}

#[test]
fn a_header_with_no_symbols_is_still_the_one_included() {
    let other = "static int helper(void) { return 1; }\n";
    let main = "#include \"defs.h\"\nint go(void) { return helper(); }\n";
    let mut repo = Repo::new(&[("a/defs.h", "enum { A, B };\n"), ("b/defs.h", other), ("a/main.c", main)]);
    assert!(repo.calls("a/main.c::go").is_empty(), "{:?}", repo.calls("a/main.c::go"));
    // Gone, the other one is what is left; back, it isn't.
    std::fs::remove_file(repo.dir.path().join("a/defs.h")).unwrap();
    repo.edit("b/defs.h", other);
    assert_eq!(repo.calls("a/main.c::go"), ["b/defs.h::helper"]);
    repo.edit("a/defs.h", "\n");
    assert!(repo.calls("a/main.c::go").is_empty());
}

#[test]
fn an_include_of_a_file_that_is_not_c_is_not_followed() {
    let definitions = "namespace ns { void f() {} }\nnamespace other { void f() {} }\n";
    let mut repo = Repo::new(&[("f.cpp", definitions), ("m.cpp", "#include \"gen.py\"\nvoid go() { f(); }\n"), ("gen.py", "x = 1\n")]);
    repo.edit("gen.py", "from ns import *\n");
}

/// GoogleTest derives a class from the fixture around the body of each `TEST_F`.
#[test]
fn a_test_is_inside_its_fixture() {
    let fixture = "namespace n { struct DBTest { void Put(int k); void Reopen(); }; struct Model { void Put(int k); void Drop(); }; }\n";
    let mut repo = Repo::new(&[
        ("fixture.h", fixture),
        ("t.cpp", "#include \"fixture.h\"\nnamespace n {\nTEST_F(DBTest, Writes) { Put(1); Reopen(); }\nTEST(DBTest, Plain) { Put(1); }\n}\n"),
    ]);
    let test = "t.cpp::n::TEST_F(DBTest, Writes)";
    let both = ["fixture.h::n::DBTest::Put", "fixture.h::n::DBTest::Reopen"];
    assert_eq!(repo.calls(test), both);
    assert!(repo.calls("t.cpp::n::TEST(DBTest, Plain)").is_empty());
    // Its own names come first.
    repo.edit("u.cpp", "TEST_F(Env, One) { struct State {}; State s; }\nTEST_F(Env, Two) { struct State {}; State s; }\nstruct Env {};\n");
    let uses = edges(&repo.store).into_iter().filter(|e| e.starts_with("Edge") && e.contains("One") && e.contains("State")).count();
    assert_eq!(uses, 1);
    repo.edit("fixture.h", &fixture.replace("DBTest", "Other"));
    assert!(repo.calls(test).is_empty());
    repo.edit("fixture.h", fixture);
    assert_eq!(repo.calls(test), both);
}

/// Only the header says that `ns` is a namespace and `Foo` a class.
#[test]
fn a_function_of_a_namespace_is_no_method() {
    let header = "namespace out { namespace ns { void f(); class Foo { void g(); }; } }\n";
    let mut repo = Repo::new(&[("a.h", header), ("a.cpp", "#include \"a.h\"\nvoid out::ns::f() {}\nvoid out::ns::Foo::g() {}\n")]);
    repo.edit("b.cpp", "using namespace out;\nvoid ns::h() {}\n");
    let kind = |repo: &Repo, id: &str| repo.store.node(id).unwrap().unwrap().kind;
    let kinds = |repo: &Repo| ["a.cpp::out::ns::f", "a.cpp::out::ns::Foo::g", "b.cpp::ns::h"].map(|id| kind(repo, id));
    assert_eq!(kinds(&repo), [NodeKind::Function, NodeKind::Method, NodeKind::Function]);
    // The sources aren't touched when the header changes.
    repo.edit("a.h", "namespace out { class ns { void f(); void h(); class Foo { void g(); }; }; }\n");
    assert_eq!(kinds(&repo), [NodeKind::Method, NodeKind::Method, NodeKind::Method]);
    repo.edit("a.h", header);
    assert_eq!(kinds(&repo), [NodeKind::Function, NodeKind::Method, NodeKind::Function]);
}

const DB: &str = "namespace lib { class Db { public: void close(int); }; }\n";

#[test]
fn a_method_says_it_is_one_and_a_struct_of_the_same_name_does_not() {
    let out = "namespace x { void D::out() { close(1); } }\n";
    let epoll = "struct epoll { int x; };\nint epoll(int fd) { close(fd); return 0; }\n";
    let repo = Repo::new(&[("db.h", DB), ("out.cpp", out), ("e.cpp", epoll)]);
    assert_eq!(repo.calls("out.cpp::x::D::out"), ["db.h::lib::Db::close"]);
    assert!(repo.calls("e.cpp::epoll#2").is_empty(), "{:?}", edges(&repo.store));
}

#[test]
fn a_using_declaration_ends_a_search_only_where_it_holds() {
    let base = "struct D : B { using Base::size; void in() { size(1); } };\nstruct Base { void size(int); };\n";
    let size = "void size(int n) {}\n";
    let main = "#include \"d.h\"\n#include \"size.h\"\nvoid go() { size(1); }\n";
    let repo = Repo::new(&[("d.h", base), ("size.h", size), ("m.cpp", main)]);
    assert_eq!(repo.calls("m.cpp::go"), ["size.h::size"]);
    assert_eq!(repo.calls("d.h::D::in"), ["d.h::Base::size"]);

    // In a block: the lines after it, and no others.
    let block = "int max(int a, int b) { return a; }\n\
                 void p() { max(3, 4); { using std::max; max(1, 2); } }\n\
                 void q() { max(1, 2); }\n\
                 void r() {\n  using std::max;\n  max(1, 2);\n}\n";
    let mut repo = Repo::new(&[("a.cpp", block)]);
    assert_eq!(repo.calls("a.cpp::q"), ["a.cpp::max"]);
    assert!(repo.calls("a.cpp::r").is_empty());
    // Its lines move.
    repo.edit("a.cpp", &format!("\n\n{block}"));
    assert!(repo.calls("a.cpp::r").is_empty());

    // In a namespace: inside it, however often it is opened, and nowhere else.
    let spaces = "namespace b { void move2(int) {} }\nnamespace a { using std::move2; void in() { move2(1); } }\n\
                  using namespace b;\nvoid out() { move2(1); }\n";
    let mut repo = Repo::new(&[("n.h", spaces), ("o.cpp", "#include \"n.h\"\nnamespace a { void too() { move2(1); } }\n")]);
    assert!(repo.calls("n.h::a::in").is_empty());
    assert!(repo.calls("o.cpp::a::too").is_empty());
    assert_eq!(repo.calls("n.h::out"), ["n.h::b::move2"]);
    repo.edit("n.h", &spaces.replace("using std::move2;", ""));
    assert_eq!(repo.calls("o.cpp::a::too"), ["n.h::b::move2"]);
}

#[test]
fn using_namespace_and_aliases_hold_where_they_are_written() {
    let header = "namespace a { void f() {} }\nnamespace b { void f() {} }\n";
    let source = "#include \"h.h\"\nvoid one() { using namespace a; f(); }\nvoid two() { namespace n = b; n::f(); }\n\
                  namespace c { using namespace b; void three() { f(); } }\n";
    let repo = Repo::new(&[("h.h", header), ("s.cpp", source)]);
    assert_eq!(repo.calls("s.cpp::one"), ["h.h::a::f"]);
    assert_eq!(repo.calls("s.cpp::two"), ["h.h::b::f"]);
    assert_eq!(repo.calls("s.cpp::c::three"), ["h.h::b::f"]);
}

#[test]
fn a_fixture_is_found_through_other_names_for_it() {
    let fixture = "namespace n { struct FooTest { void Put(int k); }; struct Other { void Put(int k); }; }\n";
    let aliases = "#include \"f.h\"\nnamespace n {\nusing FooDeathTest = FooTest;\ntypedef FooDeathTest Again;\n}\n";
    let tests = "#include \"a.h\"\nusing Local = n::FooTest;\nTEST_F(Local, A) { Put(1); }\n\
                 namespace n {\nTEST_F(Again, B) { Put(2); }\n}\nusing namespace n;\nTEST_F(FooTest, C) { Put(3); }\n\
                 TEST_F(FooDeathTest, D) { Put(4); }\n";
    let mut repo = Repo::new(&[("f.h", fixture), ("a.h", aliases), ("t.cpp", tests)]);
    let put = ["f.h::n::FooTest::Put"];
    let names = ["t.cpp::TEST_F(Local, A)", "t.cpp::n::TEST_F(Again, B)", "t.cpp::TEST_F(FooTest, C)", "t.cpp::TEST_F(FooDeathTest, D)"];
    for test in names {
        assert_eq!(repo.calls(test), put, "{test}");
    }
    // An edit further down the chain reaches the tests, which name neither end of it.
    repo.edit("a.h", &aliases.replace("= FooTest", "= Other"));
    assert_eq!(repo.calls(names[1]), ["f.h::n::Other::Put"]);
    repo.edit("a.h", aliases);
    repo.edit("f.h", &fixture.replace("struct FooTest", "struct Gone"));
    assert_ne!(repo.calls(names[1]), put);
}

#[test]
fn usings_that_build_on_each_other_still_pair() {
    let header = "namespace a { namespace b { class Foo { public: void f(); void g(); }; } }\n";
    let two = "#include \"h.h\"\nusing namespace a;\nusing namespace b;\nvoid Foo::f() {}\n";
    let inside = "#include \"h.h\"\nnamespace a {\nusing b::Foo;\nvoid Foo::g() {}\n}\n";
    let repo = Repo::new(&[("h.h", header), ("two.cpp", two), ("in.cpp", inside)]);
    assert_eq!(repo.find("a::b::Foo::f"), "two.cpp::Foo::f");
    assert_eq!(repo.find("a::b::Foo::g"), "in.cpp::a::Foo::g");
}

/// The class that befriends `a::helper` neither declares it nor takes its calls.
#[test]
fn a_qualified_friend_leaves_the_calls_to_the_real_function() {
    let repo = Repo::new(&[
        ("a.h", "namespace a { void helper(); }\nnamespace b { class Y { friend void a::helper(); }; }\n"),
        ("a.cpp", "#include \"a.h\"\nvoid a::helper() {}\n"),
        ("b.cpp", "#include \"a.h\"\nnamespace b { void go() { a::helper(); } }\n"),
    ]);
    assert_eq!(repo.calls("b.cpp::b::go"), ["a.cpp::a::helper"]);
    assert_eq!(repo.find("helper"), "a.cpp::a::helper");
}

/// Lines alone don't tell these functions apart.
#[test]
fn a_using_in_a_one_line_function_stays_in_it() {
    let line = "int max(int a, int b) { return a; } void p() { using std::max; { max(3, 4); } } void q() { max(1, 2); }\n";
    let repo = Repo::new(&[("a.cpp", line)]);
    assert_eq!(repo.calls("a.cpp::q"), ["a.cpp::max"]);
    assert_eq!(repo.calls("a.cpp::p"), [""; 0]);
}

/// A test is named with its arguments, whatever they hold.
#[test]
fn a_using_in_a_one_line_test_holds_in_that_test() {
    let header = "namespace a { void f(int); }\nnamespace b { void f(int); }\n";
    let names = ["TEST(Foo, B)", "TEST_F(a::Fix, C)", "TEST_P(Foo,  D)", "TEST(Foo, B /* x@y #1 */)", "TYPED_TEST(a::Fix<int>, E)"];
    for using in ["using a::f;", "using namespace a;", "using namespace a; { int x; }"] {
        for name in names {
            let line = format!("#include \"f.h\"\nnamespace t {{\n{name} {{ {using} f(1); }} TEST(Other, Z) {{ using b::f; f(2); }}\n}}\n");
            let repo = Repo::new(&[("f.h", header), ("t.cpp", &line)]);
            let test = format!("t.cpp::t::{}", name.replace("  ", " "));
            assert_eq!(repo.calls(&test), ["f.h::a::f"], "{line}");
            assert_eq!(repo.calls("t.cpp::t::TEST(Other, Z)"), ["f.h::b::f"], "{line}");
        }
    }
    // Two tests of one name, told apart by a number after it.
    let twice = "#include \"f.h\"\nTEST(Foo, B) { }\nTEST(Foo, B) { using a::f; f(1); }\n";
    assert_eq!(Repo::new(&[("f.h", header), ("t.cpp", twice)]).calls("t.cpp::TEST(Foo, B)#2"), ["f.h::a::f"]);
}

/// Three functions of one name, so that only the right `using` tells which is meant.
const THREE: &str = "namespace a { void f(int); struct K { static void make(); }; }\n\
                     namespace b { void f(int); struct K { static void make(); }; }\n\
                     namespace c { void f(int); struct K { static void make(); }; }\n";

#[test]
fn a_using_inside_a_namespace_holds_wherever_that_is_opened_or_named() {
    let call = "void go() { f(1); }\n";
    let cases = [
        ("namespace x { using namespace b; }", "using namespace x;", call),
        ("namespace x { using b::f; }", "using namespace x;", call),
        ("namespace x { using namespace b; }", "", "void go() { x::f(1); }\n"),
        ("namespace x { using b::f; }", "", "void go() { ::x::f(1); }\n"),
        ("namespace x { using b::f; }", "using x::f;", call),
        ("namespace x { using b::f; }", "namespace n = x;", "void go() { n::f(1); }\n"),
        ("namespace x { namespace n = b; }", "", "void go() { x::n::f(1); }\n"),
        ("namespace x { using b::K; }", "", "void go() { x::K::make(); }\n"),
        ("namespace x { using namespace b; }", "", "void go() { using namespace x; f(1); }\n"),
        ("namespace x { using namespace b; }", "", "void go() {\n  namespace n = x;\n  using namespace n;\n  f(1);\n}\n"),
        ("namespace x { using namespace b; }", "", "namespace x { void go() { f(1); } }\n"),
        ("namespace x { using namespace b; }", "", "namespace x { namespace y {\nvoid go() { f(1); }\n} }\n"),
        // Two and three steps, and round in circles.
        ("namespace x { using namespace b; }\nnamespace y { using namespace x; }", "using namespace y;", call),
        ("namespace x { using b::f; }\nnamespace y { using x::f; }\nnamespace z { using namespace y; }", "using namespace z;", call),
        ("namespace y { }\nnamespace x { using namespace y; }\nnamespace y { using namespace x; using namespace b; }", "using namespace x;", call),
        ("namespace x { using x::f; using namespace x; using b::f; }", "using namespace x;", call),
        // One names a namespace that another opens.
        ("namespace x { namespace y { using namespace b; } }", "using namespace y;\nusing namespace x;", call),
        ("namespace x { inline namespace y { using b::f; } using namespace y; }", "", "void go() { x::f(1); }\n"),
    ];
    for (header, opening, body) in cases {
        for ext in ["h", "hpp"] {
            let header = format!("{THREE}{header}\n");
            let include = format!("h.{ext}");
            let source = format!("#include \"{include}\"\n{opening}\n{body}");
            let repo = Repo::new(&[(&include, &header), ("m.cpp", &source)]);
            let from = ["m.cpp::go", "m.cpp::x::go", "m.cpp::x::y::go"].into_iter().find(|f| repo.store.node(f).unwrap().is_some()).unwrap();
            let to = if body.contains("make") { "b::K::make" } else { "b::f" };
            assert_eq!(repo.calls(from), [format!("{include}::{to}")], "{header}{source}");
        }
    }
    // What a namespace declares itself comes before what it opens.
    let header = format!("{THREE}namespace c {{ using namespace b; }}\n");
    let repo = Repo::new(&[("h.h", &header), ("m.cpp", "#include \"h.h\"\nvoid go() { c::f(1); }\n")]);
    assert_eq!(repo.calls("m.cpp::go"), ["h.h::c::f"]);
    // One of something that isn't indexed leaves nothing else to mean.
    let header = format!("{THREE}namespace x {{ using std::f; }}\n");
    let repo = Repo::new(&[("h.h", &header), ("m.cpp", "#include \"h.h\"\nvoid go() { x::f(1); }\nvoid to() { using namespace x; f(1); }\n")]);
    assert_eq!((repo.calls("m.cpp::go"), repo.calls("m.cpp::to")), (Vec::new(), Vec::new()));
}

#[test]
fn a_fixture_is_looked_up_like_any_other_name() {
    let header = "namespace lib { struct FooTest { void Put(int k); }; }\nstruct Other { void Put(int k); };\n\
                  namespace more { using lib::FooTest; }\nnamespace all { using namespace lib; }\n";
    let cases = [
        ("", "using lib::FooTest;", ""),
        ("", "using namespace lib;", ""),
        ("", "using more::FooTest;", ""),
        ("", "using namespace all;", ""),
        ("v", "", "using namespace lib;"),
        ("v", "", "using lib::FooTest;"),
        ("v", "", "using namespace more;"),
        ("v", "using namespace lib;", ""),
        ("v::w", "", "using all::FooTest;"),
        ("v", "namespace l = lib;", "using l::FooTest;"),
        ("v", "", "using Mine = lib::FooTest;"),
        ("lib::inner", "", ""),
        ("all", "", ""),
    ];
    for (namespace, before, inside) in cases {
        for kind in ["TEST_F", "TEST_P"] {
            let fixture = if inside.contains("Mine") { "Mine" } else { "FooTest" };
            let (open, close) = if namespace.is_empty() { (String::new(), "") } else { (format!("namespace {namespace} {{"), "}") };
            let source = format!("#include \"f.h\"\n{before}\n{open}\n{inside}\n{kind}({fixture}, Works) {{ Put(4); }}\n{close}\n");
            let repo = Repo::new(&[("f.h", header), ("t.cpp", &source)]);
            let scope = if namespace.is_empty() { String::new() } else { format!("{namespace}::") };
            assert_eq!(repo.calls(&format!("t.cpp::{scope}{kind}({fixture}, Works)")), ["f.h::lib::FooTest::Put"], "{source}");
        }
    }
}

#[test]
fn a_global_of_its_own_comes_before_a_using_declaration_at_file_scope() {
    for header in ["using std::isnan;\nbool isnan(int x);\n", "bool isnan(int x);\nusing std::isnan;\n", "#define isnan(x) (x)\nusing std::isnan;\n"]
    {
        let repo = Repo::new(&[("h.h", header), ("m.cpp", "#include \"h.h\"\nvoid go() { isnan(1); }\n")]);
        assert_eq!(repo.calls("m.cpp::go"), ["h.h::isnan"], "{header}");
    }
    let repo = Repo::new(&[("a.cpp", "using std::swap;\nstatic void swap(int, int) {}\nnamespace n { void go() { swap(1, 2); } }\n")]);
    assert_eq!(repo.calls("a.cpp::n::go"), ["a.cpp::swap"]);
    // Not one the file doesn't see.
    let repo = Repo::new(&[("a.cpp", "using std::swap;\nvoid go() { swap(1, 2); }\n"), ("b.c", "void swap(int a, int b) {}\n")]);
    assert_eq!(repo.calls("a.cpp::go"), [""; 0]);
    // Nor where a nearer scope says otherwise.
    let source = "void swap(int, int) {}\nnamespace n { using std::swap; void go() { swap(1, 2); } }\nvoid to() { using std::swap; swap(1, 2); }\n";
    let repo = Repo::new(&[("a.cpp", source)]);
    assert_eq!((repo.calls("a.cpp::n::go"), repo.calls("a.cpp::to")), (Vec::new(), Vec::new()));
}

#[test]
fn an_inner_alias_or_using_hides_an_outer_one() {
    let bodies = [
        "namespace n = a;\nvoid go() {\n  namespace n = b;\n  n::f(1);\n}\n",
        "namespace n = a;\nvoid go() { namespace n = b; n::f(1); }\n",
        "namespace n = a;\nvoid go() {\n  namespace n = c;\n  {\n    namespace n = b;\n    n::f(1);\n  }\n}\n",
        "namespace n = a;\nnamespace z {\nnamespace n = b;\nvoid go() { n::f(1); }\n}\n",
        "namespace n = a;\nstruct z { void go() {\n  namespace n = b;\n  n::K::make();\n} };\n",
        "namespace n = a;\nvoid go() {\n  namespace n = b;\n  using n::f;\n  f(1);\n}\n",
        "namespace n = a;\nvoid go() {\n  namespace n = b;\n  using namespace n;\n  f(1);\n}\n",
        "namespace n = a;\nvoid go() {\n  namespace n = b;\n  namespace m = n;\n  m::f(1);\n}\n",
        "using a::f;\nvoid go() {\n  using c::f;\n  {\n    using b::f;\n    f(1);\n  }\n}\n",
        // A namespace of that name is as good as an alias.
        "namespace n = a;\nnamespace z { namespace n { using b::f; }\nvoid go() { n::f(1); }\n}\n",
    ];
    for body in bodies {
        let source = format!("{THREE}{body}");
        let repo = Repo::new(&[("a.cpp", &source)]);
        let from = ["a.cpp::go", "a.cpp::z::go"].into_iter().find(|f| repo.store.node(f).unwrap().is_some()).unwrap();
        let to = if body.contains("make") { "a.cpp::b::K::make" } else { "a.cpp::b::f" };
        assert_eq!(repo.calls(from), [to], "{source}");
    }
    // Outside the block the outer one holds.
    let source = format!("{THREE}namespace n = a;\nvoid one() {{\n  {{\n    namespace n = b;\n  }}\n  n::f(1);\n}}\nvoid two() {{ n::f(1); }}\n");
    let repo = Repo::new(&[("a.cpp", &source)]);
    assert_eq!((repo.calls("a.cpp::one"), repo.calls("a.cpp::two")), (vec!["a.cpp::a::f".to_string()], vec!["a.cpp::a::f".to_string()]));
}

#[test]
fn a_definition_pairs_through_the_usings_of_other_files_and_namespaces() {
    let header = "namespace a { namespace b { class Foo { public: void f(); }; } }\nnamespace c { class Foo { public: void f(); }; }\n";
    let cases = [
        ("using namespace a::b;", "", "Foo::f"),
        ("namespace x { using namespace a::b; }", "using namespace x;", "Foo::f"),
        ("namespace x { using a::b::Foo; }", "using namespace x;", "Foo::f"),
        ("namespace x { using a::b::Foo; }", "using x::Foo;", "Foo::f"),
        ("namespace n = a::b;", "", "n::Foo::f"),
        ("namespace n = a;", "using namespace n;\nusing namespace b;", "Foo::f"),
        ("namespace n = a;", "namespace n2 = n::b;\nusing n2::Foo;", "Foo::f"),
    ];
    for (more, opening, name) in cases {
        let source = format!("#include \"u.h\"\n{opening}\nvoid {name}() {{}}\n");
        let using = format!("#include \"h.h\"\n{more}\n");
        let repo = Repo::new(&[("h.h", header), ("u.h", &using), ("s.cpp", &source), ("m.cpp", "#include \"h.h\"\nvoid go() { a::b::Foo::f(); }\n")]);
        assert_eq!(repo.calls("m.cpp::go"), [format!("s.cpp::{name}")], "{using}{source}");
        assert_eq!(repo.find("a::b::Foo::f"), format!("s.cpp::{name}"), "{using}{source}");
    }
}

#[test]
fn edits_to_namespaces_and_usings_reach_the_files_that_depend_on_them() {
    let using = "#include \"h.h\"\nnamespace x { using namespace b; }\n";
    let main = "#include \"u.h\"\nusing namespace x;\nvoid go() { f(1); }\n";
    let mut repo = Repo::new(&[("h.h", THREE), ("u.h", using), ("m.cpp", main), ("o.h", "namespace o { int n; }\n")]);
    assert_eq!(repo.calls("m.cpp::go"), ["h.h::b::f"]);
    repo.edit("u.h", &using.replace("namespace b", "namespace c"));
    assert_eq!(repo.calls("m.cpp::go"), ["h.h::c::f"]);
    repo.edit("u.h", &using.replace("using namespace b", "using a::f"));
    assert_eq!(repo.calls("m.cpp::go"), ["h.h::a::f"]);
    repo.edit("u.h", using);
    // One that `m.cpp` doesn't see changes nothing.
    let through = "#include \"o.h\"\n#include \"h.h\"\nnamespace w { using namespace b; }\nnamespace x { using namespace w; }\n";
    let inner = "namespace x { namespace w { int other; } }\n";
    repo.edit("u.h", &through.replace("#include \"o.h\"\n", ""));
    repo.edit("o.h", inner);
    assert_eq!(repo.calls("m.cpp::go"), ["h.h::b::f"]);
    // When it does, `w` is another namespace there, and opens nothing: neither what `m.cpp`
    // names nor any scope of it has changed.
    repo.edit("o.h", "namespace o { int n; }\n");
    repo.edit("u.h", through);
    assert_eq!(repo.calls("m.cpp::go"), ["h.h::b::f"]);
    repo.edit("o.h", inner);
    assert_ne!(repo.calls("m.cpp::go"), ["h.h::b::f"]);
    repo.edit("o.h", "namespace o { int n; }\n");
    assert_eq!(repo.calls("m.cpp::go"), ["h.h::b::f"]);
}

#[test]
fn an_inheriting_constructor_declares_no_name() {
    let base = "class Base { public: Base(int) {} typedef int type; void size(int); };\nnamespace ns { class Base2 { public: Base2(int) {} }; }\n\
                template <class T> class Box { public: Box(int) {} };\nusing Super = Base;\n";
    let classes = [
        ("class D : public Base { public: using Base::Base; };", "D", "Base"),
        ("struct D : Base { using Base::Base; using Base::size; };", "D", "Base"),
        ("struct D : Base {\n  using Base::size;\n  using Base::Base;\n  using typename Base::type;\n  void go(Base b);\n};", "D", "Base"),
        ("struct D : ns::Base2 { using ns::Base2::Base2; };", "D", "ns::Base2"),
        ("struct D : ns::Base2 { using Base2::Base2; };", "D", "ns::Base2"),
        ("namespace ns { struct D : Base2 { using Base2::Base2; }; }", "ns::D", "ns::Base2"),
        ("template <class F> struct D : Box<F> { using Box<F>::Box; };", "D", "Box"),
        ("struct D : Box<int> { using Box<int>::Box; };", "D", "Box"),
        ("struct D : Base { using Super::Base; void go(Base b); };", "D", "Base"),
    ];
    for (class, from, to) in classes {
        for file in ["d.h", "d.cpp"] {
            let mut repo = Repo::new(&[("b.h", base), (file, &format!("#include \"b.h\"\n{class}\n"))]);
            let kinds = |repo: &Repo| -> Vec<EdgeKind> {
                let edges = repo.store.edges_from(&format!("{file}::{from}"), None, 100).unwrap();
                edges.into_iter().filter(|e| e.to == format!("b.h::{to}") && e.confidence > 0.8).map(|e| e.kind).collect()
            };
            let before = kinds(&repo);
            assert!(before.contains(&EdgeKind::Implements), "{class} {before:?}");
            if class.contains("go(") {
                let user = format!("{file}::D::go");
                assert!(edges(&repo.store).iter().any(|e| e.contains(&user) && e.contains("b.h::Base\"")), "{class}");
            }
            // Whether that is an alias of the base is told by another file.
            repo.edit("b.h", &base.replace("using Super = Base;", "using Super = int;"));
            repo.edit("b.h", base);
            assert_eq!(kinds(&repo), before, "{class}");
        }
    }
    // In a namespace it is a name like any other.
    let date = "namespace date { class date {}; }\nnamespace other { class date {}; }\n";
    let repo = Repo::new(&[("d.h", date), ("m.cpp", "#include \"d.h\"\nnamespace m { using date::date; void go(date d) {} }\n")]);
    let uses = edges(&repo.store).into_iter().filter(|e| e.contains("m::go") && e.contains("d.h::date::date\"")).count();
    assert_eq!(uses, 1);
}

#[test]
fn a_using_declaration_reaches_into_a_namespace_that_a_macro_opened() {
    let header = "#define BEGIN namespace fmt {\n#define END }\nBEGIN\nclass file {};\nint sys(int);\nEND\n";
    let bodies = [
        "using fmt::file;\nusing fmt::sys;\nvoid go() { file f; sys(1); }\n",
        "void go() { using fmt::file; using fmt::sys; file f; sys(1); }\n",
        "namespace t {\nusing fmt::file;\nusing fmt::sys;\nvoid go() { file f; sys(1); }\n}\n",
        "namespace t { using fmt::file; using fmt::sys; }\nusing namespace t;\nvoid go() { file f; sys(1); }\n",
        "namespace u = fmt;\nvoid go() {\n  using u::file;\n  using u::sys;\n  file f;\n  sys(1);\n}\n",
    ];
    for body in bodies {
        let repo = Repo::new(&[("os.h", header), ("m.cpp", &format!("#include \"os.h\"\n{body}"))]);
        let from = ["m.cpp::go", "m.cpp::t::go"].into_iter().find(|f| repo.store.node(f).unwrap().is_some()).unwrap();
        let to: Vec<String> = repo.store.edges_from(from, None, 100).unwrap().into_iter().filter(|e| e.confidence >= 0.6).map(|e| e.to).collect();
        assert!(to.contains(&"os.h::sys".to_string()) && to.contains(&"os.h::file".to_string()), "{body} {to:?}");
    }
    // Not for `std`, by any name; nor for one the file doesn't see, or of a class.
    let nothing = [
        "void go() { using std::sys; sys(1); }\n",
        "namespace s = std;\nvoid go() { using s::sys; sys(1); }\n",
        "void go() { using ::std::sys; sys(1); }\n",
        "namespace t { using std::sys; void go() { sys(1); } }\n",
        "struct t : Gone { using Gone::sys; void go() { sys(1); } };\n",
    ];
    for body in nothing {
        let repo = Repo::new(&[("os.h", header), ("m.cpp", &format!("#include \"os.h\"\n{body}"))]);
        assert!(!edges(&repo.store).iter().any(|e| e.starts_with("Edge") && e.contains("go\"") && e.contains("os.h::sys")), "{body}");
    }
    let repo = Repo::new(&[("os.h", header), ("m.cpp", "void go() { using fmt::sys; sys(1); }\n")]);
    assert_eq!(repo.calls("m.cpp::go"), [""; 0]);
}

#[test]
fn a_macro_of_a_source_file_holds_only_around_it() {
    let define = "#define put(x) other(x)\nvoid here() { put(1); }\n";
    let call = "void go() { put(1); }\n";
    for ext in ["c", "cc", "cpp"] {
        let (own, user) = (format!("m.{ext}"), format!("u.{ext}"));
        // One that nobody includes.
        let repo = Repo::new(&[(&own, define), (&user, call)]);
        assert_eq!(repo.calls(&format!("{user}::go")), [""; 0]);
        assert_eq!(repo.calls(&format!("{own}::here")), [format!("{own}::put")]);
        // It is no rival of a function either, even beside one in its own file.
        let real = "int put(int x);\n";
        let mut repo = Repo::new(&[(&own, define), (&user, call), ("p.h", real)]);
        assert_eq!(repo.calls(&format!("{user}::go")), ["p.h::put"]);
        repo.edit(&own, &format!("int put(int x) {{ return x; }}\n{define}"));
        assert_eq!(repo.calls(&format!("{user}::go")), [format!("{own}::put")], "the function");
        // What includes it sees it, directly or not.
        let mut repo = Repo::new(&[(&own, define), (&user, call)]);
        repo.edit(&user, &format!("#include \"{own}\"\n{call}"));
        assert_eq!(repo.calls(&format!("{user}::go")), [format!("{own}::put")]);
        repo.edit(&user, &format!("#include \"mid.h\"\n{call}"));
        repo.edit("mid.h", &format!("#include \"{own}\"\n"));
        assert_eq!(repo.calls(&format!("{user}::go")), [format!("{own}::put")]);
        // A header may use what the file that includes it defines.
        let repo = Repo::new(&[(&own, &format!("{define}#include \"t.h\"\n")), ("t.h", call), ("v.h", call)]);
        assert_eq!(repo.calls("t.h::go"), [format!("{own}::put")]);
        assert_eq!(repo.calls("v.h::go"), [""; 0]);
        // But for one that a header defines for everybody.
        let repo = Repo::new(&[(&own, &format!("{define}#include \"t.h\"\n")), ("t.h", call), ("w.h", "#define put(x) (x)\n")]);
        assert_eq!(repo.calls("t.h::go"), ["w.h::put"]);
    }
    // One of a header holds as before.
    let repo = Repo::new(&[("m.h", define), ("u.c", call)]);
    assert_eq!(repo.calls("u.c::go"), ["m.h::put"]);
}

#[test]
fn a_friend_defined_in_a_class_sees_its_members() {
    let other = "static int side(int);\nstruct Other { static int side(int); };\nnamespace n { int side(int); }\n";
    // The friend's class, what is written, the friend, what it calls and what else it names.
    let friend = "friend bool operator==(C a, C b) { return side(1); }";
    let cases = [
        (format!("class C {{ public: static int side(int); {friend} }};"), "operator==", "C::side"),
        (format!("class C {{ public:\n  {friend}\n  static int side(int); }};"), "operator==", "C::side"),
        (format!("namespace n {{ class C {{ public: static int side(int); {friend} }}; }}"), "n::operator==", "n::C::side"),
        (format!("template <class T> class C {{ public: static int side(int); {friend} }};"), "operator==", "C::side"),
        ("struct C { static int side(int); template <class T> friend void go(T t) { side(1); } };".into(), "go", "C::side"),
        ("struct C { static int side(int); friend void go(C c) { C::side(1); } };".into(), "go", "C::side"),
        ("struct C { static int side(int); struct D { friend void go(D d) { side(1); } }; };".into(), "go", "C::side"),
        ("namespace n { struct C { struct D { static int side(int); friend void go(D d) { side(1); } }; }; }".into(), "n::go", "n::C::D::side"),
        // Its name is a method's too.
        ("struct C { static int side(int); void go(); friend void go(C c) { side(1); } };".into(), "go", "C::side"),
        // Outwards from the class.
        ("namespace n { struct C { friend void go(C c) { side(1); } }; }".into(), "n::go", "n::side"),
    ];
    for (class, from, to) in &cases {
        for file in ["a.h", "a.cpp"] {
            let repo = Repo::new(&[("o.h", other), (file, &format!("#include \"o.h\"\n{class}\n"))]);
            let found: Vec<_> = repo.store.edges_from(&format!("{file}::{from}"), Some(EdgeKind::Calls), 100).unwrap();
            let expected = if *to == "n::side" { "o.h::n::side".to_string() } else { format!("{file}::{to}") };
            assert_eq!(found.iter().map(|e| e.to.as_str()).collect::<Vec<_>>(), [expected], "{class}");
            assert!(found[0].confidence > 0.8, "{class}");
        }
    }
    // Two classes with the same friend.
    let twice = "struct A { static int side(int); friend bool operator==(A a, A b) { return side(1); } };\n\
                 struct B { static int side(int); friend bool operator==(B a, B b) { return side(1); } };\n";
    let repo = Repo::new(&[("a.h", twice)]);
    assert_eq!(
        (repo.calls("a.h::operator=="), repo.calls("a.h::operator==#2")),
        (vec!["a.h::A::side".to_string()], vec!["a.h::B::side".to_string()])
    );
    // A type of the class, and a base's static member.
    let more = "struct T {};\nstruct Base { static int side(int); };\nstruct C : Base { struct T {}; friend void go(C c) { T t; side(1); } };\n";
    let repo = Repo::new(&[("a.cpp", more)]);
    assert_eq!(repo.calls("a.cpp::go"), ["a.cpp::Base::side"]);
    let uses: Vec<String> = repo.store.edges_from("a.cpp::go", Some(EdgeKind::References), 100).unwrap().into_iter().map(|e| e.to).collect();
    assert!(uses.contains(&"a.cpp::C::T".to_string()) && !uses.contains(&"a.cpp::T".to_string()), "{uses:?}");
    // One only declared there is no more in the class than any function.
    let outside = "struct C { static int side(int); friend void go(C c); };\nvoid go(C c) { side(1); }\n";
    assert_eq!(Repo::new(&[("a.cpp", outside)]).calls("a.cpp::go"), [""; 0]);
}

#[test]
fn a_friend_follows_edits_to_its_class_and_around_it() {
    let class = "#include \"o.h\"\nstruct C : Base { static int side(int); friend void go(C c) { side(1); } };\n";
    let base = "struct Base { static int side(int); };\n";
    let mut repo = Repo::new(&[("o.h", base), ("a.h", class), ("z.h", "int z;\n")]);
    assert_eq!(repo.calls("a.h::go"), ["a.h::C::side"]);
    repo.edit("a.h", &class.replace("static int side(int); ", ""));
    assert_eq!(repo.calls("a.h::go"), ["o.h::Base::side"]);
    repo.edit("o.h", "struct Base { static int other(int); };\n");
    assert!(repo.calls("a.h::go").is_empty());
    repo.edit("o.h", base);
    repo.edit("a.h", &class.replace("friend void", "static void"));
    assert!(repo.calls("a.h::go").is_empty());
    repo.edit("a.h", class);
    assert_eq!(repo.calls("a.h::go"), ["a.h::C::side"]);

    // A class whose own name another file completes.
    let header = "namespace n { class Foo { public: static int side(int); class Inner; }; }\nint side(int);\n";
    let source = "#include \"h.h\"\nusing namespace n;\nclass Foo::Inner { friend void go(int) { side(1); } };\n";
    let mut repo = Repo::new(&[("h.h", header), ("s.cpp", source)]);
    assert_eq!(repo.calls("s.cpp::go"), ["h.h::n::Foo::side"]);
    repo.edit("h.h", &header.replace("class Foo", "class Fob"));
    assert_eq!(repo.calls("s.cpp::go"), ["h.h::side"]);
    repo.edit("h.h", header);
    assert_eq!(repo.calls("s.cpp::go"), ["h.h::n::Foo::side"]);
}

/// Enough namespaces, each opening the next and the last the first, for a lookup to start from the
/// name and not from them.
#[test]
fn names_in_a_large_web_of_namespaces() {
    let web: String = (0..20).map(|i| format!("namespace n{i} {{ using namespace n{}; void f{i}(); }}\n", (i + 1) % 20)).collect();
    let more = "namespace n3 { void twice(); namespace in { void deep(); } struct C { static void s(); }; }\n\
                namespace n9 { void twice(int); }\n\
                namespace out { void far(); void same(); struct D { static void s(); }; }\n\
                namespace n5 { using out::far; namespace o = ::out; }\n\
                namespace n6 { using out::D; namespace in { using namespace out; } }\n";
    let calls = "#include \"web.h\"\n\
                 namespace n12 { void a() { f3(); } void b() { far(); } void c() { in::deep(); } void d() { C::s(); } }\n\
                 void e() { n12::f3(); }\nvoid f() { n12::far(); }\nvoid g() { n0::in::same(); }\nvoid h() { n12::D::s(); }\n\
                 void i() { n12::o::same(); }\nvoid j() { n12::twice(); }\nvoid k() { same(); }\nvoid l() { n12::none(); }\n\
                 void m() { using namespace n7; far(); }\nvoid n() { using n12::far; far(); }\n";
    let mut repo = Repo::new(&[("web.h", &(web.clone() + more)), ("s.cpp", calls)]);
    let expected = [
        ("n12::a", "n3::f3"),
        ("n12::b", "out::far"),
        ("n12::c", "n3::in::deep"),
        ("n12::d", "n3::C::s"),
        ("e", "n3::f3"),
        ("f", "out::far"),
        ("g", "out::same"),
        ("h", "out::D::s"),
        ("i", "out::same"),
        ("m", "out::far"),
        ("n", "out::far"),
    ];
    let check = |repo: &Repo, expected: &[(&str, &str)]| {
        for (from, to) in expected {
            assert_eq!(repo.calls(&format!("s.cpp::{from}")), [format!("web.h::{to}")], "{from}");
        }
        assert!(repo.calls("s.cpp::l").is_empty());
    };
    check(&repo, &expected);
    // `n3` is on the way from there to `n9`, and hides it.
    assert_eq!(repo.calls("s.cpp::j"), ["web.h::n3::twice"]);
    // What a namespace has itself hides what it opens.
    let hiding = web.clone() + more + "namespace n12 { void twice(); void f3(); }\n";
    repo.edit("web.h", &hiding);
    assert_eq!(repo.calls("s.cpp::j"), ["web.h::n12::twice"]);
    assert_eq!(repo.calls("s.cpp::e"), ["web.h::n12::f3"]);
    repo.edit("web.h", &(web + more));
    check(&repo, &expected);
}

#[test]
fn a_name_through_many_using_declarations() {
    let chain = |first: &str| {
        let links: String = (1..30).map(|i| format!("namespace n{i} {{ using n{}::f; using n{}::T; }}\n", i - 1, i - 1)).collect();
        format!("namespace n0 {{ {first} }}\n{links}namespace o {{ using namespace n29; }}\n")
    };
    let calls = "#include \"c.h\"\nvoid a() { n29::f(); }\nvoid b() { n3::f(); }\nvoid c() { o::f(); }\nvoid d() { n29::T::s(); }\n\
                 namespace n17 { void e() { f(); } }\nvoid g() { using n20::f; f(); }\n";
    let whole = chain("void f(); struct T { static void s(); };");
    let mut repo = Repo::new(&[("c.h", &whole), ("s.cpp", calls), ("z.h", "namespace z { void f(); }\n")]);
    let check = |repo: &Repo| {
        for from in ["a", "b", "c", "n17::e", "g"] {
            assert_eq!(repo.calls(&format!("s.cpp::{from}")), ["c.h::n0::f"], "{from}");
        }
        assert_eq!(repo.calls("s.cpp::d"), ["c.h::n0::T::s"]);
    };
    check(&repo);
    // With nothing at its end it means nothing, not something else of the name.
    repo.edit("c.h", &chain(""));
    for from in ["a", "b", "c", "d", "n17::e", "g"] {
        assert!(repo.calls(&format!("s.cpp::{from}")).is_empty(), "{from}");
    }
    repo.edit("c.h", &whole);
    check(&repo);
}

/// `fmt::detail::cast` is `detail::cast` in the index where a macro opened `fmt`.
#[test]
fn a_using_of_an_inner_namespace_of_one_that_a_macro_opened() {
    let header = "#define BEGIN namespace fmt {\n#define END }\nBEGIN\n\
                  namespace detail { int cast(int); struct big { static void s(); }; namespace in { void deep(int); } }\nint top(int);\nEND\n";
    let real = "namespace real { namespace detail { int cast(int); } }\n";
    let known = "namespace fmt { void other(); }\n";
    // What else a header has, the source, what it calls, and how sure that is.
    let cases = [
        ("", "using fmt::detail::cast;\nvoid go() { cast(1); }\n", "detail::cast", 0.85),
        ("", "namespace z { namespace detail { using fmt::detail::cast;\nvoid go() { cast(1); } } }\n", "detail::cast", 0.6),
        ("", "namespace z { using ::fmt::detail::cast; }\nnamespace z { void go() { cast(1); } }\n", "detail::cast", 0.6),
        ("", "void go() { using fmt::detail::cast; cast(1); }\n", "detail::cast", 0.6),
        ("", "using a::fmt::detail::cast;\nvoid go() { cast(1); }\n", "detail::cast", 0.85),
        ("", "namespace z { using a::b::fmt::detail::cast;\nvoid go() { cast(1); } }\n", "detail::cast", 0.6),
        ("", "void go() { using fmt::detail::in::deep; deep(1); }\n", "detail::in::deep", 0.6),
        ("", "using namespace fmt::detail;\nvoid go() { cast(1); }\n", "detail::cast", 0.85),
        ("", "namespace d = fmt::detail;\nvoid go() { d::cast(1); }\n", "detail::cast", 0.6),
        ("", "void go() { namespace f = fmt; f::detail::cast(1); }\n", "detail::cast", 0.6),
        ("", "namespace z { using fmt::detail::cast; }\nvoid go() { z::cast(1); }\n", "detail::cast", 0.6),
        // Beside a real namespace of the same inner name, whichever is meant.
        (real, "namespace z { using fmt::detail::cast;\nvoid go() { cast(1); } }\n", "detail::cast", 0.6),
        (real, "namespace z { using real::detail::cast;\nvoid go() { cast(1); } }\n", "real::detail::cast", 0.85),
        // Where something does open `fmt`, and before a global one of the last name.
        (known, "using fmt::detail::cast;\nvoid go() { cast(1); }\n", "detail::cast", 0.85),
        (known, "namespace z { using fmt::detail::cast;\nvoid go() { cast(1); } }\n", "detail::cast", 0.6),
        ("int cast(int);\n", "namespace z { using fmt::detail::cast;\nvoid go() { cast(1); } }\n", "detail::cast", 0.6),
        // With no `detail::top`, the last name.
        ("", "namespace z { using fmt::detail::top;\nvoid go() { top(1); } }\n", "top", 0.6),
    ];
    let calls = |files: &[(&str, &str)]| -> Vec<(String, f32)> {
        let repo = Repo::new(files);
        let from = ["m.cpp::go", "m.cpp::z::go", "m.cpp::z::detail::go"].into_iter().find(|f| repo.store.node(f).unwrap().is_some()).unwrap();
        repo.store.edges_from(from, Some(EdgeKind::Calls), 100).unwrap().into_iter().map(|e| (e.to, e.confidence)).collect()
    };
    for (more, source, to, confidence) in cases {
        let found = calls(&[("f.h", &format!("{header}{more}")), ("m.cpp", &format!("#include \"f.h\"\n{source}"))]);
        assert_eq!(found, [(format!("f.h::{to}"), confidence)], "{more}{source}");
    }
    // What the file sees comes before the whole path where it doesn't.
    let far = "namespace fmt { namespace detail { int cast(int) { return 1; } } }\n";
    let source = "#include \"f.h\"\nnamespace z { using fmt::detail::cast;\nvoid go() { cast(1); } }\n";
    assert_eq!(calls(&[("f.h", header), ("far.cpp", far), ("m.cpp", source)]), [("f.h::detail::cast".to_string(), 0.6)]);
    let nothing = [
        "using std::detail::cast;\nvoid go() { cast(1); }\n",
        "void go() { using ::std::a::detail::cast; cast(1); }\n",
        "namespace s = std;\nnamespace z { using s::detail::cast;\nvoid go() { cast(1); } }\n",
        "namespace s = std;\nvoid go() { s::detail::cast(1); }\n",
        "void go() { std::detail::cast(1); }\n",
        // The last name alone isn't enough for an alias.
        "namespace d = other::json;\nvoid go() { d::top(1); }\n",
    ];
    for source in nothing {
        assert_eq!(calls(&[("f.h", header), ("m.cpp", &format!("#include \"f.h\"\n{source}"))]), [], "{source}");
    }
    assert_eq!(calls(&[("f.h", header), ("m.cpp", "void go() { using fmt::detail::cast; cast(1); }\n")]), []);
}

#[test]
fn edits_to_an_inner_namespace_of_one_that_a_macro_opened() {
    let inner = "OPEN\nnamespace detail { int cast(int); }\nCLOSE\n";
    let source = "#include \"f.h\"\nnamespace z { using fmt::detail::cast;\nvoid go() { cast(1); } }\n";
    let mut repo = Repo::new(&[("f.h", inner), ("m.cpp", source), ("g.h", "int g;\n")]);
    assert_eq!(repo.calls("m.cpp::z::go"), ["f.h::detail::cast"]);
    repo.edit("f.h", "namespace fmt { namespace detail { int cast(int); } }\n");
    assert_eq!(repo.calls("m.cpp::z::go"), ["f.h::fmt::detail::cast"]);
    repo.edit("f.h", "OPEN\nint cast(int);\nCLOSE\n");
    assert_eq!(repo.calls("m.cpp::z::go"), ["f.h::cast"]);
    repo.edit("g.h", inner);
    repo.edit("f.h", "#include \"g.h\"\nint cast(int);\n");
    assert_eq!(repo.calls("m.cpp::z::go"), ["g.h::detail::cast"]);
    repo.edit("f.h", "int other;\n");
    assert!(repo.calls("m.cpp::z::go").iter().all(|to| to != "g.h::cast"));
}

/// The targets of all that `from` refers to, but for the classes `B…`, `D…` and `S…` themselves.
fn members(repo: &Repo, from: &str) -> Vec<(String, f32)> {
    let edges = repo.store.edges_from(from, None, 100).unwrap();
    let is_class = |id: &str| id.rsplit("::").next().is_some_and(|name| name.starts_with(['B', 'D', 'S']));
    let mut to: Vec<_> = edges.into_iter().filter(|e| !is_class(&e.to)).map(|e| (e.to, e.confidence)).collect();
    to.sort_by(|a, b| a.0.cmp(&b.0));
    to
}

#[test]
fn a_using_declaration_in_a_class_names_what_its_base_has_or_inherits() {
    // What `D::go` finds, where some other class has a `put` and an `In` too.
    let cases = [
        ("struct B { void put(int); };", "struct D : B { typedef B Super; using Super::put;", "a.h::B::put"),
        ("struct B { void put(int); };", "struct D : public B { using Super = B; using Super::put;", "a.h::B::put"),
        ("struct A { void put(int); }; struct B : A {};", "struct D : B { using B::put;", "a.h::A::put"),
        (
            "namespace n { struct A { void put(int); }; struct B : virtual protected A {}; struct B2 : B {}; }",
            "struct D : n::B2 { using n::B2::put;",
            "a.h::n::A::put",
        ),
        ("struct A { void put(int); }; struct B : A {}; using S1 = B; typedef S1 S2;", "struct D : S2 { using S2::put;", "a.h::A::put"),
        (
            "template <class T, int N> struct B { void put(int); };",
            "template <class T> struct D : B<T, 1> { typedef B<T, 1> Base; using Base::put;",
            "a.h::B::put",
        ),
        ("template <class T> struct B { void put(int); };", "template <class T> struct D : B<T> { using B<T>::put;", "a.h::B::put"),
        ("struct B1 { void get(int); }; struct A { void put(int); }; struct B : B1, A {};", "struct D : B { using B::put;", "a.h::A::put"),
        ("struct A { void put(int); }; struct B : A { void put(char); };", "struct D : B { using B::put;", "a.h::B::put"),
        // Several names, in one or two declarations.
        ("struct B { void put(int); void get(int); };", "struct D : B { typedef B Super; using Super::get, Super::put;", "a.h::B::put"),
        // Of what isn't indexed, nothing is known; and bases may name each other by mistake.
        ("struct B {};", "struct D : gone::B { typedef gone::B Super; using Super::put;", ""),
        ("struct A : B {}; struct B : A {};", "struct D : B { using B::put;", ""),
    ];
    for (header, class, wanted) in cases {
        let header = format!("struct Z {{ void put(int); }};\n{header}\n");
        let inside = format!("#include \"a.h\"\n{class} void go() {{ put(2); }} }};\nint after(int);\n");
        let outside = [format!("#include \"a.h\"\n{class} void go(); }};\n"), "#include \"d.h\"\nvoid D::go() { put(2); }\n".to_string()];
        let wanted: Vec<_> = Some((wanted.to_string(), 0.85)).filter(|(w, _)| !w.is_empty()).into_iter().collect();
        let repo = Repo::new(&[("a.h", &header), ("d.cpp", &inside)]);
        assert_eq!(members(&repo, "d.cpp::D::go"), wanted, "{header}{inside}");
        assert_eq!(repo.find("after"), "d.cpp::after");
        let repo = Repo::new(&[("a.h", &header), ("d.h", &outside[0]), ("d.cpp", &outside[1])]);
        assert_eq!(members(&repo, "d.cpp::D::go"), wanted, "{header}{}", outside[0]);
    }
    // Types: `typename` may be written, and a base is itself a name of what is derived from it.
    for using in ["using B::In;", "using typename B::In;", "typedef B Super; using typename Super::In;", "using typename B::Out, B::In;"] {
        let text = format!(
            "struct Z {{ struct In {{}}; }};\nstruct A {{ struct In {{}}; struct Out {{}}; }};\nstruct B : A {{}};\nstruct D : B {{ {using} void go() {{ In i; }} }};\n"
        );
        let repo = Repo::new(&[("d.cpp", &text)]);
        assert_eq!(members(&repo, "d.cpp::D::go"), [("d.cpp::A::In".to_string(), 0.9)], "{using}");
    }
    let repo =
        Repo::new(&[("d.cpp", "namespace z { struct A {}; }\nstruct A {};\nstruct B : A {};\nstruct D : B { using B::A; void go() { A a; } };\n")]);
    assert_eq!(members(&repo, "d.cpp::D::go"), [("d.cpp::A".to_string(), 0.9)]);
}

#[test]
fn a_file_scope_using_declaration_comes_before_a_global_it_can_see() {
    let (g, p) = ("void log(int);\nstruct T {};\n", "namespace util { void log(const char *); struct T {}; }\n");
    let calls = |files: &[(&str, &str)]| Repo::new(files).calls("x.cpp::go");
    let both = "#include \"g.h\"\n#include \"p.h\"\n";
    let go = "void go() { log(\"c\"); }\n";
    let main = |using: &str| format!("{both}{using}\n{go}");
    assert_eq!(calls(&[("g.h", g), ("p.h", p), ("x.cpp", &main("using util::log;"))]), ["p.h::util::log"]);
    assert_eq!(calls(&[("g.h", g), ("p.h", p), ("x.cpp", &main("using ::util::log;"))]), ["p.h::util::log"]);
    assert_eq!(
        calls(&[("g.h", g), ("p.h", p), ("u.h", &format!("{both}using util::log;\n")), ("x.cpp", &format!("#include \"u.h\"\n{go}"))]),
        ["p.h::util::log"]
    );
    let around = format!("{both}using util::log;\nnamespace z {{ {go} }}\n");
    assert_eq!(Repo::new(&[("g.h", g), ("p.h", p), ("x.cpp", &around)]).calls("x.cpp::z::go"), ["p.h::util::log"]);
    // The global one if the other isn't indexed, or is only in some file not included.
    for using in ["using std::log;", "using gone::log;"] {
        assert_eq!(calls(&[("g.h", g), ("p.h", p), ("x.cpp", &main(using))]), ["g.h::log"], "{using}");
    }
    assert_eq!(calls(&[("g.h", g), ("old/p.h", p), ("x.cpp", &format!("#include \"g.h\"\nusing util::log;\n{go}"))]), ["g.h::log"]);
}

#[test]
fn edits_to_a_base_or_its_alias_reach_the_classes_that_use_it() {
    let d = "#include \"sup.h\"\nclass D : public Super { using Super::Base; using Super::put; void m(); };\n";
    let base = "struct Base { int a; void put(int); };\nstruct Other { int b; };\n";
    let sup = |target: &str| format!("#include \"base.h\"\nusing Super = {target};\n");
    let source = "#include \"d.h\"\nvoid D::m() { Base *b = 0; put(1); }\n";
    let mut repo = Repo::new(&[("base.h", base), ("sup.h", &sup("Base")), ("d.h", d), ("d.cpp", source)]);
    let refers = |repo: &Repo| repo.store.edges_from("d.cpp::D::m", None, 100).unwrap().into_iter().map(|e| e.to).collect::<Vec<_>>();
    assert_eq!(refers(&repo), ["base.h::Base", "base.h::Base::put"]);
    repo.edit("sup.h", &sup("Other"));
    assert!(refers(&repo).is_empty());
    repo.edit("sup.h", &sup("Base"));
    assert_eq!(refers(&repo), ["base.h::Base", "base.h::Base::put"]);
    // Through a second alias, and what the base inherits, each in a file of its own.
    repo.edit("sup.h", "#include \"two.h\"\nusing Super = Two;\n");
    repo.edit("two.h", "#include \"base.h\"\ntypedef Other Two;\n");
    assert!(refers(&repo).is_empty());
    repo.edit("two.h", "#include \"base.h\"\ntypedef Base Two;\n");
    assert_eq!(refers(&repo), ["base.h::Base", "base.h::Base::put"]);
    repo.edit("base.h", "#include \"root.h\"\nstruct Base : Root {};\nstruct Other {};\n");
    repo.edit("root.h", "struct Root { void put(int); };\n");
    assert_eq!(repo.calls("d.cpp::D::m"), ["root.h::Root::put"]);
    repo.edit("root.h", "struct Root { };\nstruct Far { void put(int); };\n");
    assert!(repo.calls("d.cpp::D::m").is_empty());
    repo.edit("root.h", "struct Far { void put(int); };\nstruct Root : Far { };\n");
    assert_eq!(repo.calls("d.cpp::D::m"), ["root.h::Far::put"]);
}

#[test]
fn a_name_in_an_inline_namespace_is_one_of_the_namespace_around_it_too() {
    let to = |header: &str, body: &str, from: &str| -> Vec<String> {
        let repo = Repo::new(&[("l.h", header), ("x.cpp", &format!("#include \"l.h\"\n{body}\n"))]);
        assert_eq!(repo.find("after"), "l.h::lib::after", "{header}");
        repo.store.edges_from(from, None, 100).unwrap().into_iter().map(|e| e.to).collect()
    };
    let inside = "void put(int); struct W { int a; static void s(); };";
    let headers = [
        format!("namespace lib {{ inline namespace v1 {{ {inside} }} void after(int); }}\n"),
        format!("namespace lib\n{{\ninline\nnamespace v1\n{{\n{inside}\n}}\nvoid after(int);\n}}\n"),
        format!("namespace lib::inline v1 {{ {inside} }}\nnamespace lib {{ void after(int); }}\n"),
        format!("namespace lib {{ namespace v0 {{ {inside} }} inline namespace v1 {{ {inside} }} void after(int); }}\n"),
    ];
    let all = ["l.h::lib::v1::W", "l.h::lib::v1::put"];
    for header in &headers {
        for body in [
            "using lib::put; using lib::W; void go() { put(1); W w; }",
            "using namespace lib; void go() { put(1); W w; }",
            "void go() { lib::put(1); lib::W w; }",
            "void go() { using lib::put; put(1); lib::W *w; }",
            "namespace q = lib; void go() { q::put(1); q::W w; }",
            "void go() { lib::v1::put(1); lib::v1::W w; }",
        ] {
            assert_eq!(to(header, body, "x.cpp::go"), all, "{header}{body}");
        }
        assert_eq!(to(header, "namespace lib { void go() { put(1); W w; } }", "x.cpp::lib::go"), all, "{header}");
        assert_eq!(to(header, "void go() { lib::W::s(); }", "x.cpp::go"), ["l.h::lib::v1::W::s"], "{header}");
    }
    let nested = "namespace lib { inline namespace a { inline namespace b { void put(int); } } void after(int); }\n";
    assert_eq!(to(nested, "using lib::put; void go() { put(1); lib::a::put(2); }", "x.cpp::go"), ["l.h::lib::a::b::put"]);
    let plain = "namespace lib { namespace v1 { void put(int); } void after(int); }\n";
    assert!(to(plain, "using lib::put; void go() { put(1); lib::put(1); }", "x.cpp::go").is_empty());
}

#[test]
fn a_definition_of_what_an_inline_namespace_declares() {
    let header = "namespace lib { inline namespace v1 { void put(int); struct W { void s(); }; } }\n";
    let main = "#include \"l.h\"\nvoid go() { lib::put(1); lib::W::s(); lib::v1::put(1); }\n";
    let mut repo = Repo::new(&[("l.h", header), ("l.cpp", "#include \"l.h\"\nvoid lib::put(int) { }\nvoid lib::W::s() { }\n"), ("x.cpp", main)]);
    assert_eq!(repo.calls("x.cpp::go"), ["l.cpp::lib::W::s", "l.cpp::lib::put"]);
    assert_eq!([repo.find("lib::v1::put"), repo.find("lib::v1::W::s")], ["l.cpp::lib::put", "l.cpp::lib::W::s"]);
    repo.edit("l.h", &header.replace("inline ", ""));
    repo.edit("l.h", header);
    assert_eq!(repo.calls("x.cpp::go"), ["l.cpp::lib::W::s", "l.cpp::lib::put"]);
}

#[test]
fn a_definition_written_through_an_alias_of_a_header_is_found_by_its_full_name() {
    let names = "namespace a { namespace b { void f(int); struct K { void m(); }; } }\n";
    let main = "#include \"h.h\"\nvoid go() { a::b::f(1); a::b::K::m(); }\n";
    for (header, first, scope) in [
        (format!("{names}namespace n = a::b;\n"), "", "n"),
        (format!("{names}namespace m = a;\n"), "namespace n = m::b;\n", "n"),
        (format!("{names}namespace m = a;\nnamespace n = m::b;\n"), "", "n"),
        (format!("{names}namespace n = a;\n"), "", "n::b"),
    ] {
        let source = format!("#include \"h.h\"\n{first}void {scope}::f(int) {{ }}\nvoid {scope}::K::m() {{ }}\n");
        // The alias in the header itself, and in one that it includes.
        for (top, deep) in [(header.as_str(), ""), ("#include \"deep.h\"\n", header.as_str())] {
            let repo = Repo::new(&[("h.h", top), ("deep.h", deep), ("s.cpp", &source), ("m.cpp", main)]);
            let (f, m) = (format!("s.cpp::{scope}::f"), format!("s.cpp::{scope}::K::m"));
            assert_eq!([repo.find("a::b::f"), repo.find("a::b::K::m")], [f.clone(), m.clone()], "{header}{first}");
            let mut calls = [f, m];
            calls.sort();
            assert_eq!(repo.calls("m.cpp::go"), calls, "{header}{first}");
        }
    }
    // An alias of something else pairs with that.
    let other = format!("{names}namespace z {{ void f(int); }}\nnamespace n = z;\n");
    let repo = Repo::new(&[("h.h", &other), ("s.cpp", "#include \"h.h\"\nvoid n::f(int) { }\n")]);
    assert_eq!([repo.find("a::b::f"), repo.find("z::f")], ["h.h::a::b::f", "s.cpp::n::f"]);
}

#[test]
fn source_files_that_one_file_includes_see_those_before_them() {
    let (macros, main) = ("#define SQ(x) ((x)*(x))\nstatic int sq(int x) { return x; }\n", "int b(void) { return SQ(3) + sq(3); }\n");
    let calls = |files: &[(&str, &str)], from: &str| Repo::new(files).calls(from);
    let unit = "#include \"util.c\"\n#include \"main.c\"\n";
    assert_eq!(calls(&[("all.c", unit), ("util.c", macros), ("main.c", main)], "main.c::b"), ["util.c::SQ", "util.c::sq"]);
    // Whether through headers, and also in what the later one includes.
    let files = [("all.c", "#include \"u.h\"\n#include \"main.c\"\n"), ("u.h", "#include \"util.c\"\n"), ("util.c", macros)];
    let deeper = [("main.c", "#include \"in.h\"\n"), ("in.h", main)];
    assert_eq!(calls(&[files.as_slice(), &deeper].concat(), "in.h::b"), ["util.c::SQ", "util.c::sq"]);
    // Not what comes later, nor what nothing includes together, and its own first.
    let swapped = "#include \"main.c\"\n#include \"util.c\"\n";
    assert!(calls(&[("all.c", swapped), ("util.c", macros), ("main.c", main)], "main.c::b").is_empty());
    assert!(calls(&[("util.c", macros), ("main.c", main)], "main.c::b").is_empty());
    let own = format!("static int sq(int x) {{ return 1; }}\n{main}");
    assert_eq!(calls(&[("all.c", unit), ("util.c", macros), ("main.c", &own)], "main.c::b"), ["main.c::sq", "util.c::SQ"]);
    // In C++ the macros only.
    let unit = "#include \"util.cpp\"\n#include \"main.cpp\"\n";
    let mut repo = Repo::new(&[("all.cpp", unit), ("util.cpp", macros), ("main.cpp", main)]);
    assert_eq!(repo.calls("main.cpp::b"), ["util.cpp::SQ"]);
    repo.edit("all.cpp", "#include \"main.cpp\"\n#include \"util.cpp\"\n");
    assert!(repo.calls("main.cpp::b").is_empty());
}

#[test]
fn a_namespace_is_named_without_the_inline_one_it_is_in() {
    let one = "namespace a { inline namespace v { namespace b { void t(int); struct K { static void s(); }; } } }\n";
    let two = "namespace a { inline namespace v { inline namespace w { namespace b { inline namespace x { void t(int); struct K { static void s(); }; } } } } }\n";
    let other = "namespace zz { void t(int); struct K { static void s(); }; }\n";
    let source = "#include \"home.h\"\nvoid a::b::t(int) { }\nvoid a::b::K::s() { }\n";
    for (home, full) in [(one, "a::v::b"), (two, "a::v::w::b::x")] {
        for (header, body, from) in [
            ("using namespace a::b;", "void go() { t(1); K::s(); }", "go"),
            ("using namespace ::a::b;", "void go() { t(1); K::s(); }", "go"),
            ("", "using namespace a::b;\nvoid go() { t(1); K::s(); }", "go"),
            ("", "void go() { using namespace a::b; t(1); K::s(); }", "go"),
            ("", "namespace a { using namespace b; void go() { t(1); K::s(); } }", "a::go"),
            ("namespace z { using namespace a::b; }", "void go() { z::t(1); z::K::s(); }", "go"),
            ("namespace q = a; using namespace q::b;", "void go() { t(1); K::s(); }", "go"),
            ("namespace q = a::b;", "void go() { q::t(1); q::K::s(); }", "go"),
            ("using a::b::t; using a::b::K;", "void go() { t(1); K::s(); }", "go"),
        ] {
            let header = format!("#include \"home.h\"\n{header}\n");
            let main = format!("#include \"home.h\"\n#include \"other.h\"\n#include \"use.h\"\n{body}\n");
            let mut repo = Repo::new(&[("home.h", home), ("other.h", other), ("use.h", &header), ("main.cpp", &main), ("def.cpp", source)]);
            let from = format!("main.cpp::{from}");
            assert_eq!(repo.calls(&from), ["def.cpp::a::b::K::s", "def.cpp::a::b::t"], "{home}{header}{body}");
            repo.edit("def.cpp", "");
            assert_eq!(repo.calls(&from), [format!("home.h::{full}::K::s"), format!("home.h::{full}::t")], "{home}{header}{body}");
        }
    }
    // Without `inline`, nothing may be left out; and one of that very name comes first.
    let plain = one.replace("inline ", "");
    let main = "#include \"home.h\"\nusing namespace a::b;\nvoid go() { t(1); }\n";
    let mut repo = Repo::new(&[("home.h", &format!("{one}namespace a {{ namespace b {{ void t(int); }} }}\n")), ("main.cpp", main)]);
    assert_eq!(repo.calls("main.cpp::go"), ["home.h::a::b::t"]);
    repo.edit("home.h", &plain);
    repo.edit("home.h", one);
    assert_eq!(repo.calls("main.cpp::go"), ["home.h::a::v::b::t"]);
}

#[test]
fn types_and_calls_reach_an_inline_namespace_through_the_headers_of_headers() {
    let declared = "void t(int); struct W { int a; };";
    let other = "namespace zz { void t(int); struct W { int z; }; }\n";
    for (home, full) in [
        (format!("namespace a {{ inline namespace v {{ namespace b {{ {declared} }} }} }}\n"), "a::v::b"),
        (format!("namespace a {{ inline namespace v {{ inline namespace w {{ namespace b {{ {declared} }} }} }} }}\n"), "a::v::w::b"),
        (format!("namespace a {{ inline namespace v {{ namespace b {{ inline namespace x {{ {declared} }} }} }} }}\n"), "a::v::b::x"),
        (format!("namespace a::inline v::b {{ {declared} }}\n"), "a::v::b"),
    ] {
        for using in ["using namespace a::b;", "namespace q = a::b;\nusing namespace q;", "using a::b::t;\nusing a::b::W;"] {
            // Each header sees the one before it, and the caller only the last.
            let (deep, top) = (format!("#include \"home.h\"\n{using}\n"), "#include \"other.h\"\n#include \"deep.h\"\n");
            let main = "#include \"top.h\"\nvoid go() { t(1); W w; }\n";
            let mut repo = Repo::new(&[("home.h", &home), ("other.h", other), ("deep.h", &deep), ("top.h", top), ("main.cpp", main)]);
            let refers =
                |repo: &Repo| repo.store.edges_from("main.cpp::go", None, 100).unwrap().into_iter().map(|e| (e.to, e.confidence)).collect::<Vec<_>>();
            let wanted = [(format!("home.h::{full}::W"), 0.85), (format!("home.h::{full}::t"), 0.85)];
            assert_eq!(refers(&repo), wanted, "{home}{using}");
            // `edit` compares with a fresh index each time.
            repo.edit("home.h", &home.replace("inline ", ""));
            repo.edit("deep.h", "#include \"home.h\"\n");
            repo.edit("home.h", &home);
            repo.edit("deep.h", &deep);
            assert_eq!(refers(&repo), wanted, "{home}{using}");
        }
    }
}

#[test]
fn a_namespace_of_many_segments_opens_those_around_it() {
    let home = "namespace a::inline v::b { void t(int); }\n";
    let last = "namespace a::b::inline v { void t(int); }\n";
    let other = "namespace zz { void t(int); }\n";
    for (home, full) in [(home, "a::v::b"), (last, "a::b::v")] {
        for (using, call) in
            [("", "a::b::t(1);"), ("namespace q = a;", "q::b::t(1);"), ("using namespace a;", "b::t(1);"), ("using namespace a::b;", "t(1);")]
        {
            let main = format!("#include \"home.h\"\n#include \"other.h\"\n{using}\nvoid go() {{ {call} }}\n");
            let source = "#include \"home.h\"\nvoid a::b::t(int) { }\n";
            let mut repo = Repo::new(&[("home.h", home), ("other.h", other), ("main.cpp", &main), ("def.cpp", source)]);
            assert_eq!(repo.calls("main.cpp::go"), ["def.cpp::a::b::t"], "{home}{main}");
            repo.edit("def.cpp", "");
            assert_eq!(repo.calls("main.cpp::go"), [format!("home.h::{full}::t")], "{home}{main}");
        }
    }
}

#[test]
fn a_definition_in_a_namespace_reopened_without_its_inline_one() {
    let inside = "void t(int); template <class T> void m(T); struct K { static void s(); }; struct F; extern int n;";
    let other = "namespace zz { void t(int); template <class T> void m(T); struct K { static void s(); }; struct F { int z; }; }\n";
    let defined = "void t(int) { } template <class T> void m(T) { } void K::s() { } struct F { static void r() { } };";
    let homes = [
        (format!("namespace a {{ inline namespace v {{ namespace b {{ {inside} }} }} }}\n"), "a::v::b"),
        (format!("namespace a {{ inline namespace v {{ inline namespace w {{ namespace b {{ {inside} }} }} }} }}\n"), "a::v::w::b"),
        (format!("namespace a::inline v::b {{ {inside} }}\n"), "a::v::b"),
        (format!("inline namespace v {{ namespace a {{ namespace b {{ {inside} }} }} }}\n"), "v::a::b"),
    ];
    let source = |open: &str, close: &str| format!("#include \"home.h\"\n{open} {defined} {close}\n");
    for (home, full) in &homes {
        for source in [
            source("namespace a { namespace b {", "} }"),
            source("namespace a::b {", "}"),
            source("namespace a { namespace b { void own(); } } namespace a::b {", "}"),
        ] {
            for (using, body) in [
                ("using namespace a::b;", "t(1); m(1); K::s(); F::r();"),
                ("", "a::b::t(1); a::b::m(1); a::b::K::s(); a::b::F::r();"),
                ("namespace q = a::b;", "q::t(1); q::m(1); q::K::s(); q::F::r();"),
            ] {
                let main = format!("#include \"home.h\"\n#include \"other.h\"\n{using}\nvoid go() {{ {body} }}\n");
                let mut repo = Repo::new(&[("home.h", home), ("other.h", other), ("main.cpp", &main), ("def.cpp", &source)]);
                let all = ["def.cpp::a::b::F::r", "def.cpp::a::b::K::s", "def.cpp::a::b::m", "def.cpp::a::b::t"];
                assert_eq!(repo.calls("main.cpp::go"), all, "{home}{source}{main}");
                // Asked for by the full name, it is found too.
                let named = repo.store.nodes_named(&format!("{full}::t"), None, 9).unwrap();
                assert!(named.iter().any(|n| n.id == "def.cpp::a::b::t"), "{home}{source}");
                // `edit` compares with a fresh index each time.
                repo.edit("home.h", &home.replace("inline ", ""));
                repo.edit("home.h", home);
                repo.edit("def.cpp", &source.replace("#include \"home.h\"\n", ""));
                repo.edit("def.cpp", &source);
                assert_eq!(repo.calls("main.cpp::go"), all, "{home}{source}{main}");
            }
        }
    }
}

#[test]
fn a_reopened_namespace_that_is_another_one_or_may_be() {
    let home = "namespace a { inline namespace v { namespace b { void t(int); } } }\n";
    let main = "#include \"home.h\"\nvoid go() { a::v::b::t(1); }\n";
    let body = "namespace a { namespace b { void t(int) { } } }\n";
    let sees = format!("#include \"home.h\"\n{body}");
    let both = format!("#include \"home.h\"\n#include \"more.h\"\n{body}");
    let more = "namespace a { namespace b { void u(); } }\n";
    let reopens = format!("#include \"home.h\"\n{more}");
    for (home, more, source, to) in [
        (home, "", sees.as_str(), "def.cpp::a::b::t"),
        // Another header that sees the first only opens the same again.
        (home, reopens.as_str(), both.as_str(), "def.cpp::a::b::t"),
        // One that doesn't has an `a::b` of its own.
        (home, more, both.as_str(), "home.h::a::v::b::t"),
        // The file doesn't see the header.
        (home, "", body, "home.h::a::v::b::t"),
        // Not inline; and one of this file alone.
        (&home.replace("inline ", ""), "", sees.as_str(), "home.h::a::v::b::t"),
        (home, "", &sees.replace("void t(int) { }", "static void t(int) { }"), "home.h::a::v::b::t"),
        (home, "", &sees.replace("void t(int) { }", "namespace { void t(int) { } }"), "home.h::a::v::b::t"),
        // Nothing declares it there.
        (home, "", &sees.replace("void t(", "void w("), "home.h::a::v::b::t"),
    ] {
        let mut repo = Repo::new(&[("home.h", home), ("more.h", more), ("main.cpp", main), ("def.cpp", source)]);
        assert_eq!(repo.calls("main.cpp::go"), [to], "{home}{more}{source}");
        repo.edit("more.h", "");
        repo.edit("more.h", more);
        repo.edit("def.cpp", "");
        repo.edit("def.cpp", source);
        assert_eq!(repo.calls("main.cpp::go"), [to], "{home}{more}{source}");
    }
}

/// Classes with a `t` and a `k` of their own or a base's, and some to be mistaken for them.
const ALIASED: &str = "namespace a {
struct K { static void t(int); template <class V> static void k(); };
struct E { static void t(int); template <class V> static void k(); };
struct D : K { };
template <class V> struct Q { static void t(int); template <class W> static void k(); };
}
namespace zz { struct K { static void t(int); template <class V> static void k(); }; struct T { static void t(int); template <class V> static void k(); }; }
";

#[test]
fn a_static_call_through_an_alias_of_a_type() {
    let body = "T::t(1); T::k<int>(); T::template k<int>();";
    for (class, of) in [("a::K", "K"), ("::a::K", "K"), ("a::D", "K"), ("a::Q<int>", "Q"), ("struct a::K", "K")] {
        let forms = [
            format!("typedef {class} T;"),
            format!("using S = {class}; typedef S T;"),
            format!("using T = {class};"),
            format!("typedef {class} S; using T = S;"),
        ];
        // All of them for one class, and for the others one that has another alias in it.
        for alias in &forms[if class == "a::K" { 0..4 } else { 1..2 }] {
            for (header, main) in [
                (alias.clone(), format!("void go() {{ {body} }}")),
                (String::new(), format!("{alias}\nvoid go() {{ {body} }}")),
                (String::new(), format!("void go() {{ {alias} {body} }}")),
                (String::new(), format!("void go() {{\n  {alias}\n  if (1) {{\n    {body}\n  }}\n}}")),
                // The innermost of that name is meant.
                ("using T = zz::K;".to_string(), format!("void go() {{\n  using T = zz::K;\n  {{\n    {alias}\n    {body}\n  }}\n}}")),
                (
                    format!("namespace n {{ {alias} }}"),
                    format!("void go() {{ {} }}", body.replace("T::t", "n::T::t").replace("T::k", "n::T::k").replace("T::te", "n::T::te")),
                ),
                (format!("namespace n {{ {alias} }}"), format!("using namespace n;\nvoid go() {{ {body} }}")),
                (format!("namespace n {{ {alias} }}"), format!("using n::T;\nvoid go() {{ {body} }}")),
                (format!("struct N {{ {alias} static void go(); }};"), format!("void N::go() {{ {body} }}")),
            ] {
                let main = format!("#include \"home.h\"\n#include \"use.h\"\n{main}\n");
                let header = format!("#include \"home.h\"\n{header}\n");
                let mut repo = Repo::new(&[("home.h", ALIASED), ("use.h", &header), ("main.cpp", &main)]);
                let from = if main.contains("N::go") { "main.cpp::N::go" } else { "main.cpp::go" };
                let wanted = [format!("home.h::a::{of}::k"), format!("home.h::a::{of}::t")];
                assert_eq!(repo.calls(from), wanted, "{header}{main}");
                // `edit` compares with a fresh index each time.
                for (file, text) in [("use.h", &header), ("main.cpp", &main)] {
                    if text.contains(class) {
                        repo.edit(file, &text.replace(class, "a::E"));
                        assert_eq!(repo.calls(from), ["home.h::a::E::k", "home.h::a::E::t"], "{header}{main}");
                        repo.edit(file, text);
                    }
                }
                repo.edit("home.h", &ALIASED.replace("D : K", "D : E").replace("struct Q", "struct R"));
                repo.edit("home.h", ALIASED);
                assert_eq!(repo.calls(from), wanted, "{header}{main}");
            }
        }
    }
}

#[test]
fn an_alias_of_what_is_not_here_or_not_known_leads_nowhere() {
    let call = "T::t(1); T::k<int>(); T::template k<int>();";
    for main in [
        format!("using T = other::K;\nvoid go() {{ {call} }}"),
        format!("typedef other::Q<a::K> T;\nvoid go() {{ {call} }}"),
        format!("void go() {{ using T = other::K; {call} }}"),
        format!("void go() {{ typedef other::Q<a::K> T; {call} }}"),
        // What a local alias hides isn't meant, whatever it is itself.
        format!("using T = a::K;\nvoid go() {{ using T = decltype(f()); {call} }}"),
        format!("using T = a::K;\nvoid go() {{ using T = a::K *; {call} }}"),
        format!("using T = a::K;\ntemplate <class V> void go() {{ using T = typename V::X; {call} }}"),
        // A template's parameter may be anything.
        format!("using T = a::K;\ntemplate <class T> void go() {{ {call} }}"),
        format!("using U = a::K;\ntemplate <class U> void go() {{ using T = U; {call} }}"),
        // One of another block, or of another function.
        format!("void go() {{\n  {{\n    using T = a::K;\n  }}\n  {call}\n}}"),
        format!("void of() {{\n  using T = a::K;\n}}\nvoid go() {{ {call} }}"),
    ] {
        let main = format!("#include \"home.h\"\n{main}\n");
        let mut repo = Repo::new(&[("home.h", ALIASED), ("main.cpp", &main)]);
        let calls = |repo: &Repo| repo.calls("main.cpp::go").into_iter().filter(|to| to.contains("::a::")).collect::<Vec<_>>();
        assert!(calls(&repo).is_empty(), "{main}{:?}", calls(&repo));
        repo.edit("home.h", "");
        repo.edit("home.h", ALIASED);
        assert!(calls(&repo).is_empty(), "{main}");
    }
    // A local alias is of no namespace: `T::f` is still a method.
    let source = "struct T { void f(); };\nvoid T::f() { }\nvoid go() { using T = a::K; }\n";
    let repo = Repo::new(&[("main.cpp", source)]);
    let node = repo.store.nodes_named("T::f", None, 9).unwrap();
    assert!(node.iter().all(|n| n.kind == symdex::model::NodeKind::Method), "{node:?}");
}

#[test]
fn an_alias_called_like_a_class_that_a_macro_put_in_a_namespace() {
    let home = "LIB_BEGIN\nstruct P { static void t(int); };\nLIB_END\n";
    for (alias, path) in [("using P = ::lib::P;", "P"), ("typedef lib::P P;", "P"), ("using P = lib::P; using Q = P;", "Q")] {
        let main = format!("#include \"home.h\"\nstruct N {{ {alias} void go() {{ {path}::t(1); }} }};\n");
        let mut repo = Repo::new(&[("home.h", home), ("main.cpp", &main)]);
        assert_eq!(repo.calls("main.cpp::N::go"), ["home.h::P::t"], "{main}");
        repo.edit("home.h", "");
        repo.edit("home.h", home);
        assert_eq!(repo.calls("main.cpp::N::go"), ["home.h::P::t"], "{main}");
        // An older one, not seen, that spells the namespace out isn't it.
        repo.edit("old.h", "namespace lib { struct P { static void t(int); }; }\n");
        assert_eq!(repo.calls("main.cpp::N::go"), ["home.h::P::t"], "{main}");
    }
    // By another name, it may as well be a class that isn't here.
    let main = "#include \"home.h\"\nusing T = other::P;\nvoid go() { T::t(1); }\n";
    assert!(Repo::new(&[("home.h", home), ("main.cpp", main)]).calls("main.cpp::go").is_empty());
    // The type that a template's parameter has is still looked for by name.
    let main = "struct Types { struct Head { }; };\ntemplate <class Types> void go() { typename Types::Head h; }\n";
    let repo = Repo::new(&[("main.cpp", main)]);
    assert_eq!(repo.store.edges_from("main.cpp::go", None, 9).unwrap().len(), 1);
}
