//! The candidates of one name, indexed once for every file that refers to it.
//!
//! A common name (`get`) has about as many nodes as the repository has classes, and as many
//! files calling it. Looking through all of them in each file would be quadratic, so a file
//! only asks for the ones it can name: by qualified name, or in the files it sees.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use super::super::Key;
use super::pair::is_source_file;
use crate::model::NodeKind;

/// A [`Pool`] several threads ask for and one builds.
pub type SharedPool<'a> = Arc<OnceLock<Pool<'a>>>;

/// The nodes of one name that one kind of reference may mean.
pub struct Pool<'a> {
    /// The kind and name of the references it is for.
    pub key: String,
    pub all: Group<'a>,
    by_qual: HashMap<&'a str, Group<'a>>,
    /// By every `::` suffix of the qualified name shorter than the whole, built when asked.
    by_suffix: OnceLock<HashMap<&'a str, Group<'a>>>,
    /// Whether any file can call something of this name, so that it doesn't mean a type.
    pub callable: bool,
    /// The files with a `static` function of this name: only those that see them can.
    pub internal_callables: HashSet<&'a str>,
    /// The source files with a macro of this name ([`is_source_macro`]).
    pub source_macros: HashSet<&'a str>,
    pub has_types: bool,
}

pub fn is_callable(kind: NodeKind) -> bool {
    matches!(kind, NodeKind::Function | NodeKind::Method | NodeKind::Macro)
}

/// Whether `n` is a macro defined in a source file, which holds in that file, what includes it, what
/// it includes and what is included after it ([`Includes::before`]), and nowhere else.
///
/// [`Includes::before`]: super::Includes::before
pub fn is_source_macro(n: &Key) -> bool {
    n.kind == NodeKind::Macro && is_source_file(n.file)
}

/// Some of a name's nodes.
pub struct Group<'a> {
    pub nodes: Vec<&'a Key<'a>>,
    /// Whether every file can name one of them; and whether one that is callable.
    pub open: [bool; 2],
    pub has_source_macros: bool,
    /// By file, built when asked.
    by_file: OnceLock<HashMap<&'a str, Vec<&'a Key<'a>>>>,
    /// What they mean to a file that sees none of them: the same for all of those.
    pub far: [OnceLock<Vec<&'a Key<'a>>>; 6],
}

impl<'a> Group<'a> {
    fn new(nodes: Vec<&'a Key<'a>>) -> Self {
        let open = |n: &&Key| !n.marks.internal && !is_source_macro(n);
        let open = [nodes.iter().any(|n| open(n)), nodes.iter().any(|n| open(n) && is_callable(n.kind))];
        let has_source_macros = nodes.iter().any(|n| is_source_macro(n));
        Group { nodes, open, has_source_macros, by_file: OnceLock::new(), far: Default::default() }
    }

    /// The nodes of each file that has any.
    pub fn files(&self) -> &HashMap<&'a str, Vec<&'a Key<'a>>> {
        self.by_file.get_or_init(|| {
            let mut by_file: HashMap<&str, Vec<&Key>> = HashMap::new();
            for &node in &self.nodes {
                by_file.entry(node.file).or_default().push(node);
            }
            by_file
        })
    }

    pub fn in_file(&self, file: &str) -> &[&'a Key<'a>] {
        self.files().get(file).map_or(&[], Vec::as_slice)
    }
}

fn groups<'a>(nodes: HashMap<&'a str, Vec<&'a Key<'a>>>) -> HashMap<&'a str, Group<'a>> {
    nodes.into_iter().map(|(name, nodes)| (name, Group::new(nodes))).collect()
}

impl<'a> Pool<'a> {
    pub fn new(key: String, nodes: Vec<&'a Key<'a>>) -> Self {
        let mut by_qual: HashMap<&str, Vec<&Key>> = HashMap::new();
        for &node in &nodes {
            by_qual.entry(node.qual_name).or_default().push(node);
        }
        let callable = nodes.iter().any(|n| is_callable(n.kind) && !n.marks.internal && !is_source_macro(n));
        let internal_callables = nodes.iter().filter(|n| is_callable(n.kind) && n.marks.internal).map(|n| n.file).collect();
        let source_macros = nodes.iter().filter(|n| is_source_macro(n)).map(|n| n.file).collect();
        let has_types = nodes.iter().any(|n| !is_callable(n.kind));
        let by_qual = groups(by_qual);
        Pool { key, all: Group::new(nodes), by_qual, by_suffix: OnceLock::new(), callable, internal_callables, source_macros, has_types }
    }

    /// The nodes whose qualified name is `qual_name`, if there are any.
    pub fn qualified(&self, qual_name: &str) -> Option<&Group<'a>> {
        self.by_qual.get(qual_name)
    }

    /// The nodes whose qualified name ends in `::` and `path`, if there are any.
    pub fn ending(&self, path: &str) -> Option<&Group<'a>> {
        let by_suffix = self.by_suffix.get_or_init(|| {
            let mut map: HashMap<&str, Vec<&Key>> = HashMap::new();
            for &node in &self.all.nodes {
                for (at, _) in node.qual_name.match_indices("::") {
                    map.entry(&node.qual_name[at + 2..]).or_default().push(node);
                }
            }
            groups(map)
        });
        by_suffix.get(path)
    }
}
