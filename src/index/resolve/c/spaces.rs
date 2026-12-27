//! What `using namespace`, using-declarations and namespace aliases bring into reach.
//!
//! A name put in a namespace by a `using` is found wherever that namespace is: by code inside it,
//! by a path that names it, and through a `using namespace` of it, transitively ([`Usings::find`]).
//! What all files say is indexed once ([`Written`]). What a file sees of it, and which namespace a
//! `using namespace` opens there, is worked out for the scopes its lookups ask about ([`Usings`]),
//! and what all of them open together once for all scopes that open the same ([`Graph`]).
//!
//! A lookup doesn't go through every namespace open: it starts from those that have the name, or a
//! `using` that could lead to it ([`Usings::relevant`]). Where a using-declaration leads is
//! remembered ([`Meanings`]).

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::meaning::{Meanings, State, Step};
use super::pair::{Place, join, placed};
use super::reach::{Graph, Name, Opened};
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
    /// From the qualified name and file of every namespace node. `namespace a::b` has one of `a::b`
    /// alone, and opens `a` too.
    pub fn new(nodes: impl Iterator<Item = (&'a str, &'a str)>) -> Self {
        let mut spaces = Namespaces::default();
        for (qual_name, file) in nodes {
            let around = qual_name.match_indices("::").map(|(at, _)| &qual_name[..at]);
            for name in around.chain([qual_name]) {
                let files = spaces.files.entry(name).or_default();
                if files.is_empty() {
                    spaces.by_name.entry(last_segment(name)).or_default().push(name);
                }
                files.insert(file);
            }
        }
        spaces
    }

    /// Whether one of the files `visible` opens the namespace `name`.
    fn seen(&self, name: &str, visible: &HashSet<&str>) -> bool {
        self.files.get(name).is_some_and(|files| share(files, visible))
    }

    /// Whether `scope`, where a `using` is written, is a class.
    fn is_class(&self, scope: &str) -> bool {
        !scope.is_empty() && !self.files.contains_key(scope)
    }

    /// The index's own `name`, if it has that namespace.
    fn own(&self, name: &str) -> Option<&'a str> {
        self.files.get_key_value(name).map(|(&own, _)| own)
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

impl<'r> Written<'r> {
    /// The namespaces that `name` may be, written without an inline one they are in.
    pub fn short(&self, name: &str) -> &[&'r str] {
        self.short.get(name).map(Vec::as_slice).unwrap_or_default()
    }

    /// The files that have a namespace of their own by such a name, by the name. One that sees the
    /// namespace it may be only opens that again; of one that has both, no telling. `closure` gives
    /// the files a file sees.
    pub fn apart(&self, closure: impl Fn(&'r str) -> HashSet<&'r str>) -> HashMap<&str, HashSet<&'r str>> {
        let opens = |file: &str, names: &[&str]| names.iter().any(|n| self.spaces.files[n].contains(file));
        let sees = |file: &'r str, names: &[&str]| {
            let seen = closure(file);
            names.iter().any(|n| self.spaces.seen(n, &seen))
        };
        let of = |name: &str, may: &[&str]| -> HashSet<&'r str> {
            let files = self.spaces.files.get(name).into_iter().flatten().copied();
            files.filter(|file| opens(file, may) || !sees(file, may)).collect()
        };
        self.short.iter().map(|(name, may)| (name.as_str(), of(name, may))).collect()
    }
}

/// Whether `a` and `b` have a file in common.
pub fn share(a: &HashSet<&str>, b: &HashSet<&str>) -> bool {
    let (few, many) = if a.len() < b.len() { (a, b) } else { (b, a) };
    few.iter().any(|file| many.contains(file))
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
        !self.declaration && !self.is_glob() && self.of_type().is_none()
    }

    /// The path of the type that it is an alias of, in a block; `""` if that is not known.
    pub fn of_type(&self) -> Option<&'r str> {
        self.module.strip_prefix("typename ")
    }

    /// The line the block it is in ends on.
    pub fn end(&self) -> u32 {
        match self.place {
            Place::Block(end, _) => end,
            Place::Scope(_) => u32::MAX,
        }
    }
}

