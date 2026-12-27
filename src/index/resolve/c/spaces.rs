//! What `using namespace`, using-declarations and namespace aliases bring into reach.
//!
//! A name put in a namespace by a `using` is found wherever that namespace is: by code inside it,
//! by a path that names it, and through a `using namespace` of it, transitively ([`Usings::find`]).
//! Which namespace each `using namespace` opens is worked out once for a file ([`Usings::new`]),
//! and what all of them open together once for all scopes that open the same ([`Graph`]).
//!
//! A lookup doesn't go through every namespace open: it starts from those that have the name, or a
//! `using` that could lead to it ([`Usings::relevant`]). Where a using-declaration leads is
//! remembered ([`Meanings`]).

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::meaning::{Meanings, State, Step};
use super::pair::{Place, join, placed};
use super::reach::{Graph, Opened};
use crate::model::Import;

/// The namespaces of the whole index.
#[derive(Default)]
pub struct Namespaces<'a> {
    /// The files that open each, by qualified name.
    files: HashMap<&'a str, HashSet<&'a str>>,
    /// Their qualified names, by the last segment.
    by_name: HashMap<&'a str, Vec<&'a str>>,
    /// How many names were looked at: what tests of speed count.
    pub work: AtomicUsize,
}

impl<'a> Namespaces<'a> {
    /// From the qualified name and file of every namespace node.
    pub fn new(nodes: impl Iterator<Item = (&'a str, &'a str)>) -> Self {
        let mut spaces = Namespaces::default();
        for (qual_name, file) in nodes {
            let files = spaces.files.entry(qual_name).or_default();
            if files.is_empty() {
                spaces.by_name.entry(last_segment(qual_name)).or_default().push(qual_name);
            }
            files.insert(file);
        }
        spaces
    }

    /// Whether one of the files `visible` opens the namespace `name`.
    fn seen(&self, name: &str, visible: &HashSet<&str>) -> bool {
        let Some(files) = self.files.get(name) else { return false };
        if files.len() < visible.len() { files.iter().any(|f| visible.contains(f)) } else { visible.iter().any(|f| files.contains(f)) }
    }

    /// The namespaces inside another whose names end in `path`, each with what is before that.
    fn ending(&self, path: &str) -> impl Iterator<Item = (&'a str, &'a str)> {
        let named = self.by_name.get(last_segment(path)).into_iter().flatten();
        named.filter_map(move |&n| Some((n, n.strip_suffix(path)?.strip_suffix("::")?)))
    }

    fn count(&self, n: usize) {
        self.work.fetch_add(n, Ordering::Relaxed);
    }
}

/// A `using namespace`, using-declaration or namespace alias, and where it holds.
pub struct Using<'r> {
    /// The name it declares; [`Import::GLOB`] for `using namespace`.
    pub local: &'r str,
    /// Whether it is a using-declaration, not an alias.
    pub declaration: bool,
    pub module: &'r str,
    pub place: Place<'r>,
    pub line: u32,
}

impl<'r> Using<'r> {
    /// `None` for an `#include`.
    fn new(import: &'r Import) -> Option<Self> {
        if import.module.starts_with(['"', '<']) {
            return None;
        }
        let (module, place) = placed(&import.module);
        let declaration = !import.is_glob() && import.symbol.is_some();
        Some(Using { local: &import.local, declaration, module, place, line: import.line })
    }

    pub fn is_glob(&self) -> bool {
        self.local == Import::GLOB
    }

    pub fn is_alias(&self) -> bool {
        !self.declaration && !self.is_glob()
    }

    /// The line the block it is in ends on.
    pub fn end(&self) -> u32 {
        match self.place {
            Place::Block(end, _) => end,
            Place::Scope(_) => u32::MAX,
        }
    }
}

/// What a name is declared to be in a scope.
#[derive(Default)]
struct Bound<'r> {
    /// By using-declarations: what the name is qualified with.
    declared: BTreeSet<&'r str>,
    /// By namespace aliases: the namespaces.
    aliases: BTreeSet<&'r str>,
}

