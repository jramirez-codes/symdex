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
//! | `using T = a::K<int>;` in a block, or the `typedef` | `T` | `typename a::K`; `typename ` if not a plain type | |
//!
//! The quotes and brackets are what tell a file from a namespace:
//! [`module_files`](Language::module_files) gives files only for the first two.

mod guard;

use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;

use tree_sitter::Node;

use super::common::{cap_signature, line, named_children, node_text, strip_comment_markers};
use super::modules::{join, parent};
use super::{Ancestry, Declared, FileSet, Language, Named, Place};
use crate::model::{Import, Marks, NodeKind};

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

/// A node, the namespaces and classes around it, the last line of the block it is in, and the
/// function around it if that is all on one line, which others may share.
type Around<'t> = (Node<'t>, Rc<str>, Option<u32>, Option<Rc<str>>);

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

    fn prepare<'s>(&self, src: &'s [u8]) -> Cow<'s, [u8]> {
        blank_macros(src, self.id == "cpp")
    }

    fn range_doubt(&self, src: &[u8], range: Range<usize>, name: &str, kind: NodeKind) -> Option<&'static str> {
        guard::doubt(src, range, name, kind == NodeKind::Macro)
    }

    fn set_aside(&self, src: &[u8], prepared: &[u8]) -> Option<Vec<u8>> {
        blanked_defines(src, prepared)
    }

    fn definitions<'t>(&self, def: Node<'t>, name: Node<'t>, kind: NodeKind, src: &[u8], ancestry: &Ancestry<'t>) -> Vec<Declared<'t>> {
        let mut found = match def.kind() {
            "preproc_def" | "preproc_function_def" => {
                if is_include_guard(def, src) {
                    return Vec::new();
                }
                vec![Declared { place: Place::File, ..declared(NodeKind::Macro, node_text(name, src), name.byte_range(), def) }]
            }
            "function_definition" | "declaration" | "field_declaration" => declarators(def, src, ancestry),
            "type_definition" => typedef(def, src, ancestry),
            "struct_specifier" | "union_specifier" | "enum_specifier" | "class_specifier" => tag(def, name, kind, src, ancestry),
            _ => named(def, name, kind, src, ancestry),
        };
        // Where the source has an error, the parser may make up a name of no characters.
        found.retain(|d| !d.name.is_empty());
        found
    }

    fn reference<'t>(&self, name: Node<'t>, _qualifier: Option<Node<'t>>, src: &[u8], ancestry: &Ancestry<'t>) -> Option<Named> {
        let mut node = name;
        let mut object = None;
        loop {
            node = match node.kind() {
                "identifier" | "field_identifier" | "type_identifier" | "operator_name" | "destructor_name" => break,
                "qualified_identifier" | "template_function" | "template_type" | "template_method" => node.child_by_field_name("name")?,
                "field_expression" => {
                    object = node.child_by_field_name("argument");
                    node.child_by_field_name("field")?
                }
                "dependent_name" | "parenthesized_expression" => node.named_child(0)?,
                _ => return None,
            };
        }
        let text = squash(&node_text(node, src));
        let qualifier = match object {
            Some(object) => Some(if object.kind() == "this" { "this" } else { "." }.to_string()),
            None => scopes_around(node, src, ancestry),
        };
        // Of a call `T::f()` too, a template's parameter may be anything.
        let scope = qualifier.as_deref().filter(|_| node.kind() != "type_identifier").and_then(|q| q.split("::").next());
        let is_parameter = |name| is_template_parameter(node, name, src, ancestry);
        if object.is_none() && (qualifier.is_none() && is_parameter(&text) || scope.is_some_and(is_parameter)) {
            return None;
        }
        Some(Named { name: text, name_bytes: node.byte_range(), qualifier })
    }

    fn signature(&self, def: Node<'_>, src: &[u8]) -> String {
        signature(def, src)
    }

    fn doc(&self, def: Node<'_>, src: &[u8]) -> Option<String> {
        doc(def, src)
    }

    fn imports(&self, root: Node<'_>, src: &[u8]) -> Vec<Import> {
        let mut imports = Vec::new();
        let ancestry = Ancestry::new(root, src);
        let mut stack: Vec<Around> = vec![(root, Rc::from(""), None, None)];
        while let Some((node, mut scope, mut block, mut function)) = stack.pop() {
            match node.kind() {
                "preproc_include" | "using_declaration" | "namespace_alias_definition" => {
                    imports.extend(import(node, src, &scope, block.map(|end| (function.as_deref().unwrap_or_default(), end))));
                    continue;
                }
                "namespace_definition" | "class_specifier" | "struct_specifier" | "union_specifier" => {
                    // An anonymous one is no scope of its own.
                    if let Some(name) = node.child_by_field_name("name") {
                        let name = squash(&node_text(name, src));
                        let name = name.split('<').next().unwrap_or_default();
                        if node.kind() == "namespace_definition" {
                            let is_inline = node.children(&mut node.walk()).any(|c| c.kind() == "inline");
                            imports.extend(inline_namespaces(&scope, name, is_inline).into_iter().map(|module| glob(module, node)));
                        }
                        // As the symbols in `a::inline b` are named.
                        let name = name.replace("inline ", "");
                        scope = if scope.is_empty() { Rc::from(name) } else { Rc::from(format!("{scope}::{name}")) };
                    }
                }
                "function_definition" if node.start_position().row == node.end_position().row => {
                    // As `declarators` names it.
                    let declarator = node.child_by_field_name("declarator");
                    function = declarator.and_then(|d| Some((d, unwrap_declarator(d)?))).map(|(whole, d)| {
                        let name = split_name(d.name, src).name;
                        let is_test = node.child_by_field_name("type").is_none() && is_macro(name.as_bytes());
                        let name = if is_test { with_arguments(whole, src) } else { name };
                        Rc::from(name.replace(['@', '#'], ""))
                    });
                }
                "function_definition" => function = None,
                "compound_statement" => block = Some(node.end_position().row as u32 + 1),
                "alias_declaration" | "type_definition" => {
                    let place = block.map(|end| format!("{}#{end}", function.as_deref().unwrap_or_default()));
                    imports.extend(place.map(|place| local_aliases(node, src, &place, &ancestry)).unwrap_or_default());
                }
                _ => {}
            }
            stack.extend(named_children(node).into_iter().rev().map(|child| (child, scope.clone(), block, function.clone())));
        }
        imports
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

/// How many scopes a name is written with (see [`Marks::written`]).
fn written_scopes(receiver: Option<&str>) -> u8 {
    receiver.map_or(0, |r| r.split("::").count().try_into().unwrap_or(u8::MAX))
}

/// A symbol with no receiver or marks of its own, which nothing is named under.
fn declared<'t>(kind: NodeKind, name: String, name_bytes: Range<usize>, node: Node<'t>) -> Declared<'t> {
    Declared {
        kind,
        name,
        name_bytes,
        node,
        receiver: None,
        marks: Marks::default(),
        is_scope: false,
        place: Place::Nested,
        on_namespace: false,
        own: None,
    }
}

/// `extern "C" int f(void);`, as opposed to a block of declarations.
fn is_braceless_linkage(node: Node<'_>) -> bool {
    node.kind() == "linkage_specification" && node.child_by_field_name("body").is_some_and(|b| b.kind() != "declaration_list")
}

/// The whole definition: `template <...>` lines, `friend` and a braceless `extern "C"` are part
/// of it.
fn outermost<'t>(mut node: Node<'t>, ancestry: &Ancestry<'t>) -> Node<'t> {
    while let Some(p) =
        ancestry.parent(node).filter(|&p| matches!(p.kind(), "template_declaration" | "friend_declaration") || is_braceless_linkage(p))
    {
        node = p;
    }
    node
}

/// The class, struct or union `node` is directly a member of.
fn enclosing_class<'t>(node: Node<'t>, ancestry: &Ancestry<'t>) -> Option<Node<'t>> {
    let outer = ancestry.ancestors(node).find(|a| a.kind() != "template_declaration" && !a.kind().starts_with("preproc_"))?;
    (outer.kind() == "field_declaration_list").then(|| ancestry.parent(outer))?
}

/// Whitespace collapsed, and removed where no two words need it: `operator <` is `operator<`.
fn squash(text: &str) -> String {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::new();
    for part in text.split_whitespace() {
        if out.chars().next_back().is_some_and(word) && part.chars().next().is_some_and(word) {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

/// One segment of a scope, without its template arguments.
fn segment(node: Node<'_>, src: &[u8]) -> String {
    let node = match node.kind() {
        "template_type" | "template_function" | "template_method" => node.child_by_field_name("name").unwrap_or(node),
        _ => node,
    };
    squash(&node_text(node, src))
}

/// A declared name, taken apart: `Foo` and `get` of `Foo<T>::get`.
struct Name {
    receiver: Option<String>,
    name: String,
    bytes: Range<usize>,
}

fn split_name(mut node: Node<'_>, src: &[u8]) -> Name {
    let mut scopes = Vec::new();
    while node.kind() == "qualified_identifier" {
        let Some(name) = node.child_by_field_name("name") else { break };
        scopes.extend(node.child_by_field_name("scope").map(|s| segment(s, src)));
        node = name;
    }
    let receiver = (!scopes.is_empty()).then(|| scopes.join("::"));
    if node.kind() == "operator_cast" {
        // The node runs on through `() const`: the name ends where the parameters start.
        let mut inner = node.child_by_field_name("declarator");
        while let Some(d) = inner.filter(|d| d.child_by_field_name("parameters").is_none()) {
            inner = d.child_by_field_name("declarator").or_else(|| d.named_child(0));
        }
        let end = inner.and_then(|d| d.child_by_field_name("parameters")).map_or(node.end_byte(), |p| p.start_byte());
        let text = String::from_utf8_lossy(&src[node.start_byte()..end]);
        let name = squash(&text);
        let bytes = node.start_byte()..node.start_byte() + text.trim_end().len();
        return Name { receiver, name, bytes };
    }
    if matches!(node.kind(), "template_type" | "template_function" | "template_method") {
        node = node.child_by_field_name("name").unwrap_or(node);
    }
    Name { receiver, name: squash(&node_text(node, src)), bytes: node.byte_range() }
}

/// What a declarator declares.
struct Declarator<'t> {
    name: Node<'t>,
    /// The innermost function declarator declares the name itself: `int (*fp)(int)` is a
    /// pointer, `int (*get(void))(int)` a function.
    function: bool,
    /// The pointer or reference nearest the name, which is what a `const` of the variable
    /// itself would be written on.
    indirection: Option<Node<'t>>,
}

fn unwrap_declarator(mut node: Node<'_>) -> Option<Declarator<'_>> {
    let (mut function, mut indirection) = (false, None);
    loop {
        node = match node.kind() {
            "identifier"
            | "field_identifier"
            | "type_identifier"
            | "primitive_type"
            | "qualified_identifier"
            | "destructor_name"
            | "operator_name"
            | "template_function" => break,
            "operator_cast" => {
                function = true;
                break;
            }
            "function_declarator" => {
                function = true;
                node.child_by_field_name("declarator")?
            }
            "pointer_declarator" => {
                (function, indirection) = (false, Some(node));
                node.child_by_field_name("declarator")?
            }
            "reference_declarator" => {
                (function, indirection) = (false, Some(node));
                named_children(node).into_iter().rfind(|c| c.kind() != "comment")?
            }
            "array_declarator" => {
                function = false;
                node.child_by_field_name("declarator")?
            }
            "init_declarator" => node.child_by_field_name("declarator")?,
            "parenthesized_declarator" => named_children(node).into_iter().rfind(|c| c.kind() != "comment")?,
            "attributed_declarator" => node.named_child(0)?,
            _ => return None,
        };
    }
    // `Foo::operator bool` keeps its conversion inside the qualified name.
    let mut last = node;
    while let Some(name) = last.child_by_field_name("name").filter(|_| last.kind() == "qualified_identifier") {
        last = name;
    }
    function |= last.kind() == "operator_cast";
    Some(Declarator { name: node, function, indirection })
}

fn declarators_of(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.children_by_field_name("declarator", &mut cursor).collect()
}

/// Whether `node` has a qualifier or storage class written `word`.
fn has_word(node: Node<'_>, src: &[u8], words: &[&str]) -> bool {
    named_children(node)
        .into_iter()
        .any(|c| matches!(c.kind(), "type_qualifier" | "storage_class_specifier") && words.contains(&node_text(c, src).as_str()))
}

/// The name of what `TEST(Foo, Bar) { ... }` defines, given its declarator.
fn with_arguments(declarator: Node<'_>, src: &[u8]) -> String {
    node_text(declarator, src).split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect()
}

/// The symbols of a function definition or a (field) declaration.
fn declarators<'t>(def: Node<'t>, src: &[u8], ancestry: &Ancestry<'t>) -> Vec<Declared<'t>> {
    if ancestry.in_function(def) {
        return Vec::new();
    }
    let definition = def.kind() == "function_definition";
    let untyped = def.child_by_field_name("type").is_none();
    // An unnamed struct has members all the same.
    let member_of = enclosing_class(def, ancestry);
    let is_friend = ancestry.parent(def).is_some_and(|p| p.kind() == "friend_declaration");
    let class = member_of.and_then(|c| c.child_by_field_name("name")).map(|n| split_name(n, src).name);
    let node = outermost(def, ancestry);
    let is_static = has_word(def, src, &["static"]);
    let anonymous = ancestry.in_anonymous_namespace(def);
    let mut found = Vec::new();
    for child in declarators_of(def) {
        let Some(d) = unwrap_declarator(child) else { continue };
        if is_friend && matches!(d.name.kind(), "qualified_identifier" | "destructor_name") {
            // `friend void a::f();` can only name what is declared elsewhere, and so can
            // `friend a::A::~A();`, whose scopes the grammar takes for a type.
            continue;
        }
        let Name { mut receiver, mut name, bytes } = split_name(d.name, src);
        let owner = class.as_deref().or_else(|| receiver.as_deref()?.rsplit("::").next());
        let constructor = d.function && owner == Some(name.as_str());
        let special = constructor || name.starts_with('~') || name.starts_with("operator");
        if untyped && !special && is_macro(name.as_bytes()) {
            if !definition {
                continue;
            }
            // `TEST(Foo, Bar) { ... }`: only the arguments tell these apart.
            name = with_arguments(child, src);
            receiver = None;
        }
        let kind = if d.function {
            NodeKind::Function
        } else if member_of.is_some() {
            continue;
        } else {
            let constant = has_word(def, src, &["constexpr"])
                || match d.indirection {
                    Some(p) => p.kind() == "pointer_declarator" && has_word(p, src, &["const"]),
                    None => has_word(def, src, &["const"]),
                };
            if constant { NodeKind::Constant } else { NodeKind::Variable }
        };
        let external = has_word(def, src, &["extern"]) || ancestry.parent(def).is_some_and(is_braceless_linkage);
        let marks = Marks {
            // `Foo::~Foo() = default;` is a definition too.
            declaration: if d.function { !definition && child.kind() != "init_declarator" } else { external && child.kind() != "init_declarator" },
            internal: anonymous || is_static && member_of.is_none(),
            constructor,
            written: written_scopes(receiver.as_deref()),
        };
        let on_namespace = receiver.as_deref().and_then(|r| r.rsplit("::").next()).is_some_and(|r| ancestry.is_namespace(r));
        found.push(Declared {
            kind,
            name,
            name_bytes: bytes,
            node,
            receiver,
            marks,
            is_scope: d.function && definition,
            place: if is_friend { Place::Module } else { Place::Nested },
            on_namespace,
            own: Some(child.byte_range()),
        });
    }
    found
}

/// The symbols of a `typedef`. A body without a name of its own takes the typedef's.
fn typedef<'t>(def: Node<'t>, src: &[u8], ancestry: &Ancestry<'t>) -> Vec<Declared<'t>> {
    let Some(ty) = def.child_by_field_name("type") else { return Vec::new() };
    let tag_kind = match ty.kind() {
        "struct_specifier" => Some(NodeKind::Struct),
        "union_specifier" => Some(NodeKind::Union),
        "enum_specifier" => Some(NodeKind::Enum),
        "class_specifier" => Some(NodeKind::Class),
        _ => None,
    };
    let body = ty.child_by_field_name("body").is_some();
    let tag_name = ty.child_by_field_name("name").map(|n| split_name(n, src).name);
    let local = ancestry.in_function(def);
    let marks = Marks { internal: ancestry.in_anonymous_namespace(def), ..Marks::default() };
    let node = outermost(def, ancestry);
    let mut unnamed = body && tag_name.is_none();
    let mut found = Vec::new();
    for child in declarators_of(def) {
        let Some(d) = unwrap_declarator(child) else { continue };
        let Name { name, bytes, .. } = split_name(d.name, src);
        let plain = child == d.name;
        let mut symbol = declared(NodeKind::TypeAlias, name, bytes, node);
        symbol.marks = marks;
        symbol.own = Some(child.byte_range());
        match tag_kind {
            Some(kind) if unnamed && plain => {
                unnamed = false;
                symbol.kind = kind;
                symbol.is_scope = true;
            }
            _ if local => continue,
            Some(kind) if plain && tag_name.as_deref() == Some(symbol.name.as_str()) => {
                // The body is a symbol by its own capture.
                if body {
                    continue;
                }
                symbol.kind = kind;
                symbol.marks.declaration = true;
            }
            _ => {}
        }
        found.push(symbol);
    }
    found
}

/// A struct, union, enum or class: a symbol where it has a body or is declared on its own,
/// not where the type is merely used.
fn tag<'t>(def: Node<'t>, name: Node<'t>, kind: NodeKind, src: &[u8], ancestry: &Ancestry<'t>) -> Vec<Declared<'t>> {
    let body = def.child_by_field_name("body").is_some();
    if !body {
        let alone = ancestry.ancestors(def).find(|a| a.kind() != "template_declaration").is_some_and(|p| match p.kind() {
            "translation_unit" | "declaration_list" | "field_declaration_list" | "linkage_specification" => true,
            "declaration" | "field_declaration" => p.child_by_field_name("declarator").is_none(),
            // One unreadable line can turn a whole header into an error; `class Foo;` in it
            // still shows by its semicolon.
            "ERROR" => [Some(def), def.parent()].into_iter().flatten().any(|n| n.next_sibling().is_some_and(|s| s.kind() == ";")),
            kind => kind.starts_with("preproc_"),
        });
        if !alone || ancestry.in_function(def) {
            return Vec::new();
        }
    }
    let Name { receiver, name, bytes } = split_name(name, src);
    let mut symbol = declared(kind, name, bytes, outermost(def, ancestry));
    let written = written_scopes(receiver.as_deref());
    symbol.receiver = receiver;
    symbol.marks = Marks { declaration: !body, internal: ancestry.in_anonymous_namespace(def), constructor: false, written };
    symbol.is_scope = true;
    vec![symbol]
}

/// A namespace, alias or concept.
fn named<'t>(def: Node<'t>, name: Node<'t>, kind: NodeKind, src: &[u8], ancestry: &Ancestry<'t>) -> Vec<Declared<'t>> {
    if ancestry.in_function(def) {
        return Vec::new();
    }
    let mut symbol = if name.kind() == "nested_namespace_specifier" {
        // `namespace a::b`: `b`, in `a`. Of `a::inline b::c` all but `a` is a node of its own.
        let mut parts = Vec::new();
        let mut rest = Some(name);
        while let Some(nested) = rest.take() {
            for part in named_children(nested) {
                match part.kind() {
                    "comment" => {}
                    "nested_namespace_specifier" => rest = Some(part),
                    _ => parts.push(part),
                }
            }
        }
        let Some(last) = parts.pop() else { return Vec::new() };
        let mut symbol = declared(kind, node_text(last, src), last.byte_range(), outermost(def, ancestry));
        symbol.receiver = (!parts.is_empty()).then(|| parts.iter().map(|&p| segment(p, src)).collect::<Vec<_>>().join("::"));
        symbol
    } else {
        declared(kind, node_text(name, src), name.byte_range(), outermost(def, ancestry))
    };
    symbol.marks.internal = ancestry.in_anonymous_namespace(def);
    symbol.is_scope = kind == NodeKind::Module;
    vec![symbol]
}

/// Whether `def` is the `#define X` that only says its header was read.
fn is_include_guard(def: Node<'_>, src: &[u8]) -> bool {
    let (Some(block), Some(name)) = (def.parent(), def.child_by_field_name("name")) else { return false };
    let name = node_text(name, src);
    let (header, opens) = match block.kind() {
        "preproc_ifdef" => {
            let header = block.child_by_field_name("name");
            let ifndef = block.child(0).is_some_and(|c| c.kind() == "#ifndef");
            (header, ifndef && header.is_some_and(|h| node_text(h, src) == name))
        }
        "preproc_if" => {
            let header = block.child_by_field_name("condition");
            let opens = header.is_some_and(|h| {
                let mut text = node_text(h, src);
                text.retain(|c| !c.is_whitespace() && c != '(' && c != ')');
                text.strip_prefix("!defined") == Some(name.as_str())
            });
            (header, opens)
        }
        _ => return false,
    };
    if !opens || block.parent().is_none_or(|p| p.kind() != "translation_unit") {
        return false;
    }
    let preceded = std::iter::successors(block.prev_sibling(), |s| s.prev_sibling())
        .all(|s| s.kind() == "comment" || s.kind() == "preproc_call" && node_text(s, src).starts_with("#pragma"));
    let mut items = named_children(block);
    items.retain(|&i| Some(i) != header && i.kind() != "comment");
    preceded && items.first() == Some(&def) && items.len() > 1
}

/// The scopes written before a name: `a::b` of `a::b::g<T>`, `::` of `::f`.
fn scopes_around<'t>(mut node: Node<'t>, src: &[u8], ancestry: &Ancestry<'t>) -> Option<String> {
    let mut scopes = Vec::new();
    let mut global = false;
    while let Some(p) = ancestry.parent(node).filter(|p| p.child_by_field_name("name") == Some(node)) {
        match p.kind() {
            "template_function" | "template_type" | "template_method" => {}
            "qualified_identifier" => match p.child_by_field_name("scope") {
                Some(scope) => scopes.push(segment(scope, src)),
                None => global = true,
            },
            _ => break,
        }
        node = p;
    }
    scopes.reverse();
    let joined = scopes.join("::");
    match (global, scopes.is_empty()) {
        (true, _) => Some(format!("::{joined}")),
        (false, false) => Some(joined),
        (false, true) => None,
    }
}

/// Whether an enclosing `template <...>` takes a parameter called `name`.
fn is_template_parameter<'t>(node: Node<'t>, name: &str, src: &[u8], ancestry: &Ancestry<'t>) -> bool {
    ancestry
        .templates(node)
        .filter_map(|a| a.child_by_field_name("parameters"))
        .any(|list| named_children(list).into_iter().any(|p| parameter_is(p, name, src)))
}

fn parameter_is(parameter: Node<'_>, name: &str, src: &[u8]) -> bool {
    let is = |n: Node<'_>| node_text(n, src) == name;
    match parameter.kind() {
        "type_parameter_declaration" | "variadic_type_parameter_declaration" => named_children(parameter).into_iter().any(is),
        "optional_type_parameter_declaration" => parameter.child_by_field_name("name").is_some_and(is),
        "template_template_parameter_declaration" => {
            named_children(parameter).into_iter().filter(|c| c.kind() != "template_parameter_list").any(|c| parameter_is(c, name, src))
        }
        _ => {
            let mut declarator = parameter.child_by_field_name("declarator");
            if let Some(d) = declarator.filter(|d| d.kind() == "variadic_declarator") {
                declarator = d.named_child(0);
            }
            declarator.and_then(unwrap_declarator).is_some_and(|d| is(d.name))
        }
    }
}

/// The definition inside any `template <...>`, `friend` or braceless `extern "C"` around it.
fn unwrapped(mut node: Node<'_>) -> Node<'_> {
    loop {
        let inner = match node.kind() {
            "template_declaration" | "friend_declaration" => named_children(node).into_iter().rfind(|c| c.kind() != "comment"),
            "linkage_specification" if is_braceless_linkage(node) => node.child_by_field_name("body"),
            _ => None,
        };
        match inner {
            Some(inner) => node = inner,
            None => return node,
        }
    }
}

/// Where the first `{ ... }` in the value `node` opens: a lambda's body, or a list.
fn first_braces(node: Node<'_>) -> Option<usize> {
    let mut stack = vec![node];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "compound_statement" | "initializer_list" | "field_declaration_list") {
            return Some(node.start_byte());
        }
        stack.extend(named_children(node).into_iter().rev());
    }
    None
}

fn signature(def: Node<'_>, src: &[u8]) -> String {
    let inner = unwrapped(def);
    let mut end = def.end_byte();
    let mut cut = None;
    match inner.kind() {
        "preproc_function_def" => end = inner.child_by_field_name("parameters").map_or(end, |p| p.end_byte()),
        // The grammar takes a `//` comment after the value as part of it.
        "preproc_def" => {
            if let Some(value) = inner.child_by_field_name("value") {
                let tokens = lex(&src[value.byte_range()]);
                let comment = tokens.iter().find(|t| matches!(t.what, Lexeme::LineComment | Lexeme::BlockComment));
                end = comment.map_or(value.end_byte(), |c| value.start_byte() + c.start);
            }
        }
        "type_definition" | "declaration" | "field_declaration" => {
            cut = inner.child_by_field_name("type").and_then(|t| t.child_by_field_name("body")).map(|b| b.byte_range());
            // A table's contents are its body.
            let list = declarators_of(inner).into_iter().find_map(|d| {
                let value = d.child_by_field_name("value")?;
                if value.kind() != "initializer_list" {
                    return first_braces(value);
                }
                let mut cursor = d.walk();
                let equals = d.children(&mut cursor).find(|c| c.kind() == "=");
                Some(equals.unwrap_or(value).start_byte())
            });
            end = list.unwrap_or(end);
        }
        _ => {
            // `Foo() try : a(1) { ... } catch ...` has no body field.
            let body = inner.child_by_field_name("body").or_else(|| named_children(inner).into_iter().find(|c| c.kind() == "try_statement"));
            if let Some(body) = body {
                let initializers = named_children(inner).into_iter().find(|c| c.kind() == "field_initializer_list");
                end = initializers.unwrap_or(body).start_byte();
            }
        }
    }
    let text = |range: Range<usize>| String::from_utf8_lossy(src.get(range).unwrap_or_default()).into_owned();
    let whole = match cut {
        Some(body) if body.end <= end => format!("{} {}", text(def.start_byte()..body.start), text(body.end..end)),
        _ => text(def.start_byte()..end),
    };
    let mut sig = whole.split_whitespace().collect::<Vec<_>>().join(" ");
    sig.truncate(sig.trim_end_matches(['{', ';', ' ']).len());
    cap_signature(&mut sig);
    sig
}

/// [`super::common::comments_above`], leaving out the comments that trail other code: C
/// puts as many after a declaration as before one.
fn comments_of(def: Node<'_>, src: &[u8]) -> Option<String> {
    let last_row = |n: Node<'_>| {
        let (start, end) = (n.start_position(), n.end_position());
        if end.column == 0 && end.row > start.row { end.row - 1 } else { end.row }
    };
    let mut parts = Vec::new();
    let mut next_start = def.start_byte();
    let mut sibling = def.prev_sibling();
    while let Some(node) = sibling {
        if node.kind() == "comment" {
            let trailing = node.prev_sibling().is_some_and(|p| p.kind() != "comment" && last_row(p) == node.start_position().row);
            // Asked of the source, where a macro `prepare` blanked still fills its line.
            let between = src.get(node.end_byte()..next_start).unwrap_or_default();
            let mut lines = between.split(|&b| b == b'\n').skip(1).collect::<Vec<_>>();
            lines.pop();
            if trailing || lines.iter().any(|l| l.trim_ascii().is_empty()) {
                break;
            }
            let text = node_text(node, src);
            if !["///<", "//!<", "/**<", "/*!<"].iter().any(|m| text.starts_with(m)) {
                let text = match text.strip_prefix("/*!") {
                    Some(rest) => format!("/**{rest}"),
                    None => text,
                };
                parts.push(strip_comment_markers(&text));
            }
        } else if !node.kind().contains("attribute") {
            break;
        }
        next_start = node.start_byte();
        sibling = node.prev_sibling();
    }
    parts.reverse();
    let doc = parts.join("\n").trim().to_string();
    (!doc.is_empty()).then_some(doc)
}

fn doc(def: Node<'_>, src: &[u8]) -> Option<String> {
    comments_of(def, src).or_else(|| {
        let p = def.parent()?;
        let wraps = matches!(p.kind(), "template_declaration" | "declaration" | "field_declaration" | "type_definition") || is_braceless_linkage(p);
        wraps.then(|| doc(p, src))?
    })
}

/// The aliases of types that `node` declares in the block `place`, where they are no symbols. Each is
/// the import of `typename ` and the type's path: none after it if that is not known, as of a pointer
/// or a template's parameter.
fn local_aliases<'t>(node: Node<'t>, src: &[u8], place: &str, ancestry: &Ancestry<'t>) -> Vec<Import> {
    let Some(described) = node.child_by_field_name("type") else { return Vec::new() };
    let target = described.child_by_field_name("type").filter(|_| described.kind() == "type_descriptor").unwrap_or(described);
    // `typedef struct K T;`
    let named = target.child_by_field_name("name").filter(|_| target.kind().ends_with("_specifier") && target.child_by_field_name("body").is_none());
    let target = named.unwrap_or(target);
    let is_path = matches!(target.kind(), "type_identifier" | "qualified_identifier" | "template_type");
    let path = (is_path && described.child_by_field_name("declarator").is_none()).then(|| {
        let Name { receiver, name, .. } = split_name(target, src);
        let global = if node_text(target, src).starts_with("::") { "::" } else { "" };
        format!("{global}{}", receiver.map_or(name.clone(), |scope| format!("{scope}::{name}")))
    });
    let path = path.filter(|p| !is_template_parameter(target, p.split("::").next().unwrap_or_default(), src, ancestry)).unwrap_or_default();
    let field = if node.kind() == "alias_declaration" { "name" } else { "declarator" };
    let mut cursor = node.walk();
    let names = node.children_by_field_name(field, &mut cursor).filter_map(|mut name| {
        let is_plain = name.kind() == "type_identifier";
        while name.kind() != "type_identifier" {
            name = name.child_by_field_name("declarator").or_else(|| name.named_child(0))?;
        }
        let module = format!("typename {}@{place}", if is_plain { &path } else { "" });
        Some(Import { local: node_text(name, src), module, symbol: None, line: line(node) })
    });
    names.collect()
}

/// The import of all of `module` that `node` is.
fn glob(module: String, node: Node<'_>) -> Import {
    Import { local: Import::GLOB.to_string(), module, symbol: None, line: line(node) }
}

/// The inline namespaces among those that `namespace name` opens in `scope`, each as the module of
/// a `using namespace` in the one around it, which has all that an inline one has. `name` may be
/// `a::inline b`; the first is inline if `is_inline`.
fn inline_namespaces(scope: &str, name: &str, is_inline: bool) -> Vec<String> {
    let mut outer = scope.to_string();
    let mut modules = Vec::new();
    for (i, segment) in name.split("::").enumerate() {
        let (segment, inline) = segment.strip_prefix("inline ").map_or((segment, i == 0 && is_inline), |name| (name, true));
        if inline {
            modules.push(if outer.is_empty() { segment.to_string() } else { format!("{segment}@{outer}") });
        }
        outer = if outer.is_empty() { segment.to_string() } else { format!("{outer}::{segment}") };
    }
    modules
}

/// The import an `#include` or `using` line makes, as the table at the top of this file says.
fn import(node: Node<'_>, src: &[u8], scope: &str, block: Option<(&str, u32)>) -> Vec<Import> {
    // Where a `using` or alias holds, written after its module (see `resolve::c`).
    let placed = |module: String| match block {
        Some((function, end)) => format!("{module}@{function}#{end}"),
        None if scope.is_empty() => module,
        None => format!("{module}@{scope}"),
    };
    let glob = |module: String| glob(module, node);
    let mut cursor = node.walk();
    let words: Vec<&str> = node.children(&mut cursor).map(|c| c.kind()).collect();
    match node.kind() {
        "preproc_include" => {
            let path = node.child_by_field_name("path").filter(|p| matches!(p.kind(), "string_literal" | "system_lib_string"));
            path.map(|path| glob(node_text(path, src).replace('\\', "/"))).into_iter().collect()
        }
        "namespace_alias_definition" => {
            let Some(name) = node.child_by_field_name("name") else { return Vec::new() };
            let target = named_children(node).into_iter().rfind(|&c| c != name && c.kind() != "comment");
            let alias =
                |target| Import { local: node_text(name, src), module: placed(squash(&node_text(target, src))), symbol: None, line: line(node) };
            target.map(alias).into_iter().collect()
        }
        _ if words.contains(&"enum") => Vec::new(),
        _ => {
            let target = named_children(node).into_iter().find(|c| matches!(c.kind(), "identifier" | "qualified_identifier"));
            let Some(target) = target else { return Vec::new() };
            if words.contains(&"namespace") {
                return vec![glob(placed(squash(&node_text(target, src))))];
            }
            // The grammar knows neither `using typename B::T;` nor `using a::f, a::g;`.
            let names = if target.has_error() || node_text(target, src).starts_with("typename") {
                using_names(&node_text(node, src))
            } else {
                let Name { receiver, name, .. } = split_name(target, src);
                receiver.map(|module| (module, name)).into_iter().collect()
            };
            names
                .into_iter()
                .map(|(module, name)| Import { local: name.clone(), module: placed(module), symbol: Some(name), line: line(node) })
                .collect()
        }
    }
}

/// What the using-declaration `text` declares: what each name is qualified with, and the name.
fn using_names(text: &str) -> Vec<(String, String)> {
    let mut names = Vec::new();
    // The segments of a name so far, without template arguments.
    let mut path = vec![String::new()];
    let mut depth = 0;
    let text = text.trim_start().strip_prefix("using").unwrap_or(text);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '<' | '(' => depth += 1,
            '>' | ')' => depth -= 1,
            _ if depth > 0 => {}
            ':' => {
                chars.next_if_eq(&':');
                path.push(String::new());
            }
            ',' | ';' => names.push(std::mem::replace(&mut path, vec![String::new()])),
            _ => path.last_mut().expect("never empty").push(c),
        }
    }
    let clean = |segment: &String| {
        let segment = squash(segment.trim_end().trim_end_matches('.'));
        // Of `typename ::a::b` the first is empty.
        segment.strip_prefix("typename").filter(|rest| rest.is_empty() || rest.starts_with(' ')).unwrap_or(&segment).trim().to_string()
    };
    let split = |path: Vec<String>| {
        let (name, module) = path.split_last()?;
        let name = clean(name);
        let is_name = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
        (is_name && !module.is_empty()).then(|| (module.iter().map(clean).collect::<Vec<_>>().join("::"), name))
    };
    names.into_iter().filter_map(split).collect()
}