/// What a name is declared to be in a scope, each with the files that say so.
#[derive(Default)]
struct Bound<'r> {
    /// By using-declarations: what the name is qualified with.
    declared: BTreeMap<&'r str, HashSet<&'r str>>,
    /// By namespace aliases: the namespaces.
    aliases: BTreeMap<&'r str, HashSet<&'r str>>,
}

/// A `using namespace` in some scope.
struct Directive<'r> {
    module: &'r str,
    /// The files that have it there.
    files: HashSet<&'r str>,
    /// The namespaces of the index it can name from where it is, innermost first; none if an
    /// alias may have a say.
    may: Option<Vec<&'r str>>,
}

/// The `using`s and aliases of all files, but for how a file sees them.
pub struct Written<'r> {
    spaces: &'r Namespaces<'r>,
    directives: HashMap<&'r str, Vec<Directive<'r>>>,
    /// The scope and position of each directive that may name a namespace inside one that another
    /// opens.
    inner: Vec<(&'r str, usize)>,
    /// What each scope declares, by its qualified name and then the name.
    names: HashMap<&'r str, HashMap<&'r str, Bound<'r>>>,
    /// Those that hold in a block, by file and in source order.
    blocks: HashMap<&'r str, Vec<Using<'r>>>,
    /// The scopes with a using-declaration or alias of each name.
    naming: HashMap<&'r str, Vec<&'r str>>,
    /// Those that open a namespace, by their own last segment.
    opening: HashMap<&'r str, Vec<&'r str>>,
    /// The namespaces that may be named without an inline one they are in, by each such name.
    short: HashMap<String, Vec<&'r str>>,
}

/// As many inline namespaces around one as may each be left out of its name or not.
const MAX_INLINE: u32 = 4;

/// The names in `spaces` that may be written without an inline namespace they are in, by each name
/// they then have: `a::b` of `a::v::b`. `opens` has what each scope opens, inline ones included.
fn short_names<'r>(spaces: &'r Namespaces<'r>, opens: impl Iterator<Item = (&'r str, &'r str)>) -> HashMap<String, Vec<&'r str>> {
    let inline: HashSet<&str> =
        opens.filter(|(_, module)| !module.contains("::")).filter_map(|(scope, module)| spaces.own(&join(scope, module))).collect();
    let mut short: HashMap<String, Vec<&str>> = HashMap::new();
    if inline.is_empty() {
        return short;
    }
    for &name in spaces.files.keys() {
        // Its last segment is always written.
        let ends = name.match_indices("::").map(|(at, _)| at);
        let segments: Vec<(&str, bool)> =
            ends.scan(0, |from, at| Some((&name[std::mem::replace(from, at + 2)..at], inline.contains(&name[..at])))).collect();
        let count = segments.iter().filter(|(_, inline)| *inline).count() as u32;
        // Of many, all or none are.
        let ways = if count > MAX_INLINE { 2 } else { 1 << count };
        for way in 1..ways {
            let mut nth = 0;
            let mut written: Vec<&str> = Vec::new();
            for &(segment, inline) in &segments {
                let left_out = inline && (count > MAX_INLINE || way >> nth & 1 == 1);
                nth += u32::from(inline);
                if !left_out {
                    written.push(segment);
                }
            }
            written.push(last_segment(name));
            short.entry(written.join("::")).or_default().push(name);
        }
    }
    for names in short.values_mut() {
        names.sort_unstable_by_key(|name| (name.len(), *name));
    }
    short
}