/// What [`Usings::find`] found.
#[derive(Default)]
pub struct Hits {
    /// The qualified names, in order.
    pub found: Vec<String>,
    /// What using-declarations of the name itself say it is, in order: those that
    /// [matter](Names::matters), or else at least one. If nothing was found, that isn't indexed, or
    /// not under the name they give.
    pub declared: Vec<String>,
}

/// Where to look for a path.
pub enum Start {
    In(String, String),
    /// In every namespace open.
    Opened(String),
}

impl Start {
    /// Where to look for `name` in what this is.
    pub fn then(self, name: &str) -> Start {
        match self {
            Start::In(scope, path) => Start::In(scope, join(&path, name)),
            Start::Opened(path) => Start::Opened(join(&path, name)),
        }
    }
}

/// The names a lookup may find.
pub trait Names {
    /// Whether something it may mean has this qualified name.
    fn has(&self, qual_name: &str) -> bool;
    /// The scopes that may have `path`; none if that takes looking at more than `most`.
    fn scopes_of(&self, path: &str, most: usize) -> Option<Vec<&str>>;
    /// Whether it makes a difference that a using-declaration says that this is what is meant.
    fn matters(&self, qual_name: &str) -> bool;
    /// What all else that decides [`has`](Names::has) is named, among the lookups of a file.
    fn key(&self) -> String;
}

/// What is before `::path` in `name`.
pub fn before<'n>(name: &'n str, path: &str) -> Option<&'n str> {
    name.strip_suffix(path)?.strip_suffix("::")
}

/// As many namespaces as are looked through one by one.
const FEW: usize = 8;

/// The `using`s and aliases a file sees, but for those in a block of another file.
pub struct Usings<'r> {
    spaces: &'r Namespaces<'r>,
    /// The namespaces each scope opens itself, by its qualified name.
    opens: HashMap<&'r str, BTreeSet<String>>,
    /// What each scope declares, by its qualified name and then the name.
    names: HashMap<&'r str, HashMap<&'r str, Bound<'r>>>,
    /// The file's own that hold in a block, in source order.
    pub blocks: Vec<Using<'r>>,
    graph: OnceCell<Rc<Graph>>,
    /// The scopes with a using-declaration or alias of each name, and those that open a namespace,
    /// by their own last segment.
    places: OnceCell<[HashMap<&'r str, Vec<&'r str>>; 2]>,
    /// By [`Names::key`].
    meanings: RefCell<HashMap<String, Meanings>>,
}

impl<'r> Usings<'r> {
    /// Those of `file`, which sees the files `visible`; `imports` gives a file's imports.
    pub fn new<I: Iterator<Item = &'r Import>>(
        spaces: &'r Namespaces<'r>,
        file: &str,
        visible: &HashSet<&'r str>,
        imports: impl Fn(&'r str) -> I,
    ) -> Self {
        let mut usings = Usings {
            spaces,
            opens: HashMap::new(),
            names: HashMap::new(),
            blocks: Vec::new(),
            graph: OnceCell::new(),
            places: OnceCell::new(),
            meanings: RefCell::default(),
        };
        // However many files repeat one, it says the same.
        let mut directives: BTreeSet<(&str, &str)> = BTreeSet::new();
        for &seen in visible {
            for using in imports(seen).filter_map(Using::new) {
                match using.place {
                    Place::Block(..) if seen == file => usings.blocks.push(using),
                    Place::Block(..) => {}
                    Place::Scope(scope) if using.is_glob() => {
                        directives.insert((scope, using.module));
                    }
                    // `using Base::Base;` in a class inherits constructors and declares no name.
                    // In a namespace it is an ordinary one: `using date::date;`.
                    Place::Scope(scope) if using.declaration && usings.is_class(scope) && last_segment(using.module) == using.local => {}
                    Place::Scope(scope) => {
                        let bound = usings.names.entry(scope).or_default().entry(using.local).or_default();
                        if using.declaration { &mut bound.declared } else { &mut bound.aliases }.insert(using.module);
                    }
                }
            }
        }
        usings.blocks.sort_by_key(|u| (u.line, u.local, u.module));
        usings.open(directives, visible);
        usings
    }

