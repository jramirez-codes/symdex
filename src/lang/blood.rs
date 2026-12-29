//! Blood.
//!
//! - `definitions`: a name is qualified by the `namespace` above it, which is a statement rather
//!   than a block around it ([`full_name`]): `fn Line.total` after `namespace shop.cart` is
//!   `shop.cart.Line.total`, a method. `test` blocks are not symbols.
//! - `reference`: the last segment of a dotted path, with the segments before it as qualifier.
//! - `signature`: without attributes and body.
//! - `doc`: the `///` lines above a definition.
//! - `imports`: Blood has none, but each `namespace` is kept as a glob import of itself, which
//!   tells the resolver (`index::resolve::blood`) whose names a file sees.

use tree_sitter::Node;
use tree_sitter_language::LanguageFn;

use crate::lang::common::{self, cap_signature, line, named_children, node_text};
use crate::lang::{Ancestry, Declared, Language, Named, Place};
use crate::model::{Import, Marks, NodeKind};

unsafe extern "C" {
    /// The grammar in `vendor/tree-sitter-blood`, compiled by `build.rs`.
    fn tree_sitter_blood() -> *const ();
}

pub struct Blood;

/// This file's languages, for the registry.
pub fn languages() -> Vec<Box<dyn Language>> {
    vec![Box::new(Blood)]
}

/// The qualifier of a method called on something that is no path: `f().run()`.
pub const VALUE: &str = "()";

impl Language for Blood {
    fn id(&self) -> &'static str {
        "blood"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["blood"]
    }

    fn grammar(&self) -> tree_sitter::Language {
        // SAFETY: the function is a tree-sitter grammar's entry point, as `from_raw` requires.
        unsafe { LanguageFn::from_raw(tree_sitter_blood) }.into()
    }

    fn tags_query(&self) -> &'static str {
        include_str!("queries/blood.scm")
    }

    fn scope_separator(&self) -> &'static str {
        "."
    }

    fn signature(&self, def: Node<'_>, src: &[u8]) -> String {
        let mut cursor = def.walk();
        let children: Vec<Node> = def.children(&mut cursor).collect();
        let start = children.iter().find(|n| !matches!(n.kind(), "attribute" | "pin")).map_or(def.start_byte(), |n| n.start_byte());
        let body = def.child_by_field_name("body").or_else(|| children.iter().copied().find(|n| n.kind() == "{"));
        let end = body.map_or(def.end_byte(), |n| n.start_byte());
        let text = String::from_utf8_lossy(src.get(start..end).unwrap_or_default());
        let mut signature = text.split_whitespace().collect::<Vec<_>>().join(" ");
        // `fn f() -> u64 = 1` has its body after the `=`.
        let cut = signature.trim_end_matches(if body.is_some() { ['=', ' '] } else { [';', ' '] }).len();
        signature.truncate(cut);
        cap_signature(&mut signature);
        signature
    }

    fn doc(&self, def: Node<'_>, src: &[u8]) -> Option<String> {
        common::comments_above(def, src, |text| text.starts_with("///"))
    }

    fn definitions<'t>(&self, def: Node<'t>, name: Node<'t>, kind: NodeKind, src: &[u8], ancestry: &Ancestry<'t>) -> Vec<Declared<'t>> {
        let (mut path, last) = match kind {
            NodeKind::Impl => match type_segments(name) {
                Some(segments) => (segments.iter().map(|&n| node_text(n, src)).collect(), segments[segments.len() - 1]),
                // `impl Show for [u8]`.
                None => (vec![node_text(name, src)], name),
            },
            _ => {
                let mut cursor = def.walk();
                let names: Vec<Node> = def.children_by_field_name("name", &mut cursor).filter(|n| n.is_named()).collect();
                (names.iter().map(|&n| node_text(n, src)).collect::<Vec<_>>(), names.last().copied().unwrap_or(name))
            }
        };
        // What is inside a service, layer, trait or impl is named under it.
        if ancestry.parent(def).is_some_and(|p| matches!(p.kind(), "source_file" | "ERROR"))
            && !(kind == NodeKind::Impl && last.kind() != "identifier")
        {
            path = full_name(&ancestry.namespace_statement(def).map(|n| namespace_name(n, src)).unwrap_or_default(), path);
        }
        let Some(name) = path.pop() else {
            return Vec::new();
        };
        let on_namespace = !path.last().is_some_and(|s| is_type_name(s));
        vec![Declared {
            kind,
            name,
            name_bytes: last.byte_range(),
            node: def,
            receiver: (!path.is_empty()).then(|| path.join(".")),
            marks: Marks::default(),
            is_scope: true,
            place: Place::Nested,
            on_namespace,
            own: None,
        }]
    }

    fn reference<'t>(&self, name: Node<'t>, _qualifier: Option<Node<'t>>, src: &[u8], ancestry: &Ancestry<'t>) -> Option<Named> {
        let parent = ancestry.parent(name)?;
        let segments = match name.kind() {
            "type_path" => type_segments(name)?,
            // One name of a list; the others of its path are its siblings.
            "identifier" | "raw_identifier" if parent.kind() == "brace_list" => listed(name)?,
            "path" if !is_callee(name, ancestry) => type_in_value(name, src, ancestry)?,
            "path" => return None,
            // A call's callee, or `xs.filter` before a closure.
            _ => {
                let is_call = matches!(parent.kind(), "call_expr" | "generic_call_expr") && parent.child_by_field_name("function") == Some(name);
                if !is_call && !before_closure(name, ancestry) {
                    return None;
                }
                return callee(name, src);
            }
        };
        named(&segments, src)
    }

    fn imports(&self, root: Node<'_>, src: &[u8]) -> Vec<Import> {
        let namespaces = named_children(root).into_iter().filter(|n| n.kind() == "namespace_item");
        namespaces.map(|n| Import { local: Import::GLOB.into(), module: namespace_name(n, src), symbol: None, line: line(n) }).collect()
    }
}