impl<'r> Written<'r> {
    /// From the imports of every C and C++ file.
    pub fn new(spaces: &'r Namespaces<'r>, imports: impl Iterator<Item = (&'r str, &'r Import)>) -> Self {
        // However many files repeat one, it says the same.
        let mut directives: BTreeMap<(&str, &str), HashSet<&str>> = BTreeMap::new();
        let mut names: HashMap<&str, HashMap<&str, Bound>> = HashMap::new();
        let mut blocks: HashMap<&str, Vec<Using>> = HashMap::new();
        for (file, using) in imports.filter_map(|(file, import)| Some((file, Using::new(import)?))) {
            match using.place {
                Place::Block(..) => blocks.entry(file).or_default().push(using),
                Place::Scope(scope) if using.is_glob() => {
                    directives.entry((scope, using.module)).or_default().insert(file);
                }
                // `using Base::Base;` in a class inherits constructors and declares no name.
                // In a namespace it is an ordinary one: `using date::date;`.
                Place::Scope(scope) if using.declaration && spaces.is_class(scope) && last_segment(using.module) == using.local => {}
                Place::Scope(scope) => {
                    let bound = names.entry(scope).or_default().entry(using.local).or_default();
                    if using.declaration { &mut bound.declared } else { &mut bound.aliases }.entry(using.module).or_default().insert(file);
                }
            }
        }
        for blocks in blocks.values_mut() {
            blocks.sort_by_key(|u| (u.line, u.local, u.module));
        }
        let mut naming: HashMap<&str, Vec<&str>> = HashMap::new();
        for (&scope, names) in &names {
            for &name in names.keys() {
                naming.entry(name).or_default().push(scope);
            }
        }
        let short = short_names(spaces, directives.keys().copied());
        let mut opening: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut inner = Vec::new();
        let mut by_scope: HashMap<&str, Vec<Directive>> = HashMap::new();
        for ((scope, module), files) in directives {
            let absolute = module.strip_prefix("::");
            let path = absolute.unwrap_or(module);
            let around = scopes(if absolute.is_some() { "" } else { scope });
            let first = split_first(path).0;
            let is_alias = |scope: &&str| names.get(scope).and_then(|n| n.get(first)).is_some_and(|b| !b.aliases.is_empty());
            let named = |scope: &&str| {
                let name = join(scope, path);
                spaces.own(&name).into_iter().chain(short.get(&name).into_iter().flatten().copied()).collect::<Vec<_>>()
            };
            let may = (!around.iter().any(is_alias)).then(|| around.iter().flat_map(named).collect());
            let of_scope = by_scope.entry(scope).or_default();
            if of_scope.is_empty() {
                opening.entry(last_segment(scope)).or_default().push(scope);
            }
            if may.is_none() || spaces.ending(path).next().is_some() {
                inner.push((scope, of_scope.len()));
            }
            of_scope.push(Directive { module, files, may });
        }
        Written { spaces, directives: by_scope, inner, names, blocks, naming, opening, short }
    }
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

/// A scope, and a name or path as it is written there.
type At = (String, String);

/// The `using`s and aliases a file sees, but for those in a block of another file.
pub struct Usings<'r> {
    written: &'r Written<'r>,
    spaces: &'r Namespaces<'r>,
    /// The file and everything it includes, transitively.
    visible: Rc<HashSet<&'r str>>,
    /// The file's own that hold in a block, in source order.
    pub blocks: &'r [Using<'r>],
    graph: Rc<Graph<'r>>,
    /// What [`Usings::settle`] worked out.
    settled: OnceCell<HashMap<&'r str, BTreeSet<Name<'r>>>>,
    /// What [`Usings::unalias`] did, by the scope and the first segment.
    unaliased: RefCell<HashMap<At, Option<At>>>,
    /// By [`Names::key`].
    meanings: RefCell<HashMap<String, Meanings>>,
}

impl<'r> Usings<'r> {
    /// Those of `file`, which sees the files `visible`.
    pub fn new(written: &'r Written<'r>, file: &str, visible: Rc<HashSet<&'r str>>) -> Self {
        Usings {
            written,
            spaces: written.spaces,
            visible,
            blocks: written.blocks.get(file).map(Vec::as_slice).unwrap_or_default(),
            graph: Rc::default(),
            settled: OnceCell::new(),
            unaliased: RefCell::default(),
            meanings: RefCell::default(),
        }
    }

    pub fn seen(&self, namespace: &str) -> bool {
        self.spaces.seen(namespace, &self.visible)
    }

    /// The directives of `scope` that the file sees.
    fn directives(&self, scope: &str) -> impl Iterator<Item = &'r Directive<'r>> {
        let written: &'r Written<'r> = self.written;
        let all = written.directives.get(scope).into_iter().flatten().inspect(|_| self.spaces.count(1));
        all.filter(|d| share(&d.files, &self.visible))
    }