/// `_*[A-Z][A-Z0-9_]*`, two characters or more: how macros are spelled by convention.
fn is_macro(word: &[u8]) -> bool {
    word.len() >= 2
        && word.iter().find(|&&b| b != b'_').is_some_and(u8::is_ascii_uppercase)
        && word.iter().all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

#[derive(Clone, Copy, PartialEq)]
enum Lexeme {
    Word,
    Punct,
    Literal,
    LineComment,
    BlockComment,
    /// A whole preprocessor line, with its continuations.
    Directive,
}

#[derive(Clone, Copy)]
struct Token {
    what: Lexeme,
    start: usize,
    end: usize,
    line: usize,
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii()
}

#[cfg(test)]
thread_local! {
    /// The steps the lexer has taken on this thread.
    static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The end of the comment starting at `at`, if one does.
fn comment_end(src: &[u8], at: usize) -> Option<(usize, Lexeme)> {
    #[cfg(test)]
    STEPS.set(STEPS.get() + 1);
    match src.get(at..at + 2)? {
        b"//" => Some((line_end(src, at + 2), Lexeme::LineComment)),
        b"/*" => {
            let end = src[at + 2..].windows(2).position(|w| w == b"*/").map_or(src.len(), |i| at + 2 + i + 2);
            Some((end, Lexeme::BlockComment))
        }
        _ => None,
    }
}

/// Whether the newline at `at` has a `\` before it.
fn is_continued(src: &[u8], at: usize) -> bool {
    let before = &src[..at];
    before.strip_suffix(b"\r").unwrap_or(before).ends_with(b"\\")
}

/// Where the logical line ends: the first newline without a `\` before it.
fn line_end(src: &[u8], mut at: usize) -> usize {
    while at < src.len() && (src[at] != b'\n' || is_continued(src, at)) {
        at += 1;
    }
    at
}

/// The end of the string or character literal opening at `at`; an unclosed one ends with its line.
fn literal_end(src: &[u8], at: usize) -> usize {
    let mut i = at + 1;
    while i < src.len() && src[i] != b'\n' {
        if src[i] == b'\\' {
            i += 1;
        } else if src[i] == src[at] {
            return i + 1;
        }
        i += 1;
    }
    i.min(src.len())
}

/// The end of the raw string whose opening quote is at `at`: `R"tag( ... )tag"`.
fn raw_string_end(src: &[u8], at: usize) -> Option<usize> {
    let tag = src[at + 1..].iter().take(17).position(|&b| b == b'(')?;
    let close = [b")", &src[at + 1..at + 1 + tag], b"\""].concat();
    let from = at + tag + 2;
    Some(src[from..].windows(close.len()).position(|w| w == close).map_or(src.len(), |i| from + i + close.len()))
}

fn directive_end(src: &[u8], mut at: usize) -> usize {
    while at < src.len() {
        if let Some((end, _)) = comment_end(src, at) {
            at = end;
            continue;
        }
        match src[at] {
            b'"' | b'\'' => at = literal_end(src, at),
            b'\n' if !is_continued(src, at) => break,
            _ => at += 1,
        }
    }
    at
}

/// Just enough of a lexer to tell code from what only looks like it.
fn lex(src: &[u8]) -> Vec<Token> {
    let mut tokens = Vec::new();
    let (mut at, mut line, mut blank_line) = (0, 0, true);
    while at < src.len() {
        let b = src[at];
        if b.is_ascii_whitespace() || b == b'\\' {
            if b == b'\n' {
                (line, blank_line) = (line + 1, true);
            }
            at += 1;
            continue;
        }
        let (end, what) = if let Some(comment) = comment_end(src, at) {
            comment
        } else if b == b'#' && blank_line {
            (directive_end(src, at), Lexeme::Directive)
        } else if b == b'"' || b == b'\'' {
            (literal_end(src, at), Lexeme::Literal)
        } else if is_word_byte(b) {
            // A number's `'` separates digits, it opens nothing.
            let number = b.is_ascii_digit();
            let part = |i: usize| {
                src.get(i)
                    .is_some_and(|&c| is_word_byte(c) || number && (c == b'.' || c == b'\'' && src.get(i + 1).is_some_and(|&d| is_word_byte(d))))
            };
            let end = (at + 1..).find(|&i| !part(i)).unwrap_or(src.len());
            let raw = matches!(&src[at..end], b"R" | b"u8R" | b"uR" | b"UR" | b"LR") && src.get(end) == Some(&b'"');
            match raw.then(|| raw_string_end(src, end)).flatten() {
                Some(end) => (end, Lexeme::Literal),
                None => (end, Lexeme::Word),
            }
        } else {
            (at + 1, Lexeme::Punct)
        };
        tokens.push(Token { what, start: at, end, line });
        line += src[at..end].iter().filter(|&&b| b == b'\n').count();
        if !matches!(what, Lexeme::LineComment | Lexeme::BlockComment) {
            blank_line = false;
        }
        at = end;
    }
    tokens
}

#[cfg(test)]
thread_local! {
    /// How often this thread looked at a token: what reading macros costs.
    static LOOKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The code of a file: its tokens without comments and preprocessor lines.
struct Code<'s> {
    src: &'s [u8],
    cpp: bool,
    tokens: Vec<Token>,
    /// For each `(`, the index of its `)`, and for each `)` of its `(`.
    partner: Vec<Option<usize>>,
    /// What each token is directly inside.
    scope: Vec<Scope>,
    /// Whether a preprocessor line comes between each token and the one before.
    after_directive: Vec<bool>,
    /// The `}` of each `{`.
    closing: Vec<Option<usize>>,
    /// The words that the file itself declares as types, or for `__name` writes like one.
    types: HashSet<&'s [u8]>,
    /// What stands where the grammar can't read it: what a C file holds for C++ alone, which is in
    /// none of the above, and the `#define` and `#undef` lines between an initializer's braces.
    foreign: Vec<Range<usize>>,
    /// The `#if`, `#else`, `#elif` and `#endif` lines, in order.
    branches: Vec<Branch>,
}

/// A line that starts or ends what the preprocessor may leave out.
struct Branch {
    /// The token it comes before.
    at: usize,
    line: Range<usize>,
    opens: bool,
    closes: bool,
}

/// What the braces around a token make of it, as far as their heads tell.
#[derive(Clone, Copy)]
struct Scope {
    /// The file, a namespace or a type, where no statement can stand.
    declarations: bool,
    /// The file, a namespace or an `extern "C"` block, and not a type.
    outside: bool,
    /// The token naming the class, struct or union around.
    class: Option<usize>,
}

/// Words that say something about a declaration without being its type.
fn is_qualifier(word: &[u8]) -> bool {
    matches!(
        word,
        b"const"
            | b"volatile"
            | b"static"
            | b"extern"
            | b"inline"
            | b"virtual"
            | b"constexpr"
            | b"explicit"
            | b"friend"
            | b"mutable"
            | b"register"
            | b"restrict"
            | b"typedef"
            | b"__inline"
            | b"__inline__"
            | b"__forceinline"
            | b"__restrict"
            | b"__restrict__"
            | b"__extension__"
            | b"__unaligned"
            | b"_Noreturn"
            | b"_Atomic"
            | b"_Thread_local"
            | b"thread_local"
            | b"__thread"
            | b"consteval"
            | b"constinit"
            | b"__cdecl"
            | b"__stdcall"
            | b"__fastcall"
            | b"__thiscall"
            | b"__vectorcall"
            | b"__clrcall"
    )
}

/// A preprocessor line without its `#`, and its first word.
fn directive_line(src: &[u8], token: Token) -> (&[u8], &[u8]) {
    let line = src[token.start + 1..token.end].trim_ascii_start();
    (line, &line[..line.iter().position(|&b| !is_word_byte(b)).unwrap_or(line.len())])
}

/// The comments a `#define` goes on after, `#define A(x) f(x); /* why */ \`: the grammar ends the
/// macro at the first of them, and takes the lines left of it for code.
fn comments_in_define(src: &[u8], token: Token) -> Vec<Range<usize>> {
    let text = &src[token.start..token.end];
    if directive_line(src, token).1 != b"define" || !text.windows(2).any(|two| two == b"/*") {
        return Vec::new();
    }
    // Without its `#`, or it would be one token.
    let comments = lex(&text[1..]).into_iter().filter(|t| matches!(t.what, Lexeme::BlockComment));
    let whole = comments.map(|t| token.start + 1 + t.start..token.start + 1 + t.end);
    let goes_on = |range: &Range<usize>| {
        let rest = &src[range.end..token.end];
        let line = rest.split(|&b| b == b'\n').next().unwrap_or(rest);
        !src[range.clone()].contains(&b'\n') && !line.trim_ascii().is_empty() && !line.trim_ascii().starts_with(b"//")
    };
    whole.filter(goes_on).collect()
}

/// Where the `#if`s start whose branch nothing ends: neither an `#endif` nor an `#else`.
fn unclosed_branches(src: &[u8], all: &[Token]) -> HashSet<usize> {
    let mut open = Vec::new();
    for &t in all.iter().filter(|t| t.what == Lexeme::Directive) {
        match directive_line(src, t).1 {
            b"if" | b"ifdef" | b"ifndef" => open.push((t.start, false)),
            b"else" | b"elif" | b"elifdef" | b"elifndef" => {
                if let Some(last) = open.last_mut() {
                    last.1 = true;
                }
            }
            b"endif" => {
                open.pop();
            }
            _ => {}
        }
    }
    open.into_iter().filter(|&(_, ends)| !ends).map(|(start, _)| start).collect()
}

/// Whether a directive, without its `#`, opens a branch that only a C++ compiler reads.
fn is_for_cpp(directive: &[u8]) -> bool {
    let text: Vec<u8> = directive.iter().copied().filter(|b| !b.is_ascii_whitespace() && !matches!(b, b'(' | b')')).collect();
    let rest = text.strip_prefix(b"ifdef__cplusplus").or_else(|| text.strip_prefix(b"ifdefined__cplusplus"));
    // Of `defined(__cplusplus) == 0` and the like only more conditions are read.
    let ends = |rest: &[u8]| rest.is_empty() || [b"&&".as_slice(), b"//", b"/*"].iter().any(|next| rest.starts_with(next));
    rest.is_some_and(|rest| ends(rest) && !rest.contains(&b'|') && !rest.contains(&b'?'))
}

/// Whether a word that isn't spelled like a macro reads as an annotation: `__init`, and not
/// `__m128i`, `__u32` or `__off_t`, which are types.
fn is_annotation(word: &[u8]) -> bool {
    let type_like = [b"_t".as_slice(), b"_type", b"_ptr", b"_pointer", b"_iterator"].iter().any(|end| word.ends_with(end));
    word.starts_with(b"__") && !type_like && !word.starts_with(b"__builtin") && !word.iter().any(u8::is_ascii_digit)
}

/// Whether a word can't be an annotation beside a type: `int`, `u32`, `_Bool`, `SDValue`, `crc_t`.
fn is_known_type(word: &[u8]) -> bool {
    let numbered = word.iter().any(u8::is_ascii_digit);
    let reserved = word.first() == Some(&b'_') && word.get(1).is_some_and(u8::is_ascii_uppercase);
    is_type_like(word) || numbered || reserved || matches!(word, b"auto" | b"typename" | b"uint" | b"ulong" | b"ushort" | b"uchar")
}

fn is_tag_key(word: &[u8]) -> bool {
    matches!(word, b"struct" | b"union" | b"enum" | b"class")
}

/// Words that may follow a parameter list and are the language's own.
fn follows_parameters(word: &[u8]) -> bool {
    matches!(
        word,
        b"const"
            | b"volatile"
            | b"override"
            | b"final"
            | b"noexcept"
            | b"throw"
            | b"try"
            | b"requires"
            | b"mutable"
            | b"asm"
            | b"__asm"
            | b"__asm__"
            | b"__attribute"
            | b"__attribute__"
            | b"__declspec"
    )
}

/// Whether a word is a type by its spelling: `int`, `size_t`, `SDValue`, and not `mu_` or `MU`.
fn is_type_like(word: &[u8]) -> bool {
    is_builtin_type(word) || word.ends_with(b"_t") || word.first().is_some_and(u8::is_ascii_uppercase) && word.iter().any(u8::is_ascii_lowercase)
}

/// A plain name in place of a word that is a keyword, or means something, in C++ only; each has its
/// own, so that two are the same name only where they were. C23 has `constexpr`, `bool` and the like.
fn plain_in_c(word: &[u8]) -> Option<&'static [u8]> {
    Some(match word {
        b"template" => b"template_",
        b"class" => b"class_",
        b"namespace" => b"namespace_",
        b"typename" => b"typename_",
        b"using" => b"using_",
        b"operator" => b"operator_",
        b"new" => b"new_",
        b"delete" => b"delete_",
        b"friend" => b"friend_",
        b"virtual" => b"virtual_",
        b"public" => b"public_",
        b"private" => b"private_",
        b"protected" => b"protected_",
        b"explicit" => b"explicit_",
        b"concept" => b"concept_",
        b"requires" => b"requires_",
        b"this" => b"this_",
        b"try" => b"try_",
        b"catch" => b"catch_",
        b"throw" => b"throw_",
        b"mutable" => b"mutable_",
        b"export" => b"export_",
        b"final" => b"final_",
        b"override" => b"override_",
        b"noexcept" => b"noexcept_",
        b"decltype" => b"decltype_",
        b"typeid" => b"typeid_",
        b"consteval" => b"consteval_",
        b"constinit" => b"constinit_",
        b"co_return" => b"co_return_",
        b"co_await" => b"co_await_",
        b"co_yield" => b"co_yield_",
        _ => return None,
    })
}

/// Words a `(` may follow that do not name a function.
fn is_operator_word(word: &[u8]) -> bool {
    matches!(
        word,
        b"if"
            | b"for"
            | b"while"
            | b"switch"
            | b"return"
            | b"sizeof"
            | b"catch"
            | b"decltype"
            | b"noexcept"
            | b"throw"
            | b"alignas"
            | b"alignof"
            | b"asm"
            | b"__asm__"
            | b"__attribute__"
            | b"__declspec"
            | b"static_assert"
            | b"defined"
    )
}

fn is_builtin_type(word: &[u8]) -> bool {
    matches!(word, b"void" | b"char" | b"short" | b"int" | b"long" | b"float" | b"double" | b"bool" | b"unsigned" | b"signed" | b"size_t")
}

const MAX_HEAD_TOKENS: usize = 64;
/// The same for what is between the `<` and the `>` of `template <...>`.
const MAX_HEADER_TOKENS: usize = 512;

/// How many macro calls in a row without a `;` the C++ grammar is left to read.
const MAX_OPEN_CALLS: usize = 8;

impl<'s> Code<'s> {
    fn new(src: &'s [u8], all: &[Token], cpp: bool) -> Self {
        let mut tokens = Vec::new();
        let mut after_directive = Vec::new();
        let mut directive = false;
        let mut branches = Vec::new();
        let mut foreign = Vec::new();
        let mut defines = Vec::new();
        // How many `#if`s are open inside an `#ifdef __cplusplus` of a C file, itself included.
        let mut skipped = 0;
        let unclosed = if cpp { HashSet::new() } else { unclosed_branches(src, all) };
        for &t in all {
            match t.what {
                Lexeme::Word | Lexeme::Punct | Lexeme::Literal if skipped > 0 => foreign.push(t.start..t.end),
                Lexeme::Word | Lexeme::Punct | Lexeme::Literal => {
                    tokens.push(t);
                    after_directive.push(directive);
                    directive = false;
                }
                Lexeme::Directive => {
                    directive = true;
                    let (line, word) = directive_line(src, t);
                    if matches!(word, b"define" | b"undef") {
                        defines.push((tokens.len(), t.start..t.end));
                    }
                    if matches!(word, b"if" | b"ifdef" | b"ifndef" | b"else" | b"elif" | b"elifdef" | b"elifndef" | b"endif") {
                        branches.push(Branch { at: tokens.len(), line: t.start..t.end, opens: word[0] == b'i', closes: word == b"endif" });
                        skipped = match skipped {
                            0 => usize::from(!cpp && is_for_cpp(line) && !unclosed.contains(&t.start)),
                            1 if word[0] == b'e' => 0,
                            _ if word[0] == b'i' => skipped + 1,
                            _ => skipped - usize::from(word == b"endif"),
                        };
                    }
                }
                Lexeme::LineComment | Lexeme::BlockComment => {}
            }
        }
        let mut code = Code {
            src,
            cpp,
            partner: vec![None; tokens.len()],
            scope: Vec::new(),
            after_directive,
            closing: vec![None; tokens.len()],
            types: HashSet::new(),
            foreign,
            tokens,
            branches,
        };
        code.foreign.extend(code.in_initializers(defines));
        let (mut open, mut braces) = (Vec::new(), Vec::new());
        for i in 0..code.tokens.len() {
            match code.text(i) {
                b"{" => braces.push(i),
                b"}" => {
                    if let Some(o) = braces.pop() {
                        code.closing[o] = Some(i);
                    }
                }
                b"(" => open.push(i),
                b")" => {
                    if let Some(o) = open.pop() {
                        (code.partner[o], code.partner[i]) = (Some(i), Some(o));
                    }
                }
                _ => {}
            }
        }
        code.join_specifiers();
        code.types = code.declared_types();
        let file = Scope { declarations: true, outside: true, class: None };
        let mut around = vec![file];
        // Where the head of the next `{` starts.
        let mut head = 0;
        // What was open at each `#if` not yet closed.
        let mut saved: Vec<Vec<Scope>> = Vec::new();
        let mut branches = code.branches.iter().peekable();
        for i in 0..code.tokens.len() {
            while let Some(branch) = branches.next_if(|b| b.at <= i) {
                if branch.opens {
                    saved.push(around.clone());
                } else if branch.closes {
                    saved.pop();
                } else if let Some(before) = saved.last() {
                    around.clone_from(before);
                }
                head = i;
            }
            let here = around.last().copied().unwrap_or(file);
            code.scope.push(here);
            match code.text(i) {
                b"{" => around.push(code.opened(head, i)),
                b"}" if around.len() > 1 => {
                    around.pop();
                }
                b";" => {}
                _ => continue,
            }
            head = i + 1;
        }
        code
    }

    /// Which of the lines, each with the token it comes before, are in `= { ... }`.
    fn in_initializers(&self, lines: Vec<(usize, Range<usize>)>) -> Vec<Range<usize>> {
        let mut depth = 0u32;
        let mut lines = lines.into_iter().peekable();
        let mut found = Vec::new();
        for i in 0..self.tokens.len() {
            while let Some((_, line)) = lines.next_if(|line| line.0 <= i) {
                found.extend((depth > 0).then_some(line));
            }
            match self.text(i) {
                b"{" if depth > 0 || i > 0 && self.text(i - 1) == b"=" => depth += 1,
                b"}" => depth = depth.saturating_sub(1),
                // None is in an initializer: braces that `#if` leaves open end here.
                b";" => depth = 0,
                _ => {}
            }
        }
        found
    }

    /// The words that are types by what the file says: `struct x`, `typedef ... x;`, `using x =`,
    /// `typename x`. And `__x` in `(__x *` or `__x<`, which no annotation is.
    fn declared_types(&self) -> HashSet<&'s [u8]> {
        let mut found = HashSet::new();
        // The braces and parentheses open, and how many there were at a `typedef`.
        let (mut depth, mut typedef) = (0u32, None);
        for i in 0..self.tokens.len() {
            match self.text(i) {
                b"{" | b"(" => depth += 1,
                b"}" | b")" => depth = depth.saturating_sub(1),
                b"typedef" => typedef = Some(depth),
                b";" | b"," if typedef == Some(depth) => {
                    if self.is_word(i - 1) {
                        found.insert(self.text(i - 1));
                    }
                    typedef = typedef.filter(|_| self.text(i) == b",");
                }
                b"using" if self.text(i + 2) == b"=" => {
                    found.insert(self.text(i + 1));
                }
                b"struct" | b"union" | b"enum" | b"class" | b"typename" if self.is_word(i + 1) => {
                    // `class EXPORT Cache;`, `class EXPORT ALIGNED Cache`, `class EXPORT Cache<int>`. `struct RECT r;` has a type.
                    let word = self.text(i + 1);
                    let two = is_macro(word) && self.is_word(i + 2) && !is_qualifier(self.text(i + 2));
                    let forward = self.text(i + 3) == b";" && (self.text(i) == b"class" || is_export(word));
                    // `class EXPORT [[nodiscard]] Cache {`
                    let attribute = matches!(self.text(i + 2), b"alignas" | b"__attribute__" | b"__declspec")
                        || self.text(i + 2) == b"[" && self.text(i + 3) == b"[";
                    // `struct __packed x {`
                    let annotation = attribute
                        || self.text(i + 2) == b"("
                        || two && self.text(i) != b"typename" && (forward || self.is_word(i + 3) || self.text(i + 3) == b"<")
                        || self.is_word(i + 2) && self.text(i + 2) != b"final" && matches!(self.text(i + 3), b"{" | b":")
                        || self.is_word(i + 2) && is_annotation(self.text(i + 1)) && self.text(i) != b"typename";
                    if !annotation {
                        found.insert(self.text(i + 1));
                    }
                }
                word if word.starts_with(b"__") => {
                    let first = i == 0 || !self.is_word(i - 1) || matches!(self.text(i - 1), b"const" | b"typename");
                    if first && matches!(self.text(i + 1), b"*" | b"&" | b"<") && !is_qualifier(word) && !follows_parameters(word) {
                        found.insert(word);
                    }
                }
                _ => {}
            }
        }
        found
    }

    /// Whether the word at `i`, in a declaration's head, reads as an annotation: `__init`. In
    /// `FOO __node *f(void)` the word before the `*` is the type.
    fn annotates(&self, i: usize) -> bool {
        is_annotation(self.text(i)) && !self.types.contains(self.text(i)) && !matches!(self.text(i + 1), b"*" | b"&" | b"<")
    }

    /// The scope a `{` at `brace` opens, given the tokens from `head` on before it.
    fn opened(&self, head: usize, brace: usize) -> Scope {
        let mut scope = Scope { declarations: false, outside: false, class: None };
        let mut keyed = false;
        let mut i = head;
        while i < brace {
            match self.text(i) {
                b"namespace" | b"extern" => (scope.declarations, scope.outside) = (true, true),
                b"enum" => (scope.declarations, scope.outside) = (true, false),
                b"class" | b"struct" | b"union" => (keyed, scope.declarations, scope.outside) = (true, true, false),
                b":" if keyed && self.text(i + 1) != b":" && self.text(i - 1) != b":" => keyed = false,
                b"final" => keyed = false,
                // A macro's arguments are not a parameter list.
                word if (is_macro(word) || matches!(word, b"alignas" | b"__attribute__" | b"__declspec" | b"decltype"))
                    && self.text(i + 1) == b"(" =>
                {
                    i = self.partner[i + 1].unwrap_or(i);
                }
                b"(" => return Scope { declarations: false, outside: false, class: None },
                _ if keyed && self.is_word(i) => scope.class = Some(i),
                _ => {}
            }
            i += 1;
        }
        scope
    }

    /// The text of token `i`, empty past the end. In a C file a word that only C++ keeps for
    /// itself is given as another one, so that every rule reads it as the name it is there.
    fn text(&self, i: usize) -> &'s [u8] {
        #[cfg(test)]
        LOOKS.with(|looks| looks.set(looks.get() + 1));
        let word = self.tokens.get(i).map_or(b"".as_slice(), |t| &self.src[t.start..t.end]);
        if self.cpp { word } else { plain_in_c(word).unwrap_or(word) }
    }

    fn is_word(&self, i: usize) -> bool {
        self.tokens.get(i).is_some_and(|t| t.what == Lexeme::Word && !self.src[t.start].is_ascii_digit())
    }

    fn starts_line(&self, i: usize) -> bool {
        i == 0 || self.tokens[i - 1].line != self.tokens[i].line
    }

    /// The last token of the macro use starting at `i`: its name, or the `)` of its arguments.
    fn macro_end(&self, i: usize) -> Option<usize> {
        if !is_macro(self.text(i)) {
            None
        } else if self.text(i + 1) == b"(" {
            self.partner[i + 1]
        } else {
            Some(i)
        }
    }

    /// Whether token `i` names the class around it, as a constructor does.
    fn names_class(&self, i: usize) -> bool {
        self.scope.get(i).and_then(|s| s.class).is_some_and(|c| self.text(c) == self.text(i))
    }

    /// Whether the name at `i`, written `X::X` or like the class around, is a constructor's.
    fn is_constructor(&self, i: usize) -> bool {
        self.names_class(i) || self.scope_before(i).is_some_and(|scope| self.text(scope) == self.text(i))
    }

    fn after_scope(&self, i: usize) -> bool {
        i >= 2 && self.text(i - 1) == b":" && self.text(i - 2) == b":"
    }

    /// The word before the `::` in front of token `i`: `Foo` for both `Foo::bar` and `Foo<T>::bar`.
    fn scope_before(&self, i: usize) -> Option<usize> {
        let mut at = i.checked_sub(3).filter(|_| self.after_scope(i))?;
        if self.text(at) == b">" {
            let open = (at.saturating_sub(MAX_HEAD_TOKENS)..at).rev().find(|&j| self.text(j) == b"<" && self.angle_end(j) == Some(at))?;
            at = open.checked_sub(1)?;
        }
        Some(at)
    }

    /// The `>` that closes the template parameters or arguments the `<` at `open` starts.
    fn angle_end(&self, open: usize) -> Option<usize> {
        self.angle_close(open, false)
    }

    /// The same, where `across` says whether directives may stand between the two.
    fn angle_close(&self, open: usize, across: bool) -> Option<usize> {
        let (mut depth, mut at) = (0u32, open);
        // The header of a template can be longer than all the rest of a declaration.
        let most = if open > 0 && self.text(open - 1) == b"template" { MAX_HEADER_TOKENS } else { MAX_HEAD_TOKENS };
        while at < open + most && (at == open || !*self.after_directive.get(at)? || across) {
            match self.text(at) {
                b"<" => depth += 1,
                b">" if self.text(at - 1) != b"-" => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(at);
                    }
                }
                b"(" => at = self.partner[at]?,
                b")" | b";" | b"{" | b"}" => return None,
                _ => {}
            }
            at += 1;
        }
        None
    }

    /// R1: `class EXPORT Foo {`. The range of tokens to blank.
    fn after_class_key(&self, i: usize) -> Option<(usize, usize)> {
        let key = self.text(i);
        if !matches!(key, b"class" | b"struct" | b"union" | b"enum") {
            return None;
        }
        let mut end = self.macro_end(i + 1)?;
        // `class LOCKABLE ALIGNED(8) Foo {`
        while let Some(further) = self.macro_end(end + 1).filter(|&e| self.is_word(e + 1) && self.text(e + 1) != b"final") {
            end = further;
        }
        // `typedef struct ALIGNED(32) {`: what takes arguments is not the struct's name.
        if end > i + 1 && self.text(end + 1) == b"{" {
            return Some((i + 1, end));
        }
        let mut name = end + 1;
        // `class API [[nodiscard]] Foo {`
        while self.text(name) == b"[" && self.text(name + 1) == b"[" && name < end + MAX_HEAD_TOKENS {
            name += 2;
            while !matches!(self.text(name), b"]" | b"") && name < end + MAX_HEAD_TOKENS {
                name += 1;
            }
            name += 2;
        }
        let next = self.text(name + 1);
        let opens = next == b"{" || next == b"final" || next == b":" && self.text(name + 2) != b":";
        // `struct STAT st;` declares a variable, so a forward declaration must show itself:
        // by `class`, or by a macro that says it exports.
        let forward = next == b";" && (key == b"class" || is_export(self.text(i + 1)));
        (self.is_word(name) && self.text(name) != b"final" && (opens || forward)).then_some((i + 1, end))
    }

    /// R3: the head of a declaration, read once and across lines: `MACRO\nU32 f(`,
    /// `EXPORT size_t ATTR(pure)\nname(`, `int WINAPI Foo::bar(`. Which of its words are macros
    /// is decided with all of them in view, so that exactly the type is left: beside a word
    /// that isn't spelled like a macro every macro goes; of macros only, one stays (the one
    /// before a `*`, else the last that doesn't read as a calling convention or an export).
    /// None if what starts at `i` is no such head.
    fn declaration(&self, i: usize) -> Option<Declaration> {
        let (mut words, mut calls) = (Vec::new(), Vec::new());
        let (mut at, mut stars, mut typed, mut wrapped_type) = (i, None, false, None);
        let mut steps = 0;
        while steps < MAX_HEAD_TOKENS && (at == i || !self.after_directive.get(at).copied().unwrap_or(true)) {
            steps += 1;
            match self.text(at) {
                b"<" | b">" if words.last().is_some_and(|&w| self.text(w) == b"operator") => {}
                b"<" => match self.angle_end(at) {
                    Some(close) => at = close,
                    None => break,
                },
                b"*" | b"&" => stars = stars.or(Some(words.len())),
                b":" if self.text(at + 1) == b":" => {
                    // The chain so far was only a scope: `Foo::` or `Foo<T>::`.
                    words.pop_if(|&mut w| self.scope_before(at + 2) == Some(w));
                    at += 1;
                }
                _ if !self.is_word(at) => break,
                word if is_statement_word(word) => {
                    // `TAIL return x;`: the grammar can't read past a macro before a statement.
                    let macros = !words.is_empty() && calls.is_empty() && words.iter().all(|&w| is_macro(self.text(w)));
                    let blanked = words.iter().map(|&w| (w, w)).collect();
                    return macros.then_some(Declaration { blanked, words, end: at });
                }
                b"template" => {}
                b"local" => {}
                b"__attribute__" | b"__declspec" | b"alignas" if self.text(at + 1) == b"(" => at = self.partner[at + 1]?,
                b"struct" | b"union" | b"enum" | b"class" => {
                    typed = true;
                    // The tag is the type, however it is spelled.
                    if self.is_word(at + 1) {
                        at += 1;
                        words.push(at);
                    }
                }
                word if is_qualifier(word) => {}
                word => {
                    // `ATTR(pure) name(`: a macro's call with more of the head after it.
                    let close = (is_macro(word) && self.text(at + 1) == b"(").then(|| self.partner[at + 1]).flatten();
                    match close {
                        // `API STACK_OF(T) *name(`: this call is the type.
                        Some(close) if self.scope[at].declarations && self.text(close + 1) == b"*" && self.holds_type(at + 1) => {
                            (typed, wrapped_type) = (true, Some((at, close)));
                            at = close;
                        }
                        Some(close) if self.scope[at].declarations && self.head_goes_on(close + 1) => {
                            calls.push((at, close));
                            at = close;
                        }
                        _ => words.push(at),
                    }
                }
            }
            at += 1;
        }
        // `TRACE_ENTER\nstep(a);` in a body is a macro and a call.
        if !self.scope[i].declarations && self.is_alone(i) {
            return None;
        }
        let end = at;
        let operator = words.iter().position(|&w| self.text(w) == b"operator");
        let parenthesized = self.text(end) == b"(" && self.is_word(end + 1) && self.text(end + 2) == b")" && self.text(end + 3) == b"(";
        // `void (*hook)(int)`: the name is inside, so every word here is of the type.
        let pointer = self.text(end) == b"(" && matches!(self.text(end + 1), b"*" | b"^");
        // `int deflate OF((z_streamp s));`, a prototype for old compilers too: the macro around the
        // parameters goes, and the word before it is the name.
        let wrapped = self.text(end) == b"(" && self.text(end + 1) == b"(" && self.partner[end].is_some_and(|c| self.partner[end + 1] == Some(c - 1));
        if let [.., before, last] = words[..]
            && wrapped
            && is_macro(self.text(last))
            && !is_macro(self.text(before))
        {
            words.pop();
            let close = self.partner[end]?;
            let blanked = vec![(last, end), (close, close)];
            return Some(Declaration { blanked, words, end });
        }
        let name = if let Some(k) = operator {
            words.truncate(k);
            None
        } else if parenthesized || pointer {
            None
        } else {
            let name = words.pop()?;
            let ends = match self.text(end) {
                b";" | b"=" | b"[" | b"," | b")" | b"{" => true,
                b"(" => self.declarator_at(name, end),
                _ => false,
            };
            if !ends || is_builtin_type(self.text(name)) {
                return None;
            }
            Some(name)
        };
        if words.is_empty() && wrapped_type.is_none() {
            return None;
        }
        // `ns::DWORD` is a type however it is spelled.
        let spelled = |w: usize| is_macro(self.text(w)) && !self.after_scope(w);
        // `__init RGB f(void)`: beside nothing but annotations, a macro is the type.
        let annotated =
            !typed && words.iter().all(|&w| spelled(w) || self.annotates(w)) && words.iter().any(|&w| spelled(w) && !is_modifier(self.text(w)));
        let plain = typed || !annotated && words.iter().any(|&w| !spelled(w));
        let kept = (!plain).then(|| {
            let before_star = stars.filter(|&n| n > 0 && n <= words.len()).map(|n| n - 1).filter(|&k| spelled(words[k]));
            before_star.or_else(|| words.iter().rposition(|&w| spelled(w) && !is_modifier(self.text(w)))).unwrap_or(0)
        });
        let calls_stand = calls.is_empty() || name.is_none_or(|n| !is_macro(self.text(n)) || self.is_constructor(n));
        let mut blanked: Vec<(usize, usize)> = words
            .iter()
            .enumerate()
            .filter(|&(k, &w)| Some(k) != kept && (spelled(w) || annotated) && !is_tag_key(self.text(w.wrapping_sub(1))))
            .map(|(_, &w)| (w, w))
            .collect();
        // The C grammar knows a type in a macro; the C++ one takes `STACK_OF(T) *f(T *x);` for an
        // expression, so there only the type is left.
        if let Some((first, close)) = wrapped_type.filter(|_| self.cpp) {
            blanked.extend([(first, first + 1), (close, close)]);
        }
        // Without the parentheses of `EXPORT int (foo)(` the C++ grammar takes the line for an
        // expression. (`int (foo)(T *x);` with no macro stays one: it can't be told from a call.)
        if parenthesized && !blanked.is_empty() && wrapped_type.is_none() {
            blanked.extend([(end, end), (end + 2, end + 2)]);
        }
        // A call among the head's words is part of it. One that only leads them may be its own
        // item, as `REGISTER(a, b)` above a definition is: in a class, above a method, it can't.
        let first_word = words.iter().copied().chain(name).find(|&w| !self.is_alone(w)).unwrap_or(end);
        let method = self.text(end) == b"(" && self.scope[i].class.is_some();
        blanked.extend(calls.into_iter().filter(|&(first, _)| method || first > first_word));
        // `int RUN_ALL_TESTS() MUST_USE;`: what looked like a call before the name is the name.
        // And of `json MACRO(name)(`, the macro holds the name: that one is not this rule's.
        let holds_name = parenthesized && plain && words.last().is_some_and(|&w| is_macro(self.text(w)));
        if holds_name || !calls_stand {
            return None;
        }
        words.extend(name);
        Some(Declaration { blanked, words, end })
    }

    /// `int f(int x)\nfoo_t y;` in a C file, with the `;` missing: whether after the parameters that
    /// end at `close` another declaration starts, for which the grammar would drop them both.
    fn lacks_semicolon(&self, close: usize) -> bool {
        let Some(open) = self.partner[close].filter(|&open| open + 1 < close && self.text(close) == b")") else { return false };
        let next = self.text(close + 1);
        let item = is_builtin_type(next)
            || matches!(next, b"static" | b"extern" | b"typedef")
            || is_type_like(next) && self.is_word(close + 2) && matches!(self.text(close + 3), b";" | b"=" | b"[" | b"," | b"(");
        item && self.starts_line(close + 1)
            && !self.after_directive[close + 1]
            && self.scope[open].declarations
            && self.shows_parameters(open)
            && self.declares_parameters(open)
            && self.old_parameters(open).is_none()
    }

    /// Whether a `:` that starts a constructor's initializers follows the parameters at `open`.
    fn has_initializers(&self, open: usize) -> bool {
        let Some(mut at) = self.partner.get(open).copied().flatten().filter(|&c| c > open).map(|c| c + 1) else { return false };
        while self.text(at) == b"noexcept" || is_macro(self.text(at)) {
            at = self.partner.get(at + 1).copied().flatten().filter(|_| self.text(at + 1) == b"(").unwrap_or(at) + 1;
        }
        self.scope[open].declarations && self.text(at) == b":" && self.text(at + 1) != b":" && self.is_word(at + 1)
    }

    /// The head of the function declared or defined from `i` on, if one is. Which word is the name,
    /// which is the type and which are macros is decided with all of them in view, so that what is
    /// left never depends on how a grammar recovers from the rest.
    ///
    /// The name is the first word or path that has a type before it and parameters after it, with
    /// nothing but annotations from there to the end. Where the roles can't be told, None.
    fn function(&self, i: usize) -> Option<Function> {
        let starts = i == 0
            || self.after_directive[i]
            || match self.text(i - 1) {
                b";" | b"{" | b"}" => true,
                b":" => i > 1 && self.text(i - 2) != b":",
                _ => self.is_set_apart(i - 1),
            };
        if !(starts && self.scope[i].declarations) {
            return None;
        }
        let mut i = i;
        let (mut parts, mut blanked, mut attributes) = (Vec::<Part>::new(), Vec::new(), Vec::new());
        // How many parts come before the first `*`.
        let mut star = None;
        let mut at = i;
        for _ in 0..MAX_HEAD_TOKENS {
            if at > i && self.after_directive.get(at) != Some(&false) {
                return None;
            }
            // `DEFINE(T)\nstatic int f(`: nothing stands before these, so calls there are items.
            let items = |parts: &[Part]| {
                parts.iter().all(|part| {
                    if part.first < part.last { self.starts_line(part.last + 1) && self.scope[at].class.is_none() } else { self.is_alone(part.first) }
                })
            };
            if starts_item(self.text(at)) && !is_tag_key(self.text(at)) && !parts.is_empty() && items(&parts) {
                let values = parts.iter().filter(|part| part.first < part.last && self.is_value(part.first + 2));
                blanked.extend(values.map(|part| (part.first, part.last)));
                // `EXPORT\nstatic T f(`: left where it is, it would be the type.
                blanked.extend(
                    parts.iter().filter(|part| part.first == part.last && is_macro(self.text(part.first))).map(|part| (part.first, part.last)),
                );
                parts.clear();
                (i, star) = (at, None);
            }
            match self.text(at) {
                b"template" if self.text(at + 1) == b"<" => at = self.angle_end(at + 1)?,
                b"requires" => at = self.constraint_end(at)?,
                b"extern" if self.tokens.get(at + 1).is_some_and(|t| t.what == Lexeme::Literal) => at += 1,
                b"*" | b"&" => star = star.or(Some(parts.len())),
                // `[[nodiscard]]`
                b"[" if self.text(at + 1) == b"[" => {
                    at = (at..at + MAX_HEAD_TOKENS).find(|&j| self.text(j) == b"]" && self.text(j + 1) == b"]")? + 1;
                }
                b"__attribute__" | b"__attribute" | b"__declspec" | b"alignas" if self.text(at + 1) == b"(" => {
                    let close = self.partner[at + 1]?;
                    if !parts.is_empty() {
                        attributes.push((at, close));
                    }
                    at = close;
                }
                word if is_calling_convention(word) => blanked.push((at, at)),
                word if is_statement_word(word) || starts_item(word) && !is_qualifier(word) && !is_tag_key(word) => return None,
                word if is_qualifier(word) => {
                    if self.text(at + 1) == b"(" {
                        return None;
                    }
                }
                _ => {
                    let (name, last) = self.path(at)?;
                    if self.text(last + 1) != b"(" {
                        parts.push(Part { first: at, last, what: self.part_kind(at, name, last) });
                        at = last;
                    } else {
                        let close = self.partner[last + 1]?;
                        if let Some((after, end)) = self.names_function(&parts, star, (at, name, last)) {
                            blanked.extend(after);
                            let start = self.pick_type(i, &parts, star, self.is_special(name, last + 1), &mut blanked);
                            // The grammars read these, but not beside everything.
                            if !blanked.is_empty() || is_macro(self.text(name)) {
                                blanked.extend(attributes);
                            }
                            return Some(Function { blanked, start, end });
                        }
                        let wraps = is_macro(self.text(name)) && self.holds_type(last + 1);
                        parts.push(Part { first: at, last: close, what: if wraps { PartKind::Wrapped } else { PartKind::Macro } });
                        at = close;
                    }
                }
            }
            at += 1;
        }
        None
    }

    /// `template <class T>\n#if CPP14\nconstexpr\n#endif\nauto get()`: specifiers alone are no item, so an
    /// `#if` with nothing else in its branches is inside what they specify, where no grammar reads
    /// one. So is one between the `<` and the `>` of `template <...>`. The first branch that isn't
    /// empty stays; the others and the directives go.
    fn join_specifiers(&mut self) {
        let mut headers: Vec<Range<usize>> = Vec::new();
        for at in (0..self.tokens.len()).filter(|_| self.cpp && !self.branches.is_empty()) {
            if self.text(at) == b"template"
                && self.text(at + 1) == b"<"
                && headers.last().is_none_or(|header| header.end < at)
                && let Some(end) = self.angle_close(at + 1, true)
            {
                headers.push(at + 1..end);
            }
        }
        let mut kept = Vec::with_capacity(self.branches.len());
        for branch in std::mem::take(&mut self.branches) {
            let closes = branch.closes;
            kept.push(branch);
            let Some(first) = kept.iter().rposition(|b: &Branch| b.opens).filter(|_| closes) else { continue };
            let group = &kept[first..];
            // An `#endif` between them ends a group that stays.
            let whole = group[1..group.len() - 1].iter().all(|b| !b.closes);
            let parts: Vec<_> = group.windows(2).map(|pair| pair[0].at..pair[1].at).collect();
            let from = group[0].at;
            let to = group[group.len() - 1].at;
            let in_header = headers.get(headers.partition_point(|header| header.end < to)).is_some_and(|header| header.start < from);
            if !whole || to == from || !in_header && !parts.iter().all(|part| self.are_specifiers(part)) {
                continue;
            }
            let goes_on = in_header || from > 0 && (matches!(self.text(from - 1), b">" | b"]") || is_qualifier(self.text(from - 1)));
            if goes_on {
                self.after_directive[from] = false;
            }
            for part in parts.iter().filter(|part| part.end > from && part.end < self.tokens.len()) {
                self.after_directive[part.end] = false;
            }
            let left_out = parts.iter().filter(|part| !part.is_empty()).skip(1);
            self.foreign.extend(left_out.map(|part| self.tokens[part.start].start..self.tokens[part.end - 1].end));
            self.foreign.extend(kept.drain(first..).map(|b| b.line));
        }
        self.branches = kept;
    }

    /// Whether these tokens are only `constexpr`, `[[nodiscard]]` and the like, or a `requires` clause.
    fn are_specifiers(&self, part: &Range<usize>) -> bool {
        let mut at = part.start;
        while at < part.end {
            at = match self.text(at) {
                b"[" if self.text(at + 1) == b"[" => {
                    let Some(end) = (at..part.end).find(|&j| self.text(j) == b"]" && self.text(j + 1) == b"]") else { return false };
                    end + 2
                }
                b"requires" if self.cpp => match self.constraint_end(at) {
                    Some(end) => end + 1,
                    None => return false,
                },
                word if is_qualifier(word) => at + 1,
                _ => return false,
            };
        }
        at == part.end
    }

    /// `PRIVATE_UNLESS_TESTED:`, `signals:` or `public slots:` on a line of a class: a macro that says who
    /// may use what follows, or the part of the label that is one. `UINT : 3;` is a field.
    fn access_label(&self, i: usize) -> Option<(usize, usize)> {
        let starts = self.after_directive[i] || i > 0 && matches!(self.text(i - 1), b";" | b"{" | b"}" | b":");
        if !starts || !self.starts_line(i) || !self.is_word(i) || self.scope[i].class.is_none() {
            return None;
        }
        let known = matches!(self.text(i), b"public" | b"private" | b"protected");
        let name = i + usize::from(known && self.is_word(i + 1));
        let ends = self.text(name + 1) == b":" && self.text(name + 2) != b":" && (name + 2 >= self.tokens.len() || self.starts_line(name + 2));
        (ends && !(known && name == i)).then_some((name, if known { name } else { name + 1 }))
    }

    /// The last token of the `requires` clause at `at`: what C++ allows there without parentheses is
    /// names, `(...)` and `requires (T t) { ... }`, joined by `&&` and `||`.
    fn constraint_end(&self, at: usize) -> Option<usize> {
        let mut at = at + 1;
        while at < self.tokens.len() {
            let last = match self.text(at) {
                b"(" => self.partner[at]?,
                b"requires" => {
                    let open = if self.text(at + 1) == b"(" { self.partner[at + 1]? + 1 } else { at + 1 };
                    let mut depth = 0;
                    (open..open + MAX_HEAD_TOKENS).take_while(|&j| j > open || self.text(j) == b"{").find(|&j| {
                        depth += i32::from(self.text(j) == b"{") - i32::from(self.text(j) == b"}");
                        depth == 0
                    })?
                }
                b":" if self.text(at + 1) == b":" => self.path(at + 2)?.1,
                _ => self.path(at)?.1,
            };
            let joins = matches!(self.text(last + 1), b"&" | b"|") && self.text(last + 1) == self.text(last + 2);
            if !joins {
                return Some(last);
            }
            at = last + 3;
        }
        None
    }

    /// The name at `at`, which may be a path or an operator's, as the token that says it and the
    /// last one before what follows: for `struct foo`, `a::Foo<T>`, `X::~X`, `operator+=`.
    fn path(&self, at: usize) -> Option<(usize, usize)> {
        let mut name = at + usize::from(is_tag_key(self.text(at)) || self.text(at) == b"typename");
        loop {
            if self.text(name) == b":" && self.text(name + 1) == b":" {
                name += 2 + usize::from(self.text(name + 2) == b"template");
            }
            if self.text(name) == b"~" {
                name += 1;
            }
            if !self.is_word(name) {
                return None;
            }
            if matches!(self.text(name), b"decltype" | b"typeof" | b"__typeof__" | b"_Atomic") && self.text(name + 1) == b"(" {
                return Some((name, self.partner[name + 1]?));
            }
            if self.text(name) == b"operator" {
                let symbol = name + if self.text(name + 1) == b"(" && self.text(name + 2) == b")" { 3 } else { 1 };
                let open = (symbol..name + MAX_HEAD_TOKENS).find(|&j| matches!(self.text(j), b"(" | b"" | b";" | b"{"))?;
                return (self.text(open) == b"(").then_some((name, open - 1));
            }
            let last = if self.text(name + 1) == b"<" { self.angle_end(name + 1)? } else { name };
            let goes_on = self.text(last + 1) == b":" && self.text(last + 2) == b":" && !is_builtin_type(self.text(name));
            // `WINAPI ::f(` is no path.
            if !goes_on {
                return Some((name, last));
            }
            name = last + 1;
        }
    }

    fn part_kind(&self, first: usize, name: usize, last: usize) -> PartKind {
        let word = self.text(name);
        let known = if is_macro(word) { is_sized(word) } else { is_known_type(word) };
        if first != last || known || self.types.contains(word) {
            PartKind::Type
        } else if is_modifier(word) || self.annotates(name) || word == b"local" {
            PartKind::Macro
        } else if is_macro(word) {
            PartKind::Capitals
        } else {
            PartKind::Word
        }
    }

    /// Whether the function named at `name` has no result type: a constructor, a destructor, a
    /// conversion, or whatever a constructor's initializers follow.
    fn is_special(&self, name: usize, open: usize) -> bool {
        let word = self.text(name);
        let conversion = word == b"operator" && self.is_word(name + 1) && !matches!(self.text(name + 1), b"new" | b"delete" | b"co_await");
        self.cpp && (conversion || self.is_constructor(name) || name > 0 && self.text(name - 1) == b"~" || self.has_initializers(open))
    }

    /// Whether the path from `first` to `last` is the function's name, given what is before it: then
    /// the annotations after its parameters, and the token the head ends at.
    fn names_function(
        &self,
        parts: &[Part],
        star: Option<usize>,
        (first, name, last): (usize, usize, usize),
    ) -> Option<(Vec<(usize, usize)>, usize)> {
        let open = last + 1;
        if self.is_special(name, open) {
            return self.after_function(open);
        }
        let typed = |part: &Part| part.what != PartKind::Macro;
        if !parts.iter().any(typed) || is_operator_word(self.text(name)) || is_builtin_type(self.text(name)) || is_tag_key(self.text(first)) {
            return None;
        }
        let capitals = is_macro(self.text(name)) && first == last;
        // `jint JAVA(run)(JNIEnv *env) {`: a call that makes the name, and then the parameters.
        if let Some(second) = self.partner[open].map(|close| close + 1).filter(|&at| capitals && self.text(at) == b"(")
            && parts.iter().any(|part| matches!(part.what, PartKind::Type | PartKind::Word))
            && self.parameters(second) == Parameters::Yes
        {
            return self.after_function(second);
        }
        let shown = self.parameters(open);
        // `XPORT(int)` may be the type, `PROPERTY(int x)` is not.
        let wraps_type = |open: usize| self.holds_sure_type(open) && !self.arguments(open).iter().any(|argument| self.is_parameter(argument));
        // `BEGIN_NS\nTEST(Foo, Bar) {`: a macro on a line of its own is no sign of a type.
        let alone = || {
            parts.iter().all(|part| match part.what {
                PartKind::Macro => true,
                PartKind::Capitals => self.is_alone(part.first),
                PartKind::Wrapped => self.starts_line(part.last + 1) && !wraps_type(part.first + 1),
                _ => false,
            })
        };
        // `Foo h GUARDED_BY(Mu);`: a name stands before it, and a type before that.
        let field = || {
            let Some((before, types)) = parts.split_last() else { return false };
            let word = self.text(before.first);
            let named = match before.what {
                PartKind::Word => types.iter().any(typed),
                // `Foo Bar GUARDED_BY(Mu);`
                PartKind::Type => before.first == before.last && !is_builtin_type(word) && types.last().is_some_and(|t| t.what == PartKind::Type),
                _ => false,
            };
            !word.starts_with(b"__") && (named || before.what == PartKind::Word && star.is_some_and(|n| n < parts.len()))
        };
        if shown < Parameters::Yes && capitals && (alone() || field()) {
            return None;
        }
        // `LONG __stdcall f(POINT* p);`: only a function's name follows `__stdcall`, though `POINT* p`
        // could be a product. In `int __cdecl CALL(2) f(void);` it is the next one.
        let called = first > 0 && is_calling_convention(self.text(first - 1)) && !self.is_value(open + 1);
        if shown == Parameters::No && !called && self.old_parameters(open).is_none() {
            return None;
        }
        let found = self.after_function(open)?;
        // `RGB CALL(X) name(int x);`: the later one shows its parameters, or is no macro.
        let later = |&(at, close): &(usize, usize)| {
            let least = if is_macro(self.text(at)) || is_annotation(self.text(at)) { Parameters::Yes } else { Parameters::Capitals };
            close > at + 2 && self.text(at + 1) == b"(" && self.parameters(at + 1) >= least
        };
        let closed = matches!(self.text(found.1), b";" | b"{" | b"=" | b"," | b"-" | b"try" | b"requires");
        // `Q_OBJECT\nQ_PROPERTY(int x READ x)\npublic:`: calls that go on into the next item, however
        // much their arguments look like parameters. `BOOL\nINIT(int x);` ends as a function does. A
        // `:` is a label's there: only constructors have initializers, and they are seen above.
        if !closed && capitals && alone() {
            return None;
        }
        // `IMPLEMENT(T)\nint f(`: only for a function that shows itself is a missing `;` supplied.
        let ended = closed || self.text(found.1) == b":" || self.after_directive.get(found.1) == Some(&true);
        if shown < Parameters::Yes && !ended && self.old_parameters(open).is_none() {
            return None;
        }
        if shown < Parameters::Yes && capitals && found.0.iter().any(later) {
            return None;
        }
        Some(found)
    }

    /// Whether what a macro wraps can be nothing but a type: `(foo_t)`, `(struct x)`, `(T *)`.
    fn holds_sure_type(&self, open: usize) -> bool {
        let sure = |j: usize| {
            let word = self.text(j);
            matches!(word, b"*" | b"&") || is_builtin_type(word) || is_tag_key(word) || word.ends_with(b"_t")
        };
        self.partner[open].is_some_and(|close| (open + 1..close).any(sure))
    }

    /// Whether a macro's argument starts with a number, a string or a size.
    fn is_value(&self, i: usize) -> bool {
        self.tokens[i].what == Lexeme::Literal || self.text(i)[0].is_ascii_digit() || self.text(i) == b"sizeof"
    }

    /// What the `(` at `open` holds, as far as it can be a function's parameters.
    fn parameters(&self, open: usize) -> Parameters {
        let arguments = self.arguments(open);
        let value = |argument: &Range<usize>| argument.is_empty() || self.is_value(argument.start) || self.text(argument.start) == b"(";
        let sure = |argument: &Range<usize>| {
            let word = self.text(argument.start);
            is_builtin_type(word) || is_tag_key(word) || word == b"const" || word == b"std"
        };
        let types = self.names_types(open, true);
        if self.partner[open] == Some(open + 1) {
            Parameters::Yes
        } else if arguments.iter().any(value) {
            Parameters::No
        } else if arguments.iter().any(|argument| self.is_parameter(argument)) || types && arguments.iter().any(sure) {
            Parameters::Yes
        } else if self.names_types(open, false) {
            Parameters::Types
        } else if types {
            Parameters::Capitals
        } else {
            Parameters::No
        }
    }

    /// The annotations after the parameters at `open`, and the token that ends the head: a `;`, a
    /// body, the initializers, old C's declarations, or, where a `;` is missing, what comes next.
    fn after_function(&self, open: usize) -> Option<(Vec<(usize, usize)>, usize)> {
        let mut found = Vec::new();
        let mut at = self.partner[open]? + 1;
        if self.old_parameters(open).is_some() {
            return Some((found, at));
        }
        for _ in 0..MAX_HEAD_TOKENS {
            let Some(token) = self.tokens.get(at) else { return Some((found, at)) };
            let word = self.text(at);
            let call = self.text(at + 1) == b"(";
            let end = if call { self.partner[at + 1]? } else { at };
            if self.after_directive[at] {
                return Some((found, at));
            }
            match word {
                b"=" if !matches!(self.text(at + 1), b"0" | b"default" | b"delete") => return None,
                b";" | b"{" | b"=" | b"," | b"-" | b"try" | b"requires" => return Some((found, at)),
                b":" => return (self.text(at + 1) != b":").then_some((found, at)),
                // `void f(int) BODY_OR_NOT({}, ;) }`: the macro has the `;`.
                b"}" if found.last().is_some_and(|&(_, last)| last + 1 == at) => return Some((found, at)),
                b"const" | b"volatile" | b"override" | b"final" | b"&" => {}
                b"noexcept" | b"throw" | b"asm" | b"__asm" | b"__asm__" => at = end,
                b"[" if self.text(at + 1) == b"[" => at = (at..at + MAX_HEAD_TOKENS).find(|&j| self.text(j) == b"]" && self.text(j + 1) == b"]")? + 1,
                b"__attribute__" | b"__attribute" | b"__declspec" => {
                    found.push((at, end));
                    at = end;
                }
                _ if !self.is_word(at) => return None,
                _ if is_macro(word) || is_annotation(word) => {
                    found.push((at, end));
                    at = end;
                }
                _ => {
                    // `int f(int x)\nfoo_t y;`: a type and a name on one line, with a `;` missing.
                    let new_line = token.line != self.tokens[at - 1].line;
                    let own = is_qualifier(word) || is_builtin_type(word) || is_tag_key(word) || starts_item(word);
                    let pair = self.is_word(at + 1) && self.tokens[at + 1].line == token.line;
                    if new_line && (own || pair) {
                        return Some((found, at));
                    }
                    if own || is_statement_word(word) || pair && is_type_like(word) || call && self.parameters(at + 1) == Parameters::Yes {
                        return None;
                    }
                    found.push((at, end));
                    at = end;
                }
            }
            at += 1;
        }
        None
    }

    /// Of the parts before a function's name, which is its type: `blanked` gets the others. Returns
    /// where the head starts, which a macro's call on lines of its own before it does not say.
    fn pick_type(&self, i: usize, parts: &[Part], star: Option<usize>, special: bool, blanked: &mut Vec<(usize, usize)>) -> usize {
        let ends_line = |part: &Part| self.tokens.get(part.last + 1).is_none_or(|next| next.line != self.tokens[part.last].line);
        let beside = parts.iter().any(|part| part.what == PartKind::Capitals && !ends_line(part));
        let rank = |k: usize| {
            let part = &parts[k];
            match part.what {
                PartKind::Macro => 0,
                _ if special => 0,
                PartKind::Type => 6,
                PartKind::Capitals | PartKind::Word if star == Some(k + 1) => 5,
                PartKind::Word => 4,
                // `REGISTER(int)\nDWORD f(`: an item of its own above, unless it reads as an export.
                PartKind::Wrapped if beside && ends_line(part) && !is_export(self.text(part.first)) => 1,
                PartKind::Wrapped => 3,
                PartKind::Capitals => 2,
            }
        };
        let best = (0..parts.len()).map(rank).max().unwrap_or(0);
        // Of several words the last is the type; of several types the first.
        let mut ranked = (0..parts.len()).filter(|&k| best > 0 && rank(k) == best);
        let kept = if best == 6 { ranked.next() } else { ranked.next_back() };
        let builtin = |k: usize| parts[k].first == parts[k].last && is_builtin_type(self.text(parts[k].first));
        let mut start = i;
        for (k, part) in parts.iter().enumerate() {
            if Some(k) == kept {
                if part.what == PartKind::Wrapped && (self.cpp || star != Some(k + 1)) {
                    let end = self.arguments(part.first + 1).first().map_or(part.last, |argument| argument.end);
                    blanked.extend([(part.first, part.first + 1), (end, part.last)]);
                }
            } else if kept.is_some_and(|kept| builtin(kept) && builtin(k)) {
                // `unsigned ATTR long`
            } else if part.first == start
                && part.last > part.first
                && ends_line(part)
                && self.scope[i].class.is_none()
                && !self.is_value(part.first + 2)
            {
                // `REGISTER(a, b)` above a function may be an item of its own, and stays: `ATTR(2)` is none.
                start = part.last + 1;
            } else {
                blanked.push((part.first, part.last));
            }
        }
        start
    }

    /// Whether what follows a macro's call at `at` can be more of a declaration's head, as in
    /// `ATTR(pure) const char *name(`, and not the end of one: `int SIZE() const noexcept;`.
    fn head_goes_on(&self, mut at: usize) -> bool {
        let first = at;
        while at < first + MAX_HEAD_TOKENS && follows_parameters(self.text(at)) {
            at += 1;
            if self.text(at) == b"(" {
                let Some(close) = self.partner[at] else { return false };
                at = close + 1;
            }
        }
        self.is_word(at) && (at == first || !matches!(self.text(at + 1), b";" | b"{"))
    }

    /// Whether the `(` at `open`, after the name at `name`, can be a parameter list being
    /// declared: not `DEFINE_int32(x, 1, "h")`, and, if the name is spelled like a macro,
    /// written like parameters, as `GET_ID(void)` is and `TEST(Foo, Bar)` is not.
    fn declarator_at(&self, name: usize, open: usize) -> bool {
        let Some(close) = self.partner[open] else { return false };
        if !self.scope[name].declarations {
            return !is_macro(self.text(name));
        }
        if self.old_parameters(open).is_some() {
            return true;
        }
        // `UINT MAX_SIZE();` and `SDValue LEA(SDValue);`, after a type on the same line.
        let before = name.wrapping_sub(1);
        let typed =
            matches!(self.text(before), b"*" | b"&" | b">") || self.is_word(before) && !is_qualifier(self.text(before)) && !self.is_alone(before);
        // Behind nothing but exports and the like the word before is the type: `API Foo MAP(RGB);`.
        let first = (0..before).rev().take(MAX_HEAD_TOKENS).find(|&j| !is_qualifier(self.text(j)) && !is_modifier(self.text(j)));
        let sure = !is_modifier(self.text(before)) && first.is_none_or(|j| !self.is_word(j) || self.tokens[j].line != self.tokens[before].line);
        let unnamed = close == open + 1 || (sure || !is_macro(self.text(before))) && self.names_types(open, sure);
        if !(self.takes_parameters(name, open) || typed && unnamed) {
            return false;
        }
        let mut at = close + 1;
        for _ in 0..MAX_HEAD_TOKENS {
            let Some(end) = self.annotation_end(open, at) else { break };
            at = end + 1;
        }
        // A signature in each branch of an `#if`, and one body after them.
        self.after_directive.get(at) == Some(&true)
            || matches!(
                self.text(at),
                b"{" | b";"
                    | b":"
                    | b"="
                    | b"["
                    | b"-"
                    | b","
                    | b")"
                    | b"try"
                    | b"const"
                    | b"noexcept"
                    | b"override"
                    | b"final"
                    | b"volatile"
                    | b"&"
                    | b"throw"
                    | b"__attribute__"
                    | b"asm"
                    | b"__asm__"
            )
    }

    /// Whether what is between the `(` at `open` and its `)` can be the parameters of `name`:
    /// no literal or number is one, and a name spelled like a macro has to show parameters.
    fn takes_parameters(&self, name: usize, open: usize) -> bool {
        let Some(close) = self.partner[open] else { return false };
        let inside = open + 1..close.min(open + MAX_HEAD_TOKENS);
        let value = |j: usize| {
            matches!(self.text(j - 1), b"(" | b",")
                && (self.tokens[j].what == Lexeme::Literal || self.text(j).first().is_some_and(u8::is_ascii_digit))
        };
        let typed = |j: usize| self.is_word(j) && (self.is_word(j - 1) || matches!(self.text(j - 1), b"*" | b"&"));
        !inside.clone().any(value)
            && (!is_macro(self.text(name)) || self.is_constructor(name) || self.text(open + 1) == b"void" || inside.clone().any(typed))
    }

    /// `T *f(T *a, STACK_OF(T) *b);`: a macro around a parameter's type, which makes the C++ grammar
    /// take the line for a multiplication unless its first parameter shows itself to be one. The
    /// parentheses to write as `<` and `>`: a template type names both the macro and the type.
    fn wrapped_parameters(&self, open: usize) -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        let Some(close) = self.partner[open].filter(|_| self.cpp && self.scope[open].declarations) else { return found };
        let wraps = |j: usize| {
            let end = self.macro_end(j).filter(|&end| end == j + 3 && self.is_word(j + 2))?;
            let name = (end + 1..end + 5).find(|&j| self.text(j) != b"*")?;
            (name > end + 1 && self.is_word(name) && matches!(self.text(name + 1), b"," | b")")).then_some(end)
        };
        let product = self.is_word(open + 1) && self.text(open + 2) == b"*" || wraps(open + 1).is_some();
        for j in (open + 1..close.min(open + MAX_HEAD_TOKENS)).filter(|_| product) {
            if let Some(end) = wraps(j).filter(|_| matches!(self.text(j - 1), b"(" | b"," | b"const")) {
                found.push((j + 1, end));
            }
        }
        found
    }

    /// What the `(` at `open` holds, cut at its own commas: not at those of a template's
    /// arguments or in more parentheses.
    fn arguments(&self, open: usize) -> Vec<Range<usize>> {
        let Some(close) = self.partner[open].filter(|&c| c > open + 1) else { return Vec::new() };
        let (mut found, mut from, mut at) = (Vec::new(), open + 1, open + 1);
        while at < close {
            match self.text(at) {
                b"(" => at = self.partner[at].unwrap_or(at),
                b"<" => at = self.angle_end(at).filter(|&end| end < close).unwrap_or(at),
                b"," => {
                    found.push(from..at);
                    from = at + 1;
                }
                _ => {}
            }
            at += 1;
            // Enough to tell what they are.
            if at >= open + MAX_HEAD_TOKENS && !found.is_empty() {
                return found;
            }
        }
        found.push(from..close);
        found
    }

    /// Whether an argument can only be a parameter: `T x`, `const T *x`, `int (*f)(T)`, `...`. What
    /// is in parentheses or template arguments of its own says nothing (`sizeof(unsigned long)`), and
    /// `a * b` is a product unless `a` reads as a type.
    fn is_parameter(&self, argument: &Range<usize>) -> bool {
        let is_type = |j: usize| {
            let word = self.text(j);
            is_type_like(word) || word.len() == 1 && word[0].is_ascii_uppercase() || self.types.contains(word)
        };
        let named = |j: usize| self.is_word(j) && !is_builtin_type(self.text(j)) && !is_qualifier(self.text(j)) && !is_statement_word(self.text(j));
        let mut at = argument.start;
        // The type before the token: `const T`, and through any `*`.
        let (mut typed, mut angles, mut words) = (false, 0, 0);
        while at < argument.end {
            match self.text(at) {
                b"." => return self.text(at + 1) == b"." && at == argument.start,
                b"(" if self.text(at + 1) == b"*" && at > argument.start && self.is_word(at - 1) && !is_operator_word(self.text(at - 1)) => {
                    return self.partner[at].is_some_and(|c| self.text(c + 1) == b"(");
                }
                b"(" => at = self.partner[at].unwrap_or(at),
                b"<" => {
                    // `vector<T> &x`
                    typed = self.angle_end(at).is_some();
                    at = self.angle_end(at).unwrap_or(at);
                    angles = at;
                }
                b"*" | b"&" => {}
                b":" if self.text(at + 1) == b":" => at += 1,
                _ if self.is_word(at) => {
                    let beside = at > argument.start && (self.is_word(at - 1) || self.text(at - 1) == b">" && angles == at - 1);
                    // What follows `const` or `struct` is the type itself: the name comes after it.
                    let is_the_type = words == 0 && beside && (is_tag_key(self.text(at - 1)) || is_qualifier(self.text(at - 1)));
                    words += usize::from(!is_tag_key(self.text(at)) && !is_qualifier(self.text(at)));
                    let scoped = at > argument.start && self.text(at - 1) == b":";
                    if named(at) && !is_the_type && !scoped && (typed || beside && !is_statement_word(self.text(at - 1))) {
                        return true;
                    }
                    typed = is_the_type || is_type(at) || typed && (scoped || is_qualifier(self.text(at))) || self.text(at) == b"std";
                }
                _ => typed = false,
            }
            at += 1;
        }
        false
    }

    /// The macros among the parameters at `open`, each beside a type and a name: `T *RESTRICT x`,
    /// `int UNUSED x`, `T x UNUSED`.
    fn parameter_macros(&self, open: usize) -> Vec<usize> {
        let mut found = Vec::new();
        for argument in self.arguments(open) {
            for j in argument.start + 1..argument.end {
                let (before, next) = (self.text(j - 1), self.text(j + 1));
                // `T *nonnull x`: behind a `*` only one word can be the name, so the first of two is
                // a macro however it is spelled.
                let words = self.is_word(j) && !is_qualifier(self.text(j)) && j + 1 < argument.end && self.is_word(j + 1) && !is_qualifier(next);
                if words && matches!(before, b"*" | b"&") {
                    found.push(j);
                    continue;
                }
                if !is_macro(self.text(j)) {
                    continue;
                }
                let plain = |j: usize| self.is_word(j) && !is_macro(self.text(j)) && !is_qualifier(self.text(j)) && !is_tag_key(self.text(j));
                let named = |j: usize| plain(j) && !is_builtin_type(self.text(j));
                let ends = j + 1 == argument.end;
                let after_name = ends
                    && named(j - 1)
                    && j > argument.start + 1
                    && (plain(j - 2)
                        || found.last() == Some(&(j - 2))
                        || is_macro(self.text(j - 2))
                        || matches!(self.text(j - 2), b"*" | b"&" | b">"));
                if !ends && self.is_word(j + 1) && !is_qualifier(next) && (matches!(before, b"*" | b"&" | b">") || plain(j - 1)) || after_name {
                    found.push(j);
                }
            }
        }
        found
    }

    /// Whether the `(` at `open` holds what can only be parameters.
    fn shows_parameters(&self, open: usize) -> bool {
        self.text(open + 1) == b"void" || self.arguments(open).iter().any(|argument| self.is_parameter(argument))
    }

    /// Whether the `(` at `open` holds only types or parameters: `(SDValue, int *)`, `(std::string)`.
    /// `capitals` says whether a word spelled like a macro may be a type.
    fn names_types(&self, open: usize, capitals: bool) -> bool {
        let is_type = |argument: &Range<usize>| {
            let (mut at, mut typed, mut library) = (argument.start, false, false);
            while at < argument.end {
                match self.text(at) {
                    b"*" | b"&" if typed => {}
                    b":" if self.text(at + 1) == b":" => {
                        (typed, library) = (false, library || at > argument.start && self.text(at - 1) == b"std");
                        at += 1;
                    }
                    b"<" if typed => match self.angle_end(at) {
                        Some(end) => at = end,
                        None => return false,
                    },
                    b"const" | b"volatile" | b"struct" | b"union" | b"enum" | b"class" | b"typename" => {}
                    word if self.is_word(at) && (!typed || is_builtin_type(word)) => {
                        let tagged = at > argument.start && is_tag_key(self.text(at - 1));
                        let scope = self.text(at + 1) == b":";
                        let spelled = is_type_like(word) || self.types.contains(word) || capitals && is_macro(word);
                        typed = tagged || scope || library || spelled;
                        if !typed {
                            return false;
                        }
                    }
                    _ => return false,
                }
                at += 1;
            }
            typed
        };
        let arguments = self.arguments(open);
        !arguments.is_empty() && arguments.iter().all(|argument| is_type(argument) || self.is_parameter(argument))
    }

    /// `bool f(T a)\n#if OLD\n= delete;\n#else\n{ ... }\n#endif`: no grammar reads an `#if` between a
    /// function's head, which ends before the token `end`, and the rest of it. The bytes to blank, so
    /// that one branch is left: the one with the body, or else the longest. Where several have a
    /// body, all stay, for the calls in them.
    fn branches_after_head(&self, end: usize) -> Vec<Range<usize>> {
        let from = self.branches.partition_point(|b| b.at < end);
        let Some(first) = self.branches.get(from).filter(|b| b.at == end && b.opens) else { return Vec::new() };
        let (mut depth, mut parts, mut lines, mut start) = (0, Vec::new(), Vec::new(), first.at);
        for branch in self.branches[from..].iter().take(MAX_HEAD_TOKENS) {
            depth += usize::from(branch.opens);
            if depth == 1 {
                if !branch.opens {
                    parts.push(start..branch.at);
                }
                start = branch.at;
                lines.push(branch.line.clone());
            }
            depth -= usize::from(branch.closes);
            if depth == 0 {
                break;
            }
        }
        let goes_on = |part: &Range<usize>| {
            let word = self.text(part.start);
            part.is_empty() || matches!(word, b"{" | b"=" | b":" | b"requires" | b";" | b"try") || follows_parameters(word) || is_macro(word)
        };
        let has_body = |part: &Range<usize>| part.clone().any(|at| self.text(at) == b"{");
        let bodies = parts.iter().filter(|part| has_body(part)).count();
        if depth > 0 || bodies > 1 || !parts.iter().all(goes_on) {
            return Vec::new();
        }
        // Of `: ok(false)` and `: ok(n() < most())` the longer says more.
        let longest = || (0..parts.len()).rev().max_by_key(|&k| parts[k].len()).unwrap_or(0);
        let kept = parts.iter().position(has_body).unwrap_or_else(longest);
        let left_out = parts.iter().enumerate().filter(|&(k, part)| k != kept && !part.is_empty());
        lines.extend(left_out.map(|(_, part)| self.tokens[part.start].start..self.tokens[part.end - 1].end));
        lines
    }

    /// `#if A\nTEST(S, Old) {\n#else\nTEST(S, New) {\n#endif\n ... }`: branches that each leave the same
    /// braces open share what closes them, and the grammar, which reads every branch, takes all that
    /// follows for the first one's body. Each but the last is closed on the line of the directive
    /// that ends it: the bytes to blank, and the braces to write. A branch that is only part of a
    /// statement, `&& a) {`, is blanked instead.
    fn shared_bodies(&self) -> (Vec<Range<usize>>, Vec<(usize, u8)>) {
        struct Part {
            tokens: Range<usize>,
            /// The braces it leaves open; none where it closes one that was open before it.
            open: Option<usize>,
            /// Whether its parentheses are all its own.
            whole: bool,
        }
        let read = |tokens: Range<usize>, inner: &[(Range<usize>, Option<usize>)]| {
            let (mut braces, mut parens, mut at) = (Some(0_usize), Some(0_usize), tokens.start);
            let mut inner = inner.iter().peekable();
            while at < tokens.end {
                // An `#if` in this one, whose branches all leave the same open, if that is known.
                if let Some((group, open)) = inner.next_if(|(group, _)| group.start == at) {
                    braces = braces.zip(*open).map(|(n, open)| n + open);
                    at = group.end;
                    continue;
                }
                match self.text(at) {
                    b"{" => braces = braces.map(|n| n + 1),
                    b"}" => braces = braces.and_then(|n| n.checked_sub(1)),
                    b"(" => parens = parens.map(|n| n + 1),
                    b")" => parens = parens.and_then(|n| n.checked_sub(1)),
                    _ => {}
                }
                at += 1;
            }
            Part { tokens, open: braces, whole: parens == Some(0) }
        };
        let (mut blank, mut put) = (Vec::new(), Vec::new());
        // For each `#if` that is open: its lines, its branches, and the groups in the last of them.
        type Group<'a> = (Vec<&'a Branch>, Vec<Part>, Vec<(Range<usize>, Option<usize>)>);
        let mut stack: Vec<Group> = Vec::new();
        for branch in &self.branches {
            if branch.opens {
                stack.push((vec![branch], Vec::new(), Vec::new()));
                continue;
            }
            let Some((lines, parts, inner)) = stack.last_mut() else { continue };
            parts.push(read(lines[lines.len() - 1].at..branch.at, inner));
            lines.push(branch);
            inner.clear();
            if !branch.closes {
                continue;
            }
            let Some((lines, parts, _)) = stack.pop() else { continue };
            // What an `#if` alone leaves open is only there with it, so nothing is known of that.
            let same = parts[0].open.filter(|open| parts.iter().all(|part| part.open == Some(*open)));
            if let Some((_, _, around)) = stack.last_mut() {
                around.push((lines[0].at..branch.at, same.filter(|&open| open == 0 || parts.len() > 1)));
            }
            let Some(open) = same.filter(|open| parts.len() > 1 && (1..=3).contains(open)) else { continue };
            let first = lines[0].at;
            let begins = |part: &Part| {
                let word = self.text(part.tokens.start);
                let after = first == 0 || matches!(self.text(first - 1), b";" | b"{" | b"}" | b":" | b"else" | b"do");
                part.whole && self.is_word(part.tokens.start) && (after || self.text(first - 1) == b")" && !is_qualifier(word))
            };
            let all_begin = parts.iter().all(begins);
            blank.extend(lines.iter().map(|line| line.line.clone()));
            for (part, line) in parts.iter().zip(&lines[1..]).take(parts.len() - 1) {
                let (start, last) = (part.tokens.start, part.tokens.end - 1);
                if all_begin {
                    // `struct A {` needs a `;` after its brace.
                    let class = is_tag_key(self.text(start)) && self.text(last) == b"{" && self.text(last - 1) != b")";
                    let ends = std::iter::repeat_n(b'}', open).chain(class.then_some(b';'));
                    put.extend((line.line.start..).zip(ends));
                } else {
                    blank.push(self.tokens[start].start..self.tokens[last].end);
                }
            }
        }
        (blank, put)
    }

    /// `ERR(X)\nERR(Y)\n}` in a body: a call on lines of its own, where a statement starts and with
    /// another or the end of the block after it, is a whole one, whose `;` is in the macro. After
    /// some of them the grammar takes one for a function's head, and all that follows for its body.
    /// The bytes to write for each `;`: on a blank, since a newline has to stay for the lines to be
    /// right. With no blank beside it, [`Code::room_for_end`] makes room: the bytes to blank for that.
    fn statement_ends(&self) -> (Vec<(usize, u8)>, Vec<Range<usize>>) {
        let (mut found, mut blanked) = (Vec::new(), Vec::new());
        // The `)` of the last call found, which another may follow.
        let mut last = None;
        // Whether each `{` that is open holds the values of an initializer, where a call is one.
        let mut values: Vec<bool> = Vec::new();
        for i in 1..self.tokens.len() {
            let word = self.text(i);
            match word {
                b"{" => {
                    let inside = values.last().copied().unwrap_or(false);
                    values.push(inside && self.text(i - 1) != b")" || matches!(self.text(i - 1), b"=" | b"," | b"(" | b"]" | b"return"));
                }
                b"}" => {
                    values.pop();
                }
                _ => {}
            }
            let after = match self.text(i - 1) {
                b";" | b"{" | b"}" | b":" | b"else" | b"do" => true,
                // `if (a)\n  CALL(b)`, and not `s =\n  PART(a)\n  PART(b);`
                b")" => {
                    let head = |open: usize| open > 0 && matches!(self.text(open - 1), b"if" | b"for" | b"while" | b"switch");
                    last == Some(i - 1) || self.partner[i - 1].is_some_and(head)
                }
                _ => false,
            };
            let stands = after && !self.scope[i].declarations && values.last() != Some(&true);
            // `TRY {\n f();\n}\nCATCH(E, e) {`: no `;` or operator after the `}`, so this is a block and
            // not a `TRY{...}`, which the grammars take it for, losing the braces that follow.
            if stands
                && is_macro(word)
                && self.text(i + 1) == b"{"
                && self.closing[i + 1].is_some_and(|close| self.is_word(close + 1) || self.text(close + 1) == b"}")
            {
                blanked.push(self.tokens[i].start..self.tokens[i].end);
                continue;
            }
            let starts = stands && self.starts_line(i);
            let other = is_operator_word(word) || is_statement_word(word) || is_qualifier(word) || is_builtin_type(word);
            if !starts || other || !self.is_word(i) || self.text(i + 1) != b"(" {
                continue;
            }
            let Some(close) = self.partner[i + 1].filter(|&close| close + 1 < self.tokens.len()) else { continue };
            let next = self.tokens[close + 1];
            // Before a `struct` the grammar reads it, and what stands above may belong to that.
            let whole = self.text(close + 1) == b"}" || self.is_word(close + 1) && !is_tag_key(self.text(close + 1));
            if whole && next.line != self.tokens[close].line {
                last = Some(close);
                let blank = |at: usize| matches!(self.src[at], b' ' | b'\t' | b'\r');
                // What stands before the next token may be in another branch of an `#if`.
                let before = Some(next.start - 1).filter(|_| !self.after_directive[close + 1]);
                let end = self.tokens[close];
                if let Some(at) = Some(end.end).into_iter().chain(before).find(|&at| blank(at)) {
                    found.push((at, b';'));
                } else if before.is_some() && close > i + 2 {
                    let (put, blank) = self.room_for_end(i, close);
                    found.extend(put);
                    blanked.extend(blank);
                }
            }
        }
        (found, blanked)
    }

    /// Room for a `;` after the call at `i`, which ends at `close` with no blank after it: the bytes to
    /// write, and those to blank. The calls among the arguments all stay:
    /// - `CONV({ f(); })` has a blank before what closes it, and becomes `CONV({ f();});`;
    /// - `ERR(f(a, b))` loses the last plain argument of the last call in it: `ERR(f(a ));`;
    /// - `ERR(f())`, at the end of a block, becomes `!ERR(f())`: what is clearly an expression gets its
    ///   `;` from the grammar there;
    /// - `ERR(f() + 1)` loses the macro elsewhere: `    f() + 1;`.
    fn room_for_end(&self, i: usize, close: usize) -> (Vec<(usize, u8)>, Option<Range<usize>>) {
        let end = self.tokens[close].start;
        let mut first = close;
        loop {
            let at = self.tokens[first].start - 1;
            if matches!(self.src[at], b' ' | b'\t') {
                // All that closes the call moves one to the left.
                let closers = (first..=close).map(|k| self.text(k)[0]).chain([b';']);
                let places = std::iter::once(at).chain((first..=close).map(|k| self.tokens[k].start));
                return (places.zip(closers).collect(), None);
            }
            if first <= i + 3 || !matches!(self.text(first - 1), b")" | b"}") {
                break;
            }
            first -= 1;
        }
        let last_argument = |open: usize| {
            let plain = |j: &usize| !matches!(self.text(*j), b"," | b"(" | b")" | b"{" | b"}");
            let from = (open + 1..first).rev().take_while(plain).last()?;
            let before = from - 1;
            let start = if self.text(before) == b"," { self.tokens[before].start } else { self.tokens[from].start };
            let at = self.tokens[first].start - 1;
            (matches!(self.text(before), b"," | b"(") && !matches!(self.src[at], b'\n' | b'\r')).then_some((start..at + 1, at))
        };
        let called = |open: &usize| *open == i + 1 || self.is_word(open - 1) && !is_operator_word(self.text(open - 1));
        if let Some((range, at)) = self.partner[first].filter(|open| *open < first).filter(called).and_then(last_argument) {
            return (vec![(at, b')'), (end, b';')], Some(range));
        }
        let before = self.tokens[i].start - 1;
        if self.text(close + 1) == b"}" && matches!(self.src[before], b' ' | b'\t') {
            return (vec![(before, b'!')], None);
        }
        // What is left must be a list of values, or a block.
        let value = |argument: &Range<usize>| {
            let word = self.text(argument.start);
            let named = self.is_word(argument.start) && !is_builtin_type(word) && !is_qualifier(word) && !is_tag_key(word);
            !argument.is_empty()
                && (named || matches!(word, b"(" | b"!" | b"&" | b"*" | b"-" | b"~") || self.tokens[argument.start].what == Lexeme::Literal)
        };
        let arguments = self.arguments(i + 1);
        let block = self.text(i + 2) == b"{" && self.text(close - 1) == b"}";
        if block || arguments.last().is_some_and(|last| last.end == close) && arguments.iter().all(value) {
            return (vec![(end, b';')], Some(self.tokens[i].start..self.tokens[i + 1].end));
        }
        (Vec::new(), None)
    }

    /// `unsigned(i) < n` in a body: the C++ grammar reads such a cast for types of one word only, and
    /// takes the `<` for a template's. Without the word it is `(i)`.
    fn casts_to_sized(&self, i: usize) -> bool {
        if i < 2 || self.scope[i].declarations || !matches!(self.text(i), b"unsigned" | b"signed" | b"long" | b"short") {
            return false;
        }
        // Not `long (*f)(int)` or `function<long(int)>`.
        let compares = || self.text(i - 2) == b")" || self.text(i - 2)[0].is_ascii_digit();
        let in_expression = match self.text(i - 1) {
            b"<" => compares(),
            b"(" | b"=" | b"+" | b"-" | b"/" | b"%" | b"!" | b"&" | b"|" | b"?" | b"return" => true,
            _ => false,
        };
        in_expression && self.text(i + 1) == b"(" && !matches!(self.text(i + 2), b"*" | b"&" | b")")
    }

    /// `DEFINE_FLAG(name, bool, true);` among declarations: with a type and a value it declares
    /// nothing, and is no expression either. The `)` of such a call; `static_assert(` is none.
    fn call_of_types_and_values(&self, i: usize) -> Option<usize> {
        let first = i == 0 || self.after_directive[i] || matches!(self.text(i - 1), b";" | b"{" | b"}" | b":");
        if !(first || self.is_set_apart(i - 1))
            || !self.scope[i].declarations
            || !self.is_word(i)
            || self.text(i + 1) != b"("
            || self.text(i) == b"static_assert"
        {
            return None;
        }
        // `FLAG(int, x, 1, "h").OnUpdate(f);`: no declaration goes on like that.
        let close = self.partner[i + 1].filter(|&close| matches!(self.text(close + 1), b";" | b"." | b"+"))?;
        let (mut types, mut values, mut at) = (false, false, i + 2);
        while at < close {
            if matches!(self.text(at - 1), b"(" | b",") {
                let word = self.text(at);
                let ends = matches!(self.text(at + 1), b"," | b")");
                // `{}` is a value too, and in no expression.
                let braces = word == b"{" && self.text(at + 1) == b"}";
                types |= braces || is_builtin_type(word) || is_qualifier(word) || is_tag_key(word) || word.ends_with(b"_t");
                types |= self.is_word(at) && self.text(at + 1) == b":" && self.text(at + 2) == b":";
                values |= braces;
                let literal = matches!(self.tokens[at].what, Lexeme::Literal) || word[0].is_ascii_digit();
                values |= ends && (literal || matches!(word, b"true" | b"false" | b"nullptr" | b"NULL"));
            }
            at = self.partner[at].filter(|&end| end > at).unwrap_or(at) + 1;
        }
        (types && values).then_some(close)
    }

    /// `extern template void f<int>(T &x);` names what another file instantiates and declares
    /// nothing; the C++ grammar doesn't know it, and takes its parameters for variables. The `;`
    /// that ends one which starts at `i`.
    fn instantiation(&self, i: usize) -> Option<usize> {
        if self.text(i) != b"extern" || self.text(i + 1) != b"template" || self.text(i + 2) == b"<" {
            return None;
        }
        let mut at = i + 2;
        for _ in 0..MAX_HEAD_TOKENS {
            match self.text(at) {
                b";" => return Some(at),
                b"(" => at = self.partner[at]?,
                b"" | b"{" | b"}" => return None,
                _ => {}
            }
            at += 1;
        }
        None
    }

    /// The `{` of an old C definition whose parameters start at `open`: `main(argc, argv) int
    /// argc; char **argv; {`. Every declaration before the body is of a name in the parentheses.
    fn old_parameters(&self, open: usize) -> Option<usize> {
        let close = self.partner[open].filter(|&c| self.is_word(c + 1) && self.scope[open].declarations && c < open + MAX_HEAD_TOKENS)?;
        let list = open + 1..close;
        let named = |(k, j): (usize, usize)| if k % 2 == 0 { self.is_word(j) } else { self.text(j) == b"," };
        if list.len() % 2 == 0 || !list.clone().enumerate().all(named) {
            return None;
        }
        let mut declares = false;
        for at in close + 1..close + 4 * MAX_HEAD_TOKENS {
            match self.text(at) {
                b"{" => return (self.text(at - 1) == b";").then_some(at),
                b";" if declares => declares = false,
                b"*" | b"," | b"[" | b"]" | b"(" | b")" => {}
                b"" | b";" => return None,
                word if self.tokens[at].what == Lexeme::Word => declares |= list.clone().any(|j| self.text(j) == word),
                _ => return None,
            }
        }
        None
    }

    /// The end of the annotation at `at`, after the parameters at `open`: a macro, or where only
    /// declarations stand, any word that isn't the language's (`__nothrow`, `__contract__(...)`).
    fn annotation_end(&self, open: usize, at: usize) -> Option<usize> {
        if let Some(end) = self.macro_end(at) {
            return Some(end);
        }
        let word = self.text(at);
        // What an `#if` comes before may be another branch's signature.
        let other = follows_parameters(word) || is_qualifier(word) || is_builtin_type(word) || is_statement_word(word);
        if !self.is_word(at) || other || self.after_directive[at] || !self.scope[open].declarations {
            return None;
        }
        // In `static DEFINE(x) name(a) {` and `static define(x) name(a) {` the name is the second.
        let name = open.checked_sub(1)?;
        let before = self.text(name.checked_sub(1)?);
        // `static BOOL INIT(HANDLE) __nothrow;`: behind a return type the first is.
        let typed = || is_annotation(word) && !is_modifier(before) && (self.is_word(name - 1) || matches!(before, b"*" | b"&"));
        let declared = !is_qualifier(before) && (!is_macro(self.text(name)) || typed());
        let has_parameters = |open: usize| self.partner[open] == Some(open + 1) || self.holds_parameters(open) || self.names_types(open, false);
        if !declared || !is_annotation(word) && !has_parameters(open) {
            return None;
        }
        // `int f(int x)\nfoo_t y;`, with a `;` missing: a type and a name on one line.
        let pair = self.is_word(at + 1) && self.tokens[at + 1].line == self.tokens[at].line;
        if pair && !is_annotation(word) && (is_type_like(word) || self.tokens[at].line != self.tokens[at - 1].line) {
            return None;
        }
        if self.text(at + 1) != b"(" {
            return Some(at);
        }
        // `int f(int x)\ng(int y) {`, with a `;` missing or in a macro.
        if is_annotation(word) || !has_parameters(at + 1) { self.partner[at + 1] } else { None }
    }

    /// Whether what the `(` at `open` holds can be a type: `(const char *)`, `(a::B<C>)`.
    fn holds_type(&self, open: usize) -> bool {
        let word = |j: usize| self.is_word(j) && !self.text(j)[0].is_ascii_digit();
        let in_type = |j: usize| word(j) || matches!(self.text(j), b"*" | b"&" | b":" | b"<" | b">");
        self.is_word(open + 1) && self.partner[open].is_some_and(|close| (open + 1..close).all(in_type))
    }

    /// Whether the `(` at `open` starts the parameters of a function being declared, not the
    /// condition of an `if` or the arguments of a macro or a call.
    fn declares_parameters(&self, open: usize) -> bool {
        let Some(mut name) = open.checked_sub(1) else { return false };
        if (name.saturating_sub(3)..=name).any(|j| self.text(j) == b"operator") {
            return true;
        }
        // `int (foo)(void)`
        if self.text(name) == b")" {
            let Some(group) = self.partner[name].filter(|&g| g + 2 == name && g > 0) else { return false };
            return self.is_word(group - 1) && !is_operator_word(self.text(group - 1));
        }
        if !self.is_word(name) || is_operator_word(self.text(name)) {
            return false;
        }
        if self.is_constructor(name) {
            return true;
        }
        while name >= 3 && self.text(name - 1) == b":" && self.text(name - 2) == b":" {
            name -= 3;
            if !self.is_word(name) {
                // `Foo<T>::bar`
                return self.text(name) == b">";
            }
        }
        let Some(before) = name.checked_sub(1) else { return false };
        // `BEGIN_NS\nDEFINE_int32(x, 1, "h")\nTEST(a, b) {`: a lone macro is no sign of a type.
        if self.is_alone(before) && !self.takes_parameters(name, open) {
            return false;
        }
        match self.text(before) {
            b"~" | b"*" | b"&" | b">" | b"]" => true,
            word => self.is_word(before) && !matches!(word, b"return" | b"else" | b"do" | b"case" | b"goto" | b"new" | b"delete" | b"throw"),
        }
    }

    /// R5: `) NOEXCEPT {` and `) GUARDED_BY(mu);`, the macros after a parameter list, among
    /// the words that may stand there. The ranges of tokens to blank.
    fn after_parameters(&self, i: usize) -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        let Some(open) = self.partner[i].filter(|_| self.text(i) == b")") else { return found };
        // Between declarations a name in capitals here is no function's: [`Code::function`] reads those.
        let capitals = open > 0 && is_macro(self.text(open - 1)) && self.scope[i].declarations;
        let first = |mut at: usize| {
            while at > 0 && is_qualifier(self.text(at - 1)) {
                at -= 1;
            }
            at
        };
        // `typedef STACK_OF(X) LIST PACKED;`: this call is the type, and what follows it the name.
        let wraps = capitals && {
            let first = first(open - 1);
            first < open - 1 || first > 0 && self.text(first - 1) == b"typedef"
        };
        // `TEST(S, Name) NO_ANALYSIS {`: a macro that starts an item and has a body defines something.
        let starts =
            |name: usize| self.starts_line(name) && (name == 0 || self.after_directive[name] || matches!(self.text(name - 1), b";" | b"{" | b"}"));
        let defines = capitals && !wraps;
        if defines && !starts(open - 1) || !self.declares_parameters(open) && !defines {
            return found;
        }
        let mut at = i + 1;
        loop {
            match self.text(at) {
                b"const" | b"volatile" | b"override" | b"final" | b"&" => at += 1,
                b"noexcept" | b"throw" => at = self.partner.get(at + 1).copied().flatten().unwrap_or(at) + 1,
                _ => match self.annotation_end(open, at) {
                    Some(end) => {
                        found.push((at, end));
                        at = end + 1;
                    }
                    None => break,
                },
            }
        }
        // Only a body tells a definition from a statement; before the rest, so must the scope.
        let stands = match self.text(at) {
            b"{" | b"try" => true,
            _ if defines => false,
            b":" => self.text(at + 1) != b":",
            b"=" => self.scope[i].declarations && self.text(at + 1) != b"=",
            b";" | b"[" | b"asm" | b"__asm__" | b"__attribute__" => self.scope[i].declarations,
            b"-" => self.text(at + 1) == b">",
            _ => false,
        };
        // `POP_WARNINGS()\nTEST(S, Name) {`: a call on a line of its own is the one that defines.
        let another = defines && found.iter().any(|&(first, last)| last > first && self.starts_line(first));
        if !stands || another {
            found.clear();
        } else if wraps && !found.is_empty() {
            found.remove(0);
        }
        found
    }

    /// `void (*hook)() = NULL;`: with nothing in the last parentheses the C++ grammar takes the
    /// line for an expression. Without all three pairs it is a pointer of the same name. The
    /// tokens to blank.
    fn empty_pointer(&self, i: usize) -> Option<[usize; 4]> {
        if !(self.scope[i].declarations && self.text(i) == b"(" && self.text(i + 1) == b"*" && self.is_word(i.checked_sub(1)?)) {
            return None;
        }
        let close = self.partner[i]?;
        let empty = self.text(close + 1) == b"(" && self.text(close + 2) == b")" && self.text(close + 3) == b"=";
        (empty && self.is_word(close - 1)).then_some([i, close, close + 1, close + 2])
    }

    /// `BOOL init(int (*cb)(HANDLE));`: the C++ grammar takes this for a variable made from a call.
    /// The parentheses to blank, so that `int *cb(HANDLE)` is left, which it can only declare.
    fn pointer_parameter(&self, i: usize) -> Option<[usize; 2]> {
        if !(self.text(i) == b"(" && self.text(i + 1) == b"*" && self.scope[i].declarations && is_builtin_type(self.text(i.checked_sub(1)?))) {
            return None;
        }
        let close = self.partner[i].filter(|&c| c == i + 3 && self.is_word(i + 2) && self.text(c + 1) == b"(")?;
        // The first parameter; the others follow the reading of that one.
        let open = (0..i).rev().take_while(|&j| self.is_word(j) || self.text(j) == b"(").find(|&j| self.text(j) == b"(")?;
        (open > 1 && self.is_word(open - 1) && !is_operator_word(self.text(open - 1))).then_some([i, close])
    }

    /// R7: `int count_ GUARDED_BY(mu);`, a macro's call between a variable's name and its end.
    /// `API Type FOO(void);` declares `FOO`, so the arguments must not look like parameters.
    fn after_field(&self, i: usize) -> Option<(usize, usize)> {
        let mut name = i.checked_sub(1)?;
        // `int g_[4] GUARDED_BY(mu);`
        while self.text(name) == b"]" {
            let open = (name.saturating_sub(MAX_HEAD_TOKENS)..name).rev().find(|&j| self.text(j) == b"[")?;
            name = open.checked_sub(1)?;
        }
        let mut before = name.checked_sub(1)?;
        // `T* const a_`
        while matches!(self.text(before), b"const" | b"volatile" | b"restrict") && before > 0 {
            before -= 1;
        }
        let typed = matches!(self.text(before), b"*" | b"&" | b">") || self.is_word(before) && !is_qualifier(self.text(before));
        let named = self.is_word(name) && !is_builtin_type(self.text(name)) && !is_qualifier(self.text(name)) && self.text(name) != b"operator";
        if !(self.scope[i].declarations && named && typed && self.text(i + 1) == b"(") {
            return None;
        }
        // `struct tm GMT(int x);`
        if is_tag_key(self.text(before)) {
            return None;
        }
        let end = self.macro_end(i)?;
        // `API SDValue LEA(SDValue);`: what stands behind an export is the type.
        let unnamed =
            || is_modifier(self.text(before)) || is_macro(self.text(before)) && is_type_like(self.text(name)) && self.names_types(i + 1, false);
        if end == i + 2 || self.shows_parameters(i + 1) || unnamed() {
            return None;
        }
        let outside = self.scope[i].class.is_none();
        // `name OF((int))` wraps a list of parameters.
        if outside && (is_macro(self.text(name)) || self.text(name).starts_with(b"__") || self.text(i + 2) == b"(") {
            return None;
        }
        matches!(self.text(end + 1), b";" | b"=" | b"{" | b",").then_some((i, end))
    }

    /// Whether something between the `(` at `open` and its `)` is written like a parameter:
    /// `void`, `int x` or `T *x`, and not `&x` or `new T`.
    fn holds_parameters(&self, open: usize) -> bool {
        let Some(close) = self.partner[open] else { return false };
        let typed = |j: usize| {
            self.is_word(j)
                && (self.is_word(j - 1) && !is_statement_word(self.text(j - 1))
                    || matches!(self.text(j - 1), b"*" | b"&") && !matches!(self.text(j - 2), b"(" | b","))
        };
        self.text(open + 1) == b"void" || (open + 1..close.min(open + MAX_HEAD_TOKENS)).any(typed)
    }

    /// R6: `EXPORT template <class T>`: no type stands before these words. And
    /// `if CONSTEXPR (`: nothing but the condition's parentheses can follow an `if`.
    fn before_keyword(&self, i: usize) -> Option<(usize, usize)> {
        if self.text(i.wrapping_sub(1)) == b"if" && is_macro(self.text(i)) && self.text(i + 1) == b"(" {
            return Some((i, i));
        }
        if matches!(self.text(i.wrapping_sub(1)), b"<" | b"," | b"class" | b"struct" | b"union" | b"enum") {
            return None;
        }
        let end = self.macro_end(i)?;
        // A call above a definition is its own item, and stays.
        if end != i && self.tokens.get(end + 1)?.line != self.tokens[end].line {
            return None;
        }
        // `THREAD_LOCAL class { ... } x;` has its type too.
        let opens = || self.text(end + 2) == b"{" || self.is_word(end + 2) && matches!(self.text(end + 3), b"{" | b":");
        match self.text(end + 1) {
            b"template" | b"namespace" | b"typedef" | b"using" => true,
            b"class" | b"struct" | b"union" | b"enum" => opens(),
            _ => false,
        }
        .then_some((i, end))
    }

    /// `WARNINGS_POP\n\n  int f();`: a macro alone on its line, with a line between it and the next, is no
    /// part of what follows. `BOOL\n\nf(int a)` is.
    fn is_set_apart(&self, i: usize) -> bool {
        // `CALL(a, b);` is an item of its own.
        let call = || is_macro(self.text(i + 1)) && self.partner[i + 2].is_some_and(|close| self.text(close + 1) == b";");
        self.is_alone(i)
            && self.tokens.get(i + 1).is_some_and(|next| next.line > self.tokens[i].line + 1)
            && self.scope[i].declarations
            && self.is_word(i + 1)
            && !matches!(self.text(i + 2), b";" | b"=" | b"," | b"[")
            && (self.text(i + 2) != b"(" || call())
            && match i.checked_sub(1).map(|before| self.text(before)) {
                None | Some(b";" | b"{" | b"}") => true,
                Some(b":") => i > 1 && self.text(i - 2) != b":",
                _ => self.after_directive[i],
            }
    }

    /// Whether token `i` is a macro's name with nothing else on its line.
    fn is_alone(&self, i: usize) -> bool {
        is_macro(self.text(i)) && self.starts_line(i) && self.tokens.get(i + 1).is_none_or(|next| next.line != self.tokens[i].line)
    }

    /// The last token of the macro at `i` that R2 may blank: a name with nothing else on its
    /// line, or a call on lines of its own, between declarations, whose arguments no parser can
    /// read (`PRAGMA(diagnostic push)`: two words side by side; `HELPER(NE, !=)`: an operator
    /// alone). Any other call stays.
    fn lone_end(&self, i: usize) -> Option<usize> {
        if self.is_alone(i) {
            return Some(i);
        }
        if !(is_macro(self.text(i)) && self.starts_line(i) && self.scope.get(i)?.declarations && self.text(i + 1) == b"(") {
            return None;
        }
        let close = self.partner[i + 1]?;
        let ends_line = self.tokens.get(close + 1).is_none_or(|next| next.line != self.tokens[close].line);
        let literal = |j: usize| self.tokens[j].what == Lexeme::Literal;
        let end = close.min(i + MAX_HEAD_TOKENS);
        // `HELPER(NE, !=)`: an operator and nothing else between two commas. In C there is no
        // namespace to lose by it, and a file that opens `extern "C" {` under an `#ifdef` reads
        // worse without the call.
        let mut operator = false;
        let bare_operator = self.cpp
            && (i + 2..=end).any(|j| {
                let ends = j == close || self.text(j) == b",";
                let found = ends && operator;
                let is_operator = matches!(self.text(j), [b] if b"=!<>+-*/%^|&~".contains(b));
                operator = is_operator && (operator || j == i + 2 || self.text(j - 1) == b",");
                found
            });
        // And MSVC's `warning(...)` pragma, wherever it is wrapped.
        let unreadable =
            self.text(i + 2) == b"warning" || bare_operator || (i + 3..end).any(|j| self.is_word(j - 1) && (self.is_word(j) || literal(j)));
        let own = !self.is_constructor(i) && !matches!(self.text(close + 1), b";" | b"{");
        (ends_line && unreadable && own).then_some(close)
    }

    /// The first and last token of the macro's call at `i`, if it is an item of its own with no `;` after it:
    /// `IMPLEMENT(T)` on its own lines, or the `END(T)` of `} END(T)`, and then another item. With
    /// no type before it and no body after it, a macro is all it can be, however it is spelled.
    fn unclosed_call(&self, i: usize, claimed: &[bool]) -> Option<(usize, usize)> {
        if i + 1 >= self.tokens.len() {
            return None;
        }
        let word = self.text(i);
        let own_word = is_operator_word(word) || is_qualifier(word) || is_builtin_type(word) || follows_parameters(word);
        if !self.is_word(i) || own_word || self.text(i + 1) != b"(" || claimed[i] {
            return None;
        }
        let close = self.partner[i + 1]?;
        let ends = self.tokens.get(close + 1).is_none_or(|next| self.is_word(close + 1) && next.line != self.tokens[close].line);
        let own = (self.starts_line(i) || self.text(i - 1) == b"}") && !self.after_directive[i + 1..=close].contains(&true);
        (ends && own && self.old_parameters(i + 1).is_none()).then_some((i, close))
    }

    /// The last token of the table that starts at `i` in a C file with a call of two arguments or
    /// more: `SEQUENCE(T, cb) = { ... } SEQUENCE_END(T)`. With one, the grammar reads a type.
    fn table_end(&self, i: usize, claimed: &[bool]) -> Option<usize> {
        if self.cpp || !self.is_word(i) || self.text(i + 1) != b"(" {
            return None;
        }
        let close = self.partner[i + 1].filter(|&c| self.text(c + 1) == b"=" && self.text(c + 2) == b"{")?;
        let mut at = i + 2;
        while at < close && self.text(at) != b"," {
            at = if self.text(at) == b"(" { self.partner[at]? } else { at } + 1;
        }
        let end = self.closing[close + 2].filter(|_| at < close)?;
        let call = self.unclosed_call(end + 1, claimed).map(|(_, last)| last);
        let closed = || self.partner.get(end + 2).copied().flatten().filter(|&c| self.is_word(end + 1) && self.text(c + 1) == b";").map(|c| c + 1);
        Some(call.or_else(closed).unwrap_or(end + usize::from(self.text(end + 1) == b";")))
    }

    /// R9: `typedef STACK_OF(T) NAMES;` and the like after `static` and `extern`, where nothing but
    /// the call can be the type. The C++ grammar doesn't read it, and which of `T` and `NAMES` it
    /// then drops depends on how long they are. The tokens to blank, so that `T` is left.
    fn type_in_call(&self, i: usize) -> Vec<usize> {
        let name = |at: usize| {
            let word = self.text(at);
            self.is_word(at) && !is_qualifier(word) && !is_builtin_type(word) && !is_tag_key(word) && !is_statement_word(word)
        };
        if !is_macro(self.text(i)) || self.text(i + 1) != b"(" || !self.is_word(i + 2) {
            return Vec::new();
        }
        let Some(close) = self.partner[i + 1].filter(|&c| name(c + 1) && matches!(self.text(c + 2), b";" | b"," | b"[" | b"=")) else {
            return Vec::new();
        };
        let qualifiers = (0..i).rev().take_while(|&j| is_qualifier(self.text(j)));
        if !qualifiers.into_iter().any(|j| matches!(self.text(j), b"typedef" | b"static" | b"extern")) {
            return Vec::new();
        }
        // Of `MAP_OF(A, B)` the first is left.
        let (mut end, mut angles) = (i + 2, 0u32);
        while end < close {
            match self.text(end) {
                b"<" => angles += 1,
                b">" => angles = angles.saturating_sub(1),
                b"," if angles == 0 => break,
                b"*" | b"&" | b":" | b"," => {}
                _ if self.is_word(end) => {}
                _ => return Vec::new(),
            }
            end += 1;
        }
        [i, i + 1].into_iter().chain(end..=close).collect()
    }

    /// R8: calls in a row with no `;` after them, from which neither grammar surely finds its way
    /// back: the C one takes `IMPLEMENT(T)\nIMPLEMENT(U)\nint *f(void) {` for one function. The
    /// first and last tokens of those to close: in C all, and also the one after a table's `}`; in
    /// C++, which reads one of them well, the last.
    ///
    /// Of a few in a row in C++ only the last is closed: the grammar reads past the others. Of more
    /// than [`MAX_OPEN_CALLS`] all are here, and the third says so: they are a table, and go, since
    /// after some hundreds the grammar gives up and makes functions of the next ones.
    fn unclosed_calls(&self, claimed: &[bool]) -> Vec<(usize, usize, bool)> {
        let mut found = Vec::new();
        let mut i = 0;
        while i < self.tokens.len() {
            let after_brace = i > 0 && self.text(i - 1) == b"}";
            // `TEMPLATE(T) =\n  TYPE(0, T)\nTEMPLATE_END(T)`: a table of one call.
            let after_value = i > 0
                && self.text(i - 1) == b")"
                && self.partner[i - 1].is_some_and(|open| open >= 3 && self.text(open - 2) == b"=" && self.text(open - 3) == b")");
            let mut run = Vec::new();
            // `T(a)\n#endif\nT(b)\nT(c)`: the table goes on.
            let after_line = i > 0 && self.after_directive[i] && self.text(i - 1) == b")";
            if self.scope[i].outside && (i == 0 || after_brace || after_value || after_line || matches!(self.text(i - 1), b";" | b"{")) {
                let table = after_value || after_brace && !self.starts_line(i);
                let mut tables = false;
                loop {
                    if let Some(last) = self.table_end(i, claimed) {
                        run.push((i, last));
                        i = last + 1;
                        tables = true;
                    } else if let Some((first, close)) = self.unclosed_call(i, claimed) {
                        run.push((first, close));
                        i = close + 1;
                    } else if self.is_alone(i) {
                        i += 1;
                    } else {
                        break;
                    }
                }
                // One alone may be part of what follows, `ATTR(x)\nint f();`, unless that shows that
                // it starts there.
                let closed = run.len() > 1 || starts_item(self.text(i)) || !self.cpp && (table || tables);
                if !closed {
                    run.clear();
                } else if self.cpp && run.len() <= MAX_OPEN_CALLS {
                    run = run.pop().into_iter().collect();
                }
            }
            let several = self.cpp && run.len() > 1;
            found.extend(run.into_iter().map(|(first, last)| (first, last, several)));
            i += 1;
        }
        found
    }

    /// R2: lines holding only a macro, between two declarations. The ranges of tokens to blank.
    /// A word that [`Code::declaration`] read as part of a head is that rule's to judge.
    fn lone_macros(&self, claimed: &[bool]) -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        let mut i = 0;
        while i < self.tokens.len() {
            // `if (x)\n  TRACE\n  step();`: a statement starts after these too.
            let starts =
                || !self.scope[i].declarations && matches!(self.text(i - 1), b")" | b"else" | b"do") && self.is_alone(i) && self.is_word(i + 1);
            let after_break = i == 0 || self.after_directive[i] || matches!(self.text(i - 1).last(), Some(b';' | b'{' | b'}' | b':')) || starts();
            let mut lines = Vec::new();
            while after_break && let Some(end) = self.lone_end(i) {
                lines.push((i, end));
                i = end + 1;
            }
            if lines.is_empty() {
                i += 1;
                continue;
            }
            // `END_ALLOW\n}` after a statement ends a body, and no list of an enum's values.
            let first = lines[0].0;
            let ends = self.text(i) == b"}" && first > 0 && !self.scope[first].declarations && matches!(self.text(first - 1), b";" | b"}");
            // The last of several may belong to what follows: `FIRST\n(1)`, `VALUE\n;`.
            if !ends && self.text(i).first().is_some_and(|b| b",;})=(+-*/%<>!&|^~?:.[]".contains(b)) {
                lines.pop();
            }
            found.extend(lines.into_iter().filter(|&(first, _)| !claimed[first]));
        }
        found
    }
}