/// Whether a segment of a path names a type rather than a namespace or a value: `Line`, or a
/// built-in type (`u64`, `u8x16`, `str`). A constant (`MAX_LEN`) does not.
pub fn is_type_name(segment: &str) -> bool {
    let is_builtin = || {
        let digits = segment.strip_prefix(['u', 'i', 'f']);
        matches!(segment, "str" | "bool")
            || digits.is_some_and(|d| d.starts_with(|c: char| c.is_ascii_digit()) && d.chars().all(|c| c.is_ascii_digit() || c == 'x'))
    };
    let is_upper = segment.starts_with(|c: char| c.is_uppercase());
    (is_upper && !is_constant_name(segment)) || is_builtin()
}

/// `MAX_LEN`; a single letter is a type parameter or a short type.
pub fn is_constant_name(segment: &str) -> bool {
    segment.len() > 1 && segment.starts_with(|c: char| c.is_uppercase()) && !segment.contains(|c: char| c.is_lowercase())
}

/// The whole name of `path` declared in `namespace`. A dotted name that starts with a namespace
/// (`std.Uuid.nil`) is whole as written; any other is in `namespace` (`nil`, `Uuid.nil`).
fn full_name(namespace: &str, path: Vec<String>) -> Vec<String> {
    let is_whole = path.len() > 1 && !path[0].starts_with(|c: char| c.is_uppercase());
    if is_whole || namespace.is_empty() { path } else { namespace.split('.').map(str::to_string).chain(path).collect() }
}

/// The name a `namespace a.b` statement gives.
fn namespace_name(item: Node<'_>, src: &[u8]) -> String {
    let names: Vec<String> = named_children(item).into_iter().filter(|n| !n.is_extra()).map(|n| node_text(n, src)).collect();
    names.join(".")
}