    fn opens_any(&self, scope: &str) -> bool {
        self.directives(scope).next().is_some()
    }

    /// The namespace that a directive in `scope` names from where it is, among those the file sees.
    fn direct(&self, scope: &str, directive: &Directive<'r>) -> Option<Name<'r>> {
        match &directive.may {
            Some(may) => may.iter().find(|n| self.seen(n)).map(|&n| Cow::Borrowed(n)),
            None => {
                let (base, module) = self.unalias(scope, directive.module);
                self.enclosing(&base, &module, &|n| self.seen(n)).map(|n| self.name(n))
            }
        }
    }

    /// `name` as the index has it, if it does.
    fn name(&self, name: String) -> Name<'r> {
        self.spaces.own(&name).map_or(Cow::Owned(name), Cow::Borrowed)
    }

    /// The namespaces that `scope` opens itself, but for those only [`Usings::settle`] can tell.
    /// `last` gives what a directive means that names none the file sees, and none inside another:
    /// it is given the one of the index it names, if any, and what it says.
    fn opens_directly(&self, scope: &str, last: &dyn Fn(Option<&'r str>, &'r str) -> Option<&'r str>) -> BTreeSet<Name<'r>> {
        let mut opens = BTreeSet::new();
        for directive in self.directives(scope) {
            let Some(may) = &directive.may else {
                opens.extend(self.direct(scope, directive));
                continue;
            };
            let module = directive.module.trim_start_matches("::");
            let last = || last(may.first().copied(), module).filter(|_| self.spaces.ending(module).next().is_none()).map(Cow::Borrowed);
            opens.extend(self.direct(scope, directive).or_else(last));
        }
        opens
    }

    /// The namespaces that `scope` opens itself, in order.
    fn opens(&self, scope: &str) -> Vec<Name<'r>> {
        // One that no file seen opens, or no namespace of the index, as far as its nodes say.
        let mut opens = self.opens_directly(scope, &|unseen, module| Some(unseen.unwrap_or(module)));
        if !self.written.inner.is_empty() {
            opens.extend(self.settled.get_or_init(|| self.settle()).get(scope).into_iter().flatten().cloned());
        }
        opens.into_iter().collect()
    }

    /// Work out which namespaces the directives mean that may be inside one that another opens.
    fn settle(&self) -> HashMap<&'r str, BTreeSet<Name<'r>>> {
        let mut settled: HashMap<&'r str, BTreeSet<Name<'r>>> = HashMap::new();
        let mut pending: Vec<(&'r str, String, String)> = Vec::new();
        for &(scope, i) in &self.written.inner {
            let directive = &self.written.directives[scope][i];
            self.spaces.count(1);
            if share(&directive.files, &self.visible) && self.direct(scope, directive).is_none() {
                let (base, module) = self.unalias(scope, directive.module);
                pending.push((scope, base, module));
            }
        }
        // Those that no file seen opens come after all that one does.
        let unseen_too = Cell::new(false);
        // Each round reaches at least one level of nesting further.
        while !pending.is_empty() {
            let mut more: Vec<(&'r str, BTreeSet<Name<'r>>)> = Vec::new();
            let mut left = Vec::new();
            let graph = Rc::new(Graph::default());
            let opens = |scope: &str| {
                let mut opens = self.opens_directly(scope, &|unseen, _| unseen.filter(|_| unseen_too.get()));
                opens.extend(settled.get(scope).into_iter().flatten().cloned());
                opens.into_iter().collect()
            };
            for (i, (scope, base, module)) in pending.iter().enumerate() {
                let inside = if self.spaces.ending(module).next().is_none() {
                    BTreeSet::new()
                } else {
                    let open = Opened::by(&graph, scopes(base), &opens);
                    self.spaces.count(graph.steps());
                    self.inside(module, &open)
                };
                if inside.is_empty() { left.push(i) } else { more.push((scope, inside.into_iter().map(Cow::Borrowed).collect())) }
            }
            let first = more.is_empty() && !unseen_too.replace(unseen_too.get() || more.is_empty());
            if more.is_empty() {
                left.retain(|&i| {
                    let (scope, base, module) = &pending[i];
                    let name = self.enclosing(base, module, &|n| self.spaces.files.contains_key(n));
                    let is_none = name.is_none();
                    more.extend(name.map(|n| (*scope, BTreeSet::from([self.name(n)]))));
                    is_none
                });
            }
            if more.is_empty() && !first {
                break;
            }
            for (scope, inside) in more {
                settled.entry(scope).or_default().extend(inside);
            }
            pending = left.into_iter().map(|i| std::mem::take(&mut pending[i])).collect();
        }
        // No namespace of the index, as far as its nodes say.
        for (scope, _, module) in pending {
            settled.entry(scope).or_default().insert(Cow::Owned(module));
        }
        settled
    }

    /// `module` in the innermost of `base` and the scopes around it where that `exists`, itself or in
    /// an inline namespace there.
    fn enclosing(&self, base: &str, module: &str, exists: &dyn Fn(&str) -> bool) -> Option<String> {
        scopes(base).into_iter().map(|scope| join(scope, module)).find_map(|name| {
            self.spaces.count(1);
            if exists(&name) {
                return Some(name);
            }
            let inside = self.written.short.get(&name).into_iter().flatten().inspect(|_| self.spaces.count(1));
            inside.copied().find(|name| exists(name)).map(String::from)
        })
    }

    /// The namespaces called `module` inside one of `open`: those the file sees, if any.
    fn inside(&self, module: &str, open: &Opened) -> BTreeSet<&'r str> {
        let inside = self.spaces.ending(module).inspect(|_| self.spaces.count(1)).filter(|(_, outer)| open.contains(outer));
        let (seen, others): (Vec<&str>, Vec<&str>) = inside.map(|(name, _)| name).partition(|n| self.seen(n));
        if seen.is_empty() { others } else { seen }.into_iter().collect()
    }