    /// Work out which namespaces `directives`, each a scope and what it opens, mean.
    fn open(&mut self, directives: BTreeSet<(&'r str, &'r str)>, visible: &HashSet<&str>) {
        let spaces = self.spaces;
        let mut pending: Vec<(&'r str, String, String)> = Vec::new();
        for (scope, module) in directives {
            let (base, module) = self.unalias(scope, module, visible);
            match self.enclosing(&base, &module, &|n| spaces.seen(n, visible)) {
                Some(name) => {
                    self.opens.entry(scope).or_default().insert(name);
                }
                None => pending.push((scope, base, module)),
            }
        }
        // The rest may name a namespace inside one that another opens. Each round reaches at
        // least one level of nesting further.
        loop {
            let graph = OnceCell::new();
            let mut more: Vec<(&'r str, BTreeSet<String>)> = Vec::new();
            let mut left = Vec::new();
            for (i, (scope, base, module)) in pending.iter().enumerate() {
                let inside = if spaces.ending(module).next().is_none() {
                    BTreeSet::new()
                } else {
                    let graph = graph.get_or_init(|| Rc::new(Graph::new(&self.opens)));
                    let open = Opened::by(graph, scopes(base));
                    self.spaces.count(graph.steps());
                    self.inside(module, &open, visible)
                };
                if inside.is_empty() { left.push(i) } else { more.push((scope, inside)) }
            }
            if more.is_empty() {
                // One that no file seen opens.
                left.retain(|&i| {
                    let (scope, base, module) = &pending[i];
                    let name = self.enclosing(base, module, &|n| spaces.files.contains_key(n));
                    more.extend(name.iter().map(|n| (*scope, BTreeSet::from([n.clone()]))));
                    name.is_none()
                });
            }
            if more.is_empty() {
                break;
            }
            for (scope, inside) in more {
                self.opens.entry(scope).or_default().extend(inside);
            }
            pending = left.into_iter().map(|i| std::mem::take(&mut pending[i])).collect();
        }
        // No namespace of the index, as far as its nodes say.
        for (scope, _, module) in pending {
            self.opens.entry(scope).or_default().insert(module);
        }
    }

    /// `module` in the innermost of `base` and the scopes around it where that `exists`.
    fn enclosing(&self, base: &str, module: &str, exists: &dyn Fn(&str) -> bool) -> Option<String> {
        scopes(base).into_iter().map(|scope| join(scope, module)).find(|name| {
            self.spaces.count(1);
            exists(name)
        })
    }

    /// The namespaces called `module` inside one of `open`: those the file sees, if any.
    fn inside(&self, module: &str, open: &Opened, visible: &HashSet<&str>) -> BTreeSet<String> {
        let inside = self.spaces.ending(module).inspect(|_| self.spaces.count(1)).filter(|(_, outer)| open.contains(outer));
        let (seen, others): (Vec<&str>, Vec<&str>) = inside.map(|(name, _)| name).partition(|n| self.spaces.seen(n, visible));
        if seen.is_empty() { others } else { seen }.into_iter().map(String::from).collect()
    }

    /// Every namespace open where the scopes around are `scopes`, the last of them the global one.
    pub fn opened_by<S: AsRef<str>>(&self, scopes: &[S]) -> Opened {
        let graph = self.graph.get_or_init(|| Rc::new(Graph::new(&self.opens)));
        let opened = Opened::by(graph, scopes.iter().map(S::as_ref));
        self.spaces.count(graph.steps());
        opened
    }

    /// `path`, written in `scope`, without the namespace aliases it starts with, and the scope
    /// that is written in. The innermost scope that has the name says whether it is an alias.
    pub fn unalias(&self, scope: &str, path: &str, visible: &HashSet<&str>) -> (String, String) {
        let (mut base, mut path) = match path.strip_prefix("::") {
            Some(absolute) => (String::new(), absolute.to_string()),
            None => (scope.to_string(), path.to_string()),
        };
        // Each is followed once, so that one that names itself ends.
        let mut followed = HashSet::new();
        loop {
            let (first, rest) = split_first(&path);
            let mut alias = None;
            for scope in scopes(&base) {
                if let Some(&target) = self.bound(scope, first).and_then(|b| b.aliases.first())
                    && followed.insert((scope.to_string(), first.to_string()))
                {
                    alias = Some((scope.to_string(), target));
                    break;
                }
                if self.spaces.seen(&join(scope, first), visible) {
                    break;
                }
            }
            let Some((scope, target)) = alias else { return (base, path) };
            let absolute = target.strip_prefix("::");
            path = append(absolute.unwrap_or(target), rest);
            base = if absolute.is_some() { String::new() } else { scope };
        }
    }

    /// Where to look for something in `module`, written in `scope` where the namespaces `open`
    /// are too: the scopes to start from, and what of `module` is still to be found there.
    pub fn starts(&self, scope: &str, module: &str, open: Option<&Opened>, visible: &HashSet<&str>) -> Vec<Start> {
        let (base, module) = self.unalias(scope, module, visible);
        if module.is_empty() {
            // `using ::f;`
            return vec![Start::In(String::new(), String::new())];
        }
        let spaces = self.spaces;
        if let Some(name) = self.enclosing(&base, &module, &|n| spaces.seen(n, visible)) {
            return vec![Start::In(name, String::new())];
        }
        let open = open.filter(|open| !open.is_empty());
        if let Some(open) = open {
            let inside = self.inside(&module, open, visible);
            if !inside.is_empty() {
                return inside.into_iter().map(|name| Start::In(name, String::new())).collect();
            }
        }
        // A class, or no namespace of the index.
        let mut starts: Vec<Start> = scopes(&base).into_iter().map(|s| Start::In(s.to_string(), module.clone())).collect();
        starts.extend(open.map(|_| Start::Opened(module)));
        starts
    }

    /// The `names` that the paths `starts` can stand for, where the namespaces `opened` are open.
    /// What a scope has itself hides what it only opens.
    pub fn find(&self, starts: Vec<Start>, opened: &Opened, visible: &HashSet<&str>, names: &dyn Names) -> Hits {
        let mut hits = Hits::default();
        // The paths looked for in all of `opened`, and so in all that those open.
        let mut everywhere: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<State> = VecDeque::new();
        let state = |scope: &str, path: &str| State { scope: scope.to_string(), path: path.to_string(), asked: segments(path), plain: false };
        for start in &starts {
            match start {
                Start::In(scope, path) => queue.push_back(state(scope, path)),
                Start::Opened(path) => {
                    let relevant = self.relevant(path, opened, names).unwrap_or_else(|| opened.names());
                    queue.extend(relevant.into_iter().map(|scope| state(scope, path)));
                    everywhere.insert(path.clone());
                }
            }
        }
        // In `a::a`, one `using` of `a` could be meant twice.
        let distinct = queue.iter().all(|state| {
            let mut seen = HashSet::new();
            state.path.split("::").all(|segment| seen.insert(segment))
        });
        let mut seen: HashSet<(String, String)> = HashSet::new();
        // Each is followed once, so that one that names itself ends.
        let mut followed: HashSet<(String, String)> = HashSet::new();
        while let Some(State { scope, path, plain, .. }) = queue.pop_front() {
            if !seen.insert((scope.clone(), path.clone())) {
                continue;
            }
            self.spaces.count(1);
            let name = join(&scope, &path);
            if names.has(&name) {
                hits.found.push(name);
                continue;
            }
            let (opening, bound) = self.leads(&scope, &path);
            for (scope, path) in opening {
                if !(everywhere.contains(path) && (scope.is_empty() || opened.contains(&scope))) {
                    queue.extend(self.through(&scope, path, segments(path), plain, names));
                }
            }
            let Some((scope, path)) = bound else { continue };
            if !followed.insert((scope.clone(), split_first(path).0.to_string())) {
                continue;
            }
            hits.declared.extend(self.said(&scope, path, visible));
            for state in self.follow(&scope, path, visible) {
                if !distinct || !self.remember(&state, visible, names, &mut hits) {
                    queue.push_back(state);
                }
            }
        }
        for names in [&mut hits.found, &mut hits.declared] {
            names.sort();
            names.dedup();
        }
        hits
    }

    /// Those of `open` where looking for `path` can lead anywhere but to what they open, in
    /// order; none if it takes less to look in all of them.
    fn relevant<'s>(&'s self, path: &str, open: &'s Opened, names: &'s dyn Names) -> Option<Vec<&'s str>> {
        let most = open.len();
        if most <= FEW {
            return None;
        }
        let mut relevant = names.scopes_of(path, most)?;
        let mut looked = relevant.len();
        let [named, opening] = self.places.get_or_init(|| {
            let mut places = [HashMap::new(), HashMap::new()];
            for (&scope, names) in &self.names {
                for &name in names.keys() {
                    places[0].entry(name).or_insert_with(Vec::new).push(scope);
                }
            }
            for &scope in self.opens.keys() {
                places[1].entry(last_segment(scope)).or_insert_with(Vec::new).push(scope);
            }
            places
        });
        // A `using` of its first segment, or in a namespace that its start names.
        let mut at = 0;
        for segment in path.split("::") {
            let start = path[..at].strip_suffix("::").unwrap_or_default();
            let scopes = named.get(segment).into_iter().chain(opening.get(last_segment(start)).filter(|_| at > 0));
            for scopes in scopes {
                looked += scopes.len();
                if looked > most {
                    return None;
                }
                relevant.extend(scopes.iter().filter_map(|&scope| if at == 0 { Some(scope) } else { before(scope, start) }));
            }
            at += segment.len() + 2;
        }
        self.spaces.count(looked);
        relevant.retain(|scope| open.contains(scope));
        relevant.sort_unstable();
        relevant.dedup();
        Some(relevant)
    }