/// The identifiers of a `type_path`, type arguments left out. `None` for any other type.
fn type_segments(path: Node<'_>) -> Option<Vec<Node<'_>>> {
    if path.kind() != "type_path" {
        return None;
    }
    let segments: Vec<Node> = named_children(path).into_iter().filter(|n| n.kind() == "type_segment").filter_map(|s| s.named_child(0)).collect();
    (!segments.is_empty()).then_some(segments)
}

/// The dotted path in a list (`{ std.sys.Clock, Db }`) that `name` ends; `None` if it goes on.
fn listed(name: Node<'_>) -> Option<Vec<Node<'_>>> {
    let is_dot = |n: Option<Node>| n.is_some_and(|n| n.kind() == ".");
    if is_dot(name.next_sibling()) {
        return None;
    }
    let mut segments = vec![name];
    while is_dot(segments[segments.len() - 1].prev_sibling()) {
        segments.push(segments[segments.len() - 1].prev_sibling()?.prev_sibling()?);
    }
    segments.reverse();
    Some(segments)
}

/// The segments of a plain dotted expression (`a.b.c`, `Vec<u8>.new`); `None` if anything else,
/// a call or an index, is in it.
fn value_segments(node: Node<'_>) -> Option<Vec<Node<'_>>> {
    match node.kind() {
        "primary" => value_segments(node.named_child(0)?),
        "path" => Some(named_children(node).into_iter().filter_map(|s| s.child_by_field_name("name")).collect()),
        "self" | "self_type" => Some(vec![node]),
        "member_expr" | "applied_member_expr" => {
            let mut segments = value_segments(node.child_by_field_name("object")?)?;
            segments.push(node.child_by_field_name("property")?);
            Some(segments)
        }
        _ => None,
    }
}

/// What a call of `function` calls. `.Some(3)` names no type to look in, and is none.
fn callee(function: Node<'_>, src: &[u8]) -> Option<Named> {
    if let Some(segments) = value_segments(function) {
        return named(&segments, src);
    }
    let property = function.child_by_field_name("property").filter(|p| matches!(p.kind(), "identifier" | "raw_identifier"))?;
    Some(Named { name: node_text(property, src), name_bytes: property.byte_range(), qualifier: Some(VALUE.into()) })
}

/// Whether `path` is all there is of a call's callee: `helper` in `helper()`.
fn is_callee<'t>(path: Node<'t>, ancestry: &Ancestry<'t>) -> bool {
    let Some(primary) = ancestry.parent(path) else { return false };
    let call = ancestry.parent(primary).filter(|p| matches!(p.kind(), "call_expr" | "generic_call_expr"));
    call.is_some_and(|c| c.child_by_field_name("function") == Some(primary))
}

/// The type (or constant) named where the value that `path` starts does: `Status` in
/// `Status.Open`, `std.BitSet` in `std.BitSet.new()`, `MAX`. `None` for `line.qty`.
fn type_in_value<'t>(path: Node<'t>, src: &[u8], ancestry: &Ancestry<'t>) -> Option<Vec<Node<'t>>> {
    let mut segments = value_segments(path)?;
    let mut node = path;
    while let Some(parent) = ancestry.parent(node) {
        match parent.kind() {
            "primary" => {}
            "member_expr" | "applied_member_expr" if parent.child_by_field_name("object") == Some(node) => {
                segments.push(parent.child_by_field_name("property")?);
            }
            _ => break,
        }
        node = parent;
    }
    let at = segments.iter().position(|&n| node_text(n, src).starts_with(|c: char| c.is_uppercase()))?;
    segments.truncate(at + 1);
    Some(segments)
}

/// Whether `callee` ends a statement and the next one is a closure: `xs.filter { x => x.ok }`.
fn before_closure<'t>(callee: Node<'t>, ancestry: &Ancestry<'t>) -> bool {
    let mut node = callee;
    while node.kind() != "statement" {
        match ancestry.parent(node) {
            Some(parent) if parent.end_byte() == callee.end_byte() => node = parent,
            _ => return false,
        }
    }
    let block = node.next_named_sibling().and_then(|next| next.named_child(0)).filter(|n| n.kind() == "block");
    block.is_some_and(|b| b.start_position().row == callee.end_position().row && b.named_child(0).is_some_and(|n| n.kind() == "block_params"))
}

/// The last of `segments`, reached through the others.
fn named(segments: &[Node<'_>], src: &[u8]) -> Option<Named> {
    let (last, path) = segments.split_last()?;
    let path: Vec<String> = path.iter().map(|&n| node_text(n, src)).collect();
    Some(Named { name: node_text(*last, src), name_bytes: last.byte_range(), qualifier: (!path.is_empty()).then(|| path.join(".")) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::extract::extract;
    use crate::model::{EdgeKind, FileIndex};

    fn index(src: &str) -> FileIndex {
        extract("a.blood", src.as_bytes(), &Blood).unwrap()
    }

    fn names(src: &str) -> Vec<(NodeKind, String)> {
        index(src).nodes.into_iter().map(|n| (n.kind, n.qual_name)).collect()
    }

    /// The references of kind `kind`, as written.
    fn refs(src: &str, kind: EdgeKind) -> Vec<String> {
        let refs = index(src).refs.into_iter().filter(|r| r.kind == kind);
        refs.map(|r| r.qualifier.map(|q| format!("{q}.")).unwrap_or_default() + &r.name).collect()
    }

    #[test]
    fn names_are_qualified_by_the_namespace_above() {
        use NodeKind::*;
        let src = "fn root() {}\nnamespace a.b;\nfn f() {}\nstruct T { x: u8 }\nfn T.g(t: T) {}\nfn std.T.h() {}\nfn std.text.len() {}\nnamespace c\nconst MAX: u8 = 1\n";
        let want = [
            (Function, "root"),
            (Function, "a.b.f"),
            (Struct, "a.b.T"),
            (Method, "a.b.T.g"),
            (Method, "std.T.h"),
            (Function, "std.text.len"),
            (Constant, "c.MAX"),
        ];
        assert_eq!(names(src), want.map(|(k, n)| (k, n.to_string())));
    }

    #[test]
    fn members_are_named_under_what_holds_them() {
        use NodeKind::*;
        let src = "namespace n\nservice S { fn op() -> u8 }\nlayer S.Live: S { fn op() -> u8 { 1 } }\nimpl std.Show for T<u8> { fn show(t: T) {} }\nimpl std.Show for [u8] { fn show(t: [u8]) {} }\n";
        let want = [
            (Interface, "n.S"),
            (Method, "n.S.op"),
            (Class, "n.S.Live"),
            (Method, "n.S.Live.op"),
            (Impl, "n.T"),
            (Method, "n.T.show"),
            (Impl, "[u8]"),
            (Method, "[u8].show"),
        ];
        assert_eq!(names(src), want.map(|(k, n)| (k, n.to_string())));
        assert_eq!(refs(src, EdgeKind::Implements), ["S", "std.Show", "std.Show"]);
    }

    #[test]
    fn calls_keep_their_path() {
        let src = "fn f() {\n  g(1)\n  a.b.T.new<u8>()\n  Vec<u8>.new()\n  g()?.run()\n  xs[0].len()\n  .Some(3)\n  \"${h(1)}\"\n  let ys = xs.filter { x => x.ok }\n  if x.ready { 1 }\n}\n";
        assert_eq!(refs(src, EdgeKind::Calls), ["g", "a.b.T.new", "Vec.new", "g", "().run", "().len", "h", "xs.filter"]);
    }

    #[test]
    fn types_are_found_in_types_values_and_lists() {
        let src = "fn f(a: std.Vec<Line>) -> Out needs { std.sys.Clock, Db } fails { E } {\n  let s = Status.Open\n  std.BitSet.new()\n  shop.Line { a: MAX }\n  a.len\n}\n";
        assert_eq!(
            refs(src, EdgeKind::References),
            ["std.Vec", "Line", "Out", "std.sys.Clock", "Db", "E", "Status", "std.BitSet", "shop.Line", "MAX"]
        );
    }

    #[test]
    fn signatures_have_no_attributes_and_no_body() {
        let src = "/// Doc.\n// aside\n@inline\npub fn f(a: u8) -> u8 needs { S } { a }\nfn g() -> u8 = @intrinsic(\"g\");\n@derive(Eq)\npub struct T { a: u8 }\nlayer L(a: u8): S needs { X } { fn op() {} }\npriv const C: u8 = 3;\nservice S { fn op() -> u8; }\n";
        let index = index(src);
        let signatures: Vec<&str> = index.nodes.iter().map(|n| n.signature.as_str()).collect();
        assert_eq!(
            signatures,
            [
                "pub fn f(a: u8) -> u8 needs { S }",
                "fn g() -> u8",
                "pub struct T",
                "layer L(a: u8): S needs { X }",
                "fn op()",
                "priv const C: u8 = 3",
                "service S",
                "fn op() -> u8"
            ]
        );
        assert_eq!(index.nodes[0].doc.as_deref(), Some("Doc."));
    }

    #[test]
    fn type_names_are_told_from_values_and_namespaces() {
        assert!(["Line", "T", "u64", "u8x16", "str", "f32"].iter().all(|s| is_type_name(s)));
        assert!(["line", "std", "MAX_LEN", "utf8", "i", "u", "f"].iter().all(|s| !is_type_name(s)));
    }
}