/// A part of a function's head before its name.
struct Part {
    first: usize,
    /// Its last token: of `ns::Foo<T>` the `>`, of a macro's call the `)`.
    last: usize,
    what: PartKind,
}

#[derive(Clone, Copy, PartialEq)]
enum PartKind {
    /// `int`, `struct foo`, `ns::Foo`, `Foo<T>`, or a word that the file or its spelling shows to be a type.
    Type,
    /// Any other word that isn't spelled like a macro or an annotation.
    Word,
    /// A word spelled like a macro, which types are too.
    Capitals,
    /// A macro's call around what can be a type: `EXPORT(void *)`.
    Wrapped,
    /// `API`, `WINAPI`, `__init`, `ATTR(2)`: never the type.
    Macro,
}

/// A function's head, as [`Code::function`] read it: `type name(parameters) end` once `blanked` is.
struct Function {
    blanked: Vec<(usize, usize)>,
    /// Its first token, which macro calls on lines of their own may come before.
    start: usize,
    /// The token after the head.
    end: usize,
}

/// How surely the parentheses after a word hold a function's parameters.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Parameters {
    /// `(2)`, `(mu)`, `(a * b)`, `((x))`
    No,
    /// `(RGB, DWORD)`
    Capitals,
    /// `(Foo, bar_t *)`
    Types,
    /// `(int x)`, `(void)`, `()`, `(...)`
    Yes,
}

