//! What the paths that using-declarations lead to mean, remembered.
//!
//! `namespace b { using a::f; }` makes `b::f` whatever `a::f` is, which another using-declaration
//! may say in turn. A file that uses every name of a long chain must not follow the chain from
//! each. So what a path in a scope means is kept: which of the names it leads to exist, as a link to
//! what the next one leads to wherever it adds nothing of its own. That stays small however long
//! the chain is, and only what a lookup really finds is gone through again.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::reach::{Walk, components};

/// A path to look for in a scope.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct State {
    pub scope: String,
    pub path: String,
    /// How many segments at the end of the path are what was asked for. What is before them is
    /// what a using-declaration put there.
    pub asked: usize,
    /// Whether to go through each namespace opened, not straight to the one that has the name.
    pub plain: bool,
}

/// What a state leads to in one step.
#[derive(Default)]
pub struct Step {
    /// The qualified name it is, if something has that.
    pub found: Option<String>,
    /// What using-declarations of the name itself say it is, if that can make a difference.
    pub said: Vec<String>,
    /// The first of the others they say.
    pub other: Option<Rc<str>>,
    /// Following what a using-declaration put there leads to ever longer paths.
    pub endless: bool,
    pub next: Vec<State>,
}

/// What the states of a component have of their own, and the groups they lead to.
struct Group {
    found: Vec<String>,
    said: Vec<String>,
    next: Vec<u32>,
}

/// What a state means.
#[derive(Clone, Default)]
struct Meaning {
    group: Option<u32>,
    other: Option<Rc<str>>,
    endless: bool,
}

/// What is known of the paths ending in one name.
#[derive(Default)]
pub struct Meanings {
    ids: HashMap<State, u32>,
    states: Vec<State>,
    /// What each leads to, until its meaning is known.
    steps: Vec<Option<(Step, Vec<u32>)>>,
    known: Vec<Option<Meaning>>,
    order: Vec<u32>,
    groups: Vec<Group>,
    /// The groups with nothing of their own, by the groups they lead to.
    joints: HashMap<Vec<u32>, u32>,
}

struct Walker<'m, F> {
    meanings: &'m mut Meanings,
    step: F,
}

impl<F: FnMut(&State) -> Step> Walk for Walker<'_, F> {
    fn next(&mut self, node: u32) -> Vec<u32> {
        let mut step = (self.step)(&self.meanings.states[node as usize]);
        let next: Vec<u32> = std::mem::take(&mut step.next).into_iter().map(|state| self.meanings.id(state)).collect();
        self.meanings.steps[node as usize] = Some((step, next.clone()));
        next
    }

    fn close(&mut self, members: &[u32]) {
        self.meanings.close(members);
    }
}

fn first(a: Option<Rc<str>>, b: Option<Rc<str>>) -> Option<Rc<str>> {
    a.into_iter().chain(b).min()
}

impl Meanings {
    fn id(&mut self, state: State) -> u32 {
        if let Some(&id) = self.ids.get(&state) {
            return id;
        }
        let id = self.states.len() as u32;
        self.states.push(state.clone());
        self.steps.push(None);
        self.known.push(None);
        self.ids.insert(state, id);
        id
    }

    fn close(&mut self, members: &[u32]) {
        let mut all = Meaning::default();
        let (mut found, mut said, mut next) = (Vec::new(), Vec::new(), Vec::new());
        for &member in members {
            let Some((step, to)) = self.steps[member as usize].take() else { continue };
            found.extend(step.found);
            said.extend(step.said);
            all.endless |= step.endless;
            all.other = first(all.other, step.other);
            // Those not known yet are members too.
            for known in to.iter().filter_map(|&to| self.known[to as usize].as_ref()) {
                all.endless |= known.endless;
                all.other = first(all.other, known.other.clone());
                next.extend(known.group);
            }
        }
        next.sort_unstable();
        next.dedup();
        let new = self.groups.len() as u32;
        all.group = match next[..] {
            _ if !found.is_empty() || !said.is_empty() => Some(new),
            [] => None,
            [only] => Some(only),
            _ => Some(*self.joints.entry(next.clone()).or_insert(new)),
        };
        if all.group == Some(new) {
            self.groups.push(Group { found, said, next });
        }
        for &member in members {
            self.known[member as usize] = Some(all.clone());
        }
    }

