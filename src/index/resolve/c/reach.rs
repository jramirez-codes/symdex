//! Which namespaces each scope opens, itself or through one it opens.
//!
//! Namespaces may open each other in any way, and a file may ask from every one of them. Those that
//! all lead to each other open the same, as do those that open the same ones, so each such set is
//! worked out once and shared ([`Graph::reach`]). Nothing here recurses: a chain may be long.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::rc::Rc;

/// The members of the sets kept, together, before they are dropped to be worked out again: scopes
/// that each open the one before have a set each, all different.
const MAX_HELD: usize = 1 << 22;

/// Something with numbered nodes for [`components`] to go through.
pub trait Walk {
    /// The nodes `node` leads to. Asked once for each.
    fn next(&mut self, node: u32) -> Vec<u32>;
    /// `members` all lead to each other, and all else they lead to was closed before.
    fn close(&mut self, members: &[u32]);
}

const CLOSED: u32 = u32::MAX;

/// Close the strongly connected components of all that `root` leads to, each after those it leads
/// to (Tarjan's algorithm). `order` remembers what is closed from one call to the next.
pub fn components(order: &mut Vec<u32>, root: u32, walk: &mut impl Walk) {
    struct Frame {
        node: u32,
        next: Vec<u32>,
        at: usize,
        low: u32,
    }
    let mut count = 0;
    let mut open: Vec<u32> = Vec::new();
    let mut frames: Vec<Frame> = Vec::new();
    let mut entered = Some(root);
    loop {
        if let Some(node) = entered.take() {
            let i = node as usize;
            if order.len() <= i {
                order.resize(i + 1, 0);
            }
            match order[i] {
                0 => {
                    count += 1;
                    order[i] = count;
                    open.push(node);
                    frames.push(Frame { node, next: walk.next(node), at: 0, low: count });
                }
                CLOSED => {}
                seen => {
                    if let Some(frame) = frames.last_mut() {
                        frame.low = frame.low.min(seen);
                    }
                }
            }
        }
        let Some(frame) = frames.last_mut() else { return };
        if let Some(&to) = frame.next.get(frame.at) {
            frame.at += 1;
            entered = Some(to);
            continue;
        }
        let Some(done) = frames.pop() else { return };
        if done.low == order[done.node as usize] {
            let first = open.iter().rposition(|&n| n == done.node).unwrap_or_default();
            let members = open.split_off(first);
            for &member in &members {
                order[member as usize] = CLOSED;
            }
            walk.close(&members);
        } else if let Some(frame) = frames.last_mut() {
            frame.low = frame.low.min(done.low);
        }
    }
}

/// The scopes that open namespaces and the namespaces they open, numbered in order of their names.
#[derive(Default)]
pub struct Graph {
    ids: HashMap<String, u32>,
    names: Vec<String>,
    opens: Vec<Vec<u32>>,
    component: Vec<u32>,
    /// Whether the nodes of each component lead to themselves.
    cyclic: Vec<bool>,
    /// The sets worked out, by the components they start from.
    reached: RefCell<HashMap<Vec<u32>, Rc<[u32]>>>,
    held: Cell<usize>,
    /// How many steps were taken, for tests of speed.
    steps: Cell<usize>,
}

/// Numbers the components of a graph.
struct Number<'g>(&'g mut Graph);

impl Walk for Number<'_> {
    fn next(&mut self, node: u32) -> Vec<u32> {
        self.0.opens[node as usize].clone()
    }

    fn close(&mut self, members: &[u32]) {
        let component = self.0.cyclic.len() as u32;
        let first = members[0];
        self.0.cyclic.push(members.len() > 1 || self.0.opens[first as usize].contains(&first));
        for &member in members {
            self.0.component[member as usize] = component;
        }
    }
}

impl Graph {
    /// From what each scope opens itself.
    pub fn new(opens: &HashMap<&str, BTreeSet<String>>) -> Self {
        let all: BTreeSet<&str> = opens.iter().flat_map(|(&scope, names)| names.iter().map(String::as_str).chain([scope])).collect();
        let names: Vec<String> = all.into_iter().map(String::from).collect();
        let ids: HashMap<String, u32> = names.iter().cloned().zip(0..).collect();
        let of = |name: &String| opens.get(name.as_str()).into_iter().flatten().map(|n| ids[n]).collect();
        let edges: Vec<Vec<u32>> = names.iter().map(of).collect();
        let mut graph = Graph { component: vec![0; names.len()], opens: edges, ids, names, ..Graph::default() };
        graph.steps.set(graph.opens.iter().map(Vec::len).sum::<usize>() + graph.names.len());
        let mut order = Vec::new();
        for node in 0..graph.names.len() as u32 {
            components(&mut order, node, &mut Number(&mut graph));
        }
        graph
    }

    /// The steps taken since this was last asked.
    pub fn steps(&self) -> usize {
        self.steps.take()
    }