/// A declaration's head, as [`Code::declaration`] read it.
struct Declaration {
    /// The ranges of tokens that are macros.
    blanked: Vec<(usize, usize)>,
    /// Its words: the type's, the macros' and the name.
    words: Vec<usize>,
    /// The token it stops at.
    end: usize,
}

/// Words that start a statement, or otherwise can't be in a declaration's head.
fn is_statement_word(word: &[u8]) -> bool {
    matches!(
        word,
        b"return"
            | b"else"
            | b"do"
            | b"case"
            | b"goto"
            | b"new"
            | b"delete"
            | b"throw"
            | b"sizeof"
            | b"if"
            | b"for"
            | b"while"
            | b"switch"
            | b"co_return"
            | b"co_await"
            | b"co_yield"
    )
}

/// `U32`, `Z_U8`: a number of bits says that a word in capitals is a type.
fn is_sized(word: &[u8]) -> bool {
    let last = word.rsplit(|&b| b == b'_').next().unwrap_or_default();
    matches!(last, [b'U' | b'S' | b'I' | b'F', bits @ ..] if matches!(bits, b"8" | b"16" | b"32" | b"64" | b"128"))
}

/// Microsoft's words between a function's type and its name.
fn is_calling_convention(word: &[u8]) -> bool {
    matches!(word, b"__cdecl" | b"__stdcall" | b"__fastcall" | b"__thiscall" | b"__vectorcall" | b"__clrcall")
}

