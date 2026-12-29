//! What is around each node of a syntax tree.
//!
//! `Node::parent` searches down from the root, so walking up from every reference in a deeply
//! nested file takes cubic time. This walks the tree once, when it is first asked, and keeps for
//! each node its parent and what the C, C++ and Blood hooks need to know about the nodes further up.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use tree_sitter::Node;

#[cfg(test)]
thread_local! {
    static CLIMBS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The looks upwards that have been made on this thread, for tests that count work.
#[cfg(test)]
pub(crate) fn climbs() -> usize {
    CLIMBS.get()
}

/// The surroundings of the nodes of one file, passed to [`Language::definitions`] and
/// [`Language::reference`](super::Language::reference).
///
/// [`Language::definitions`]: super::Language::definitions
pub struct Ancestry<'t> {
    root: Node<'t>,
    src: &'t [u8],
    walked: OnceCell<Walked<'t>>,
}

/// What encloses one node, itself not included.
#[derive(Clone, Copy, Default)]
struct Above<'t> {
    parent: Option<Node<'t>>,
    in_function: bool,
    in_anonymous_namespace: bool,
    template: Option<Node<'t>>,
}

struct Walked<'t> {
    /// By node id; named nodes only.
    above: HashMap<usize, Above<'t>>,
    namespaces: HashSet<&'t str>,
    /// Blood's `namespace a.b` statements, in source order.
    statements: Vec<Node<'t>>,
}

impl<'t> Ancestry<'t> {
    pub fn new(root: Node<'t>, src: &'t [u8]) -> Self {
        Ancestry { root, src, walked: OnceCell::new() }
    }

    fn walked(&self) -> &Walked<'t> {
        self.walked.get_or_init(|| walk(self.root, self.src))
    }

    fn above(&self, node: Node<'t>) -> Above<'t> {
        #[cfg(test)]
        CLIMBS.set(CLIMBS.get() + 1);
        self.walked().above.get(&node.id()).copied().unwrap_or_default()
    }

    pub fn parent(&self, node: Node<'t>) -> Option<Node<'t>> {
        self.above(node).parent
    }

    /// The node's ancestors, nearest first. To look all the way up from every node of a file is
    /// quadratic: use this only where the search ends soon.
    pub fn ancestors(&self, node: Node<'t>) -> impl Iterator<Item = Node<'t>> {
        std::iter::successors(self.parent(node), |&n| self.parent(n))
    }

    pub fn in_function(&self, node: Node<'t>) -> bool {
        self.above(node).in_function
    }

    pub fn in_anonymous_namespace(&self, node: Node<'t>) -> bool {
        self.above(node).in_anonymous_namespace
    }

    /// The `template <...>` declarations around `node`, innermost first.
    pub fn templates(&self, node: Node<'t>) -> impl Iterator<Item = Node<'t>> {
        std::iter::successors(self.above(node).template, |&n| self.above(n).template)
    }

    /// Whether the file itself shows that `name` is a namespace: it opens, uses or aliases one of
    /// that name, and has no class called so.
    pub fn is_namespace(&self, name: &str) -> bool {
        self.walked().namespaces.contains(name)
    }

    /// The last of Blood's `namespace a.b` statements above `node`.
    pub fn namespace_statement(&self, node: Node<'t>) -> Option<Node<'t>> {
        let statements = &self.walked().statements;
        statements[..statements.partition_point(|n| n.start_byte() < node.start_byte())].last().copied()
    }
}

fn walk<'t>(root: Node<'t>, src: &'t [u8]) -> Walked<'t> {
    let mut above = HashMap::with_capacity(root.descendant_count() / 2);
    let mut namespaces = HashSet::new();
    let mut classes = HashSet::new();
    let mut statements = Vec::new();
    let text = |node: Node<'t>| std::str::from_utf8(&src[node.byte_range()]).unwrap_or_default();
    let segments = |node: Node<'t>| text(node).split("::").map(str::trim).filter(|s| !s.is_empty());

    let mut cursor = root.walk();
    // What the children of each node on the way down to the cursor have above them.
    let mut inside: Vec<Above<'t>> = Vec::new();
    loop {
        let node = cursor.node();
        let around = inside.last().copied().unwrap_or_default();
        let mut below = Above { parent: Some(node), ..around };
        if node.is_named() {
            above.insert(node.id(), around);
            match node.kind() {
                "compound_statement" | "function_definition" => below.in_function = true,
                "template_declaration" => below.template = Some(node),
                "namespace_definition" => match node.child_by_field_name("name") {
                    Some(name) => namespaces.extend(segments(name)),
                    None => below.in_anonymous_namespace = true,
                },
                "namespace_item" => statements.push(node),
                "namespace_alias_definition" => namespaces.extend(node.child_by_field_name("name").map(text)),
                "using_declaration" if node.child(1).is_some_and(|c| c.kind() == "namespace") => {
                    namespaces.extend(node.named_child(0).into_iter().flat_map(segments));
                }
                "struct_specifier" | "union_specifier" | "class_specifier" => {
                    classes.extend(node.child_by_field_name("name").map(text));
                }
                _ => {}
            }
        }
        if cursor.goto_first_child() {
            inside.push(below);
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                namespaces.retain(|n| !classes.contains(n));
                return Walked { above, namespaces, statements };
            }
            inside.pop();
        }
    }
}
