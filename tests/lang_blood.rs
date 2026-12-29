//! Blood on its fixture repository (`tests/fixtures/blood`): symbols and cross-file edges.

mod common;

use symdex::index::index_repo;
use symdex::index::resolve::{
    CONFIDENCE_GLOB_IMPORT, CONFIDENCE_IMPORT, CONFIDENCE_QUALIFIED, CONFIDENCE_SAME_FILE, CONFIDENCE_SAME_MODULE, CONFIDENCE_UNIQUE,
};
use symdex::lang::Languages;
use symdex::model::{Edge, EdgeKind, NodeKind};
use symdex::store::{SnapshotStore, Store};

const TOTAL: &str = "shop/cart.blood::shop.cart.Line.total";
const LINE: &str = "shop/cart.blood::shop.cart.Line";
const SUM: &str = "shop/price.blood::shop.report.sum";
const MAIN: &str = "shop/main.blood::app.main";

#[test]
fn symbols_have_kinds_signatures_and_docs() {
    use NodeKind::*;
    let ix = common::index_fixture("blood");
    for (id, kind, signature, doc) in [
        ("shop/cart.blood::shop.cart.MAX_LINES", Constant, "pub const MAX_LINES: u64 = 8", Some("The most lines a cart holds.")),
        (LINE, Struct, "pub struct Line", Some("One product in a cart.")),
        ("shop/cart.blood::shop.cart.Status", Enum, "pub enum Status", None),
        ("shop/cart.blood::shop.cart.Store", Interface, "pub service Store", Some("Where carts are kept.")),
        ("shop/cart.blood::shop.cart.Store.load", Method, "fn load(id: u64) -> std.Vec<Line>", None),
        ("shop/cart.blood::shop.cart.Store.Memory", Class, "pub layer Store.Memory: Store needs { std.sys.Clock }", Some("A store in memory.")),
        ("shop/cart.blood::shop.cart.Store.Memory.load", Method, "fn load(id: u64) -> std.Vec<Line>", None),
        ("shop/cart.blood::shop.cart.Percent", TypeAlias, "pub type Percent = u64 where self <= 100", None),
        (TOTAL, Method, "pub fn Line.total(l: Line) -> u64", Some("What a line costs.")),
        ("shop/cart.blood::shop.cart.Line.show", Method, "fn show(l: Line) -> str", None),
        ("shop/price.blood::shop.cart.price", Function, "priv fn price(qty: u64) -> u64", Some("Three each.")),
        (SUM, Function, "pub fn sum(lines: Vec<shop.cart.Line>) -> u64", None),
        ("std/vec.blood::std.Vec.len", Method, "pub fn std.Vec.len<T>(v: std.Vec<T>) -> u64", Some("How many there are.")),
        ("std/vec.blood::std.Show", Trait, "pub trait Show", None),
    ] {
        let n = ix.node(id);
        assert_eq!((n.kind, n.signature.as_str(), n.doc.as_deref()), (kind, signature, doc), "{id}");
    }
}

#[test]
fn calls_resolve_through_namespaces() {
    let ix = common::index_fixture("blood");
    // The same namespace, another file.
    ix.assert_call(TOTAL, "shop/price.blood::shop.cart.price", CONFIDENCE_SAME_MODULE);
    ix.assert_call("shop/cart.blood::shop.cart.Line.show", "shop/cart.blood::shop.cart.Line.text", CONFIDENCE_QUALIFIED);
    // Written whole; a method on a value, before a closure and not; and not `price`, which is
    // in the file but in another namespace, nor the variant `Paid`.
    let new = "std/vec.blood::std.Vec.new";
    assert_eq!(
        ix.calls_from(SUM),
        [(TOTAL, CONFIDENCE_IMPORT), ("std/vec.blood::std.Vec.filter", CONFIDENCE_UNIQUE), ("std/vec.blood::std.Vec.len", CONFIDENCE_UNIQUE)]
    );
    // `run` is the nearer of the two in `app`; `Vec` is in the prelude; `std.missing` is nowhere,
    // so `len` is the one called on a constant.
    assert_eq!(
        ix.calls_from(MAIN),
        [
            ("shop/run.blood::app.run", CONFIDENCE_SAME_MODULE),
            ("std/vec.blood::std.Vec.len", CONFIDENCE_UNIQUE),
            (new, CONFIDENCE_GLOB_IMPORT),
            ("std/vec.blood::std.sys.Clock.now", CONFIDENCE_IMPORT),
            ("std/vec.blood::std.text.starts_with", CONFIDENCE_UNIQUE),
        ]
    );
    ix.assert_call("shop/cart.blood::shop.cart.Store.Memory.load", new, CONFIDENCE_IMPORT);
}

