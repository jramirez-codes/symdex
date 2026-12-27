//! Which namespaces each scope opens, itself or through one it opens.
//!
//! Namespaces may open each other in any way, and a file may ask from every one of them. Those that
//! all lead to each other open the same, as do those that open the same ones, so each such set is
//! worked out once and shared ([`Graph::reach`]). Only what is asked about is looked at, as a file may
//! see many directives that none of its lookups needs. Nothing here recurses: a chain may be long.

use std::borrow::Cow;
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

/// The name of a namespace: of the index, or as a directive that names none of those has it.
pub type Name<'r> = Cow<'r, str>;

/// Gives what a scope opens itself.
pub type Opens<'o, 'r> = &'o dyn Fn(&str) -> Vec<Name<'r>>;

/// The scopes that open namespaces and the namespaces they open, as far as was asked.
#[derive(Default)]
pub struct Graph<'r> {
    known: RefCell<Known<'r>>,
    /// How many steps were taken, for tests of speed.
    steps: Cell<usize>,
}

#[derive(Default)]
struct Known<'r> {
    ids: HashMap<Name<'r>, u32>,
    names: Vec<Name<'r>>,
    opens: Vec<Vec<u32>>,
    component: Vec<u32>,
    /// Whether the nodes of each component lead to themselves.
    cyclic: Vec<bool>,
    order: Vec<u32>,
    /// The sets worked out, by the components they start from.
    reached: HashMap<Vec<u32>, Rc<[u32]>>,
    held: usize,
}

impl<'r> Known<'r> {
    fn id(&mut self, name: Name<'r>) -> u32 {
        if let Some(&id) = self.ids.get(&name) {
            return id;
        }
        let id = self.names.len() as u32;
        self.names.push(name.clone());
        self.opens.push(Vec::new());
        self.component.push(0);
        self.ids.insert(name, id);
        id
    }
}

/// Finds what nodes open, and numbers their components.
struct Explore<'g, 'o, 'r> {
    known: &'g mut Known<'r>,
    opens: Opens<'o, 'r>,
    steps: usize,
}

impl Walk for Explore<'_, '_, '_> {
    fn next(&mut self, node: u32) -> Vec<u32> {
        let names = (self.opens)(&self.known.names[node as usize]);
        let opens: Vec<u32> = names.into_iter().map(|name| self.known.id(name)).collect();
        self.steps += 1 + opens.len();
        self.known.opens[node as usize].clone_from(&opens);
        opens
    }

    fn close(&mut self, members: &[u32]) {
        let component = self.known.cyclic.len() as u32;
        let first = members[0];
        self.known.cyclic.push(members.len() > 1 || self.known.opens[first as usize].contains(&first));
        for &member in members {
            self.known.component[member as usize] = component;
        }
    }
}

impl<'r> Graph<'r> {
    /// The steps taken since this was last asked.
    pub fn steps(&self) -> usize {
        self.steps.take()
    }

    /// Every namespace that `scope` opens, itself or through one it opens.
    fn reach(&self, scope: &str, opens: Opens<'_, 'r>) -> Option<Rc<[u32]>> {
        let mut known = self.known.borrow_mut();
        let known = &mut *known;
        let node = match known.ids.get(scope) {
            Some(&node) => node,
            None => known.id(Cow::Owned(scope.to_string())),
        };
        let mut order = std::mem::take(&mut known.order);
        let mut explore = Explore { known: &mut *known, opens, steps: 0 };
        components(&mut order, node, &mut explore);
        let mut steps = explore.steps;
        known.order = order;

        let component = known.component[node as usize];
        let mut from: Vec<u32> = if known.cyclic[component as usize] {
            vec![component]
        } else {
            known.opens[node as usize].iter().map(|&n| known.component[n as usize]).collect()
        };
        if from.is_empty() {
            self.steps.set(self.steps.get() + steps);
            return None;
        }
        from.sort_unstable();
        from.dedup();
        if let Some(reached) = known.reached.get(&from) {
            return Some(reached.clone());
        }
        let mut seen = vec![false; known.names.len()];
        let mut reached = Vec::new();
        let mut queue = VecDeque::from([node]);
        while let Some(node) = queue.pop_front() {
            steps += 1 + known.opens[node as usize].len();
            for &to in &known.opens[node as usize] {
                if !std::mem::replace(&mut seen[to as usize], true) {
                    reached.push(to);
                    queue.push_back(to);
                }
            }
        }
        self.steps.set(self.steps.get() + steps);
        reached.sort_unstable();
        let reached: Rc<[u32]> = reached.into();
        if known.held + reached.len() > MAX_HELD {
            known.reached.clear();
            known.held = 0;
        }
        known.held += reached.len();
        known.reached.insert(from, reached.clone());
        Some(reached)
    }
}