/// Words that start a declaration, and before which no type stands.
fn starts_item(word: &[u8]) -> bool {
    matches!(word, b"typedef" | b"static" | b"extern" | b"struct" | b"enum" | b"class" | b"namespace" | b"template" | b"using")
}

/// Whether a macro reads as saying how something is called, linked or compiled, not what type.
fn is_modifier(word: &[u8]) -> bool {
    let has = |part: &[u8]| word.windows(part.len()).any(|w| w == part);
    matches!(word, b"WINAPI" | b"APIENTRY" | b"PASCAL" | b"CDECL" | b"NORETURN" | b"FAR" | b"NEAR")
        || has(b"CALL")
        || has(b"INLINE")
        || is_export(word)
}

/// `FOO_API`, `DLLEXPORT`, `X_DLL`: the last `_`-separated word says so, which `DLLIST` and
/// `API_STATE` do not.
fn is_export(word: &[u8]) -> bool {
    let last = word.rsplit(|&b| b == b'_').find(|part| !part.is_empty()).unwrap_or_default();
    last.ends_with(b"API") || last.ends_with(b"EXPORT") || matches!(last, b"EXPORTS" | b"DLL" | b"VISIBLE" | b"VISIBILITY" | b"IMPORT")
}

/// The `#define`s that `prepared` has blanked, and every comment, with spaces for all else: the
/// grammars can't read one between an initializer's braces, but alone they can.
fn blanked_defines(src: &[u8], prepared: &[u8]) -> Option<Vec<u8>> {
    let blanked = |t: &Token| t.what == Lexeme::Directive && prepared[t.start] != b'#' && directive_line(src, *t).1 == b"define";
    // Most files have none, and are not read again.
    if !src.iter().zip(prepared).any(|(&was, &is)| was == b'#' && is != b'#') {
        return None;
    }
    let all = lex(src);
    if !all.iter().any(blanked) {
        return None;
    }
    let mut out: Vec<u8> = src.iter().map(|&b| if matches!(b, b'\n' | b'\r') { b } else { b' ' }).collect();
    for t in all.iter().filter(|t| blanked(t) || matches!(t.what, Lexeme::LineComment | Lexeme::BlockComment)) {
        out[t.start..t.end].copy_from_slice(&src[t.start..t.end]);
    }
    Some(out)
}