    /// Every namespace that `scope` opens, itself or through one it opens, in order.
    fn reach(&self, scope: &str) -> Option<Rc<[u32]>> {
        let node = *self.ids.get(scope)? as usize;
        let mut from: Vec<u32> = if self.cyclic[self.component[node] as usize] {
            vec![self.component[node]]
        } else {
            self.opens[node].iter().map(|&n| self.component[n as usize]).collect()
        };
        if from.is_empty() {
            return None;
        }
        from.sort_unstable();
        from.dedup();
        if let Some(reached) = self.reached.borrow().get(&from) {
            return Some(reached.clone());
        }
        let mut seen = vec![false; self.names.len()];
        let mut reached = Vec::new();
        let mut queue = VecDeque::from([node as u32]);
        while let Some(node) = queue.pop_front() {
            self.steps.set(self.steps.get() + 1 + self.opens[node as usize].len());
            for &to in &self.opens[node as usize] {
                if !std::mem::replace(&mut seen[to as usize], true) {
                    reached.push(to);
                    queue.push_back(to);
                }
            }
        }
        reached.sort_unstable();
        let reached: Rc<[u32]> = reached.into();
        if self.held.get() + reached.len() > MAX_HELD {
            self.reached.borrow_mut().clear();
            self.held.set(0);
        }
        self.held.set(self.held.get() + reached.len());
        self.reached.borrow_mut().insert(from, reached.clone());
        Some(reached)
    }
}

/// The namespaces open somewhere, with all that those open.
#[derive(Default)]
pub struct Opened {
    graph: Rc<Graph>,
    sets: Vec<Rc<[u32]>>,
    /// Those a block opens, which nothing else may.
    others: BTreeSet<String>,
}

impl Opened {
    /// Those that `scopes` open.
    pub fn by<'s>(graph: &Rc<Graph>, scopes: impl IntoIterator<Item = &'s str>) -> Self {
        let mut opened = Opened { graph: graph.clone(), ..Opened::default() };
        for scope in scopes {
            opened.through(scope);
        }
        opened
    }

    /// Open the namespace `name` too.
    pub fn open(&mut self, name: &str) {
        self.others.insert(name.to_string());
        self.through(name);
    }

    fn through(&mut self, scope: &str) {
        if let Some(set) = self.graph.reach(scope).filter(|set| !self.sets.iter().any(|s| Rc::ptr_eq(s, set))) {
            self.sets.push(set);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.others.is_empty() && self.sets.is_empty()
    }

    /// How many there are at most: sets may overlap.
    pub fn len(&self) -> usize {
        self.others.len() + self.sets.iter().map(|s| s.len()).sum::<usize>()
    }

    pub fn contains(&self, name: &str) -> bool {
        let in_sets = || self.graph.ids.get(name).is_some_and(|id| self.sets.iter().any(|s| s.binary_search(id).is_ok()));
        self.others.contains(name) || in_sets()
    }

    /// Their names, in order.
    pub fn names(&self) -> Vec<&str> {
        let of_sets = self.sets.iter().flat_map(|s| s.iter()).map(|&id| self.graph.names[id as usize].as_str());
        let mut names: Vec<&str> = self.others.iter().map(String::as_str).chain(of_sets).collect();
        names.sort_unstable();
        names.dedup();
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(edges: &[(&str, &str)]) -> Rc<Graph> {
        let mut opens: HashMap<&str, BTreeSet<String>> = HashMap::new();
        for (from, to) in edges {
            opens.entry(from).or_default().insert(to.to_string());
        }
        Rc::new(Graph::new(&opens))
    }

    #[test]
    fn a_scope_opens_what_those_it_opens_do() {
        let graph = graph(&[("a", "b"), ("b", "c"), ("c", "b"), ("c", "d"), ("e", "e"), ("x", "b"), ("", "a")]);
        let names = |scopes: &[&str]| Opened::by(&graph, scopes.iter().copied()).names().join(" ");
        assert_eq!([names(&["a"]), names(&["b"]), names(&["d"]), names(&["e"]), names(&[""])], ["b c d", "b c d", "", "e", "a b c d"]);
        assert_eq!(names(&["e", "b", "none"]), "b c d e");
        // One set for all that open the same.
        let sets = |scope| Opened::by(&graph, [scope]).sets;
        assert!(["a", "c", "x"].iter().all(|s| Rc::ptr_eq(&sets(s)[0], &sets("b")[0])));
        let mut opened = Opened::by(&graph, ["e"]);
        opened.open("c");
        opened.open("elsewhere");
        assert_eq!(opened.names(), ["b", "c", "d", "e", "elsewhere"]);
        assert!(opened.contains("d") && opened.contains("elsewhere") && !opened.contains("a"));
        assert!(Opened::by(&graph, ["d"]).is_empty());
    }

    #[test]
    fn a_long_chain_needs_no_deep_stack() {
        let run = || {
            let names: Vec<String> = (0..50_000).map(|i| format!("n{i}")).collect();
            let chain: Vec<(&str, &str)> = names.windows(2).map(|w| (w[0].as_str(), w[1].as_str())).collect();
            assert_eq!(Opened::by(&graph(&chain), ["n0"]).len(), 49_999);
            let ring = [chain, vec![("n49999", "n0")]].concat();
            assert_eq!(Opened::by(&graph(&ring), ["n7"]).len(), 50_000);
        };
        std::thread::Builder::new().stack_size(128 << 10).spawn(run).unwrap().join().unwrap();
    }
}
