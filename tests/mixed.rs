//! A repository mixing every language indexes without errors and keeps each language's
//! references in that language; files with syntax errors still yield what parses.

mod common;

use symdex::index::resolve::{CONFIDENCE_GLOB_IMPORT, CONFIDENCE_IMPORT};
use symdex::model::EdgeKind;

#[test]
fn a_mixed_repository_indexes_every_language() {
    let ix = common::index_fixture("mixed");
    for id in [
        "py/lib.py::helper",
        "rs/src/lib.rs::helper",
        "web/helper.ts::helper",
        "go/util/util.go::Helper",
        "web/app.js::main",
        "native/helper.c::helper",
        "native/app.cpp::start",
    ] {
        assert!(ix.has_node(id), "{id}");
    }
    // Each call reaches its own language's helper through its import, and nothing else.
    assert_eq!(ix.calls_from("py/app.py::main"), [("py/lib.py::helper", CONFIDENCE_IMPORT)]);
    assert_eq!(ix.calls_from("web/app.js::main"), [("web/helper.ts::helper", CONFIDENCE_IMPORT)]);
    // C++ into C, through the header.
    assert_eq!(ix.calls_from("native/app.cpp::start"), [("native/helper.c::helper", CONFIDENCE_GLOB_IMPORT)]);
    assert!(ix.edges.iter().all(|e| e.kind != EdgeKind::Imports));
}

#[test]
fn files_with_syntax_errors_keep_their_parsable_symbols() {
    let ix = common::index_fixture("broken");
    assert_eq!(ix.files.len(), 6);
    for (id, doc) in [
        ("broken.rs::before", "Before the error."),
        ("broken.py::before", "Before the error."),
        ("broken.py::After", "After the error."),
        ("broken.ts::before", "Before the error."),
        ("broken.go::Before", "Before is before the error."),
        ("broken.c::before", "Before the error."),
        ("broken.cpp::Before", "Before the error."),
        ("broken.cpp::Exported", "Behind an unknown macro."),
    ] {
        assert_eq!(ix.node(id).doc.as_deref(), Some(doc), "{id}");
    }
    assert!(ix.has_node("broken.py::After.method"));
    assert!(ix.has_node("broken.c::after"));
    assert!(ix.has_node("broken.cpp::Exported::two"));
    assert!(ix.has_node("broken.cpp::after"));
    ix.assert_call("broken.py::After.method", "broken.py::before", symdex::index::resolve::CONFIDENCE_SAME_FILE);
}
