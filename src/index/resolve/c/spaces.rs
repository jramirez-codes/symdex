//! What `using namespace`, using-declarations and namespace aliases bring into reach.
//!
//! A name put in a namespace by a `using` is found wherever that namespace is: by code inside it,
//! by a path that names it, and through a `using namespace` of it, transitively ([`Usings::find`]).
//! Which namespace each `using namespace` opens is worked out once for a file ([`Usings::new`]),
//! and what all of them open together once for each scope ([`Usings::opened`]).

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::pair::{Place, join, placed};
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
pub struct Hits<T> {
    pub found: Vec<T>,
    /// What using-declarations of the name itself say it is. If nothing was found, that isn't
    /// indexed, or not under the name they give.
    pub declared: Vec<String>,
}

/// The `using`s and aliases a file sees, but for those in a block of another file.
pub struct Usings<'r> {
    spaces: &'r Namespaces<'r>,
    /// The namespaces each scope opens itself, by its qualified name.
    opens: HashMap<&'r str, BTreeSet<String>>,
    /// What each scope declares, by its qualified name and then the name.
    names: HashMap<&'r str, HashMap<&'r str, Bound<'r>>>,
    /// The file's own that hold in a block, in source order.
    pub blocks: Vec<Using<'r>>,
    /// What [`Usings::opened`] worked out.
    opened: RefCell<HashMap<String, Rc<BTreeSet<String>>>>,
}

impl<'r> Usings<'r> {
    /// Those of `file`, which sees the files `visible`; `imports` gives a file's imports.
    pub fn new<I: Iterator<Item = &'r Import>>(
        spaces: &'r Namespaces<'r>,
        file: &str,
        visible: &HashSet<&'r str>,
        imports: impl Fn(&'r str) -> I,
    ) -> Self {
        let mut usings = Usings { spaces, opens: HashMap::new(), names: HashMap::new(), blocks: Vec::new(), opened: RefCell::default() };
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
            let mut reached: HashMap<&str, BTreeSet<String>> = HashMap::new();
            let mut more: Vec<(&'r str, BTreeSet<String>)> = Vec::new();
            let mut left = Vec::new();
            for (i, (scope, base, module)) in pending.iter().enumerate() {
                let inside = if spaces.ending(module).next().is_none() {
                    BTreeSet::new()
                } else {
                    let open = reached.entry(base).or_insert_with(|| self.reach(scopes(base)));
                    self.inside(module, open, visible)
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
    fn inside(&self, module: &str, open: &BTreeSet<String>, visible: &HashSet<&str>) -> BTreeSet<String> {
        let inside = self.spaces.ending(module).inspect(|_| self.spaces.count(1)).filter(|(_, outer)| open.contains(*outer));
        let (seen, others): (Vec<&str>, Vec<&str>) = inside.map(|(name, _)| name).partition(|n| self.spaces.seen(n, visible));
        if seen.is_empty() { others } else { seen }.into_iter().map(String::from).collect()
    }

    /// Every namespace that the scopes `from` open, themselves or through one they open.
    fn reach<'s>(&'s self, from: impl IntoIterator<Item = &'s str>) -> BTreeSet<String> {
        let mut reached: BTreeSet<String> = BTreeSet::new();
        let mut queue: Vec<&str> = from.into_iter().collect();
        while let Some(scope) = queue.pop() {
            for name in self.opens.get(scope).into_iter().flatten() {
                self.spaces.count(1);
                if reached.insert(name.clone()) {
                    queue.push(name);
                }
            }
        }
        reached
    }

    /// Every namespace that `scope` opens, itself or through one it opens, worked out once.
    pub fn opened(&self, scope: &str) -> Rc<BTreeSet<String>> {
        if let Some(opened) = self.opened.borrow().get(scope) {
            return opened.clone();
        }
        let opened = Rc::new(self.reach([scope]));
        self.opened.borrow_mut().insert(scope.to_string(), opened.clone());
        opened
    }

    /// Every namespace open where the scopes around are `scopes`.
    pub fn opened_by<S: AsRef<str>>(&self, scopes: &[S]) -> BTreeSet<String> {
        let mut all = BTreeSet::new();
        for scope in scopes {
            all.extend(self.opened(scope.as_ref()).iter().cloned());
        }
        all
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
    pub fn starts(&self, scope: &str, module: &str, open: &BTreeSet<String>, visible: &HashSet<&str>) -> Vec<(String, String)> {
        let (base, module) = self.unalias(scope, module, visible);
        if module.is_empty() {
            // `using ::f;`
            return vec![Default::default()];
        }
        let spaces = self.spaces;
        if let Some(name) = self.enclosing(&base, &module, &|n| spaces.seen(n, visible)) {
            return vec![(name, String::new())];
        }
        if !open.is_empty() {
            let inside = self.inside(&module, open, visible);
            if !inside.is_empty() {
                return inside.into_iter().map(|name| (name, String::new())).collect();
            }
        }
        // A class, or no namespace of the index.
        let mut starts: Vec<(String, String)> = scopes(&base).into_iter().map(|s| (s.to_string(), module.clone())).collect();
        starts.extend(open.iter().map(|o| (o.clone(), module.clone())));
        starts
    }

    /// What `lookup` gives for the qualified names that the paths `starts`, each from a scope,
    /// can stand for. What a scope has itself hides what it only opens.
    pub fn find<T>(&self, starts: Vec<(String, String)>, visible: &HashSet<&str>, lookup: &dyn Fn(&str) -> Vec<T>) -> Hits<T> {
        let mut hits = Hits { found: Vec::new(), declared: Vec::new() };
        let mut queue: VecDeque<(String, String)> = starts.into();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        // Each is followed once, so that one that names itself ends.
        let mut followed: HashSet<(String, String)> = HashSet::new();
        while let Some((scope, path)) = queue.pop_front() {
            if !seen.insert((scope.clone(), path.clone())) {
                continue;
            }
            self.spaces.count(1);
            let found = lookup(&join(&scope, &path));
            if !found.is_empty() {
                hits.found.extend(found);
                continue;
            }
            let (mut scope, mut path) = (scope, path.as_str());
            loop {
                let (first, rest) = split_first(path);
                let mut bound: Vec<(&str, String)> = Vec::new();
                if let Some(names) = self.bound(&scope, first) {
                    bound.extend(names.declared.iter().map(|&m| (m, path.to_string())));
                    if let Some(rest) = rest {
                        bound.extend(names.aliases.iter().map(|&m| (m, rest.to_string())));
                    } else {
                        hits.declared.extend(names.declared.iter().map(|m| join(&self.unalias(&scope, m, visible).1, first)));
                    }
                }
                if !bound.is_empty() {
                    if followed.insert((scope.clone(), first.to_string())) {
                        for (module, after) in bound {
                            let starts = self.starts(&scope, module, &BTreeSet::new(), visible);
                            queue.extend(starts.into_iter().map(|(scope, module)| (scope, join(&module, &after))));
                        }
                    }
                    break;
                }
                queue.extend(self.opens.get(scope.as_str()).into_iter().flatten().map(|open| (open.clone(), path.to_string())));
                let Some(rest) = rest else { break };
                scope = join(&scope, first);
                path = rest;
            }
        }
        hits.declared.sort();
        hits.declared.dedup();
        hits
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

/// `path`, and then `rest` if there is any.
pub fn append(path: &str, rest: Option<&str>) -> String {
    rest.map_or_else(|| path.to_string(), |rest| join(path, rest))
}