#[test]
fn types_and_implementations_resolve() {
    let ix = common::index_fixture("blood");
    let layer = "shop/cart.blood::shop.cart.Store.Memory";
    assert_eq!(ix.edge(EdgeKind::Implements, layer, "shop/cart.blood::shop.cart.Store"), Some(CONFIDENCE_SAME_FILE));
    assert_eq!(ix.edge(EdgeKind::References, layer, "std/vec.blood::std.sys.Clock"), Some(CONFIDENCE_IMPORT));
    assert!(ix.edges.iter().any(|e| e.kind == EdgeKind::Implements && e.to == "std/vec.blood::std.Show" && e.confidence == CONFIDENCE_IMPORT));
    for (to, confidence) in [
        (LINE, CONFIDENCE_IMPORT),
        ("shop/cart.blood::shop.cart.Status", CONFIDENCE_IMPORT),
        ("shop/cart.blood::shop.cart.MAX_LINES", CONFIDENCE_IMPORT),
        ("std/vec.blood::std.Vec", CONFIDENCE_GLOB_IMPORT),
    ] {
        assert_eq!(ix.edge(EdgeKind::References, SUM, to), Some(confidence), "{to}");
    }
}

#[test]
fn an_incremental_index_gives_the_edges_of_a_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |path: &str, contents: &str| {
        std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        std::fs::write(root.join(path), contents).unwrap();
    };
    for path in ["shop/cart.blood", "shop/price.blood", "shop/main.blood", "shop/run.blood", "other/run.blood", "std/vec.blood"] {
        write(path, &std::fs::read_to_string(common::fixture_dir("blood").join(path)).unwrap());
    }
    let langs = Languages::all();
    let mut store = SnapshotStore::open_in_memory(root).unwrap();
    index_repo(root, &mut store, &langs).unwrap();
    let price = "shop/price.blood::shop.cart.price";
    assert!(store.edges_from(TOTAL, None, 100).unwrap().iter().any(|e| e.to == price));

    // Only the namespaces of one file, then a method's name in another.
    let prices = std::fs::read_to_string(root.join("shop/price.blood")).unwrap();
    let vec = std::fs::read_to_string(root.join("std/vec.blood")).unwrap();
    for (path, contents) in [
        ("shop/price.blood", prices.replace("namespace shop.cart", "namespace shop.prices")),
        ("std/vec.blood", vec.replace("std.Vec.len", "std.Vec.count")),
        ("shop/price.blood", prices.clone()),
    ] {
        write(path, &contents);
        index_repo(root, &mut store, &langs).unwrap();
        let fresh = common::index_dir(root);
        for node in &fresh.nodes {
            let sorted = |mut edges: Vec<Edge>| {
                edges.sort_by(|a, b| (&a.to, a.kind.as_str()).cmp(&(&b.to, b.kind.as_str())));
                edges
            };
            let want = sorted(fresh.edges.iter().filter(|e| e.from == node.id).cloned().collect());
            assert_eq!(sorted(store.edges_from(&node.id, None, 100).unwrap()), want, "{} after {path}", node.id);
        }
    }
    assert!(store.edges_from(TOTAL, None, 100).unwrap().iter().any(|e| e.to == price));
}