/// The namespaces open somewhere, with all that those open.
#[derive(Default)]
pub struct Opened<'r> {
    graph: Rc<Graph<'r>>,
    sets: Vec<Rc<[u32]>>,
    /// Those a block opens, which nothing else may.
    others: BTreeSet<String>,
}

impl<'r> Opened<'r> {
    /// Those that `scopes` open.
    pub fn by<'s>(graph: &Rc<Graph<'r>>, scopes: impl IntoIterator<Item = &'s str>, opens: Opens<'_, 'r>) -> Self {
        let mut opened = Opened { graph: graph.clone(), ..Opened::default() };
        for scope in scopes {
            opened.through(scope, opens);
        }
        opened
    }

    /// Open the namespace `name` too.
    pub fn open(&mut self, name: &str, opens: Opens<'_, 'r>) {
        self.others.insert(name.to_string());
        self.through(name, opens);
    }

    fn through(&mut self, scope: &str, opens: Opens<'_, 'r>) {
        if let Some(set) = self.graph.reach(scope, opens).filter(|set| !self.sets.iter().any(|s| Rc::ptr_eq(s, set))) {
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
        let in_sets = || self.graph.known.borrow().ids.get(name).is_some_and(|id| self.sets.iter().any(|s| s.binary_search(id).is_ok()));
        self.others.contains(name) || in_sets()
    }

    /// Their names, in order.
    pub fn names(&self) -> Vec<String> {
        let known = self.graph.known.borrow();
        let of_sets = self.sets.iter().flat_map(|s| s.iter()).map(|&id| known.names[id as usize].to_string());
        let names: BTreeSet<String> = self.others.iter().cloned().chain(of_sets).collect();
        names.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What each scope opens, by a list of who opens what.
    fn opens(edges: Vec<(String, String)>) -> impl Fn(&str) -> Vec<Name<'static>> {
        let mut all: HashMap<String, Vec<String>> = HashMap::new();
        for (from, to) in edges {
            all.entry(from).or_default().push(to);
        }
        move |scope| all.get(scope).into_iter().flatten().map(|n| Cow::Owned(n.clone())).collect()
    }

    #[test]
    fn a_scope_opens_what_those_it_opens_do() {
        let edges = [("a", "b"), ("b", "c"), ("c", "b"), ("c", "d"), ("e", "e"), ("x", "b"), ("", "a")];
        let opens = opens(edges.map(|(a, b)| (a.to_string(), b.to_string())).to_vec());
        let graph = Rc::new(Graph::default());
        let names = |scopes: &[&str]| Opened::by(&graph, scopes.iter().copied(), &opens).names().join(" ");
        assert_eq!([names(&["a"]), names(&["b"]), names(&["d"]), names(&["e"]), names(&[""])], ["b c d", "b c d", "", "e", "a b c d"]);
        assert_eq!(names(&["e", "b", "none"]), "b c d e");
        // One set for all that open the same.
        let sets = |scope| Opened::by(&graph, [scope], &opens).sets;
        assert!(["a", "c", "x"].iter().all(|s| Rc::ptr_eq(&sets(s)[0], &sets("b")[0])));
        let mut opened = Opened::by(&graph, ["e"], &opens);
        opened.open("c", &opens);
        opened.open("elsewhere", &opens);
        assert_eq!(opened.names(), ["b", "c", "d", "e", "elsewhere"]);
        assert!(opened.contains("d") && opened.contains("elsewhere") && !opened.contains("a"));
        assert!(Opened::by(&graph, ["d"], &opens).is_empty());
    }

    #[test]
    fn a_long_chain_needs_no_deep_stack() {
        let run = || {
            let link = |i: usize| (format!("n{i}"), format!("n{}", (i + 1) % 50_000));
            let chain = opens((0..49_999).map(link).collect());
            assert_eq!(Opened::by(&Rc::default(), ["n0"], &chain).len(), 49_999);
            let ring = opens((0..50_000).map(link).collect());
            assert_eq!(Opened::by(&Rc::default(), ["n7"], &ring).len(), 50_000);
        };
        std::thread::Builder::new().stack_size(128 << 10).spawn(run).unwrap().join().unwrap();
    }
}