/// Overwrite with spaces the macros the grammar can't read past, by the rules R1 to R9 named
/// on their matchers, so that what is around them still parses. Nothing moves; the `;` that R8
/// adds takes the place of a byte of the call. A macro that may be a type, or a call, is left: a
/// wrong blank loses a symbol, which is worse.
fn blank_macros(src: &[u8], cpp: bool) -> Cow<'_, [u8]> {
    let all = lex(src);
    let code = Code::new(src, &all, cpp);
    let mut blank: Vec<Range<usize>> = code.foreign.clone();
    blank.extend(all.iter().filter(|t| matches!(t.what, Lexeme::Directive)).flat_map(|t| comments_in_define(src, *t)));
    let mut tokens = |first: usize, last: usize| blank.push(code.tokens[first].start..code.tokens[last].end);
    // The C++ grammar doesn't read the declarations between old C's parameters and the body, nor
    // does the C one where the function returns a pointer.
    let old_parameters = |i: usize, tokens: &mut dyn FnMut(usize, usize)| {
        if code.text(i) == b")"
            && let Some(open) = code.partner[i].filter(|&open| open > 0)
            && let Some(brace) = code.old_parameters(open)
        {
            let stars = (0..open - 1).rev().take_while(|&at| code.text(at) == b"*").count();
            let first = open - 1 - stars;
            // Without a type the C grammar reads no function, and would take these for variables.
            let typed = first > 0 && (code.is_word(first - 1) || code.text(first - 1) == b")");
            if cpp || !typed {
                tokens(i + 1, brace - 1);
            } else if stars > 0 {
                // Without its `*` the C grammar reads it all, the types of the parameters too.
                tokens(first, open - 2);
            }
        }
    };
    let mut claimed = vec![false; code.tokens.len()];
    // Where the last function's head ends.
    let mut inside = 0;
    // Where the last head read ends: none starts inside it.
    let mut read = 0;
    let (mut put, mut lines, mut angled) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..code.tokens.len() {
        if cpp && code.casts_to_sized(i) {
            tokens(i, i);
        }
        // `-> decltype(a.f(x), void())`: the grammar reads one expression there and no comma. As `|` it
        // leaves both sides to read.
        if cpp && code.text(i) == b"decltype" && code.text(i + 1) == b"(" {
            let operands = code.arguments(i + 1);
            put.extend(operands.iter().filter(|operand| code.text(operand.end) == b",").map(|operand| (code.tokens[operand.end].start, b'|')));
        }
        if i >= inside && code.is_set_apart(i) {
            tokens(i, i);
            claimed[i] = true;
            inside = i + 1;
            continue;
        }
        if let Some((first, last)) = Some(i).filter(|_| cpp).and_then(|i| code.access_label(i)) {
            tokens(first, last);
            claimed[i..=last].fill(true);
            inside = last + 1;
            continue;
        }
        if let Some(close) = Some(i).filter(|&i| cpp && i >= inside).and_then(|i| code.call_of_types_and_values(i)) {
            tokens(i + 2, close - 1);
            claimed[i..=close].fill(true);
            inside = close + 1;
            continue;
        }
        // `A<T>::template make<int>(x)`: the word only says that a `<` follows, and the grammar's node
        // for such a call hides the name. That of a type, `typename A::template B<int>`, does not.
        let within = |i: usize| match code.text(i - 1) {
            b"." => true,
            b":" => i > 1 && code.text(i - 2) == b":",
            b">" => i > 1 && code.text(i - 2) == b"-",
            _ => false,
        };
        if cpp
            && i > 0
            && code.text(i) == b"template"
            && within(i)
            && code.is_word(i + 1)
            && code.text(i + 2) == b"<"
            && code.angle_end(i + 2).is_some_and(|end| code.text(end + 1) == b"(")
        {
            tokens(i, i);
        }
        if !cpp && code.lacks_semicolon(i) {
            // `(int count)` becomes `(int coun);` and `(void)` becomes `(   );`.
            let last = code.tokens[i - 1];
            if !code.is_word(i - 2) || is_qualifier(code.text(i - 2)) || is_builtin_type(code.text(i - 1)) {
                tokens(i - 1, i - 1);
            }
            put.extend([(last.end - 1, b')'), (code.tokens[i].start, b';')]);
        }
        if let Some(end) = Some(i).filter(|&i| cpp && i >= inside).and_then(|i| code.instantiation(i)) {
            tokens(i, end);
            claimed[i..=end].fill(true);
            inside = end + 1;
            continue;
        }
        if let Some(function) = Some(i).filter(|&i| i >= inside).and_then(|i| code.function(i)) {
            // Where another item or the end of the scope follows the last macro, the `;` was in it.
            if (code.text(function.end) == b"}" || code.is_word(function.end) && !matches!(code.text(function.end), b"try" | b"requires"))
                && let Some(&(first, _)) = function.blanked.iter().find(|&&(_, last)| last + 1 == function.end)
            {
                put.push((code.tokens[first].start, b';'));
            }
            for (first, last) in function.blanked {
                tokens(first, last);
            }
            claimed[function.start..function.end].fill(true);
            for at in (function.start..function.end).filter(|&at| cpp && code.text(at) == b"(") {
                angled.extend(code.wrapped_parameters(at));
                for at in code.pointer_parameter(at).into_iter().flatten().chain(code.parameter_macros(at)) {
                    tokens(at, at);
                }
            }
            inside = function.end;
            lines.extend(code.branches_after_head(function.end));
        }
        // The rules below are for what is no function's head.
        if i < inside && claimed[i] {
            old_parameters(i, &mut tokens);
            continue;
        }
        if i >= read && code.starts_line(i) && code.is_word(i) {
            if let Some(declaration) = code.declaration(i) {
                for (first, last) in declaration.blanked {
                    tokens(first, last);
                }
                for word in declaration.words {
                    claimed[word] = true;
                }
                if code.text(declaration.end) == b"(" {
                    angled.extend(code.wrapped_parameters(declaration.end));
                }
                read = declaration.end;
            }
        }
        for (first, last) in
            code.after_class_key(i).into_iter().chain(code.before_keyword(i)).chain(code.after_parameters(i)).chain(code.after_field(i))
        {
            tokens(first, last);
        }
        old_parameters(i, &mut tokens);
        for at in Some(i).filter(|_| cpp).and_then(|i| code.pointer_parameter(i)).into_iter().flatten() {
            tokens(at, at);
        }
        for at in code.empty_pointer(i).into_iter().flatten() {
            tokens(at, at);
        }
        for at in Some(i).filter(|_| cpp).into_iter().flat_map(|i| code.type_in_call(i)) {
            tokens(at, at);
        }
    }
    for (first, last) in code.lone_macros(&claimed) {
        tokens(first, last);
    }
    for (open, close) in angled {
        put.extend([(code.tokens[open].start, b'<'), (code.tokens[close].start, b'>')]);
    }
    let (ends, shortened) = code.statement_ends();
    put.extend(ends);
    lines.extend(shortened);
    let (shared, closed) = code.shared_bodies();
    lines.extend(shared);
    put.extend(closed);
    let unclosed = code.unclosed_calls(&claimed);
    blank.extend(lines);
    if blank.is_empty() && unclosed.is_empty() && put.is_empty() {
        return Cow::Borrowed(src);
    }
    let mut out = src.to_vec();
    let mut before = None;
    for (first, close, several) in unclosed {
        // What only follows other items, and doesn't end a table: `} END(T)`, `T(a, b) = { ... }`.
        let ended =
            |last: usize| before == Some(last) || matches!(code.text(last), b";" | b"{") || code.text(last) == b"}" && code.starts_line(first);
        let alone = code.partner[first + 1] == Some(close) && first.checked_sub(1).is_none_or(ended);
        before = Some(close);
        if cpp && !several || !cpp && alone {
            let (open, end) = (code.tokens[first + 1], code.tokens[close]);
            // `NAME(T)` becomes `NAME( );`, on the lines it was on.
            if let Some(last) = (open.end..end.start).rev().find(|&at| !matches!(src[at], b'\n' | b'\r')) {
                blank.push(open.end..last);
                put.extend([(last, b')'), (end.start, b';')]);
            }
        } else {
            // No edge comes from a table. What stands before the call that ends one, ends here.
            blank.extend(code.tokens[first..=close].iter().map(|t| t.start..t.end));
            put.push((code.tokens[first].start, b';'));
        }
    }
    // Ranges from different rules may overlap; each byte is written once all the same.
    blank.sort_by_key(|r| r.start);
    let mut done = 0;
    for range in blank {
        for b in &mut out[range.start.max(done)..range.end.max(done)] {
            if !matches!(*b, b'\n' | b'\r') {
                *b = b' ';
            }
        }
        done = done.max(range.end);
    }
    for (at, b) in put {
        out[at] = b;
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::extract::extract;
    use crate::lang::common::test_support::parse;
    use crate::model::{EdgeKind, FileIndex, RawRef};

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

    fn index(file: &str, src: &str) -> FileIndex {
        let lang = if file.ends_with(".c") { &C } else { &CPP };
        extract(file, src.as_bytes(), lang).unwrap()
    }

    /// Each node as `kind qualified_name`, in source order.
    fn symbols_in(file: &str, src: &str) -> Vec<String> {
        index(file, src).nodes.iter().map(|n| format!("{} {}", n.kind.as_str(), n.qual_name)).collect()
    }

    fn symbols(src: &str) -> Vec<String> {
        symbols_in("a.cpp", src)
    }

    /// The names marked with `word`.
    fn marked(src: &str, word: &str) -> Vec<String> {
        let refs = index("a.cpp", src).refs;
        let has = |r: &RawRef| Marks::from_raw_ref(r).is_some() && r.qualifier.as_deref().unwrap().split(' ').any(|w| w == word);
        refs.iter().filter(|r| has(r)).map(|r| r.name.clone()).collect()
    }

    fn signatures(src: &str) -> Vec<String> {
        index("a.cpp", src).nodes.into_iter().map(|n| n.signature).collect()
    }

    /// The references of one kind, as `name` or `qualifier name`.
    fn refs(src: &str, kind: EdgeKind) -> Vec<String> {
        let refs = index("a.cpp", src).refs.into_iter().filter(|r| r.kind == kind);
        refs.map(|r| r.qualifier.map_or(r.name.clone(), |q| format!("{q} {}", r.name))).collect()
    }

    fn prepared(src: &str) -> String {
        let out = CPP.prepare(src.as_bytes());
        assert_eq!(out.len(), src.len());
        String::from_utf8(out.into_owned()).unwrap()
    }

    #[test]
    fn declarators_tell_functions_from_variables() {
        let src = "int (*fp)(int);\nint (*get(void))(int);\nchar **f(void);\nint a, *b = 0;\nvoid (g)(int x);\n";
        assert_eq!(symbols(src), ["variable fp", "function get", "function f", "variable a", "variable b", "function g"]);
        assert_eq!(symbols_in("a.c", "int (lua_gettop)(lua_State *L);\n"), ["function lua_gettop"]);
        assert_eq!(symbols_in("a.c", "LUA_API int (lua_gettop)(lua_State *L);\n"), ["function lua_gettop"]);
    }

    #[test]
    fn a_parenthesized_name_after_a_macro_is_a_prototype_in_both_languages() {
        let src = "LUA_API int (lua_gettop) (lua_State *L);\n";
        for file in ["a.c", "a.h"] {
            let index = index(file, src);
            assert_eq!(symbols_in(file, src), ["function lua_gettop"]);
            assert_eq!(index.nodes[0].signature, "LUA_API int (lua_gettop) (lua_State *L)");
            let marks: Vec<Marks> = index.refs.iter().filter_map(Marks::from_raw_ref).collect();
            assert!(marks.len() == 1 && marks[0].declaration);
        }
    }

    #[test]
    fn names_are_whole_and_qualified_ones_have_a_receiver() {
        let src = "struct A {\n  ~A();\n  bool operator <(const A&) const;\n  int operator<<(int);\n  void operator()();\n  int operator[](int);\n  operator bool() const;\n};\n\
                   void* operator new(size_t);\nlong long operator \"\"_kb(unsigned long long);\nvoid ns::Foo<T>::get() {}\n";
        assert_eq!(
            symbols(src),
            [
                "struct A",
                "method A::~A",
                "method A::operator<",
                "method A::operator<<",
                "method A::operator()",
                "method A::operator[]",
                "method A::operator bool",
                "function operator new",
                "function operator\"\"_kb",
                "method ns::Foo::get",
            ]
        );
    }

    #[test]
    fn templates_and_braceless_linkage_are_part_of_the_definition() {
        let src = "template <class T>\nvoid f(T) {}\nextern \"C\" int g(void);\nextern \"C\" { int h(void); }\n";
        assert_eq!(signatures(src), ["template <class T> void f(T)", "extern \"C\" int g(void)", "int h(void)"]);
        assert_eq!(index("a.cpp", src).nodes[0].span.start_line, 1);
    }

    #[test]
    fn kinds_follow_the_declaration() {
        let src = "void def() {}\nvoid proto();\nstruct S { S(const S&) = delete; void m(); virtual void v() = 0; };\nunion U { int x; };\n\
                   enum E { X };\nclass K { class Fwd; friend class Other; };\nstruct Later;\nenum class Sized : int;\n\
                   struct Used *p;\nstruct Ret make(void);\n";
        assert_eq!(
            symbols(src),
            [
                "function def",
                "function proto",
                "struct S",
                "method S::S",
                "method S::m",
                "method S::v",
                "union U",
                "enum E",
                "class K",
                "class K::Fwd",
                "struct Later",
                "enum Sized",
                "variable p",
                "function make",
            ]
        );
        assert_eq!(marked(src, "declaration"), ["proto", "m", "v", "Fwd", "Later", "Sized", "make"]);
    }

    #[test]
    fn typedefs_and_aliases() {
        let src = "typedef struct { int x; } Name, *NameP;\ntypedef struct Foo { int x; } Foo;\ntypedef struct Bar Bar;\n\
                   typedef enum { A } Mode;\ntypedef unsigned long u64;\ntypedef int (*Fn)(int);\nusing V = int;\n";
        assert_eq!(
            symbols(src),
            ["struct Name", "type_alias NameP", "struct Foo", "struct Bar", "enum Mode", "type_alias u64", "type_alias Fn", "type_alias V"]
        );
        assert_eq!(marked(src, "declaration"), ["Bar"]);
        assert_eq!(signatures(src)[..2], ["typedef struct Name, *NameP", "typedef struct Name, *NameP"]);
        assert_eq!(signatures("typedef struct {\n  int x;\n} Name;\n"), ["typedef struct Name"]);
    }

    #[test]
    fn variables_constants_macros_namespaces_and_concepts() {
        let src = "const char *p;\nconst char *const q = 0;\nconst int a[] = {1};\nconstexpr auto k = 2;\nextern int e;\nextern int f = 1;\n\
                   int Foo::count = 0;\n#define N 1\n#define SQ(x) ((x)*(x))\nnamespace a::b { int v; }\ntemplate<class T> concept Big = true;\n";
        assert_eq!(
            symbols(src),
            [
                "variable p",
                "constant q",
                "constant a",
                "constant k",
                "variable e",
                "variable f",
                "variable Foo::count",
                "macro N",
                "macro SQ",
                "module a::b",
                "variable a::b::v",
                "trait Big",
            ]
        );
        assert_eq!(marked(src, "declaration"), ["e"]);
    }

    #[test]
    fn internal_linkage() {
        let src = "static void f() {}\nstatic int v;\nnamespace { struct S { void m(); }; namespace in { int deep; } }\n\
                   struct T { static void g(); static int s; };\nvoid h() {}\n";
        assert_eq!(marked(src, "internal"), ["f", "v", "S", "m", "in", "deep"]);
    }

    #[test]
    fn a_blanked_macro_is_part_of_the_definition() {
        for lang in [&C, &CPP] {
            let src = "int before;\nLUA_API int (lua_gettop) (lua_State *L);\n  JSON(char *) parse(int a) { return 0; }\nSOME_MACRO\nint last;\n";
            let ix = extract("a.h", src.as_bytes(), lang).unwrap();
            let found: Vec<_> = ix
                .nodes
                .iter()
                .map(|n| (n.name.as_str(), n.signature.as_str(), &src[n.span.start_byte as usize..n.span.end_byte as usize]))
                .collect();
            assert_eq!(
                found,
                [
                    ("before", "int before", "int before;"),
                    ("lua_gettop", "LUA_API int (lua_gettop) (lua_State *L)", "LUA_API int (lua_gettop) (lua_State *L);"),
                    ("parse", "JSON(char *) parse(int a)", "JSON(char *) parse(int a) { return 0; }"),
                    ("last", "int last", "int last;"),
                ]
            );
        }
        assert_eq!(marked("LUA_API int (lua_gettop) (lua_State *L);\n", "declaration"), ["lua_gettop"]);
    }

    #[test]
    fn a_defaulted_member_out_of_line_is_a_definition() {
        assert_eq!(marked("struct Foo { ~Foo(); };\nFoo::~Foo() = default;\n", "declaration"), ["~Foo"]);
    }

    #[test]
    fn a_defines_signature_has_no_comment() {
        assert_eq!(signatures("#define N 1 /* one */\n#define M 2 // two\n"), ["#define N 1", "#define M 2"]);
    }

    #[test]
    fn a_pointer_typedef_leaves_the_struct_a_scope() {
        assert_eq!(symbols("typedef struct { struct In { int a; } in; } Out, *OutPtr;\n"), ["struct Out", "type_alias OutPtr", "struct Out::In"]);
    }

    #[test]
    fn constructors() {
        let src = "struct Foo { Foo(); ~Foo(); void Bar(); };\nFoo::Foo() {}\nvoid Foo::Baz() {}\nclass URL { URL(); };\n";
        assert_eq!(marked(src, "constructor"), ["Foo", "Foo", "URL"]);
    }

    #[test]
    fn what_is_not_a_symbol() {
        let src = "struct S { int field; int (*callback)(int); };\nenum E { ENUMERATOR };\nusing ns::x;\n\
                   void f(int param) { int local; void proto(); struct Fwd; typedef int T; struct In { int y; } in; }\n\
                   namespace { }\n#ifdef X\nint a;\n#endif\nextern \"C\" { int b; }\n";
        assert_eq!(symbols(src), ["struct S", "enum E", "function f", "struct f::In", "variable a", "variable b"]);
    }

    #[test]
    fn include_guards_are_not_symbols() {
        let guard = "// c\n#pragma once\n#ifndef G_H\n#define G_H\nint x;\n#endif\n";
        assert_eq!(symbols(guard), ["variable x"]);
        for condition in ["#if !defined(G_H)", "#if !defined G_H"] {
            assert_eq!(symbols(&format!("{condition}\n#define G_H\nint x;\n#endif\n")), ["variable x"]);
        }
        assert_eq!(symbols("#ifndef MAX\n#define MAX 10\n#endif\n"), ["macro MAX"]);
        assert_eq!(symbols("int y;\n#ifndef G\n#define G\nint x;\n#endif\n"), ["variable y", "macro G", "variable x"]);
        assert_eq!(symbols("#ifdef G\n#define G\nint x;\n#endif\n"), ["macro G", "variable x"]);
    }

    #[test]
    fn untyped_definitions_are_macros_or_old_c() {
        assert_eq!(symbols("TEST(Foo,\n     Bar) { run(); }\n"), ["function TEST(Foo, Bar)"]);
        assert_eq!(symbols("main() {}\n"), ["function main"]);
        assert_eq!(symbols("struct S { DECLARE_THINGS(S); };\n"), ["struct S"]);
        let long = format!("TEST({}, B) {{}}\n", "a".repeat(100));
        assert_eq!(index("a.cpp", &long).nodes[0].name.chars().count(), 80);
    }

    #[test]
    fn references_are_the_final_name_and_its_qualifier() {
        let src =
            "void m() {\n  f(); a::b::g<T>(); ::f(); ::a::h(); this->i(); x.j<int>(); p->k(); (*fp)(); make()();\n  new ns::T<int>(); int(1);\n}\n";
        assert_eq!(refs(src, EdgeKind::Calls), ["f", "a::b g", ":: f", "::a h", "this i", ". j", ". k", "make", "ns T"]);
        let bases = "struct D : public ns::Base<int>, Other {};\n";
        assert_eq!(refs(bases, EdgeKind::Implements), ["ns Base", "Other"]);
        let generic = "template <typename T, class... U, int N, template <class> class C, class D = int>\nstruct S : T { T t; U u; C<int> c; D d; Real r; ns::T q; };\n";
        assert_eq!(refs(generic, EdgeKind::References), ["Real", "ns T"]);
        assert!(refs(generic, EdgeKind::Implements).is_empty());
    }

    #[test]
    fn signatures_stop_before_the_body() {
        let src = "struct A : B {\n  A()\n    : x(1) {}\n};\nvoid h() try {} catch (...) {}\nstruct X table[] = {\n  {1},\n};\n\
                   #define MAX(a, b) \\\n  ((a) > (b) ? (a) : (b))\n#define N 1 // one\nint n = 3;\n";
        assert_eq!(signatures(src), ["struct A : B", "A()", "void h()", "struct X table[]", "#define MAX(a, b)", "#define N 1", "int n = 3"]);
    }

    #[test]
    fn docs_are_the_comments_above_not_beside() {
        let doc = |src: &str| index("a.cpp", src).nodes.last().unwrap().doc.clone();
        assert_eq!(doc("/*! Bang. */\nint a;\n").as_deref(), Some("Bang."));
        assert_eq!(doc("//! One\n//! two\nint a;\n").as_deref(), Some("One\ntwo"));
        assert_eq!(doc("int a; // trailing\nint b;\n"), None);
        assert_eq!(doc("///< of a\n//!< more\n/**< and */\nint b;\n"), None);
        assert_eq!(doc("/// T\ntemplate <class T>\nvoid f();\n").as_deref(), Some("T"));
        assert_eq!(doc("/// C\nextern \"C\" int f(void);\n").as_deref(), Some("C"));
        assert_eq!(doc("/// S\ntypedef struct Foo { int x; } Foo;\n").as_deref(), Some("S"));
        assert_eq!(doc("/// v\nstruct S { int x; } v;\n").as_deref(), Some("v"));
    }

    #[test]
    fn includes_and_usings_are_imports() {
        let src = "#include \"a/b.h\"\n#include <a/b.h>\n#include CONFIG_H\nusing namespace a::b;\nusing a::b::f;\nnamespace fs = a::b;\nusing enum E;\n\
                   void g() { using x::y; }\n";
        let tree = parse(&CPP, src);
        let imports: Vec<_> = CPP.imports(tree.root_node(), src.as_bytes()).into_iter().map(|i| (i.local, i.module, i.symbol, i.line)).collect();
        let import = |local: &str, module: &str, symbol: Option<&str>, line| (local.to_string(), module.to_string(), symbol.map(String::from), line);
        assert_eq!(
            imports,
            [
                import("*", "\"a/b.h\"", None, 1),
                import("*", "<a/b.h>", None, 2),
                import("*", "a::b", None, 4),
                import("f", "a::b", Some("f"), 5),
                import("fs", "a::b", None, 6),
                import("y", "x@g#8", Some("y"), 8),
            ]
        );
    }

    #[test]
    fn r1_blanks_a_macro_between_class_and_name() {
        assert_eq!(prepared("class API Foo {};"), "class     Foo {};");
        assert_eq!(prepared("struct ALIGN(8) S final {};"), "struct          S final {};");
        for kept in ["class URL final {};", "class URL : public B {};", "struct STAT st;", "enum class E {};"] {
            assert_eq!(prepared(kept), kept);
        }
        assert_eq!(symbols("class EXPORT_API Y {};\n"), ["class Y"]);
    }

    #[test]
    fn r2_blanks_a_line_holding_only_a_macro() {
        assert_eq!(prepared("BEGIN_NS\nint a;\n  Q_OBJECT\nvoid f();"), "        \nint a;\n          \nvoid f();");
        assert_eq!(prepared("#include <a>\nAPI\nint a;"), "#include <a>\n   \nint a;");
        assert_eq!(prepared("/* c */\nONE\nTWO\nint a;"), "/* c */\n   \n   \nint a;");
        let kept = ["enum { A,\nBB\n};", "int x =\nVALUE\n;", "{\nFIRST\n, b }", "{\nCALL\n(1); }", "a = b\nMASK\n| c;", "int\nNAME\n= 1;"];
        for kept in kept {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn r3_blanks_a_macro_before_a_type() {
        assert_eq!(prepared("EXPORT int foo(void);"), "       int foo(void);");
        assert_eq!(prepared("static API const char *foo(void);"), "static     const char *foo(void);");
        assert_eq!(prepared("LUA_API int (lua_gettop) (lua_State *L);"), "        int  lua_gettop  (lua_State *L);");
        assert_eq!(prepared("int (lua_gettop) (lua_State *L);"), "int (lua_gettop) (lua_State *L);");
        for kept in ["FILE *fp;", "BOOL foo(void);", "BOOL foo (void);", "HANDLE h;", "x = A B c;"] {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn r4_unwraps_a_type_in_a_macro() {
        assert_eq!(prepared("CJSON_PUBLIC(cJSON *) cJSON_Parse(int x);"), "             cJSON *  cJSON_Parse(int x);");
        for kept in ["CHECK(a == b) done(1);", "  x = CAST(int) f(1);", "DECLARE(Foo) bar;"] {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn r5_blanks_a_macro_before_a_body() {
        assert_eq!(prepared("void f() NOEXCEPT {}"), "void f()          {}");
        assert_eq!(prepared("void f() REQUIRES(mu) {}"), "void f()              {}");
        assert_eq!(prepared("void f() NOEXCEPT;"), "void f()         ;");
        for kept in ["x = f() NOEXCEPT;", "void f() override {}"] {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn prepare_leaves_comments_literals_and_directives_alone() {
        let src = "// class API Foo {\n/*\nEXPORT int f();\n*/\nchar *s = \"class API Foo {\";\nauto r = R\"x(\n)\"\nEXPORT int f();\n)x\";\n\
                   #define D \\\n  class API Foo {\nint n = 1'000; char c = '\\'';\n";
        assert!(matches!(CPP.prepare(src.as_bytes()), Cow::Borrowed(_)));
    }

    #[test]
    fn prepare_takes_linear_time() {
        let src = "MACRO(".repeat(100_000) + &"\nA B\n".repeat(100_000);
        assert_eq!(CPP.prepare(src.as_bytes()).len(), src.len());
    }

    #[test]
    fn crlf_gives_the_same_names_and_clean_signatures() {
        let src = "#define N 1\n/// Doc\n/// two\nstruct S {\n  void f();\n};\nAPI\nint g(int a,\n      int b) {}\n";
        let crlf = src.replace('\n', "\r\n");
        assert_eq!(symbols(&crlf), symbols(src));
        assert_eq!(signatures(&crlf), signatures(src));
        assert_eq!(index("a.cpp", &crlf).nodes[1].doc.as_deref(), Some("Doc\ntwo"));
    }

    #[test]
    fn a_syntax_error_in_one_function_leaves_the_others() {
        let found = symbols("void a() {}\nvoid b() { int = ; ) }\nvoid c() {}\n");
        assert!(found.contains(&"function a".to_string()) && found.contains(&"function c".to_string()), "{found:?}");
    }

    #[test]
    fn a_struct_in_an_alias_or_variable_is_not_named_under_it() {
        let src = "typedef struct Foo { struct In { int x; } i; } Bar;\nstruct S { struct T { int y; } t; } v;\n";
        assert_eq!(symbols(src), ["type_alias Bar", "struct Foo", "struct Foo::In", "variable v", "struct S", "struct S::T"]);
    }

    #[test]
    fn r1_takes_a_forward_declaration_but_not_a_variable() {
        assert_eq!(symbols("class MY_EXPORT Foo;\nstruct API_EXPORT Bar;\n"), ["class Foo", "struct Bar"]);
        assert_eq!(marked("class MY_EXPORT Foo;\n", "declaration"), ["Foo"]);
        assert_eq!(prepared("struct STAT st;"), "struct STAT st;");
    }

    #[test]
    fn a_word_that_may_be_the_return_type_stays() {
        let src = "DWORD\nhelper(int x)\n{ return x; }\nBOOL\nWINAPI\nOpenIt(int x) { return x; }\nDWORD\nhelper2(int x);\n";
        for file in ["a.c", "a.cpp"] {
            assert_eq!(symbols_in(file, src), ["function helper", "function OpenIt", "function helper2"]);
        }
        assert_eq!(signatures(src)[0], "DWORD helper(int x)");
    }

    #[test]
    fn a_macro_is_blanked_only_where_a_type_is_left() {
        let src = "static U32 const kPrime = 5;\nBYTE const *getp(void) { return 0; }\nU32 API get(void);\n";
        assert_eq!(symbols_in("a.c", src), ["constant kPrime", "function getp", "function get"]);
        assert_eq!(refs(src, EdgeKind::References), ["U32", "BYTE", "U32"]);
        let class = "struct S {\n  T1 const& get() const { return x; }\n  BYTE const *raw();\n};\n";
        assert_eq!(symbols(class), ["struct S", "method S::get", "method S::raw"]);
        assert_eq!(signatures(class)[0], "struct S");
        assert_eq!(prepared("int WINAPI f(void);"), "int        f(void);");
        assert_eq!(prepared("API FILE *f(void);"), "    FILE *f(void);");
    }

    #[test]
    fn macros_after_a_parameter_list_are_not_the_name() {
        let src = "class M {\n  void a() EXCLUSIVE_LOCKS_REQUIRED(mutex_);\n  int b() GUARDED_BY(mu);\n  virtual void c() LOCKS(mu) = 0;\n  \
                   M() NOEXC = default;\n  void d() ATTR = delete;\n  void e() const OVERRIDE_M override;\n  void f() ACQUIRE(mu) RELEASE(mu2);\n  \
                   auto g() -> int;\n};\n";
        assert_eq!(
            symbols(src),
            ["class M", "method M::a", "method M::b", "method M::c", "method M::M", "method M::d", "method M::e", "method M::f", "method M::g"]
        );
        let c = "void logc(const char *f, ...) PRINTF_FORMAT(1, 2);\nint plainc(int a) NOTHROW;\n";
        assert_eq!(symbols_in("a.c", c), ["function logc", "function plainc"]);
    }

    #[test]
    fn a_macro_call_of_its_own_stays_a_reference() {
        let src = "DEFINE_int32(x, 1, \"h\")\nTEST(Foo, Bar) { run2(); }\nvoid f(int a) {\n  if (a) FOREACH(a, b) { run(2); }\n  ASSERT(a)\n  runx(a);\n}\n";
        assert_eq!(symbols(src), ["function TEST(Foo, Bar)", "function f"]);
        assert_eq!(refs(src, EdgeKind::Calls), ["run2", "FOREACH", "run", "ASSERT", "runx"]);
        let in_c = index("a.c", "void f(int a) {\n  ASSERT(a)\n  runx(a);\n}\n").refs;
        let calls: Vec<_> = in_c.iter().filter(|r| r.kind == EdgeKind::Calls).map(|r| r.name.as_str()).collect();
        assert_eq!(calls, ["ASSERT", "runx"]);
        let above = "void g() {\n  BEGIN(setup())\n  struct T { int x; };\n}\n";
        assert_eq!(prepared(above), above);
    }

    #[test]
    fn a_macro_before_a_class_or_template_never_names_a_symbol() {
        let src = "namespace fmt {\n// Exports.\nFMT_BEGIN_EXPORT\n\ntemplate <typename T>\nclass facet {\n  virtual int put(int x) const;\n};\n\
                   FMT_END_EXPORT\n}\nFMT_BEGIN_NAMESPACE\nFMT_EXPORT template <typename T> class store {\n  void clear() { if FMT_CONSTEXPR20 (T::v) {} }\n};\n\
                   int after();\n";
        assert_eq!(
            symbols(src),
            ["module fmt", "class fmt::facet", "method fmt::facet::put", "class store", "method store::clear", "function after"]
        );
        assert_eq!(
            symbols("namespace n {\nEX template <typename T> class Tc { T t; };\nint after();\n}\n"),
            ["module n", "class n::Tc", "function n::after"]
        );
    }

    #[test]
    fn a_macro_before_a_constructor_is_blanked() {
        let src = "struct H {\n  int a;\n  CONSTX H(int n) : a(n) {}\n  CONSTX INLINE H() : a(0) {}\n  API ~H();\n  CONSTX operator bool() const;\n  CONSTX auto operator*() -> H& { return *this; }\n};\n";
        assert_eq!(symbols(src), ["struct H", "method H::H", "method H::H", "method H::~H", "method H::operator bool", "method H::operator*"]);
        assert_eq!(signatures(src)[1], "CONSTX H(int n)");
    }

    /// Five of these in a row cost gtest.h its `namespace testing`.
    #[test]
    fn a_macro_call_with_a_bare_operator_does_not_cost_the_namespace() {
        for calls in ["HELPER_(NE, !=)\nHELPER_(LE, <=)\nHELPER_(LT, <)", "OP(+)", "OP(<<, shl)", "OP(int, *, mul)\nOP(int, &&, and)"] {
            let src = format!("namespace n {{\nint a();\n{calls}\nint b();\nclass C {{ void m(); }};\n}}\nint after();\n");
            let want = ["module n", "function n::a", "function n::b", "class n::C", "method n::C::m", "function after"];
            assert_eq!(symbols(&src), want, "{calls}");
        }
        assert!(matches!(C.prepare(b"int a(void);\nOP(+)\nint b(void);\n"), Cow::Borrowed(_)));
        // Operators with something to work on are read as they are.
        for call in ["CHECK_(-1, a)", "CHECK_(&x)", "CHECK_(*p, !q)", "CHECK_(a, b < c)", "CHECK_(int*, T&)"] {
            let src = format!("int a();\n{call}\nint b();\n");
            assert!(matches!(CPP.prepare(src.as_bytes()), Cow::Borrowed(_)), "{call}");
        }
    }

    #[test]
    fn an_unreadable_pragma_does_not_cost_the_declarations_after_it() {
        let src = "PRAGMA_CLANG(diagnostic error \"-Wreturn\")\nPRAGMA_MSVC(warning(push))\nenum class R { a, b };\nclass context;\n";
        assert_eq!(symbols(src), ["enum R", "class context"]);
        assert_eq!(prepared("REGISTER(a, b)\nint x;"), "REGISTER(a, b)\nint x;");
    }

    #[test]
    fn a_doc_comment_reaches_past_a_blanked_line() {
        let index = index("a.h", "/** D */\nEXPORT_API\nint foo2(int a);\n");
        assert_eq!(index.nodes[0].doc.as_deref(), Some("D"));
    }

    #[test]
    fn a_long_continued_define_is_read_once() {
        // The lexer looks for a comment at every step it takes, so those looks are its work: no
        // more than a few for each byte, however long the define is.
        for line in ["  x(); \\\n", "  x(\"s\", 'c'); /* c */ \\\n", "  x(); \\\r\n", "  /* a\n b */ x(); // c \\\n"] {
            for lines in [500, 4_000] {
                let define = "#define M \\\n".to_string() + &line.repeat(lines) + "  y()\n";
                let src = define.repeat(2) + "int z;\n";
                let before = STEPS.get();
                // Only a comment that more of the macro follows on its line is blanked.
                let as_it_was = matches!(CPP.prepare(src.as_bytes()), Cow::Borrowed(_));
                assert_eq!(as_it_was, !line.contains("/* c */"));
                let steps = STEPS.get() - before;
                assert!(steps > lines && steps < 3 * src.len(), "{line:?}, {lines} lines: {steps} steps for {} bytes", src.len());
            }
        }
    }

    #[test]
    fn a_friend_belongs_to_the_namespace() {
        let src = "namespace n { class Foo { friend Foo make(int); friend bool operator==(Foo a, Foo b) { return true; }\n\
                   template <class T> friend void tf(T t); friend class Other; void go(); }; }\n";
        assert_eq!(symbols(src), ["module n", "class n::Foo", "function n::make", "function n::operator==", "function n::tf", "method n::Foo::go"]);
        assert_eq!(marked(src, "declaration"), ["make", "tf", "go"]);
        assert_eq!(signatures(src)[2..5], ["friend Foo make(int)", "friend bool operator==(Foo a, Foo b)", "template <class T> friend void tf(T t)"]);
        assert_eq!(symbols("class A { friend void f(); };\n"), ["class A", "function f"]);
    }

    #[test]
    fn a_friend_with_a_qualified_name_is_no_symbol() {
        for friend in [
            "friend void a::helper();",
            "friend void a::A::helper();",
            "friend void ::helper();",
            "friend T *Y::Nested::get(int);",
            "friend a::A::A();",
            "friend a::A::~A();",
            "friend bool a::operator==(int, int);",
            "template <class T> friend void a::B<T>::f(T);",
        ] {
            assert_eq!(
                symbols(&format!("namespace b {{ class Y {{ {friend} int z(); }}; }}\n")),
                ["module b", "class b::Y", "method b::Y::z"],
                "{friend}"
            );
        }
    }

    #[test]
    fn a_function_on_a_namespace_is_no_method() {
        assert_eq!(symbols("namespace a::b { void f(); }\nvoid a::b::f() {}\n").last().unwrap(), "function a::b::f");
        assert_eq!(symbols("using namespace a;\nvoid a::f() {}\n"), ["function a::f"]);
        assert_eq!(symbols("namespace c = a::b;\nvoid c::f() {}\n").last().unwrap(), "function c::f");
        assert_eq!(symbols("void Foo::f() {}\n"), ["method Foo::f"]);
        assert_eq!(symbols("namespace n { struct Foo { void f(); }; }\nvoid n::Foo::f() {}\n").last().unwrap(), "method n::Foo::f");
    }

    #[test]
    fn a_macro_has_no_scope() {
        for file in ["a.c", "a.h"] {
            assert_eq!(symbols_in(file, "void f(void) {\n#define N 3\n  g(N);\n}\n"), ["function f", "macro N"]);
        }
        assert_eq!(symbols("struct S {\n#define S_MAX 1\n  int a;\n};\n"), ["struct S", "macro S_MAX"]);
    }

    #[test]
    fn no_symbol_has_an_empty_name() {
        for file in ["a.c", "a.h"] {
            assert_eq!(symbols_in(file, "typedef struct { int x; } ;\nint after;\n"), ["variable after"]);
        }
    }

    #[test]
    fn references_come_from_the_declarator_they_are_in() {
        let from = |src: &str| -> Vec<String> {
            let refs = index("a.c", src).refs;
            refs.iter().filter(|r| r.kind.is_reference()).map(|r| format!("{} {}", r.from, r.name)).collect()
        };
        assert_eq!(from("typedef struct { struct Foo *f; } Bar, *PBar;\n"), ["a.c::Bar Foo"]);
        assert_eq!(from("int a = f(), b = g();\n"), ["a.c::a f", "a.c::b g"]);
        assert_eq!(from("struct Foo x, y;\n"), ["a.c::x Foo", "a.c::y Foo"]);
        assert_eq!(from("typedef struct Foo Bar, *PBar;\n"), ["a.c::Bar Foo", "a.c::PBar Foo"]);
    }

    #[test]
    fn signatures_leave_out_every_body() {
        assert_eq!(signatures("A::A() try : x(1) { m(); } catch (...) { int leaked; }\n"), ["A::A()"]);
        assert_eq!(signatures("void A::f() try { m(); } catch (...) { }\n"), ["void A::f()"]);
        assert_eq!(signatures("auto cmp = [](int a, int b) { int secret = a; return secret < b; };\n"), ["auto cmp = [](int a, int b)"]);
        assert_eq!(signatures("Point p = Point{1, 2};\nint n = f(1);\n"), ["Point p = Point", "int n = f(1)"]);
    }

    #[test]
    fn backslashes_in_an_include_are_slashes() {
        assert_eq!(index("a.c", "#include \"sub\\w.h\"\n").refs[0].qualifier.as_deref(), Some("\"sub/w.h\""));
    }

    type Shape<'a> = &'a dyn Fn(usize) -> String;

    /// Looking up from every node with `Node::parent` made these cubic, and climbing to the root
    /// from every node is quadratic. What is counted is [`Ancestry::above`], which finds what is
    /// around a node: four times the depth may take about four times as many, and not the sixteen
    /// of a quadratic walk. Steps through [`Ancestry::parent`], `ancestors` and `templates`, and the
    /// extractor's own walks, are not counted; a search among those that went to the root from every
    /// node would only show in how long the last file here takes.
    #[test]
    fn time_grows_with_the_depth_of_a_file_and_no_faster() {
        let sum = |n: usize| format!("int s(void) {{ return {}; }}\n", vec!["g(1)"; n].join(" + "));
        let chain = |n: usize| format!("void f(int a) {{ {} g(); }}\n", "if (a) g(); else ".repeat(n));
        let blocks = |n: usize| format!("void f(int a) {{ {} T t; g(); {} }}\n", "{ g(); ".repeat(n), "}".repeat(n));
        let lambdas = |n: usize| format!("void f() {{ {} g(); {} }}\n", "h([&] { ".repeat(n), "});".repeat(n));
        let spaces = |n: usize| format!("{}int x;{}\n", "namespace n { ".repeat(n), "}".repeat(n));
        let shapes: [(&str, Shape, usize); 5] =
            [("sum", &sum, 1), ("else if", &chain, 1), ("blocks", &blocks, 1), ("lambdas", &lambdas, 1), ("namespaces", &spaces, 401)];
        let climbs = |src: &str| {
            let before = crate::lang::ancestry::climbs();
            index("a.cpp", src);
            crate::lang::ancestry::climbs() - before
        };
        for (name, make, found) in shapes {
            let (small, large) = (make(100), make(400));
            assert_eq!(symbols(&large).len(), found, "{name}");
            let (few, many) = (climbs(&small), climbs(&large));
            assert!(few > 0 && many < few * 5, "{name}: {few} for 100 and {many} for 400");
        }
        let spaces = spaces(1000);
        assert_eq!(symbols(&spaces).len(), 1001);
    }

    /// Every file kind, since the C grammar and the C++ one read these differently.
    fn in_each(src: &str, expected: &[&str]) {
        for file in ["a.c", "a.h", "a.cpp"] {
            assert_eq!(symbols_in(file, src), expected, "{file}: {src}");
        }
    }

    #[test]
    fn a_lone_macro_and_a_lone_type_are_told_apart() {
        let definitions = [
            "FORCE_INLINE_TEMPLATE\nU32 f(int a)\n{ return 1; }\n",
            "MAC_A\nMAC_B\nU32 f(int a) { return 1; }\n",
            "MAC_A\nstatic U32 f(int a) { return 1; }\n",
            "static MAC_A\nU32 f(int a) { return 1; }\n",
            "DWORD\nf(int x)\n{ return x; }\n",
            "BOOL\nWINAPI\nf(int x) { return x; }\n",
            "static\nDWORD\nf(void) { return 0; }\n",
            "MAC_A\nDWORD\nWINAPI\nf(int x) { return x; }\n",
            "MAC_A(2)\nU32 f(int a) { return 1; }\n",
        ];
        for src in definitions {
            in_each(src, &["function f"]);
            let prototype = format!("{};\n", &src[..src.find('{').unwrap_or(0)].trim_end());
            in_each(&prototype, &["function f"]);
        }
        in_each("MAC_A\nint x;\nDWORD\ny;\n", &["variable x", "variable y"]);
        assert_eq!(signatures("MAC_A\nU32 f(int a);\n"), ["U32 f(int a)"]);
    }

    #[test]
    fn a_macro_call_before_a_name_is_not_the_name() {
        let src = "JEM_EXPORT size_t JEM_NOTHROW\nJEM_ATTR(pure)\nna(size_t size, int flags) {\n  size_t u = 1;\n  return u;\n}\n\
                   void JEM_NOTHROW *\nJEM_ATTR(malloc) JEM_SIZE(1)\nva(size_t size) { return 0; }\n";
        in_each(src, &["function na", "function va"]);
        assert_eq!(signatures(src)[0], "JEM_EXPORT size_t JEM_NOTHROW JEM_ATTR(pure) na(size_t size, int flags)");
    }

    #[test]
    fn a_function_pointer_after_a_macro_is_named_by_itself() {
        let src = "JEM_EXPORT\nvoid (*hook)() = NULL;\nJEM_EXPORT void (*hook2)(void) = NULL;\nAPI_X\nchar (*hook3)(int);\n";
        in_each(src, &["variable hook", "variable hook2", "variable hook3"]);
        in_each("void (*hook)() = NULL;\nint (**deep)() = 0;\n", &["variable hook", "variable deep"]);
        assert_eq!(signatures("void (*hook)() = NULL;\n"), ["void (*hook)() = NULL"]);
    }

    #[test]
    fn a_constructor_with_its_macro_on_the_next_line_keeps_its_class() {
        for annotation in ["NOEXCEPT {}", "noexcept;", "MY_NOEXCEPT\n      : a_(1) {}", "ATTR(x) {}"] {
            let src = format!("class RGB {{\n public:\n  RGB(const RGB &o)\n      {annotation}\n  void after();\n}};\n");
            assert_eq!(symbols(&src), ["class RGB", "method RGB::RGB", "method RGB::after"], "{src}");
        }
    }

    #[test]
    fn only_a_whole_last_word_says_a_class_is_exported() {
        let src = "struct DLLIST head;\nstruct API_STATE st;\nstruct S { struct API_ARGS args; };\n";
        in_each(src, &["variable head", "variable st", "struct S"]);
        for export in ["API", "FOO_API", "DLLEXPORT", "X_DLL", "LIB_EXPORTS"] {
            assert_eq!(symbols(&format!("struct {export} Fwd;\n")), ["struct Fwd"], "{export}");
        }
    }

    #[test]
    fn a_member_after_macro_calls_starts_where_it_does() {
        let src = "class W {\n  Q_OBJECT\n  Q_DISABLE_COPY(W)\n  Q_PROPERTY(QString title READ title)\n  /// Doc\n  Q_INVOKABLE void go();\n};\n";
        assert_eq!(symbols(src), ["class W", "method W::go"]);
        assert_eq!(signatures(src)[1], "Q_INVOKABLE void go()");
        assert_eq!(index("a.cpp", src).nodes[1].span.start_line, 6);
    }

    #[test]
    fn annotations_in_a_class_with_parentheses_in_its_head_name_nothing() {
        for head in ["struct alignas(64) Foo", "struct __attribute__((packed)) Foo", "struct __declspec(dllexport) Foo"] {
            let src = format!("{head} {{\n  void a() REQUIRES(mu);\n  int count_ GUARDED_BY(mu);\n  int *p_ PT_GUARDED_BY(mu) = nullptr;\n}};\n");
            assert_eq!(symbols(&src), ["struct Foo", "method Foo::a"], "{src}");
        }
    }

    #[test]
    fn an_annotation_after_a_variable_names_nothing() {
        let fields = "class A {\n  T* const a_ GUARDED_BY(mu);\n  T* b_ GUARDED_BY(mu);\n  const T* const c_ PT_GUARDED_BY(mu);\n  T* const d_;\n  \
                      std::map<int, T> e_ GUARDED_BY(mu);\n  int f_ GUARDED_BY(mu) = 0;\n  int g_[4] GUARDED_BY(mu);\n  T& h_ GUARDED_BY(mu);\n  \
                      mutable int i_ GUARDED_BY(mu){0};\n  int m_[2][3] GUARDED_BY(mu);\n  void z();\n};\n";
        assert_eq!(symbols(fields), ["class A", "method A::z"]);
        let file = "static T* const j GUARDED_BY(mu) = 0;\nint k GUARDED_BY(mu);\nint l[4] GUARDED_BY(mu);\n";
        in_each(file, &["constant j", "variable k", "variable l"]);
        in_each("local void reset OF((state_t));\n", &["function reset"]);
        // These declare the function.
        in_each("int zcall FOO(void);\nint __fast BAR(x);\nlocal int BAZ(int a);\n", &["function FOO", "function BAR", "function BAZ"]);
    }

    #[test]
    fn each_branch_of_an_if_starts_with_the_same_braces_open() {
        let after = "DWORD\nhelper(int x)\n{ return x; }\nvoid logc(const char *f) NOTHROW;\n";
        let flat = "void f(int a) {\n#ifdef X\n  if (a) {\n#elif Y\n  while (a) {\n#else\n  if (!a) {\n#endif\n  }\n}\n";
        let nested = "void f(int a) {\n#ifdef X\n  if (a) {\n#else\n#  ifdef Y\n  while (a) {\n#  else\n  do {\n#  endif\n#endif\n  }\n}\n";
        // The grammar loses `f` itself; what follows must not depend on the braces in it.
        for branches in [flat, nested] {
            let found = symbols(&format!("{branches}{after}"));
            assert!(found.ends_with(&["function helper".to_string(), "function logc".to_string()]), "{found:?}");
        }
        let signature_per_branch = "#ifdef X\nstatic T_RET T_CALL run(void *p)\n#else\nstatic unsigned run(void *p)\n#endif\n{ return 0; }\n";
        for file in ["a.c", "a.cpp"] {
            let found = symbols_in(file, signature_per_branch);
            assert!(!found.is_empty() && found.iter().all(|f| f == "function run"), "{found:?}");
        }
    }

    #[test]
    fn a_function_spelled_like_a_macro_keeps_its_name() {
        for src in ["DWORD\nGET_ID(void)\n{ return 1; }\n", "DWORD\nGET_ID(int x)\n{ return x; }\n", "static MAC_A\nU32 GET_ID(char *p);\n"] {
            in_each(src, &["function GET_ID"]);
        }
    }

    #[test]
    fn a_calling_convention_before_a_qualified_name_is_not_its_scope() {
        let src = "int WINAPI Foo::bar(int x) { return x; }\nint STDCALL Foo::baz(int x) { return x; }\n\
                   void CALLBACK ns::Win::proc(int x) {}\nBOOL\nAPIENTRY\nFoo::qux() { return 1; }\n";
        assert_eq!(symbols(src), ["method Foo::bar", "method Foo::baz", "method ns::Win::proc", "method Foo::qux"]);
    }

    #[test]
    fn a_macro_call_after_a_lone_macro_loses_nothing() {
        let src = "BEGIN_NS\nDEFINE_int32(x, 1, \"h\")\nTEST(Foo, Bar) { run2(); }\n";
        assert_eq!(symbols(src), ["function TEST(Foo, Bar)"]);
        assert_eq!(refs(src, EdgeKind::Calls), ["run2"]);
        assert_eq!(symbols("MAC_A\nMAC_B\nDEFINE_X(y, 2)\nTEST_F(Foo, Baz) {}\n"), ["function TEST_F(Foo, Baz)"]);
    }

    #[test]
    fn macros_that_wrap_or_make_names_are_read_past() {
        // zlib's prototypes for old compilers, and its tables.
        in_each("int ZEXPORT deflate OF((z_streamp s, int flush));\n", &["function deflate"]);
        in_each("local void reset _Z_OF((int s))\n{ }\n", &["function reset"]);
        assert!(symbols("local z_t FAR TABLE(N)[4][256];\nlocal int f(void) { return 0; }\n").contains(&"function f".to_string()));
        in_each("void g(void) {\n  TAIL return;\n}\n", &["function g"]);
        assert_eq!(symbols("int RUN_ALL() MUST_USE;\n"), ["function RUN_ALL"]);
        assert_eq!(symbols("inline ns::json LITERAL_OPERATOR(_json)(const char *s) { return 0; }\n"), ["function LITERAL_OPERATOR"]);
    }

    #[test]
    fn a_class_with_an_attribute_after_its_export_macro_closes_no_namespace() {
        for head in ["class API_ [[nodiscard]] Foo {", "struct API_ [[nodiscard]] [[deprecated(\"x\")]] Foo : public Base {"] {
            let src = format!("namespace n {{\n{head}\n public:\n  void a();\n}};\nstruct After {{}};\n}}\n");
            let found = symbols(&src);
            assert!(found.ends_with(&["method n::Foo::a".to_string(), "struct n::After".to_string()]), "{found:?}");
        }
    }

    /// The names called in each kind of file, with the function each call is in.
    fn calls_in_each(src: &str, expected: &[&str]) {
        for file in ["a.c", "a.h", "a.cpp"] {
            let calls = index(file, src).refs.into_iter().filter(|r| r.kind == EdgeKind::Calls);
            assert_eq!(calls.map(|r| r.name).collect::<Vec<_>>(), expected, "{file}: {src}");
        }
    }

    #[test]
    fn a_lone_macro_in_a_body_leaves_the_call_after_it() {
        calls_in_each("void run(int a) {\n  TRACE_ENTER\n  step(a);\n}\n", &["step"]);
        calls_in_each("void run(int a) {\n  int x = 1;\n  TRACE_ENTER\n\n  TRACE_TWO\n  step(a);\n  step(x);\n}\n", &["step", "step"]);
        calls_in_each("void run(int a) {\n  if (a)\n    TRACE_ENTER\n    step(a);\n  else\n    TRACE_ELSE\n    other(&a);\n}\n", &["step", "other"]);
        calls_in_each(
            "int run(int *a) {\n  for (;;) {\n    LOCK_ALL\n    step(\n      *a);\n    UNLOCK_ALL\n    return done(a);\n  }\n}\n",
            &["step", "done"],
        );
        assert_eq!(
            refs("namespace n { struct S { void run() {\n  TRACE_ENTER\n  ns::step(1);\n  TRACE_EXIT\n  p->go();\n} }; }\n", EdgeKind::Calls),
            ["ns step", ". go"]
        );
        // Where only declarations stand, the word is still the type.
        in_each("DWORD\nstep(int a);\nint after(void);\n", &["function step", "function after"]);
    }

    #[test]
    fn out_of_line_members_of_an_all_caps_template_keep_their_class() {
        assert_eq!(symbols("template <class K, class V> void LRU<K, V>::put(K k, V v) {}\n"), ["method LRU::put"]);
        assert_eq!(symbols("template <> int BST<int>::insert(int x) { return x; }\n"), ["method BST::insert"]);
        assert_eq!(symbols("template <class K, class V> V LRU<K, V>::get(K k) { return V(); }\n"), ["method LRU::get"]);
        assert_eq!(
            symbols("template <int N> void BUF<N + 1, (3 > 2)>::put(int x) {}\nint BUF<4>::take() { return 0; }\n"),
            ["method BUF::put", "method BUF::take"]
        );
        assert_eq!(symbols("template <class K>\nbool ns::SET<A<B<K>>>::has(K x) const { return 1; }\n"), ["method ns::SET::has"]);
        assert_eq!(symbols("template <class K> API typename LRU<K>::NODE *LRU<K>::FIND(K k) { return 0; }\n"), ["method LRU::FIND"]);
        let special = "template <class K> LRU<K>::LRU() {}\ntemplate <class K> LRU<K>::~LRU() {}\ntemplate <class K>\nAPI LRU<K>::LRU(int x) {}\n";
        assert_eq!(symbols(special), ["method LRU::LRU", "method LRU::~LRU", "method LRU::LRU"]);
        assert_eq!(symbols("API bool operator<(int a, B b);\nAPI bool operator<<(A a, int b);\n"), ["function operator<", "function operator<<"]);
    }

    #[test]
    fn an_all_caps_method_is_no_annotation() {
        let members = "Q_INVOKABLE QString ID() const;\nFORCEINLINE FVector UP();\nLLVM_ABI SDValue LEA(SDValue x);\nAPI UINT MAX_SIZE() const noexcept;\n\
                       struct tm GMT(int x);\nstatic FORCEINLINE Vec ONE() { return 1; }\nvirtual API QString KEY(int) const override;\n\
                       LLVM_ABI SDValue SUB(SDValue, const char *);\nQ_INVOKABLE QString\nNAME(void) const;\n";
        let names = ["ID", "UP", "LEA", "MAX_SIZE", "GMT", "ONE", "KEY", "SUB", "NAME"];
        for (before, after, class) in [("class W {\npublic:\n", "};\n", "W"), ("namespace n { struct W {\n", "}; }\n", "n::W")] {
            let found = symbols(&format!("{before}{members}{after}"));
            let methods: Vec<_> = found.iter().filter(|s| s.starts_with("method ")).cloned().collect();
            assert_eq!(methods, names.map(|n| format!("method {class}::{n}")));
            assert!(!found.iter().any(|s| s.ends_with("::tm")), "{found:?}");
        }
        let fields = "Foo m GUARDED_BY(mu);\nFoo *p GUARDED_BY(&mu);\nint a_ GUARDED_BY(mu_), b_;\nUINT n ALIGNED(16);\n\
                      std::vector<int> v GUARDED_BY(this->mu);\nFoo Bar GUARDED_BY(Mu);\n";
        assert_eq!(symbols(&format!("class W {{\n{fields}}};\n")), ["class W"]);
    }

    #[test]
    fn an_annotation_after_the_parameters_is_no_name_however_it_is_spelled() {
        in_each(
            "int WINAPI a5(int x) __nothrow;\nDWORD\na6(int x) __nothrow;\nint a7(int x) __nothrow;\n",
            &["function a5", "function a6", "function a7"],
        );
        in_each(
            "void f(char *s, ...) print_like(1, 2);\nstatic int g(void) __acquires(a) __releases(b);\nint h(int x) notrace;\n",
            &["function f", "function g", "function h"],
        );
        in_each(
            "static INLINE int16_t ct(uint32_t u)\n__contract__(\n  requires(u <= 3)\n  ensures(return_value >= 0)\n)\n{ return u; }\nint after(void);\n",
            &["function ct", "function after"],
        );
        in_each("INTERNAL_API\nvoid poly(int *p)\n__contract__(\n  requires(no_alias(p, 4))\n  assigns(p)\n);\n", &["function poly"]);
        assert_eq!(
            symbols("namespace n { class W {\n  API int f(int x) __nothrow;\n  int g() const __pure { return 1; }\n}; }\n"),
            ["module n", "class n::W", "method n::W::f", "method n::W::g"]
        );
        // The other branch's signature is no annotation.
        in_each("#ifdef A\nint pick(int a)\n#else\nint pick(int a, int b)\n#endif\n{ return 0; }\n", &["function pick", "function pick"]);
        assert_eq!(symbols("template <class T> T h(T x) requires Small<T> { return x; }\n"), ["function h"]);
    }

    #[test]
    fn an_old_definition_with_its_type_on_a_line_of_its_own() {
        in_each("INT\nmain(argc, argv)\n  INT argc;\n  CHAR **argv;\n{ return 0; }\n", &["function main"]);
        in_each("static INT\nrun(a, b)\n  INT a, b;\n{ return 0; }\nint after(void) { return 1; }\n", &["function run", "function after"]);
        in_each(
            "API DWORD\nnext(a) DWORD a[4]; { return a[0]; }\nint\nlast(name, cb)\n  const struct foo *name;\n  int (*cb)();\n{ return 0; }\n",
            &["function next", "function last"],
        );
        in_each("static struct foo *\nfind(name, len)\n  const char *name;\n  int len;\n{ return 0; }\n", &["function find"]);
        // Two declarations and a block of another kind are not one definition.
        in_each("INT first(int a);\nINT b;\nstruct S { int a; };\n", &["function first", "variable b", "struct S"]);
    }

    #[test]
    fn an_all_caps_type_beside_an_annotation_is_referred_to() {
        let src = "__forceinline RGB c1(int x);\n_Noreturn RGB c2(void);\n__init RGB c3(void);\nstatic RGB __init c4(void);\nAPI __inline__ RGB *c5(void);\n";
        in_each(src, &["function c1", "function c2", "function c3", "function c4", "function c5"]);
        assert_eq!(refs(src, EdgeKind::References), ["RGB"; 5]);
        // A type spelled with underscores is the type, and the macro beside it is none.
        assert_eq!(refs("__m128i VECTORCALL v(void);\n__u32 FOO w(void);\n", EdgeKind::References), ["__m128i", "__u32"]);
    }

    #[test]
    fn a_type_in_a_macro_is_read_past_as_result_and_as_parameter() {
        in_each(
            "API STACK_OF(X) *f1(const T *a);\nSTACK_OF(X) *f2(T *a);\nAPI OLD STACK_OF(X) *\nf3(void);\n",
            &["function f1", "function f2", "function f3"],
        );
        in_each(
            "API T *g1(T *a, STACK_OF(X) *b, int c);\nT *g2(STACK_OF(X) *b);\nvoid g3(T *a, STACK_OF(X) *b) { }\n",
            &["function g1", "function g2", "function g3"],
        );
        in_each("typedef STACK_OF(X) *(*lookup_fn)(T *a);\n", &["type_alias lookup_fn"]);
        assert_eq!(symbols("struct Q {\n  STACK_OF(X) *m;\n  STACK_OF(X) *all(T *a);\n};\n"), ["struct Q", "method Q::all"]);
    }

    #[test]
    fn a_macro_call_after_typedef_or_static_is_the_type() {
        for file in ["a.c", "a.h", "a.cpp"] {
            for (src, name) in [
                ("typedef STACK_OF(X) FOO_LIST;\n", "type_alias FOO_LIST"),
                ("typedef LIST_OF(int) FOO_LIST;\n", "type_alias FOO_LIST"),
                ("typedef const MAP_OF(A, B) FOO_MAP;\n", "type_alias FOO_MAP"),
                ("typedef\n  STACK_OF(X)\n  FOO_LIST;\n", "type_alias FOO_LIST"),
                ("typedef STACK_OF(X) *FOO_PTR;\n", "type_alias FOO_PTR"),
                ("typedef STACK_OF(X) foo_list;\n", "type_alias foo_list"),
                ("typedef STACK_OF(X) FOO_LIST PACKED;\n", "type_alias FOO_LIST"),
                ("typedef STACK_OF(X) FOO_LIST ALIGNED(8);\n", "type_alias FOO_LIST"),
                ("typedef int FOO_T ALIGNED(8);\n", "type_alias FOO_T"),
                ("static STACK_OF(X) FOO_LIST = 0;\n", "variable FOO_LIST"),
                ("extern STACK_OF(X) FOO_LIST;\n", "variable FOO_LIST"),
                ("static const STACK_OF(X) FOO_LIST[2];\n", "constant FOO_LIST"),
            ] {
                assert_eq!(symbols_in(file, src), [name], "{file}: {src}");
            }
            // With a return type, what follows the parameters still says something about them.
            let src = "typedef int FOO_FN(int x) NOTHROW;\nBOOL INIT(int x) NOTHROW;\nstatic void run(void) UNUSED;\n";
            let found = symbols_in(file, src);
            assert!(!found.iter().any(|s| s.contains("NOTHROW") || s.contains("UNUSED")), "{file}: {found:?}");
        }
    }

    #[test]
    fn a_type_beside_an_unknown_word_and_a_macro_is_referred_to() {
        let forms = [
            "local ATTR crc_t f(int x) { return x; }",
            "ATTR local crc_t f(int x) { return x; }",
            "local NOINLINE ATTR crc_t *f(int x) { return 0; }",
            "quiet ATTR crc_t f(int x) { return x; }",
            "static ATTR quiet crc_t\nf(int x) { return x; }",
            "local ATTR const crc_t *f(int x);",
            "local crc_t f(int x);",
        ];
        for file in ["a.c", "a.h", "a.cpp"] {
            for form in forms {
                let found = index(file, &format!("typedef int crc_t;\n{form}\nint after(void);\n"));
                let names: Vec<_> = found.nodes.iter().map(|n| n.qual_name.as_str()).collect();
                assert_eq!(names, ["crc_t", "f", "after"], "{file}: {form}");
                let types = found.refs.iter().filter(|r| r.kind == EdgeKind::References && r.name == "crc_t").count();
                assert_eq!(types, 1, "{file}: {form}");
            }
        }
        // The type may stand first, and may be spelled like a macro or be a struct's.
        assert_eq!(refs("static u32 ATTR quiet f(void);\n", EdgeKind::References), ["u32"]);
        assert_eq!(refs("local ATTR Z_U8 g(void);\nlocal ATTR struct foo *h(void);\n", EdgeKind::References), ["Z_U8", "foo"]);
        in_each(
            "local ATTR unsigned int f(int x) { return x; }\nlocal int g(void);\nlocal ATTR void h(void) { }\n",
            &["function f", "function g", "function h"],
        );
    }

    #[test]
    fn a_function_after_tables_and_calls_without_semicolons_is_found() {
        let table = |name: &str, end: &str| {
            format!("ASN1_SEQUENCE({name}) = {{\n  ASN1_OPT({name}, a, B),\n  ASN1_OPT({name}, e, C),\n}} ASN1_SEQUENCE_END({name}){end}\n")
        };
        let implement = "IMPLEMENT_FUNCTIONS(NN)\n";
        let before = [
            table("NN", ""),
            table("NN", ";"),
            table("NN", "") + implement,
            table("NN", ";") + implement,
            table("NN", "") + implement + "\n" + &table("MM", "") + implement,
            table("NN", "") + "\n" + implement + "IMPLEMENT_DUP(\n  NN,\n  MM)\n" + &table("MM", ";"),
            implement.repeat(2),
            implement.repeat(3) + "DEFINE_STACK_OF(NN)\n",
            "ASN1_TEMPLATE(NN) =\n  ASN1_EX(0, NN)\nASN1_TEMPLATE_END(NN)\n".to_string() + implement,
        ];
        for file in ["a.c", "a.h", "a.cpp"] {
            for before in &before {
                for head in ["int find(int a)", "static void *find(const T *m,\n    const char *value)", "API DWORD find(void)", "API T *find(T *p)"]
                {
                    let found = index(file, &format!("{before}{head} {{\n  mark(1);\n}}\nvoid mark(int a) {{ }}\n"));
                    let functions: Vec<_> = found.nodes.iter().filter(|n| n.kind == NodeKind::Function).map(|n| n.qual_name.as_str()).collect();
                    assert_eq!(functions, ["find", "mark"], "{file}: {before}{head}");
                    assert!(found.refs.iter().any(|r| r.kind == EdgeKind::Calls && r.name == "mark"), "{file}: {before}{head}");
                }
            }
        }
        in_each("DECLARE(NN)\nDECLARE(MM)\nAPI OLD T *dup(T *p);\nint after(int x);\n", &["function dup", "function after"]);
    }

    #[test]
    fn only_a_call_that_is_an_item_of_its_own_is_closed() {
        let unchanged = [
            "enum E {\n  ITEM(a)\n  ITEM(b)\n  LAST\n};\n",
            "struct S {\n  FIELD(a)\n  FIELD(b)\n  int x;\n};\n",
            "const char s[] =\n  PART(a)\n  PART(b)\n  PART(c);\n",
            "void f(int a) {\n  T s[] = {\n    ITEM(a)\n    ITEM(b)\n  };\n}\n",
            "void f(int a) {\n#if X\n  ADD(1)\n#endif\n#if Y\n  ADD(2)\n#endif\n  g(a);\n}\n",
            "void f(int a) {\n  s =\n    PART(a)\n    PART(b)\n    PART(c);\n}\n",
            "REGISTER(a);\nREGISTER(b);\nint x;\n",
            "TEST(Foo, Bar)\n{ run(); }\n",
        ];
        for language in [&C, &CPP] {
            for src in unchanged {
                assert_eq!(String::from_utf8_lossy(&language.prepare(src.as_bytes())), src);
            }
        }
        let calls = "REGISTER(\r\n  a, b\r\n)\r\nREGISTER(b)\r\nint x;\r\n";
        assert_eq!(String::from_utf8_lossy(&C.prepare(calls.as_bytes())), "REGISTER(\r\n     )\r\n;\r\nREGISTER();\r\nint x;\r\n");
        assert_eq!(prepared("REGISTER(aa)\nREGISTER(bb)\nint x;\n"), "REGISTER(aa)\nREGISTER( );\nint x;\n");
        // In a body each is a statement.
        let checks = "void f(int a) {\n  CHECK(a)\n  CHECK(b)\n  g(a);\n}\n";
        assert_eq!(prepared(checks), "void f(int a) {\n  CHECK(a)\n ;CHECK(b)\n ;g(a);\n}\n");
    }

    #[test]
    fn a_function_after_tables_with_a_callback_is_found() {
        let table = |end: &str| format!("SEQUENCE_cb(NN, check) = {{\n  OPT(NN, a, B),\n  {{1, 2}},\n}} SEQUENCE_END_cb(NN, NN){end}\n");
        let plain = "SEQUENCE_cb(NN, check) = {\n  OPT(NN, a, B),\n};\n".to_string();
        let befores = [table(""), table(";"), table("") + "\nIMPLEMENT(NN)\nIMPLEMENT_DUP(NN)\n", table("") + &table(""), plain];
        for before in befores {
            for head in ["int find(int a)", "static void *find(const T *m)", "API T *find(T *p)"] {
                let src = format!("int first(void) {{ return 1; }}\n{before}{head} {{\n  mark(1);\n}}\nvoid mark(int a) {{ }}\n");
                let found = index("a.c", &src);
                let functions: Vec<_> = found.nodes.iter().filter(|n| n.kind == NodeKind::Function).map(|n| n.qual_name.as_str()).collect();
                assert_eq!(functions, ["first", "find", "mark"], "{before}{head}");
            }
        }
    }

    #[test]
    fn what_a_c_file_holds_for_cpp_alone_is_read_past() {
        for (open, close) in [
            ("#ifdef __cplusplus", "#endif"),
            ("#if defined(__cplusplus)", "#endif"),
            ("# if defined __cplusplus && __cplusplus > 1", "#else\n#endif"),
        ] {
            let src = format!(
                "{open}\nextern \"C\" {{\nnamespace n {{\n#if X\n#endif\n{close}\nint f(void) {{ return g(); }}\n{open}\n}}\n}}\n{close}\nint after(void);\n"
            );
            assert_eq!(symbols_in("a.c", &src), ["function f", "function after"], "{src}");
        }
        // The C branch, and one that C may take too, are the file's.
        let branches = "#ifdef __cplusplus\nclass A;\n#else\nint f(void);\n#endif\n#if defined(__cplusplus) || defined(X)\nint g(void);\n#endif\n#ifdef __cplusplus_x\nint h(void);\n#endif\n";
        assert_eq!(symbols_in("a.c", branches), ["function f", "function g", "function h"]);
        assert_eq!(symbols("#ifdef __cplusplus\nnamespace n { int f(); }\n#endif\n"), ["module n", "function n::f"]);
    }

    #[test]
    fn a_define_among_an_initializers_values_leaves_what_follows() {
        let src =
            "static const node_t all[] = {\n#define OP(m) {NAME(#m), CHILD(named, m##_x)},\nEVERY_ONE\n#undef OP\n  {NAME(\"r\"), CTL(r)}\n};\n";
        for file in ["a.c", "a.h", "a.cpp"] {
            let found = symbols_in(file, &format!("{src}int after(void) {{ return 1; }}\n#define LATER 1\n"));
            assert_eq!(found.len(), 4, "{file}: {found:?}");
            assert!(found[0].ends_with(" all") && found[1..] == ["macro OP", "function after", "macro LATER"], "{file}: {found:?}");
        }
    }

    #[test]
    fn a_prototype_behind_several_macros_is_found_in_every_form() {
        let macros = ["API", "API OLD", "API OLD NOINLINE", "API OLD_FOR(3) NOINLINE"];
        let results = ["PKCS7 *", "const RSA *", "RSA **", "RSA *const *", "int ", "STACK_OF(X) *", "const STACK_OF(X) *", "struct foo *", "DWORD "];
        let parameters = [
            "void",
            "X509 *cert, int flags",
            "X509 *cert, EVP_PKEY *pkey, STACK_OF(X509) *certs, BIO *data, int flags",
            "const STACK_OF(X509) *certs",
            "X509 *cert,\n    STACK_OF(X509) *certs,\n    int (*cb)(int, void *)",
        ];
        for before in macros {
            for result in results {
                for parameters in parameters {
                    for gap in [" ", "\n"] {
                        let one = format!("{before}{gap}{result}made({parameters});\nint after(int x);\n");
                        in_each(&one, &["function made", "function after"]);
                        in_each(&format!("int first(void);\n\n// Makes one.\n{one}"), &["function first", "function made", "function after"]);
                        for file in ["a.h", "a.cpp"] {
                            assert_eq!(
                                symbols_in(file, &format!("namespace n {{\n{one}}}\n")),
                                ["module n", "function n::made", "function n::after"],
                                "{one}"
                            );
                            assert_eq!(
                                symbols_in(file, &format!("class W {{\n public:\n{one}}};\n")),
                                ["class W", "method W::made", "method W::after"],
                                "{one}"
                            );
                            assert_eq!(symbols_in(file, &format!("extern \"C\" {{\n{one}}}\n")), ["function made", "function after"], "{one}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_struct_named_by_its_typedef_is_found_among_macros() {
        for before in ["", "#define mat_eager NS(mat_eager)\n", "REGISTER(a)\nREGISTER(b)\n", "#if !defined(LAZY)\n"] {
            for body in ["{\n  vecl vec[K];\n}", "ALIGNED(32)\n{\n  vecl vec[K];\n}", "{ int a; }"] {
                let after = if before.starts_with("#if") { "\n#endif\n" } else { "\n" };
                for file in ["a.c", "a.h", "a.cpp"] {
                    let src =
                        format!("{before}typedef struct {body} mat_eager;{after}API\nvoid use(mat_eager *m)\n__contract__(\n  requires(ok(m))\n);\n");
                    let found: Vec<_> = symbols_in(file, &src).into_iter().filter(|s| !s.starts_with("macro ")).collect();
                    assert_eq!(found, ["struct mat_eager", "function use"], "{file}: {src}");
                }
            }
        }
    }

    #[test]
    fn what_starts_after_one_call_without_a_semicolon_is_found() {
        let items = [
            ("typedef STACK_OF(NAME) NAMES;", "type_alias NAMES"),
            ("typedef struct st NAMES;", "type_alias NAMES"),
            ("static int f(int x) { return x; }", "function f"),
            ("static NAME *f(STACK_OF(NAME) *x);", "function f"),
            ("extern NAME *f(void);", "function f"),
            ("struct st { int a; };", "struct st"),
            ("struct st *f(NAME *x);", "function f"),
            ("enum en { ONE, TWO };", "enum en"),
        ];
        let cpp_items = [
            ("class API W { };", "class W"),
            ("enum class en { ONE };", "enum en"),
            ("namespace m { }", "module m"),
            ("template <class T> T f(T x) { return x; }", "function f"),
            ("using NAMES = STACK_OF(NAME) *;", "type_alias NAMES"),
        ];
        let calls =
            ["DEFINE_STACK_OF(NAME)", "DEFINE_STACK_OF(NAME)\n", "DEFINE_STACK_OF(NAME) // One.", "DEFINE(\n  NAME,\n  int)", "define_stack(NAME)"];
        for file in ["a.c", "a.h", "a.cpp"] {
            for (item, symbol) in items.iter().chain(cpp_items.iter().filter(|_| file != "a.c")) {
                for call in calls {
                    for before in ["", "int first(void);\n", "#include \"a.h\"\n\n"] {
                        let src = format!("{before}{call}\n{item}\nint after(void);\n");
                        let mut found = symbols_in(file, &src);
                        found.retain(|s| s != "function first" && !s.starts_with("constant "));
                        assert_eq!(found, [*symbol, "function after"], "{file}: {src}");
                    }
                }
            }
        }
        assert_eq!(symbols("namespace n {\nDEFINE(NAME)\ntypedef STACK_OF(NAME) NAMES;\n}\n"), ["module n", "type_alias n::NAMES"]);
        // Not where the call may be the type, or a member.
        for src in ["ATTR(x)\nint f(void);\n", "ATTR(x)\nNAME f(void);\n", "struct S {\n  FIELD(a)\n  static int x;\n};\n"] {
            assert_eq!(prepared(src), src);
        }
        assert_eq!(prepared("DEFINE(NAME)\ntypedef int NAMES;\n"), "DEFINE(   );\ntypedef int NAMES;\n");
    }

    #[test]
    fn a_macro_call_that_is_the_type_is_read_past_whatever_the_names_length() {
        let types = ["X", "NAME", "GENERAL_NAME", "Name", "name_t", "int", "struct st", "const NAME *"];
        for file in ["a.c", "a.h", "a.cpp"] {
            for before in ["", "DEFINE_STACK_OF(NAME)\n", "int first;\n"] {
                for ty in types {
                    for name in ["Ns", "NAMES", "GENERAL_NAMES", "A_MUCH_LONGER_NAME_THAN_THAT", "names_t"] {
                        for (head, tail, kind) in [("typedef", ";", "type_alias"), ("static", " = 0;", "variable"), ("extern", ";", "variable")] {
                            let src = format!("{before}{head} STACK_OF({ty}) {name}{tail}\nint after(void);\n");
                            let mut found = symbols_in(file, &src);
                            found.retain(|s| s != "variable first");
                            assert_eq!(found, [format!("{kind} {name}"), "function after".into()], "{file}: {src}");
                        }
                    }
                }
            }
        }
        let src = "DEFINE_STACK_OF(GENERAL_NAME)\ntypedef STACK_OF(GENERAL_NAME) GENERAL_NAMES;\n";
        assert_eq!(refs(src, EdgeKind::References), ["GENERAL_NAME"]);
        assert_eq!(prepared("typedef MAP_OF(V<A, B>, C) M;\n"), "typedef        V<A, B>     M;\n");
        // The call may say something about the type after it, or be no type.
        for src in ["typedef ALIGNED(X) foo_t BAR;\n", "typedef ALIGNED(16) int foo_t;\n", "static DEFINE_LOCK(name);\n", "x = CAST(T) y;\n"] {
            assert_eq!(prepared(src), src);
        }
    }

    #[test]
    fn a_define_with_a_comment_in_it_is_found_above_a_call() {
        let define = "#define NODE(p)\t\\\nstatic const int p[] = {\t\\\n  ONE(\"a\", 1),\t\\\n  TWO(\"b\", 2)\t\\\n  /* No more. */\t\\\n};\n";
        for file in ["a.c", "a.h", "a.cpp"] {
            for calls in ["NODE(all_of_them)\n", "NODE(all_of_them)\nNODE(others)\n", "NODE(all_of_them);\n"] {
                let src = format!("{define}\n{calls}\nstatic const int last[] = {{\n  {{ONE(\"c\", 1), 2}}\n}};\n");
                assert_eq!(symbols_in(file, &src), ["macro NODE", "constant last"], "{file}: {src}");
            }
        }
    }

    #[test]
    fn a_c_variable_named_like_a_cpp_keyword_keeps_its_type() {
        for name in ["template", "namespace", "using", "new", "delete", "other"] {
            for rest in [";", ", *value;", " = {0};", "[2];", "[2], *value;"] {
                for ty in ["CONF_VALUE", "static CONF_VALUE", "conf_t"] {
                    let src = format!("int get(int x) {{\n  {ty} {name}{rest}\n  return set(&x);\n}}\n");
                    let found = index("a.c", &src);
                    let types: Vec<_> = found.refs.iter().filter(|r| r.kind == EdgeKind::References).map(|r| r.name.as_str()).collect();
                    assert_eq!(types, [ty.trim_start_matches("static ")], "{src}");
                    assert_eq!(found.refs.iter().filter(|r| r.kind == EdgeKind::Calls).count(), 1, "{src}");
                }
            }
        }
        assert_eq!(symbols_in("a.c", "CONF_VALUE template;\nint after(void);\n"), ["variable template", "function after"]);
        assert_eq!(symbols("API template <class T> T f(T x);\nTAIL namespace n { int g(); }\n"), ["function f", "module n", "function n::g"]);
    }

    #[test]
    fn a_word_that_is_a_keyword_in_cpp_only_is_a_name_in_c() {
        let words = [
            "template",
            "class",
            "namespace",
            "typename",
            "using",
            "operator",
            "new",
            "delete",
            "friend",
            "virtual",
            "public",
            "private",
            "protected",
            "explicit",
            "concept",
            "requires",
            "this",
            "try",
            "catch",
            "throw",
            "mutable",
            "export",
            "final",
            "override",
            "noexcept",
            "decltype",
            "typeid",
            "consteval",
            "constinit",
            "co_return",
            "co_await",
            "co_yield",
        ];
        // What the same source gives with an ordinary name, but for that name, and what is left for the parser.
        let seen = |src: &str, word: &str| {
            let found = index("a.c", src);
            let plain = |name: &str| if name == word { "NAME".to_string() } else { name.to_string() };
            let nodes: Vec<_> = found.nodes.iter().map(|n| (n.kind, plain(&n.qual_name))).collect();
            let refs: Vec<_> = found.refs.iter().map(|r| (r.kind, plain(&r.name))).collect();
            let text = String::from_utf8_lossy(&C.prepare(src.as_bytes())).replace(word, "NAME");
            (nodes, refs, text)
        };
        let forms = [
            "CONF_VALUE @;",
            "CONF_VALUE @, *value;",
            "CONF_VALUE a, @;",
            "CONF_VALUE *@ = 0;",
            "static CONF_VALUE @[2];",
            "const CONF_VALUE @ = {0};",
            "conf_t @;",
            "struct st @, *old;",
            "STACK_OF(X) *@;",
        ];
        let file_forms = [
            "typedef CONF_VALUE @;",
            "typedef STACK_OF(X) @;",
            "API CONF_VALUE *@(int x);",
            "API int @(CONF_VALUE a) { return g(a); }",
            "CONF_VALUE @(void) { return 0; }",
            "int WINAPI @(int x);",
            "CONF_VALUE\n@(int x) { return 0; }",
            "API CONF_VALUE *f(CONF_VALUE *@, int b);",
            "int f(CONF_VALUE @) { return g(@); }",
            "int f(@, b)\n  CONF_VALUE @;\n  int b;\n{ return g(b); }",
            "struct st { CONF_VALUE @; CONF_VALUE *b, @2; int (*@3)(int x); };",
            "struct @ { int a; };\nstruct @ *f(struct @ *x);",
            "enum @ { ONE, TWO };",
            "union API @ { int a; };",
            "DEFINE(X)\nstatic CONF_VALUE @;",
            "REGISTER(a)\nREGISTER(b)\nCONF_VALUE @;",
        ];
        let body_forms = [
            "@ = g(1);",
            "@->a = 1;",
            "TRACE_ENTER\n  @ = g(1);",
            "if (x)\n    TRACE\n  g(@);",
            "return @;",
            "return g(@, x);",
            "@(x);",
            "x = (CONF_VALUE)@;",
            "LOCK(a)\n  @(x);",
            "goto @;\n@:\n  g(x);",
            "for (CONF_VALUE *@ = x; @; @ = g(@)) { }",
        ];
        let mut sources: Vec<String> = forms.iter().chain(&file_forms).map(|f| format!("int first(void);\n{f}\nint after(void);\n")).collect();
        sources.extend(forms.iter().chain(&body_forms).map(|f| format!("int run(int x) {{\n  {f}\n  return set(&x);\n}}\nint after(void);\n")));
        let mut wrong = Vec::new();
        for source in &sources {
            let expected = seen(&source.replace('@', "ordinary"), "ordinary");
            for word in words {
                let src = source.replace('@', word);
                let found = seen(&src, word);
                if found != expected {
                    wrong.push(format!("{src}\n  {found:?}\n  {expected:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{} of {}:\n{}", wrong.len(), sources.len() * words.len(), wrong[..wrong.len().min(12)].join("\n"));
    }

    /// A prototype or definition in every form its result, name, parameters and annotations can
    /// take, between two other symbols: one wrong span would take the second with it.
    #[test]
    fn annotations_after_parameters_never_reach_the_code_after_them() {
        let results = ["BOOL ", "RGB *", "const char *", "foo_t ", "struct foo *", "API UINT ", "static BOOL ", "EXPORT Foo *"];
        let names = ["INIT", "init"];
        let parameters = ["HANDLE", "HANDLE, DWORD", "RGB *", "void", "HANDLE h, DWORD d", "const char *, ...", "int (*)(int)", "int (*cb)(HANDLE)"];
        let annotations = ["", " NOTHROW", " PURE NOTHROW", " ATTR(1, 2) PURE", "\n  ATTR(x)", " __nothrow"];
        let mut wrong = Vec::new();
        for file in ["a.c", "a.h", "a.cpp"] {
            for result in results {
                for name in names {
                    for parameters in parameters {
                        for annotation in annotations {
                            for end in [";", "\n{ return 0; }"] {
                                let head = format!("{result}{name}({parameters}){annotation}{end}");
                                let src = format!(
                                    "int first(int);\n{head}\nint mid(int);\nstruct st1 {{ int a; }};\nint after(int x) {{ g(x); return x; }}\n"
                                );
                                let found = symbols_in(file, &src);
                                let named = format!("function {name}");
                                if found != ["function first", &named, "function mid", "struct st1", "function after"] {
                                    wrong.push(format!("{file}: {head}\n    {found:?}"));
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
    }

    const FILES: [&str; 3] = ["a.c", "a.h", "a.cpp"];

    /// What a file refers to as types.
    fn types_in(file: &str, src: &str) -> Vec<String> {
        index(file, src).refs.into_iter().filter(|r| r.kind == EdgeKind::References).map(|r| r.name).collect()
    }

    /// Each head, with a name put in for `NAME`, declares or defines one function between two others,
    /// at file scope and, for C++, in a namespace and in a class. The names are short and long, since
    /// a grammar that guesses decides by length too.
    fn each_is_one_function(heads: &[&str], files: &[&str]) {
        let mut wrong = Vec::new();
        for file in files {
            for head in heads {
                for name in ["GET", "do_q", "GET_THE_WHOLE_OF_IT_FROM_THERE", "do_the_whole_of_it_from_there"] {
                    for end in [";", " { return 0; }"] {
                        let head = format!("{}{end}", head.replace("NAME", name));
                        let mut wraps = vec![("", "", "", "function")];
                        if *file != "a.c" {
                            wraps.extend([("namespace ns {\n", "}\n", "ns::", "function"), ("class Kk {\n", "};\n", "Kk::", "method")]);
                        }
                        for (open, close, scope, kind) in wraps {
                            let src = format!("{open}int first(int);\n{head}\nint after(int x) {{ return x; }}\n{close}int last(int);\n");
                            let mut found = symbols_in(file, &src);
                            found.retain(|s| s != "module ns" && s != "class Kk");
                            let expected = [
                                format!("{kind} {scope}first"),
                                format!("{kind} {scope}{name}"),
                                format!("{kind} {scope}after"),
                                "function last".into(),
                            ];
                            if found != expected {
                                wrong.push(format!("{file}: {open}{head}\n    {found:?}"));
                            }
                        }
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
    }

    #[test]
    fn a_function_is_one_whatever_stands_around_its_type_and_name() {
        each_is_one_function(
            &[
                "static BOOL NAME(HANDLE, DWORD) NOTHROW",
                "EXPORT UINT NAME(HANDLE) PURE",
                "static RGB NAME(RGB) ATTR_CONST",
                "int NAME(int a) __nothrow",
                "int CALL(2) NAME(int a)",
                "__attribute__((pure)) int NAME(int a) LOCKS(mu)",
                "int WINAPI __cdecl NAME(int a)",
                "int WINAPI NAME(RGB, DWORD)",
                "__cdecl RGB NAME(void)",
                "void __declspec(naked) NAME(void)",
                "EXPORT const struct foo *NAME(const struct foo *p)",
                "ALLOC_SIZE(sizeof(int) * 2)\nEXPORT\nstruct foo *\nNAME(RGB, DWORD)",
                "API foo_t *NAME(const char *f, ...) ATTR(1, 2)",
                "XPORT(foo_t) NAME(foo_t *const a, int b)",
                "XPORT(foo_t *)\nATTR_MALLOC\nATTR_ALLOC_SIZE(2)\nNAME(foo_t p, int y)",
                "int NAME(int (*cb)(HANDLE), int (*)(int)) PURE",
                "API unsigned long NAME()",
            ],
            &FILES,
        );
        each_is_one_function(
            &[
                "API Foo NAME(std::string)",
                "API std::vector<Foo> NAME(const std::vector<Foo> &v) NOTHROW",
                "[[nodiscard]] API ns2::Foo NAME(ns2::Foo) noexcept PURE",
                "API Foo &NAME(Foo &&a, Foo UNUSED b)",
            ],
            &["a.h", "a.cpp"],
        );
    }

    #[test]
    fn a_constructor_keeps_its_class_behind_any_macros() {
        for head in ["", "ATTR_X ", "EXPORT CALL(2) ", "EXPORT\n", "ATTR(1, 2)\n", "__declspec(dllexport) "] {
            for parameters in ["int a", "void", "", "const Foo &o", "RGB", "const char *f, ..."] {
                let src = format!("struct Xx {{\n  {head}Xx({parameters}) NOTHROW;\n}};\n{head}Xx::Xx({parameters}) : m(0) {{ }}\nint after(int);\n");
                for file in ["a.h", "a.cpp"] {
                    assert_eq!(symbols_in(file, &src), ["struct Xx", "method Xx::Xx", "method Xx::Xx", "function after"], "{file}: {src}");
                }
            }
        }
        let src = "TPL_DEC\nCLASS_DEC::\nthin_heap(const Foo& o)\n: m(o)\n{ }\nint after(int);\n";
        assert_eq!(symbols(src), ["method CLASS_DEC::thin_heap", "function after"]);
    }

    /// `TRY {` is a block, not a value of a type `TRY`, which would take braces from its neighbours.
    #[test]
    fn a_macro_before_a_block_keeps_the_braces_around_it() {
        let bodies = [
            "TRY {\n      ff();\n    }\n    CATCH(E, e) {\n      gg();\n    }\n    END_CATCH",
            "TRY {\n      ff();\n    }\n    CATCH(E, e) {\n      gg();\n    }",
            "TRY_ {\n      ff();\n    }\n    CATCH_(loc)",
            "TRY_\n    {\n      ff();\n    }\n    CATCH_ALL()",
            "if (x) TRY { ff(); } CATCH_(loc)",
            "for (;;) {\n      TRY {\n        ff();\n      }\n      CATCH_(loc)\n    }",
        ];
        for body in bodies {
            let guarded = "#ifdef W\n  void bb(long b) {\n    if (b) {\n    }\n  }\n#endif\n";
            for next in ["  void bb() { }\n", guarded] {
                let src = format!("struct S {{\n  void aa() {{\n    {body}\n  }}\n{next}  void last();\n}};\nint after(int);\n");
                let found = symbols_in("a.h", &src);
                for name in ["struct S", "method S::aa", "method S::bb", "method S::last", "function after"] {
                    assert!(found.iter().any(|s| s == name), "{src}{found:?}");
                }
                let index = index("a.h", &src);
                let line = |name: &str| index.nodes.iter().find(|n| n.name == name).map(|n| (n.span.start_line as usize, n.span.end_line as usize));
                assert_eq!(line("S"), Some((1, src.lines().count() - 1)), "{src}");
            }
        }
        // These are values, and keep their type.
        for value in ["RGB{1, 2};", "RGB{1, 2}.show();", "return RGB{1};", "RGB a[] = { RGB{1}, RGB{2} };"] {
            let src = format!("void ff() {{\n  {value}\n}}\n");
            assert_eq!(prepared(&src), src);
        }
    }

    #[test]
    fn a_calling_convention_says_that_a_name_is_a_functions() {
        in_each("int __cdecl CALL(2) GET_IT(RGB);\nint next(int c);\n", &["function GET_IT", "function next"]);
        for head in ["static LONG __stdcall", "LONG __stdcall", "long __stdcall", "DWORD * __fastcall", "extern const LONG __cdecl"] {
            for list in ["EXCEPTION_POINTERS* p", "HWND *a, HWND *b", "FOO& a", "P a"] {
                let src = format!("{head} ff({list});\nint next(int c)\n{{\n  return 0;\n}}\n");
                for file in ["a.h", "a.cpp"] {
                    let index = index(file, &src);
                    let found: Vec<_> = index.nodes.iter().map(|n| (n.name.as_str(), n.span.start_line, n.span.end_line)).collect();
                    assert!(found.ends_with(&[("ff", 1, 1), ("next", 2, 5)]), "{src}{found:?}");
                }
            }
        }
    }

    /// A macro on a line of its own is a result type only where what follows ends as a function does.
    #[test]
    fn a_macro_call_below_a_lone_macro_is_no_function() {
        let members = ["explicit Foo(QObject *parent = nullptr);", "void gg();", "enum Bar { ONE };"];
        let names = ["method Foo::Foo", "method Foo::gg", "enum Foo::Bar"];
        let runs = [
            "Q_OBJECT\n    Q_PROPERTY(int x READ x)\n",
            "Q_OBJECT\n\n    Q_PROPERTY(int x READ x)\n\n",
            "Q_GADGET\n    Q_PROPERTY(int x READ x WRITE setX NOTIFY xChanged)\n    Q_PROPERTY(QString name READ name)\n",
            "Q_OBJECT\n    Q_PROPERTY(int x READ x)\n    Q_DISABLE_COPY(Foo)\n",
            "Q_OBJECT\n    Q_PROPERTY(int x READ x)\n    Q_CLASSINFO(\"a\", \"b\")\n    Q_DECLARE_PRIVATE(Foo)\n",
            "DECLARE_MSG\n    PARAM(float speed)\n",
            "DECLARE_MSG\n    PARAM(const Foo &a, int b)\n    PARAM(float speed)\n",
            "FRIEND_TEST(A, B)\n    FIELD(int x)\n    DISALLOW_COPY(Foo)\n",
        ];
        for file in ["a.h", "a.cpp"] {
            for run in runs {
                for label in ["", "public:\n"] {
                    for (member, name) in members.iter().zip(names) {
                        let src = format!(
                            "int first;\nclass Foo : public QObject\n{{\n    {run}{label}    {member}\n    void last();\n}};\nint after(int);\n"
                        );
                        let found = symbols_in(file, &src);
                        let macros = ["PROPERTY", "PARAM", "FIELD", "MSG", "OBJECT", "GADGET"];
                        assert!(!found.iter().any(|s| macros.iter().any(|m| s.contains(m))), "{file}: {src}{found:?}");
                        for expected in [name, "method Foo::last", "function after"] {
                            assert!(found.iter().any(|s| s == expected), "{file}: {src}{found:?}");
                        }
                    }
                }
            }
        }
        for array in ["DEFINE_ARRAY(int x)", "DEFINE_ARRAY(int x, char *y)", "DEFINE_ARRAY(int x)\nDEFINE_ARRAY(int y)"] {
            in_each(&format!("BEGIN_DECLS\n{array}\nint f1(void);\nint f2(void);\n"), &["function f1", "function f2"]);
        }
        // The same lines are a function's head when a `;` or a body follows.
        for end in [";", " ATTR(1);", "\n{ return 0; }", " NOTHROW\n{\n}"] {
            in_each(&format!("BOOL\nINIT(int x){end}\nint f1(void);\n"), &["function INIT", "function f1"]);
            in_each(&format!("XPORT(BOOL)\nINIT(HANDLE h, int x){end}\nint f1(void);\n"), &["function INIT", "function f1"]);
        }
    }

    #[test]
    fn a_type_spelled_like_an_annotation_is_a_type() {
        for file in FILES {
            for name in ["__node_ptr", "__node_type", "__hash_iterator", "__node"] {
                let src = format!("struct {name} {{ int a; }};\nFOO {name} *rr(int x) {{ return 0; }}\nint after(int);\n");
                assert_eq!(symbols_in(file, &src), [&format!("struct {name}"), "function rr", "function after"], "{file}: {src}");
                assert_eq!(types_in(file, &src), [name], "{file}: {src}");
            }
            // The type is what the file declares as one, whichever word it is.
            let src = "typedef int bar;\nstatic INLINE bar pick me(int);\nint after(int);\n";
            assert!(types_in(file, src).contains(&"bar".to_string()), "{file}");
            assert!(symbols_in(file, src).contains(&"function after".to_string()), "{file}");
        }
    }

    #[test]
    fn a_field_with_an_annotation_is_no_method() {
        let fields = "  Foo h ALIGNED(sizeof(unsigned long));\n  int m_ GUARDED_BY(a * b);\n  Foo k GUARDED_BY(&mu);\n  \
                      Foo *p GUARDED_BY(mu);\n  Foo a_[4] GUARDED_BY(mu);\n";
        let methods = "  API Foo SET(std::string);\n  API Foo LOG(...);\n  API Foo ON(int (*cb)(int));\n  API Foo MAP(RGB);\n";
        let src = format!("class Aa {{\n{fields}{methods}  int z;\n}};\nint after(int);\n");
        for file in ["a.h", "a.cpp"] {
            assert_eq!(
                symbols_in(file, &src),
                ["class Aa", "method Aa::SET", "method Aa::LOG", "method Aa::ON", "method Aa::MAP", "function after"],
                "{file}"
            );
        }
    }

    #[test]
    fn a_define_between_an_initializers_braces_is_a_symbol() {
        let src = "static struct option o[] = {\n#define OPT_A 256\n {\"a\", OPT_A},\n#undef OPT_A\n};\nint after(int);\n";
        in_each(src, &["variable o", "macro OPT_A", "function after"]);
        for file in FILES {
            let nodes = index(file, src).nodes;
            assert_eq!(nodes[1].signature, "#define OPT_A 256", "{file}");
        }
    }

    #[test]
    fn only_what_cpp_alone_reads_is_left_out_of_a_c_file() {
        for condition in ["defined(__cplusplus) == 0", "defined(__cplusplus) || X", "defined(__cplusplus) ? 0 : 1", "!defined(__cplusplus)"] {
            let src = format!("#if {condition}\nint in(void);\n#endif\nint after(int);\n");
            assert_eq!(symbols_in("a.c", &src), ["function in", "function after"], "{src}");
        }
        for condition in ["defined(__cplusplus)", "defined(__cplusplus) && X", "defined(__cplusplus) /* c++ */"] {
            let src = format!("#if {condition}\nint in(void);\n#endif\nint after(int);\n");
            assert_eq!(symbols_in("a.c", &src), ["function after"], "{src}");
        }
        // With its `#endif` missing it would take the whole file.
        let src = "#ifdef __cplusplus\nextern \"C\" {\nint aa(void);\nint bb(void);\nint after(int x) { return x; }\n";
        assert_eq!(symbols_in("a.c", src), ["function aa", "function bb", "function after"]);
    }

    #[test]
    fn a_missing_semicolon_costs_no_function() {
        in_each("int ff(int x)\nfoo_t bar1;\nint after(int);\n", &["function ff", "variable bar1", "function after"]);
        in_each("int ff(void)\nstatic int bar1;\nint after(int);\n", &["function ff", "variable bar1", "function after"]);
    }

    #[test]
    fn old_parameters_are_types_of_the_function_and_not_variables() {
        let src = "struct bar { int a; };\nstruct foo *\nfind(b) const struct bar *b; { return 0; }\nint after(int);\n";
        assert_eq!(symbols_in("a.c", src), ["struct bar", "function find", "function after"]);
        assert!(types_in("a.c", src).contains(&"bar".to_string()));
        // The C grammar reads no function without a type, but its parameters are no variables.
        let src = "find(b, n)\n char *b;\n int n;\n{ }\nint after(int);\n";
        assert_eq!(symbols_in("a.c", src), ["function after"]);
    }

    #[test]
    fn an_if_between_a_head_and_its_body_leaves_one_function() {
        let forms = [
            "\n#if OLD\n    = delete;\n#else\n{\n    return g(a);\n}\n#endif\n",
            "\n#ifndef OLD\n{\n    return g(a);\n}\n#else\n    = delete;\n#endif\n",
            " ATTR\n#if CPP >= 20\n    requires(Yes<T>::value)\n#endif\n{\n    return g(a);\n}\n",
        ];
        for form in forms {
            let src =
                format!("namespace ns {{\ntemplate <typename T>\ninline bool operator==(const T &a, const Foo<T> &b){form}int after(int);\n}}\n");
            for file in ["a.h", "a.cpp"] {
                assert_eq!(symbols_in(file, &src), ["module ns", "function ns::operator==", "function ns::after"], "{file}: {src}");
            }
            assert_eq!(refs(&src, EdgeKind::Calls), ["g"], "{src}");
        }
        // Two bodies hold calls of their own, and both stay.
        let src = "int ff(int a)\n#if OLD\n{ return g(a); }\n#else\n{ return h(a); }\n#endif\n";
        assert_eq!(prepared(src), src);
    }

    #[test]
    fn an_explicit_instantiation_elsewhere_declares_nothing() {
        let src = "namespace ns {\nextern template void ff<0, false>(Aa &, int);\nextern template void clear<true>(\n    Aa &c, const Bb &policy, Fn destroy);\n\
                   extern template class Vv<int>;\nint after(int);\n}\n";
        assert_eq!(symbols(src), ["module ns", "function ns::after"]);
    }

    #[test]
    fn macros_among_parameters_and_before_a_class_name_are_read_past() {
        let src = "namespace ns {\nATTR Span<T> make(\n    T* absl_nullable begin LIFETIME_BOUND,\n    X<T> value CAPTURED,\n    \
                   T *RESTRICT end) noexcept {\n  return Span<T>(begin, end);\n}\nint after(int);\n}\n";
        assert_eq!(symbols(src), ["module ns", "function ns::make", "function ns::after"]);
        for head in ["LOCKABLE WARN_UNUSED", "LOCKABLE ALIGNED(8)", "A_B(x) C_D", "API LOCKABLE ALIGNED(8)"] {
            let src = format!("class {head} Mutex {{\n  void ff();\n}};\nint after(int);\n");
            assert_eq!(symbols(&src), ["class Mutex", "method Mutex::ff", "function after"], "{src}");
        }
    }

    #[test]
    fn a_name_made_by_a_macro_is_no_type_and_no_variable() {
        in_each(
            "JNIEXPORT jint JNICALL JAVA_INTERFACE(nativeX)(\n    JNIEnv *env, jclass cls);\nJNIEXPORT jint JNICALL JAVA_INTERFACE(run)(int a)\n{\n}\nint after(int);\n",
            &["function JAVA_INTERFACE", "function JAVA_INTERFACE", "function after"],
        );
    }

    #[test]
    fn a_long_table_of_calls_makes_no_symbols() {
        let table = |n: usize| (0..n).map(|k| format!("PROC(void,Fn{k},(Foo *a,const char *b),(a,b),return)\n")).collect::<String>();
        for n in [9, 700] {
            in_each(&format!("{}int after(int);\n", table(n)), &["function after"]);
            in_each(&format!("#ifndef NO\n{}#endif\n{}int after(int);\n", table(3), table(n)), &["function after"]);
        }
    }

    /// Every look at a token is counted while macros are read. Heads that never end, and what may
    /// follow a head, are looked through a bounded way, so four times the file is four times the work.
    #[test]
    fn reading_macros_takes_time_in_the_length_of_a_file() {
        let shapes = [
            "API ",
            "API(x) ",
            "API(",
            "int ff(int a) ATTR ",
            "int ff(int a)\n#if X\n",
            "int ff(int a)\n#if X\n{\n",
            "extern template void ",
            "class API ",
            "T *a b, ",
            "ff(a, b) int a; ",
            "PROC(int,x)\n",
            "[[",
            "a::b<",
            "int ff(T *API a, ",
            "f() {\n  ERR(a)\n  ERR(b)\n",
            "f() { }\nFLAG(int, a, 1);\n",
            "FLAG(int, ",
            "POP\n\n  int ",
            "#if X\nf() {\n#else\nf(a) {\n#endif\n",
            "#if X\nf() {\n#else\n",
            "f(unsigned(a) < ",
        ];
        for shape in shapes {
            for cpp in [false, true] {
                let looks = |n: usize| {
                    let before = LOOKS.with(std::cell::Cell::get);
                    blank_macros(shape.repeat(n).as_bytes(), cpp);
                    LOOKS.with(std::cell::Cell::get) - before
                };
                let (few, many) = (looks(500), looks(2000));
                assert!(many < few * 5, "{shape:?} (cpp: {cpp}): {few} for 500 and {many} for 2000");
            }
        }
    }

    #[test]
    fn calls_without_a_semicolon_in_a_body_leave_the_functions_after_it() {
        for n in [1, 2, 4, 8, 40] {
            let lines = |indent: &str| (0..n).map(|k| format!("{indent}ERR(V{k})\n")).collect::<String>();
            let calls = vec!["ERR"; n];
            for src in [
                format!("const char *name(int e)\n{{\n  switch (e) {{\n{}  }}\n}}\nint after(void) {{ return 0; }}\n", lines("    ")),
                format!("static void name(S *s)\n{{\n{}}}\nint after(void) {{ if (a && *b) {{ }} return 0; }}\n", lines("  ")),
                format!("static void name(S *s)\n{{\n  switch (e) {{\n  case 1:\n{}  }}\n}}\nint after(void) {{ return 0; }}\n", lines("\t")),
            ] {
                in_each(&src, &["function name", "function after"]);
                calls_in_each(&src, &calls);
                for file in FILES {
                    let nodes = index(file, &src).nodes;
                    let lines = |text: &str| u32::try_from(text.matches('\n').count()).unwrap();
                    assert_eq!(nodes[1].span.start_line, lines(&src), "{file}: {src}");
                }
            }
        }
        // None of these ends there.
        for src in [
            "void ff(int a) {\n  FOREACH(a, b)\n  {\n    g();\n  }\n}\n",
            "void ff(int a) {\n  if (a)\n    g();\n  x = MAX(a, b)\n    + 1;\n}\n",
            "void ff(int a) {\n  while (a)\n    g();\n}\n",
        ] {
            assert_eq!(prepared(src), src);
        }
    }

    #[test]
    fn a_test_with_an_annotation_before_its_body_is_a_symbol() {
        let src = "TEST(S, Name) NO_ANALYSIS {\n  g();\n}\nTEST_F(S, Other)\nNO_ANALYSIS ATTR(x) {\n}\nint after(int);\n";
        assert_eq!(symbols(src), ["function TEST(S, Name)", "function TEST_F(S, Other)", "function after"]);
        assert_eq!(symbols("POP_WARNINGS()\nTEST(S, Name) {\n}\n"), ["function TEST(S, Name)"]);
        assert_eq!(symbols("class ALIGNED(8) FOO {\n  int f();\n};\n"), ["class FOO", "method FOO::f"]);
    }

    #[test]
    fn a_result_type_that_is_worked_out_is_no_scope() {
        let src = "namespace ns {\ntemplate <typename T>\nAPI constexpr decltype(std::make(std::declval<T>())) make(T&& v) {\n  return v;\n}\n}\n";
        assert_eq!(symbols(src), ["module ns", "function ns::make"]);
    }

    #[test]
    fn branches_that_share_a_body_each_end_before_the_next() {
        let after = "\n  run(1);\n}\nint after(void) { return 0; }\n";
        let two = |a: &str, b: &str| format!("#ifdef X\n{a}\n#else // no X\n{b}\n#endif{after}");
        let tests = two("TEST(S, Old) {", "TEST(S, New) {");
        assert_eq!(symbols(&tests), ["function TEST(S, Old)", "function TEST(S, New)", "function after"]);
        let tests = two("TEST(S, Old) NO_ANALYSIS {", "TEST(S, New) NO_ANALYSIS {");
        assert_eq!(symbols(&tests), ["function TEST(S, Old)", "function TEST(S, New)", "function after"]);
        let functions = two("static void f(int a) {", "static void g(void) {");
        for language in [&C, &CPP] {
            let prepared = language.prepare(functions.as_bytes());
            let text = String::from_utf8_lossy(&prepared);
            assert_eq!(text.len(), functions.len());
            assert_eq!(text.matches('\n').count(), functions.matches('\n').count());
            assert_eq!(text.matches('{').count(), text.matches('}').count(), "{text}");
            assert!(!text.contains('#'), "{text}");
        }
        assert_eq!(symbols(&functions), ["function f", "function g", "function after"]);
        let classes = two("struct A : B {", "struct A {").replace("  run(1);\n}", "  int x;\n};");
        assert_eq!(symbols(&classes).last().unwrap(), "function after");

        // In a body, with more branches, one in another, and a condition that began before them.
        let within = |code: &str| format!("void f(int a) {{\n{code}\n}}\nint after(void) {{ return 0; }}\n");
        for code in [
            "#if X\n  if (a) {\n#elif Y\n  if (a > 1) {\n#else\n  if (a > 2) {\n#endif\n    g();\n  }",
            "#if X\n#if Y\n  if (a) {\n#else\n  if (!a) {\n#endif\n#else\n  for (;;) {\n#endif\n    g();\n  }",
            "  if (a\n#if X\n      && a > 1) {\n#else\n      && a > 2) {\n#endif\n    g();\n  }",
            "  if (!a) {\n  } else\n#if X\n  if (a) {\n#else\n  {\n#endif\n    g();\n  }",
        ] {
            assert_eq!(symbols(&within(code)), ["function f", "function after"], "{code}");
        }
        // Each of these closes what it opens, or the branches differ: nothing is known of them.
        for src in [
            "#if X\nvoid f(void) {\n}\n#else\nvoid g(void) {\n}\n#endif\n",
            "void f(int a) {\n#if X\n  if (a) {\n#endif\n    g();\n#if X\n  }\n#endif\n}\n",
            "void f(int a) {\n#if X\n  if (a) {\n#else\n  g();\n#endif\n  g();\n}\n",
        ] {
            assert_eq!(prepared(src), src);
        }
    }

    #[test]
    fn a_macro_alone_before_the_end_of_a_body_is_no_part_of_it() {
        let src = "void f(void) {\n  BEGIN_ALLOW\n  g(1);\n  END_ALLOW\n}\nvoid h(void) {\n  g(2);\n}\n";
        assert_eq!(symbols(src), ["function f", "function h"]);
        assert!(!prepared(src).contains("ALLOW"));
        for kept in ["enum E {\n  FIRST,\n  LAST\n};\n", "enum E {\n  LAST\n};\n", "int f(void) {\n  int a[] = {\n    ONE\n  };\n  return a[0];\n}\n"]
        {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn a_template_word_inside_a_name_is_left_out() {
        for (src, plain) in [
            ("int u() { return D<G>::template Call<\n    int>(0); }\n", "int u() { return D<G>::         Call<\n    int>(0); }\n"),
            ("void u() { a.template f<1>(); p->template f<1>(); }\n", "void u() { a.         f<1>(); p->         f<1>(); }\n"),
            ("using R = typename T::template rebind<U>;\n", "using R = typename T::template rebind<U>;\n"),
        ] {
            assert_eq!(prepared(src), plain);
        }
        let declared = "template <class T> struct A { template <class U> void f(U u); };\n";
        assert_eq!(prepared(declared), declared);
    }

    #[test]
    fn a_define_goes_on_after_a_comment() {
        let src =
            "#define EACH(op) \\\n  if (a) /* first */ \\\n  { \\\n    switch (a) /* \"b\" */ { \\\n  f(\"b\")\nint after(void) { return 0; }\n";
        assert_eq!(symbols(src), ["macro EACH", "function after"]);
        let text = "#define A(x) f(\"/* no */\", x) \\\n  g(x)\n";
        assert_eq!(prepared(text), text);
        for kept in [
            "#define A 1 /* one */\n#define B 2 // two /* */\nint x;\n",
            "#define C /* begins\n  ends */ 3\nint x;\n",
            "#if 0 /* no */ || A\n#endif\n",
        ] {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn a_call_of_types_and_values_among_declarations_is_a_macro() {
        let calls = "DECORATOR(a, int, 0);\nDECORATOR(b, bool, true);\nDECORATOR(c, const char*, \"d\");\n\
                     FLAG(int64_t, d, 1L,\n     \"help\");\nFLAG(std::string, e, \"\", \"help\");\nFLAG(UDT, f, {}, \"help\");\n";
        for (src, expected) in [
            (format!("{calls}int f(int a);\nint after(int b) {{\n  return 0;\n}}\n"), vec!["function f", "function after"]),
            (format!("namespace n {{\nvoid f() {{ g(); }}\n{calls}}}\nint after();\n"), vec!["module n", "function n::f", "function after"]),
            (format!("class A {{\n{calls}  void f();\n}};\nint after();\n"), vec!["class A", "method A::f", "function after"]),
        ] {
            assert_eq!(symbols(&src), expected, "{src}");
        }
        for kept in [
            "static_assert(is_same<bool, T>::value, \"no\");\n",
            "static_assert(std::is_void<A>::value, \"no\");\n",
            "RGB(int r, int g);\nint x;\n",
            "REGISTER(a, 0);\nint x;\n",
            "struct A {\n  A(int a, bool b = true);\n};\n",
        ] {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn a_cast_to_a_type_of_one_word_or_more_is_read_alike() {
        let src = "class A {\n  void f() {\n    if (p) {\n      if (unsigned(i) < unsigned(m)) a = b;\n    }\n    if (t.u != d::v::w) a = b;\n  }\n};\n\
                   struct S {\n  template <size_t N>\n  ALWAYS_INLINE S2(const char (&s)[N]) : str(s, N - 1) {\n    (void)unused;\n  }\n};\n";
        assert_eq!(symbols(src)[..3], ["class A", "method A::f", "struct S"]);
        for kept in ["void f() { long (*g)(int) = h; }\n", "void f() { std::function<unsigned(int)> g; }\n", "void f() { sizeof(long (*)(int)); }\n"]
        {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn a_macro_set_apart_from_a_declaration_is_no_part_of_it() {
        let apart = "WARNINGS_POP\n\n  // about f\n";
        for (declared, name) in [
            ("static int GET(int a) PURE noexcept;", "function GET"),
            ("static INLINE XPORT(m_t) f(int a);", "function f"),
            ("DECORATOR(a, int, 0);\nint f(int a);", "function f"),
        ] {
            let src = format!("int before;\n{apart}{declared}\nint after(int b) {{\n  return 0;\n}}\n");
            assert_eq!(symbols(&src), ["variable before", name, "function after"], "{src}");
        }
        let class = format!("class A {{\npublic:\n{apart}  static INLINE int GET(int a) __nothrow;\n}};\n");
        assert_eq!(symbols(&class), ["class A", "method A::GET"]);
        assert_eq!(symbols("BOOL\n\nf(int a) {\n  return 0;\n}\nint after();\n"), ["function f", "function after"]);
    }

    #[test]
    fn a_statement_call_at_the_start_of_a_line_ends_there_too() {
        for call in ["ERR(V0)", "ERR(a, V0)", "ERR(a, f(b, c))", "ERR(\"s\")"] {
            let src = format!(
                "const char *name(int e)\n{{\nswitch (e) {{\n{}default:\nbreak;\n}}\nreturn 0;\n}}\nint after(void) {{ return 0; }}\n",
                format!("{call}\n").repeat(12)
            );
            for language in [&C, &CPP] {
                let out = language.prepare(src.as_bytes());
                assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), src.matches('\n').count());
                assert_eq!(out.windows(2).filter(|two| two == b");").count(), 12, "{}", String::from_utf8_lossy(&out));
            }
            assert_eq!(symbols(&src), ["function name", "function after"], "{call}");
        }
        assert_eq!(prepared("void f() {\nERR(a, V0)\nERR(b)\n}\n"), "void f() {\nERR(a   );\nERR();\n}\n");
    }

    #[test]
    fn a_macro_around_a_parameters_type_is_named_with_the_type() {
        assert_eq!(prepared("void z(STACK_OF(X) *a, const STACK_OF(Y) **b);\n"), "void z(STACK_OF<X> *a, const STACK_OF<Y> **b);\n");
        assert_eq!(symbols("static inline void z(STACK_OF(X) *a);\nint after();\n"), ["function z", "function after"]);
        let c = "void z(STACK_OF(X) *a);\n";
        assert_eq!(String::from_utf8_lossy(&C.prepare(c.as_bytes())), c);
    }

    #[test]
    fn calls_of_types_and_values_leave_the_functions_after_them() {
        for name in ["D", "Make", "DECORATOR"] {
            for calls in 1..3 {
                let src = format!("{}X int f(int a);\nint g(int v)\n{{\n}}\n", format!("{name}(a, int, 0);\n").repeat(calls));
                assert_eq!(symbols(&src), ["function f", "function g"], "{src}");
            }
        }
    }

    #[test]
    fn a_requires_clause_is_no_part_of_what_it_constrains() {
        let clauses = [
            "std::is_scalar_v<T>",
            "::a::Small<T>",
            "(sizeof(T) > 4)",
            "Yes<T>::value && (N > 1) || Other<T>",
            "requires (T t) { t.size(); }",
            "requires { typename T::type; } && Small<T>",
            "true",
        ];
        for clause in clauses {
            for head in ["bool operator==(T a, S b)", "friend bool same(T a, S b)", "std::string name(T a)", "API S *made(T a)"] {
                let src = format!("struct S {{\ntemplate<typename T>\nrequires {clause}\n{head} {{ return 0; }}\nint after();\n}};\nint last();\n");
                let out = prepared(&src);
                assert!(out.contains(&format!("requires {clause}\n")), "{out}");
                assert_eq!(out.contains(head), !head.starts_with("API"), "{out}");
                let found = symbols(&src);
                assert_eq!((found.len(), found[0].as_str(), found[3].as_str()), (4, "struct S", "function last"), "{src}{found:?}");
            }
        }
        let class = "template<typename T>\nrequires Small<T>\nclass API Box {\nint f();\n};\n";
        assert_eq!(prepared(class), class.replace("API", "   "));
    }

    #[test]
    fn an_if_around_specifiers_is_inside_the_declaration() {
        let groups = [
            ("#if A\nconstexpr\n#endif\n", "     \nconstexpr\n      \n"),
            ("#if A\n#else\ninline\n#endif\n", "     \n     \ninline\n      \n"),
            ("#ifdef A\nstatic inline\n#elif B\nstatic\n#endif\n", "        \nstatic inline\n       \n      \n      \n"),
            ("#if A\n[[nodiscard]]\n#endif\n", "     \n[[nodiscard]]\n      \n"),
        ];
        for (group, left) in groups {
            for before in ["", "template <class T>\n", "extern\n"] {
                let src = format!("struct S {{\n{before}{group}int get(int a) {{ return a; }}\nint after();\n}};\n{group}int last(void);\n");
                assert_eq!(prepared(&src), src.replace(group, left));
                assert_eq!(symbols(&src), ["struct S", "method S::get", "method S::after", "function last"], "{src}");
            }
        }
        let clause = "template <class T>\n#if A\nrequires Small<T>\n#endif\nint get(T a) { return 1; }\nint after();\n";
        assert_eq!(symbols(clause), ["function get", "function after"]);
        let header = "template <class T, enable_if<\n#if A\nBig<T>,\n#else\nSmall<T>,\n#endif\n#ifdef B\nOdd<T>,\n#endif\nYes<T> >::type = 0>\nexplicit operator T() const { return 1; }\n";
        let src = format!("class S {{\n{header}int after();\n}};\n");
        assert_eq!(symbols(&src), ["class S", "method S::operator T", "method S::after"], "{}", prepared(&src));
        assert!(prepared(&src).contains("Big<T>,\n     \n         \n"));
        let long = src.replace("Odd<T>,", &"Odd<T>,\n".repeat(40));
        assert_eq!(symbols(&long), ["class S", "method S::operator T", "method S::after"]);
        // With anything else in it a branch is an item, or part of an expression.
        for kept in ["#if A\nstatic int a;\n#endif\nint b;\n", "int a = b >\n#if A\nC\n#else\nD\n#endif\n;\n", "#if A\n#endif\nint f();\n"] {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn a_comma_in_decltype_leaves_the_class_around_it() {
        let results = [
            ("decltype(a.reserve(n), void())", "decltype(a.reserve(n)| void())"),
            ("decltype(void(), a.reserve(n), make<T, U>(a, n))", "decltype(void()| a.reserve(n)| make<T, U>(a, n))"),
            ("decltype(h = a->reserve(h, n), std::declval<T&>())", "decltype(h = a->reserve(h, n)| std::declval<T&>())"),
        ];
        for (result, left) in results {
            let member = format!("  template <class T>\n  static auto f(T &a, int n)\n  -> {result}\n  {{\n    return g(a, n);\n  }}\n");
            let src = format!(
                "class A {{\npublic:\n{}  static int last(int b) {{ if (b) {{ b = 1; }} return b; }}\n}};\nint after();\n",
                member.repeat(12)
            );
            assert_eq!(prepared(&src), src.replace(result, left));
            let found = symbols(&src);
            assert_eq!((found.len(), found[0].as_str()), (15, "class A"), "{found:?}");
            assert_eq!(found[13..], ["method A::last", "function after"]);
        }
        for kept in ["decltype(make<T, U>(a, b)) x;\n", "std::pair<decltype(a), int> x;\n", "decltype(auto) f(int a, int b);\n"] {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn an_expression_may_go_on_after_a_call_of_types_and_values() {
        for rest in [".OnUpdate(f)", " + Verify()", ".OnUpdate([]() {\n  value = get(b);\n})"] {
            let src = format!("FLAG(int, a, 100, \"\"){rest};\n\nFLAG(int, b, 200, \"\"){rest};\n\nnamespace n {{\nvoid g() {{ value = 1; }}\n}}\n");
            assert_eq!(symbols(&src), ["module n", "function n::g"], "{src}");
        }
    }

    #[test]
    fn a_macro_before_an_unnamed_class_is_no_type() {
        for head in ["LOCAL class", "static LOCAL struct", "LOCAL union"] {
            let src = format!(
                "namespace n {{\n{head}\n{{\n  int a;\n  int pop() {{ if (a) return 1; return a; }}\n}} one;\nint *push() {{ return one.push(); }}\n}}\nint after();\n"
            );
            assert_eq!(prepared(&src), src.replace("LOCAL", "     "));
            let found = symbols(&src);
            assert_eq!(found.first().map(String::as_str), Some("module n"));
            assert_eq!(found[found.len() - 2..], ["function n::push", "function after"], "{found:?}");
        }
        for kept in ["enum class E { A };\n", "struct { int a; } LOCAL;\n"] {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn a_macro_may_hold_the_end_of_a_declaration() {
        for (macros, left) in [("ENDS({}, ;)", ";          "), ("NOTHROW ENDS", "        ;   "), ("ENDS(;)", ";      ")] {
            let src = format!(
                "namespace a {{\nnamespace {{\n  void f(std::ostream&, Color::Enum) {macros}\n}}\nnamespace b {{\nint g(int c) {{ return c; }}\n}}\nvoid h(int a) {macros}\nint last(int b);\n}}\nint after();\n"
            );
            assert_eq!(prepared(&src), src.replace(macros, left));
            let found = symbols(&src);
            for name in ["module a", "function a::f", "module a::b", "function a::b::g", "function a::h", "function a::last", "function after"] {
                assert!(found.iter().any(|f| f == name), "{name}: {found:?}");
            }
        }
        for kept in ["enum E { A, B };\n", "struct S { int f(int a) const; };\n", "int f(int a)\n{ return a; }\n"] {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn a_macro_may_be_an_access_label() {
        for (label, left) in
            [("PRIVATE_UNLESS_TESTED:", ""), ("signals:", ""), ("public slots:", "public      :"), ("private Q_SLOTS :", "private         :")]
        {
            let src = format!(
                "class A {{\n{label}\n  template <class T>\n  static bool f(T a, int b = 0) {{ return a; }}\n{label} // why\n  using U = int;\n  int g();\n}};\n"
            );
            assert_eq!(symbols(&src), ["class A", "method A::f", "type_alias A::U", "method A::g"], "{src}");
            assert_eq!(prepared(&src), src.replace(label, &format!("{left:0$}", label.len())));
        }
        for kept in ["struct A {\nUINT : 3;\nint a : 2;\npublic:\nA() :\nb(1) {}\n};\n", "void f() {\nDONE:\nreturn;\n}\n", "enum E {\nA\n};\n"] {
            assert_eq!(prepared(kept), kept);
        }
    }

    #[test]
    fn a_macro_before_a_class_declared_ahead_is_no_type() {
        for class in [
            "class LIB_EXPORT Cache;",
            "struct LIB_EXPORT Cache;",
            "class LIB_EXPORT Cache {};",
            "class LIB_EXPORT ALIGNED Cache {};",
            "class LIB_EXPORT Cache final {};",
            "template <> class LIB_EXPORT Cache<int> {};",
            "class LIB_EXPORT [[nodiscard]] Cache {};",
            "class LIB_EXPORT alignas(8) Cache {};",
            "struct LIB_EXPORT __attribute__((packed)) Cache {};",
        ] {
            for head in ["LIB_EXPORT Cache* f(int n);", "LIB_EXPORT Cache f(int n) {}", "LIB_EXPORT const Cache& f(int n);"] {
                let out = prepared(&format!("{class}\n{head}\n"));
                let head = out.lines().nth(1).unwrap();
                assert!(head.contains("Cache") && !head.contains("LIB_EXPORT"), "{class} {head}");
            }
        }
        let typed = "struct RECT r;\nstatic INLINE RECT f(int a);\n";
        assert!(prepared(typed).contains(" RECT f("));
    }

    #[test]
    fn many_branches_that_share_a_body_are_read_once() {
        let deep = |n: usize| format!("{}{}", "#if A\nf(a) {\n#else\n".repeat(n), "f(b) {\n#endif\n".repeat(n));
        let looks = |n: usize| {
            LOOKS.with(|l| l.set(0));
            CPP.prepare(deep(n).as_bytes());
            LOOKS.with(|l| l.get())
        };
        let (few, many) = (looks(200), looks(800));
        assert!(many < few * 6, "{few} looks for 200, {many} for 800");
    }

    #[test]
    fn using_declarations_with_typename_and_of_several_names() {
        let imports = |src: &str| -> Vec<String> {
            let index = extract("a.cpp", src.as_bytes(), &CPP).unwrap();
            index.refs.iter().filter_map(Import::from_raw_ref).map(|i| format!("{} {}", i.module, i.symbol.unwrap_or_default())).collect()
        };
        assert_eq!(imports("struct D : B { using typename B::In; int x; };\n"), ["B@D In"]);
        assert_eq!(imports("struct D : B { using typename n::B<T, U<int>>::In;\n using  typename\n Super::It; };\n"), ["n::B@D In", "Super@D It"]);
        assert_eq!(imports("using a::f, a::b::g;\nusing typename ::a::h;\n"), ["a f", "a::b g", "::a h"]);
        assert_eq!(imports("struct D : B { using B::f, B::g, typename B::T; };\n"), ["B@D f", "B@D g", "B@D T"]);
        assert_eq!(imports("template <class... B> struct D : B... { using B::f...; };\n"), ["B@D f"]);
        assert_eq!(imports("void f() { using a::g, a::h; }\n"), ["a@f#1 g", "a@f#1 h"]);
    }

    #[test]
    fn an_inline_namespace_is_open_in_the_one_around_it() {
        let imports = |src: &str| -> Vec<String> {
            let index = extract("a.h", src.as_bytes(), &CPP).unwrap();
            index.refs.iter().filter_map(Import::from_raw_ref).map(|i| format!("{} {}", i.local, i.module)).collect()
        };
        assert_eq!(imports("namespace a { inline namespace b { void f(); } }\n"), ["* b@a"]);
        assert_eq!(imports("inline\nnamespace b\n{\nvoid f();\n}\nint x;\n"), ["* b"]);
        assert_eq!(imports("namespace a { inline namespace b { inline namespace c { } } }\n"), ["* b@a", "* c@a::b"]);
        assert_eq!(imports("namespace a::inline b { void f(); }\nnamespace a::b::inline c { }\n"), ["* b@a", "* c@a::b"]);
        assert!(imports("namespace a { namespace b { inline void f(); } }\ninline namespace { }\n").is_empty());
    }

    #[test]
    fn a_namespace_of_many_segments_is_called_by_its_last() {
        let modules = |src: &str| -> Vec<String> {
            let index = extract("a.h", src.as_bytes(), &CPP).unwrap();
            index.nodes.iter().map(|n| format!("{} {}", n.name, n.qual_name)).collect()
        };
        assert_eq!(modules("namespace a::b { void f(); }\n"), ["b a::b", "f a::b::f"]);
        assert_eq!(modules("namespace a::b::c::d { void f(); }\nvoid g();\n"), ["d a::b::c::d", "f a::b::c::d::f", "g g"]);
        assert_eq!(modules("namespace a::inline v::b { void f(); }\n"), ["b a::v::b", "f a::v::b::f"]);
        assert_eq!(modules("namespace a::inline v::inline /* 2 */ w {\nvoid f();\n}\n"), ["w a::v::w", "f a::v::w::f"]);
        assert_eq!(modules("namespace z { namespace a::b::inline c { struct S {}; } }\n"), ["z z", "c z::a::b::c", "S z::a::b::c::S"]);
    }

    #[test]
    fn a_statement_call_without_a_semicolon_keeps_the_calls_in_it() {
        // The call, and what is called in it.
        let calls = [
            ("END(stop(easy))", vec!["stop"]),
            ("END(stop())", vec!["stop"]),
            ("END(use(a), stop(b) + 1)", vec!["use", "stop"]),
            ("END(use(stop(a, b)))", vec!["use", "stop"]),
            ("END(OUTER(use(a), stop(b)))", vec!["OUTER", "use", "stop"]),
            ("END(use(a), sizeof(b))", vec!["use"]),
            ("END(use(a),\n      stop(b,\n           c))", vec!["use", "stop"]),
            ("CONV({\n  use((U8 *)d);\n  stop(1);\n  })", vec!["use", "stop"]),
            ("CONV({\nuse((U8 *)d);\nstop(1);\n})", vec!["use", "stop"]),
            ("CONV({ if (use(a)) { stop(1); } })", vec!["use", "stop"]),
            ("CONV(a, { use(a); stop(1); })", vec!["use", "stop"]),
        ];
        let places = [
            "{\n  @\n}\n",
            "{\n@\n}\n",
            "{\n@\n@\nreturn;\n}\n",
            "{\n  if (a)\n    @\n  else\n    @\n}\n",
            "{\n  if (a) {\n    @\n  } else {\n    @\n  }\n}\n",
            "{\n  switch (a) {\n  case 1:\n    @\n    break;\n  default:\n    @\n  }\n}\n",
        ];
        let last = "static void f(int a)\n{\n  use(a);\n  END(stop())\n}\nint after(void) { return 0; }\n";
        calls_in_each(last, &["use", "END", "stop"]);
        in_each(last, &["function f", "function after"]);
        for (call, names) in &calls {
            for place in places {
                let src = format!("static void f(int a)\n{}int after(void) {{ return 0; }}\n", place.replace('@', call));
                in_each(&src, &["function f", "function after"]);
                for file in FILES {
                    let index = index(file, &src);
                    for name in names {
                        let found = index.refs.iter().filter(|r| r.kind == EdgeKind::Calls && r.name == *name).count();
                        assert_eq!(found, place.matches('@').count(), "{file} {name}: {src}");
                    }
                    let casts = index.refs.iter().filter(|r| r.name == "U8").count();
                    assert_eq!(casts, place.matches('@').count() * call.matches("U8").count(), "{file}: {src}");
                }
            }
        }
    }

    #[test]
    fn an_export_above_static_is_not_the_type() {
        for head in ["EXPORT\nstatic\nXPORT(T) ", "EXPORT\nstatic XPORT(T) *", "EXPORT\nextern T "] {
            let src = format!("typedef int T;\n{head}f(int a);\nint after(void);\n");
            in_each(&src, &["type_alias T", "function f", "function after"]);
            for file in FILES {
                assert!(index(file, &src).refs.iter().any(|r| r.name == "T"), "{file}: {src}");
            }
        }
    }

    #[test]
    fn of_the_initializers_in_an_if_the_longer_stay() {
        let src = "struct G {\n  G()\n#ifdef X\n    : ok(false)\n#else\n    : ok(n() < most())\n#endif\n  {}\n  bool ok;\n};\n";
        let index = index("a.h", src);
        for name in ["n", "most"] {
            assert!(index.refs.iter().any(|r| r.name == name), "{name}");
        }
    }

    #[test]
    fn an_alias_of_a_type_in_a_block_is_an_import() {
        let imports = |src: &str| -> Vec<String> {
            let index = extract("a.cpp", src.as_bytes(), &CPP).unwrap();
            index.refs.iter().filter_map(Import::from_raw_ref).map(|i| format!("{} {}", i.local, i.module)).collect()
        };
        for (alias, stored) in [
            ("using T = K;", &["T typename K"][..]),
            ("using T = ::a::Q<int>;", &["T typename ::a::Q"]),
            ("typedef a::Q<b::K> T;", &["T typename a::Q"]),
            ("typedef struct K T;", &["T typename K"]),
            ("typedef K T, *P;", &["T typename K", "P typename "]),
            ("using T = const K;", &["T typename K"]),
            ("using T = K *;", &["T typename "]),
            ("using T = V;", &["T typename "]),
            ("using T = typename V::X;", &["T typename "]),
            ("using T = decltype(f());", &["T typename "]),
            ("typedef struct { int a; } T;", &["T typename "]),
            ("typedef void (*T)(int);", &["T typename "]),
        ] {
            let wanted: Vec<String> = stored.iter().map(|s| format!("{s}@#3")).collect();
            assert_eq!(imports(&format!("template <class V> void go() {{\n  {alias}\n}}\n")), wanted, "{alias}");
            // Elsewhere it is a symbol.
            assert!(imports(&format!("template <class V> struct N {{\n  {alias}\n}};\n")).is_empty(), "{alias}");
        }
    }
}