    /// Add to `found` the names that exist among those `state` leads to by way of `step`, and to
    /// `said` what using-declarations of the name say it is: all that matter, or one if none does.
    /// How many groups that took; `None`, with nothing added, if it is endless.
    pub fn of(&mut self, state: State, step: impl FnMut(&State) -> Step, found: &mut Vec<String>, said: &mut Vec<String>) -> Option<usize> {
        let id = self.id(state);
        let mut order = std::mem::take(&mut self.order);
        components(&mut order, id, &mut Walker { meanings: self, step });
        self.order = order;
        let meaning = self.known[id as usize].clone().unwrap_or_default();
        if meaning.endless {
            return None;
        }
        said.extend(meaning.other.map(|s| s.to_string()));
        let mut seen: HashSet<u32> = meaning.group.into_iter().collect();
        let mut queue: Vec<u32> = seen.iter().copied().collect();
        while let Some(group) = queue.pop() {
            let group = &self.groups[group as usize];
            found.extend(group.found.iter().cloned());
            said.extend(group.said.iter().cloned());
            queue.extend(group.next.iter().copied().filter(|&g| seen.insert(g)));
        }
        Some(seen.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(i: usize) -> State {
        State { scope: i.to_string(), path: "f".to_string(), asked: 1, plain: false }
    }

    /// What `from` means where each state leads to those `next` gives and `found` are there, and
    /// how many groups that took.
    fn meaning(all: &mut Meanings, from: usize, next: &dyn Fn(usize) -> Vec<usize>, found: &[usize]) -> Option<(Vec<String>, usize)> {
        let mut names = Vec::new();
        let step = |state: &State| {
            let i: usize = state.scope.parse().unwrap();
            let is = found.contains(&i);
            Step { found: is.then(|| state.scope.clone()), next: if is { vec![] } else { next(i).into_iter().map(at).collect() }, ..Step::default() }
        };
        let took = all.of(at(from), step, &mut names, &mut Vec::new())?;
        names.sort();
        Some((names, took))
    }

    #[test]
    fn a_state_means_what_all_it_leads_to_does() {
        // 1 and 2 lead to each other, 3 to nothing, 4 to both ends.
        let next = |i: usize| [vec![1], vec![2, 8], vec![1, 3], vec![], vec![0, 9], vec![9, 8]].get(i).cloned().unwrap_or_default();
        let mut all = Meanings::default();
        let mut of = |i| meaning(&mut all, i, &next, &[8, 9]).unwrap().0.join(" ");
        assert_eq!([of(0), of(2), of(3), of(4), of(5), of(8)], ["8", "8", "", "8 9", "8 9", "8"]);
    }

    #[test]
    fn a_long_chain_is_one_group_and_needs_no_deep_stack() {
        let run = || {
            let mut all = Meanings::default();
            let next = |i: usize| (i < 50_000).then_some(i + 1).into_iter().collect();
            assert_eq!(meaning(&mut all, 0, &next, &[50_000]), Some((vec!["50000".to_string()], 1)));
            assert_eq!(meaning(&mut all, 25_000, &next, &[50_000]), Some((vec!["50000".to_string()], 1)));
            assert_eq!((all.groups.len(), all.states.len()), (1, 50_001));
            let mut ring = Meanings::default();
            assert_eq!(meaning(&mut ring, 7, &|i| vec![(i + 1) % 50_000], &[]), Some((vec![], 0)));
        };
        std::thread::Builder::new().stack_size(128 << 10).spawn(run).unwrap().join().unwrap();
    }

    #[test]
    fn what_leads_to_an_endless_state_is_endless() {
        let mut all = Meanings::default();
        let step = |state: &State| match state.scope.as_str() {
            "0" => Step { next: vec![at(1), at(2)], ..Step::default() },
            "1" => Step { endless: true, ..Step::default() },
            _ => Step { found: Some("here".to_string()), ..Step::default() },
        };
        let mut found = Vec::new();
        assert_eq!(all.of(at(0), step, &mut found, &mut Vec::new()), None);
        assert!(found.is_empty());
        assert_eq!(all.of(at(2), step, &mut found, &mut Vec::new()), Some(1));
        assert_eq!(found, ["here"]);
    }
}