    /// Where `path` in `scope`, which nothing there is called, leads: to what each scope on its way
    /// opens, with the rest of the path, up to one that has a using-declaration or alias for that.
    fn leads<'p>(&self, scope: &str, mut path: &'p str) -> (Vec<InScope<'p>>, Option<InScope<'p>>) {
        let mut opening = Vec::new();
        let mut scope = scope.to_string();
        loop {
            let (first, rest) = split_first(path);
            if self.bound(&scope, first).is_some_and(|b| !b.declared.is_empty() || rest.is_some()) {
                return (opening, Some((scope, path)));
            }
            if self.opens.contains_key(scope.as_str()) {
                opening.push((scope.clone(), path));
            }
            let Some(rest) = rest else { return (opening, None) };
            scope = join(&scope, first);
            path = rest;
        }
    }

    /// Where to look for `path` in what `scope` opens. If only one of all those can have it,
    /// nothing on the way there hides it.
    fn through(&self, scope: &str, path: &str, asked: usize, plain: bool, names: &dyn Names) -> Vec<State> {
        let state = |scope: &str, plain| State { scope: scope.to_string(), path: path.to_string(), asked, plain };
        if !plain {
            let opened = self.opened_by(&[scope]);
            if let Some(mut relevant) = self.relevant(path, &opened, names) {
                relevant.retain(|&s| s != scope);
                if relevant.len() <= 1 {
                    return relevant.into_iter().map(|scope| state(scope, false)).collect();
                }
            }
        }
        self.opens.get(scope).into_iter().flatten().map(|open| state(open, true)).collect()
    }

    /// Where the using-declarations and aliases in `scope` of the first segment of `path` lead.
    fn follow(&self, scope: &str, path: &str, visible: &HashSet<&str>) -> Vec<State> {
        let (first, rest) = split_first(path);
        let Some(bound) = self.bound(scope, first) else { return Vec::new() };
        let aliased = rest.into_iter().flat_map(|rest| bound.aliases.iter().map(move |&m| (m, rest)));
        let mut states = Vec::new();
        for (module, after) in bound.declared.iter().map(|&m| (m, path)).chain(aliased) {
            for start in self.starts(scope, module, None, visible) {
                if let Start::In(scope, path) = start.then(after) {
                    states.push(State { scope, path, asked: segments(after), plain: false });
                }
            }
        }
        states
    }

    /// What the using-declarations in `scope` of the name `path`, if it is only that, say it is.
    fn said(&self, scope: &str, path: &str, visible: &HashSet<&str>) -> Vec<String> {
        let declared = self.bound(scope, path).into_iter().flat_map(|b| &b.declared);
        declared.map(|m| join(&self.unalias(scope, m, visible).1, path)).collect()
    }

    /// Add to `hits` what `state` means, worked out once for all lookups of the file. False if it
    /// has to be followed with an eye to what else was.
    fn remember(&self, state: &State, visible: &HashSet<&str>, names: &dyn Names, hits: &mut Hits) -> bool {
        let key = names.key();
        let mut meanings = self.meanings.borrow_mut().remove(&key).unwrap_or_default();
        let step = |state: &State| self.step(state, visible, names);
        let took = meanings.of(state.clone(), step, &mut hits.found, &mut hits.declared);
        self.spaces.count(took.unwrap_or(1));
        self.meanings.borrow_mut().insert(key, meanings);
        took.is_some()
    }

    fn step(&self, state: &State, visible: &HashSet<&str>, names: &dyn Names) -> Step {
        self.spaces.count(1);
        let name = join(&state.scope, &state.path);
        if names.has(&name) {
            return Step { found: Some(name), ..Step::default() };
        }
        let mut step = Step::default();
        let (opening, bound) = self.leads(&state.scope, &state.path);
        for (scope, path) in opening {
            step.next.extend(self.through(&scope, path, state.asked.min(segments(path)), state.plain, names));
        }
        if let Some((scope, path)) = bound {
            step.endless = segments(path) > state.asked;
            if !step.endless {
                let (said, others) = self.said(&scope, path, visible).into_iter().partition(|name| names.matters(name));
                step.said = said;
                step.other = others.into_iter().min().map(Rc::from);
                step.next.extend(self.follow(&scope, path, visible));
            }
        }
        step
    }

    fn bound(&self, scope: &str, name: &str) -> Option<&Bound<'r>> {
        self.names.get(scope)?.get(name)
    }

    /// Whether `scope`, where a `using` is written, is a class.
    pub fn is_class(&self, scope: &str) -> bool {
        !scope.is_empty() && !self.spaces.files.contains_key(scope)
    }

    /// What the using-declarations of `name` in `scope` qualify it with.
    pub fn declared(&self, scope: &str, name: &str) -> Vec<&'r str> {
        self.bound(scope, name).into_iter().flat_map(|b| b.declared.iter().copied()).collect()
    }
}

/// A qualified name and those of the scopes around it, innermost first, ending with the global one.
pub fn scopes(mut scope: &str) -> Vec<&str> {
    let mut scopes = Vec::new();
    while !scope.is_empty() {
        scopes.push(scope);
        scope = scope.rsplit_once("::").map_or("", |(outer, _)| outer);
    }
    scopes.push("");
    scopes
}

pub fn last_segment(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}

/// The first segment of `path`, and what follows it.
pub fn split_first(path: &str) -> (&str, Option<&str>) {
    path.split_once("::").map_or((path, None), |(first, rest)| (first, Some(rest)))
}

/// A scope, and a path to look for in it.
type InScope<'p> = (String, &'p str);

/// How many segments `path` has.
fn segments(path: &str) -> usize {
    path.split("::").count()
}

/// `path`, and then `rest` if there is any.
pub fn append(path: &str, rest: Option<&str>) -> String {
    rest.map_or_else(|| path.to_string(), |rest| join(path, rest))
}