    /// Every namespace open where the scopes around are `scopes`, the last of them the global one.
    pub fn opened_by<S: AsRef<str>>(&self, scopes: &[S]) -> Opened<'r> {
        let scopes = scopes.iter().map(S::as_ref).filter(|scope| self.opens_any(scope));
        let opened = Opened::by(&self.graph, scopes, &|scope| self.opens(scope));
        self.spaces.count(self.graph.steps());
        opened
    }

    /// Open `namespace` in `opened` too.
    pub fn open(&self, opened: &mut Opened<'r>, namespace: &str) {
        opened.open(namespace, &|scope| self.opens(scope));
        self.spaces.count(self.graph.steps());
    }

    /// `path`, written in `scope`, without the namespace aliases it starts with, and the scope
    /// that is written in. The innermost scope that has the name says whether it is an alias.
    pub fn unalias(&self, scope: &str, path: &str) -> (String, String) {
        let (base, path) = match path.strip_prefix("::") {
            Some(absolute) => ("", absolute),
            None => (scope, path),
        };
        // An alias may name another, and so on: each is followed once, for all paths.
        let mut chain: Vec<(At, At)> = Vec::new();
        let mut followed: HashSet<(String, String)> = HashSet::new();
        let mut at = (base.to_string(), split_first(path).0.to_string());
        let mut end = loop {
            if !self.written.naming.contains_key(at.1.as_str()) {
                break None;
            }
            if let Some(known) = self.unaliased.borrow().get(&at) {
                break known.clone();
            }
            if !followed.insert(at.clone()) {
                return self.unalias_ring(base, path);
            }
            self.spaces.count(1);
            let Some((scope, target)) = self.alias(&at.0, &at.1, &HashSet::new()) else {
                self.unaliased.borrow_mut().insert(at, None);
                break None;
            };
            let absolute = target.strip_prefix("::");
            let to = (if absolute.is_some() { String::new() } else { scope }, absolute.unwrap_or(target).to_string());
            let next = (to.0.clone(), split_first(&to.1).0.to_string());
            chain.push((std::mem::replace(&mut at, next), to));
        };
        while let Some((from, (base, target))) = chain.pop() {
            let real = match end {
                Some((base, real)) => (base, append(&real, split_first(&target).1)),
                None => (base, target),
            };
            self.unaliased.borrow_mut().insert(from, Some(real.clone()));
            end = Some(real);
        }
        match end {
            Some((base, real)) => (base, append(&real, split_first(path).1)),
            None => (base.to_string(), path.to_string()),
        }
    }

    /// [`Usings::unalias`] where the aliases lead back to one of them: each is followed once.
    fn unalias_ring(&self, base: &str, path: &str) -> (String, String) {
        let (mut base, mut path) = (base.to_string(), path.to_string());
        let mut followed: HashSet<At> = HashSet::new();
        loop {
            self.spaces.count(1);
            let (first, rest) = split_first(&path);
            // `namespace x = x;` is of the `x` further out.
            let Some((scope, target)) = self.alias(&base, first, &followed) else { return (base, path) };
            followed.insert((scope.clone(), first.to_string()));
            let absolute = target.strip_prefix("::");
            path = append(absolute.unwrap_or(target), rest);
            base = if absolute.is_some() { String::new() } else { scope };
        }
    }

    /// The scope and target of the alias that `name` is in `scope`, if it is one: not one of `but`.
    fn alias(&self, scope: &str, name: &str, but: &HashSet<At>) -> Option<(String, &'r str)> {
        for scope in scopes(scope) {
            let is_new = || but.is_empty() || !but.contains(&(scope.to_string(), name.to_string()));
            if let Some(target) = self.aliases(scope, name).next().filter(|_| is_new()) {
                return Some((scope.to_string(), target));
            }
            if self.seen(&join(scope, name)) {
                return None;
            }
        }
        None
    }

    /// Where to look for something in `module`, written in `scope` where the namespaces `open`
    /// are too: the scopes to start from, and what of `module` is still to be found there.
    pub fn starts(&self, scope: &str, module: &str, open: Option<&Opened>) -> Vec<Start> {
        let (base, module) = self.unalias(scope, module);
        if module.is_empty() {
            // `using ::f;`
            return vec![Start::In(String::new(), String::new())];
        }
        if let Some(name) = self.enclosing(&base, &module, &|n| self.seen(n)) {
            return vec![Start::In(name, String::new())];
        }
        let open = open.filter(|open| !open.is_empty());
        if let Some(open) = open {
            let inside = self.inside(&module, open);
            if !inside.is_empty() {
                return inside.into_iter().map(|name| Start::In(name.to_string(), String::new())).collect();
            }
        }
        // A class, or no namespace of the index.
        let mut starts: Vec<Start> = scopes(&base).into_iter().map(|s| Start::In(s.to_string(), module.clone())).collect();
        starts.extend(open.map(|_| Start::Opened(module)));
        starts
    }

    /// The `names` that the paths `starts` can stand for, where the namespaces `opened` are open.
    /// What a scope has itself hides what it only opens.
    pub fn find(&self, starts: Vec<Start>, opened: &Opened, names: &dyn Names) -> Hits {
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
                    queue.extend(relevant.iter().map(|scope| state(scope, path)));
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
            hits.declared.extend(self.said(&scope, path));
            for state in self.follow(&scope, path) {
                if !distinct || !self.remember(&state, names, &mut hits) {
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
    fn relevant(&self, path: &str, open: &Opened, names: &dyn Names) -> Option<Vec<String>> {
        let most = open.len();
        if most <= FEW {
            return None;
        }
        let mut relevant = names.scopes_of(path, most)?;
        let mut looked = relevant.len();
        // A `using` of its first segment, or in a namespace that its start names.
        let mut at = 0;
        for segment in path.split("::") {
            let start = path[..at].strip_suffix("::").unwrap_or_default();
            let naming = self.written.naming.get(segment);
            let opening = self.written.opening.get(last_segment(start)).filter(|_| at > 0);
            looked += naming.into_iter().chain(opening).map(Vec::len).sum::<usize>();
            if looked > most {
                return None;
            }
            let naming = naming.into_iter().flatten().filter(|scope| self.binds(scope, segment));
            let opening = opening.into_iter().flatten().filter(|scope| self.opens_any(scope));
            relevant.extend(naming.chain(opening).filter_map(|&scope| if at == 0 { Some(scope) } else { before(scope, start) }));
            at += segment.len() + 2;
        }
        self.spaces.count(looked);
        relevant.retain(|scope| open.contains(scope));
        relevant.sort_unstable();
        relevant.dedup();
        Some(relevant.into_iter().map(String::from).collect())
    }

    /// Where `path` in `scope`, which nothing there is called, leads: to what each scope on its way
    /// opens, with the rest of the path, up to one that has a using-declaration or alias for that.
    fn leads<'p>(&self, scope: &str, mut path: &'p str) -> (Vec<InScope<'p>>, Option<InScope<'p>>) {
        let mut opening = Vec::new();
        let mut scope = scope.to_string();
        loop {
            let (first, rest) = split_first(path);
            if self.declared(&scope, first).next().is_some() || rest.is_some() && self.aliases(&scope, first).next().is_some() {
                return (opening, Some((scope, path)));
            }
            if self.opens_any(&scope) {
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
                relevant.retain(|s| s != scope);
                if relevant.len() <= 1 {
                    return relevant.iter().map(|scope| state(scope, false)).collect();
                }
            }
        }
        self.opens(scope).iter().map(|open| state(open, true)).collect()
    }

    /// Where the using-declarations and aliases in `scope` of the first segment of `path` lead.
    fn follow(&self, scope: &str, path: &str) -> Vec<State> {
        let (first, rest) = split_first(path);
        let aliased = rest.into_iter().flat_map(|rest| self.aliases(scope, first).map(move |m| (m, rest)));
        let mut states = Vec::new();
        for (module, after) in self.declared(scope, first).map(|m| (m, path)).chain(aliased) {
            for start in self.starts(scope, module, None) {
                if let Start::In(scope, path) = start.then(after) {
                    states.push(State { scope, path, asked: segments(after), plain: false });
                }
            }
        }
        states
    }

    /// What the using-declarations in `scope` of the name `path`, if it is only that, say it is.
    fn said(&self, scope: &str, path: &str) -> Vec<String> {
        self.declared(scope, path).map(|m| join(&self.unalias(scope, m).1, path)).collect()
    }

    /// Add to `hits` what `state` means, worked out once for all lookups of the file. False if it
    /// has to be followed with an eye to what else was.
    fn remember(&self, state: &State, names: &dyn Names, hits: &mut Hits) -> bool {
        let key = names.key();
        let mut meanings = self.meanings.borrow_mut().remove(&key).unwrap_or_default();
        let step = |state: &State| self.step(state, names);
        let took = meanings.of(state.clone(), step, &mut hits.found, &mut hits.declared);
        self.spaces.count(took.unwrap_or(1));
        self.meanings.borrow_mut().insert(key, meanings);
        took.is_some()
    }

    fn step(&self, state: &State, names: &dyn Names) -> Step {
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
                let (said, others) = self.said(&scope, path).into_iter().partition(|name| names.matters(name));
                step.said = said;
                step.other = others.into_iter().min().map(Rc::from);
                step.next.extend(self.follow(&scope, path));
            }
        }
        step
    }

    fn bound(&self, scope: &str, name: &str) -> Option<&'r Bound<'r>> {
        let written: &'r Written<'r> = self.written;
        written.names.get(scope)?.get(name)
    }

    /// Whether a using-declaration or alias in `scope` that the file sees is of `name`.
    fn binds(&self, scope: &str, name: &str) -> bool {
        self.declared(scope, name).next().is_some() || self.aliases(scope, name).next().is_some()
    }

    /// The namespaces that aliases called `name` in `scope` name.
    fn aliases(&self, scope: &str, name: &str) -> impl Iterator<Item = &'r str> {
        let all = self.bound(scope, name).into_iter().flat_map(|b| &b.aliases);
        all.filter(|(_, files)| share(files, &self.visible)).map(|(&module, _)| module)
    }

    /// What the using-declarations of `name` in `scope` qualify it with.
    pub fn declared(&self, scope: &str, name: &str) -> impl Iterator<Item = &'r str> {
        let all = self.bound(scope, name).into_iter().flat_map(|b| &b.declared);
        all.filter(|(_, files)| share(files, &self.visible)).map(|(&module, _)| module)
    }

    /// Whether `scope`, where a `using` is written, is a class.
    pub fn is_class(&self, scope: &str) -> bool {
        self.spaces.is_class(scope)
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
