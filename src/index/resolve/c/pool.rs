//! The candidates of one name, indexed once for every file that refers to it.
//!
//! A common name (`get`) has about as many nodes as the repository has classes, and as many
//! files calling it. Looking through all of them in each file would be quadratic, so a file
//! only asks for the ones it can name: by qualified name, or in the files it sees.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock};

use super::super::Key;
use crate::model::NodeKind;

/// A [`Pool`] several threads ask for and one builds.
pub type SharedPool<'a> = Arc<OnceLock<Pool<'a>>>;

/// The nodes of one name that one kind of reference may mean.
pub struct Pool<'a> {
    pub nodes: Vec<&'a Key<'a>>,
    pub by_file: HashMap<&'a str, Vec<&'a Key<'a>>>,
    by_qual: HashMap<&'a str, Vec<&'a Key<'a>>>,
    /// By every `::` suffix of the qualified name shorter than the whole, built when asked.
    by_suffix: OnceLock<HashMap<&'a str, Vec<&'a Key<'a>>>>,
    /// Whether any file can call something of this name, so that it doesn't mean a type.
    pub callable: bool,
    /// The files with a `static` function of this name: only those that see them can.
    pub internal_callables: HashSet<&'a str>,
    pub has_types: bool,
    /// What the name means to a file that sees none of its nodes: the same for all of them.
    pub far: RwLock<HashMap<(u8, bool), Vec<&'a Key<'a>>>>,
}

pub fn is_callable(kind: NodeKind) -> bool {
    matches!(kind, NodeKind::Function | NodeKind::Method | NodeKind::Macro)
}

impl<'a> Pool<'a> {
    pub fn new(nodes: Vec<&'a Key<'a>>) -> Self {
        let mut by_file: HashMap<&str, Vec<&Key>> = HashMap::new();
        let mut by_qual: HashMap<&str, Vec<&Key>> = HashMap::new();
        for &node in &nodes {
            by_file.entry(node.file).or_default().push(node);
            by_qual.entry(node.qual_name).or_default().push(node);
        }
        let callable = nodes.iter().any(|n| is_callable(n.kind) && !n.marks.internal);
        let internal_callables = nodes.iter().filter(|n| is_callable(n.kind) && n.marks.internal).map(|n| n.file).collect();
        let has_types = nodes.iter().any(|n| !is_callable(n.kind));
        Pool { nodes, by_file, by_qual, by_suffix: Default::default(), callable, internal_callables, has_types, far: Default::default() }
    }

    /// The nodes whose qualified name is `qual_name`.
    pub fn qualified(&self, qual_name: &str) -> &[&'a Key<'a>] {
        self.by_qual.get(qual_name).map_or(&[], Vec::as_slice)
    }

    /// The nodes whose qualified name ends in `::` and `path`.
    pub fn ending(&self, path: &str) -> &[&'a Key<'a>] {
        let by_suffix = self.by_suffix.get_or_init(|| {
            let mut map: HashMap<&str, Vec<&Key>> = HashMap::new();
            for &node in &self.nodes {
                for (at, _) in node.qual_name.match_indices("::") {
                    map.entry(&node.qual_name[at + 2..]).or_default().push(node);
                }
            }
            map
        });
        by_suffix.get(path).map_or(&[], Vec::as_slice)
    }
}
