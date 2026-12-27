//! C and C++: references → nodes.
//!
//! There is no build configuration, so what a file sees is read from its `#include`s: the file
//! itself and everything it includes, transitively, with all their `using`s and namespace
//! aliases ([`View`]). A reference is then resolved in these steps:
//!
//! 1. Candidates: the nodes of the reference's name whose kind it may mean. Never a
//!    constructor (`Foo` means the class), never a `static` (or anonymous-namespace) symbol of
//!    a file not seen, nor a macro of such a source file, and for a call no type when something callable has the name.
//! 2. Which of them the name means, by qualified name. A bare name is looked for in the
//!    enclosing scopes, inside out, each followed by its using-declarations (which end the
//!    search, found or not; one in a class also names what its base inherits), then at global scope and in the namespaces open there, then anywhere
//!    (a method only from inside a class, whichever file declares it). `this->f` looks in
//!    the enclosing scopes, then like `obj.f`, which means any method. A path `a::f` is looked
//!    for in the enclosing scopes and the open namespaces, then as the end of a longer name; a
//!    path nothing matches makes no edge, so `std::move` is never some unrelated `move`. A
//!    `using` or alias of `a::b::f` may also mean `b::f` where a macro opened `a` ([`View::settle`]).
//! 3. The nearest of those: in the reference's file, else in the files it sees, else any. The macros
//!    and `static`s of source files come last, where one file includes several ([`Includes::before`]).
//! 4. A declaration stands for its definition. A prototype in a header is what an includer
//!    sees, but the code it means is in a source file nothing includes, so each entity (one
//!    qualified name; a function, a type or a value) is replaced by its definitions. Only when
//!    there is none is a declaration the target. Of several definitions, those beside the
//!    header that declares them win, and in one file only the first (`#ifdef` branches),
//!    except for C++ functions, which may be overloads.
//!
//! A macro named like a declared function is passed over for the function.
//!
//! A `using` or namespace alias holds where it is written ([`pair::Place`]): a block's in the
//! lines after it, a namespace's or class's in all that is inside it, the file's everywhere the
//! file is seen. What it puts in a namespace is also found through that namespace, wherever it is
//! named or opened ([`Usings`]). An inner one hides an outer one. A `TEST_F` is inside its
//! fixture, whose name is looked up like any other.
//!
//! A friend function defined in a class is named after the namespace, but its body looks names
//! up as the class's own functions do ([`friend_class`](crate::model::friend_class)).
//!
//! A common name is indexed once for all files ([`Pool`]), so that resolving stays linear.
//!
//! Before all this, an out-of-line definition takes the qualified name of what it defines
//! ([`pairings`]).
//!
//! The body of a GoogleTest `TEST_F(Fixture, Name)` is in the class `Fixture`.
//!
//! Every lookup is by the reference's own name, which is what lets
//! [`resolve_changed`](super::resolve_changed) redo only the references of changed names. The
//! exceptions: what a file sees ([`visibility_changed`], [`namespaces_changed`]), and the classes
//! whose members a using-declaration in a class names ([`declared_through`]).

mod meaning;
mod pair;
mod pool;
mod reach;
mod spaces;

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::PoisonError;

pub use pair::{Includes, is_c_file, may_reopen, namespaces, opening, pairings, settle_kinds};
use pair::{Place, class, is_source_file, join};
use pool::{Group, is_callable, is_source_macro};
pub use pool::{Pool, SharedPool};
use reach::Opened;
use spaces::{Names, Start, Using, Usings, append, before, last_segment, scopes, share, split_first};
pub use spaces::{Namespaces, Written};

use super::{
    CONFIDENCE_GLOB_IMPORT, CONFIDENCE_IMPORT, CONFIDENCE_MODULE, CONFIDENCE_QUALIFIED, CONFIDENCE_SAME_FILE, CONFIDENCE_UNIQUE, Key, MAX_CANDIDATES,
    Resolver, ambiguous,
};
use crate::lang::modules::parent;
use crate::model::{EdgeKind, FileIndex, Node, NodeKind, RawRef};

/// The language family C and C++ are.
pub const FAMILY: &str = "c";

/// What one file sees of the others.
pub struct View<'r, 'a> {
    resolver: &'r Resolver<'a>,
    file: &'r str,
    /// The file and everything it includes, transitively.
    visible: Rc<HashSet<&'r str>>,
    includes: &'r Includes<'r>,
    /// What includes the file, transitively, worked out when asked.
    includers: OnceCell<HashSet<&'r str>>,
    /// What is included before the file, where source files are compiled as one
    /// ([`Includes::before`]), and what is so in C, each worked out when asked.
    before: [OnceCell<HashSet<&'r str>>; 2],
    /// Its `using`s and namespace aliases and those of what it includes, but for the ones in a
    /// block of another file.
    usings: Usings<'r>,
    /// What references already resolved here mean, by all that decides it: many calls of a
    /// common name cost one lookup.
    cache: RefCell<HashMap<Lookup, Vec<(&'a Key<'a>, f32)>>>,
    /// What [`View::members`] found, by the pool and whether types are meant, then the class's id.
    members: RefCell<HashMap<(String, bool), MembersOf<'a>>>,
    /// The classes that an alias, by its id, is of.
    classes: RefCell<HashMap<&'a str, Classes<'a>>>,
}

type Classes<'a> = Rc<[&'a Key<'a>]>;

/// The qualified names of the members of a class that have some name.
type Members<'a> = Rc<[&'a str]>;

/// By the class's id.
type MembersOf<'a> = HashMap<&'a str, Members<'a>>;

/// A reference's kind, qualifier and name, the scope it is in, the class around that if it is a
/// friend's, whether it is in a class, and the block `using`s that hold where it is.
type Lookup = (&'static str, Option<String>, String, String, Option<String>, bool, Vec<usize>);

/// Where a reference is written, as far as a lookup cares.
struct Site<'s> {
    /// Its scopes, innermost first, ending with the global one.
    scopes: Vec<String>,
    /// The `using`s and aliases of the blocks it is in, in source order.
    blocks: Vec<&'s Using<'s>>,
    /// Every namespace that a `using namespace` opens there.
    opened: Opened<'s>,
    in_class: bool,
}

impl<'s> Site<'s> {
    fn innermost(&self, wanted: impl Fn(&Using) -> bool) -> Vec<&'s Using<'s>> {
        innermost(&self.blocks, wanted)
    }

    fn unalias(&self, path: &str) -> String {
        unalias(&self.blocks, path)
    }

    /// Where to look for `path` outside every other scope: in the global one, and in what is open.
    fn outermost(&self, path: &str) -> Vec<Start> {
        vec![Start::In(String::new(), path.to_string()), Start::Opened(path.to_string())]
    }
}

/// Those of `blocks` that are `wanted`, of the innermost block that has any.
fn innermost<'s>(blocks: &[&'s Using<'s>], wanted: impl Fn(&Using) -> bool) -> Vec<&'s Using<'s>> {
    let mut found: Vec<_> = blocks.iter().copied().filter(|u| wanted(u)).collect();
    let end = found.iter().map(|u| u.end()).min();
    found.retain(|u| Some(u.end()) == end);
    found
}

/// `path` without the namespace aliases among `blocks` that it starts with.
fn unalias(blocks: &[&Using], path: &str) -> String {
    let mut path = path.to_string();
    let mut followed = Vec::new();
    loop {
        let (first, rest) = split_first(&path);
        let alias = innermost(blocks, |u| u.is_alias() && u.local == first).pop().map(|u| u.module);
        let Some(module) = alias.filter(|m| !followed.contains(m)) else { return path };
        followed.push(module);
        path = append(module, rest);
    }
}

/// As many aliases in blocks as are followed from one to the next.
const MAX_LOCAL_ALIASES: usize = 16;

/// `path` without the aliases of types among `blocks` that it starts with; none if one is of a type
/// that is not known, or they are too many.
fn untyped(blocks: &[&Using], path: &str) -> Option<String> {
    let mut path = path.to_string();
    let mut followed = Vec::new();
    loop {
        let (first, rest) = split_first(&path);
        let using = innermost(blocks, |u| !u.is_glob() && u.local == first).pop();
        let Some(of) = using.and_then(Using::of_type).filter(|of| !followed.contains(of)) else { return Some(path) };
        if of.is_empty() || followed.len() == MAX_LOCAL_ALIASES {
            return None;
        }
        followed.push(of);
        path = append(of, rest);
    }
}

/// The nodes a name may mean, among a [`Pool`]'s.
enum Set<'p, 'a> {
    These(Vec<&'a Key<'a>>),
    /// All of a group that are [`Which`].
    Every(&'p Group<'a>, Which),
}

impl Set<'_, '_> {
    fn is_empty(&self) -> bool {
        matches!(self, Set::These(none) if none.is_empty())
    }
}

#[derive(Clone, Copy)]
enum Which {
    Any,
    Methods,
    NotMethods,
}

impl Which {
    fn has(self, kind: NodeKind) -> bool {
        match self {
            Which::Any => true,
            Which::Methods => kind == NodeKind::Method,
            Which::NotMethods => kind != NodeKind::Method,
        }
    }
}

/// How a set of candidates was found, which decides its confidence.
#[derive(Clone, Copy, PartialEq)]
enum Found {
    /// By a bare name, or on a value.
    Name,
    /// By a path.
    Path,
    /// By a path that leaves out an outer namespace.
    Suffix,
    /// Without the outer namespaces that a using-declaration or alias says it is in.
    Unspaced,
}

impl<'r, 'a> View<'r, 'a> {
    pub fn new(resolver: &'r Resolver<'a>, includes: &'r Includes<'r>, usings: &'r Written<'r>, file: &'r str) -> Self {
        let visible = Rc::new(includes.closure(file));
        let usings = Usings::new(usings, file, visible.clone());
        View {
            resolver,
            file,
            visible,
            includes,
            includers: OnceCell::new(),
            before: Default::default(),
            usings,
            cache: RefCell::default(),
            members: RefCell::default(),
            classes: RefCell::default(),
        }
    }

    /// The nodes `r`, a reference in this file, most likely means, each with its confidence.
    pub fn targets(&self, r: &RawRef) -> Vec<(&'a Key<'a>, f32)> {
        // A call on a value means the same wherever it is made from.
        let on_value = r.qualifier.as_deref() == Some(".");
        let from = if on_value { "" } else { self.scope(&r.file, &r.from) };
        let class = self.resolver.friends.get(r.from.as_str()).filter(|_| !on_value).map(|class| self.scope(&r.file, class));
        let caller = if on_value { None } else { self.resolver.kinds.get(r.from.as_str()) };
        // By its kind, or by a class around it: not by its own name, which a struct may share.
        let member = matches!(caller, Some(NodeKind::Method | NodeKind::Struct | NodeKind::Class | NodeKind::Union));
        let holds = |&i: &usize| {
            let u = &self.usings.blocks[i];
            // A test's name has its arguments in it, which may hold a `::` or `#` of their own.
            let in_function = |name: &str| {
                let id = r.from.strip_prefix(r.file.as_str()).unwrap_or(&r.from);
                let id = id.rsplit_once('#').filter(|(_, n)| n.parse::<u32>().is_ok()).map_or(id, |(id, _)| id);
                id.replace(['@', '#'], "").strip_suffix(name).is_some_and(|scope| scope.ends_with("::"))
            };
            let here = matches!(u.place, Place::Block(end, f) if (u.line..=end).contains(&r.line) && (f.is_empty() || in_function(f)));
            // An alias of a type is only looked for at the start of a path.
            here && !on_value && (u.of_type().is_none() || r.qualifier.is_some())
        };
        let blocks: Vec<usize> = (0..self.usings.blocks.len()).filter(holds).collect();
        let lookup = (r.kind.as_str(), r.qualifier.clone(), r.name.clone(), from.to_string(), class.map(String::from), member, blocks);
        if let Some(found) = self.cache.borrow().get(&lookup) {
            return found.clone();
        }
        let found = self.look_up(r, from, class, member, &lookup.6);
        self.cache.borrow_mut().insert(lookup, found.clone());
        found
    }

    fn look_up(&self, r: &RawRef, from: &str, class: Option<&str>, member: bool, blocks: &[usize]) -> Vec<(&'a Key<'a>, f32)> {
        let shared = self.pool(r);
        let pool = shared.get().expect("built by `pool`");
        if pool.all.nodes.is_empty() {
            return Vec::new();
        }
        // A friend defined in a class has that around it, and what is around that.
        let around = match class {
            Some(class) => [from].into_iter().chain(scopes(class)).collect(),
            None => scopes(from),
        };
        let mut scopes: Vec<String> = around.into_iter().map(String::from).collect();
        let mut opened = self.usings.opened_by(&scopes);
        if let Some(fixture) = fixture(from) {
            // Between the test and the namespace it is in.
            let outside = scopes.iter().position(|s| !s.contains('(')).unwrap_or(scopes.len());
            let fixtures = self.fixtures(fixture, &scopes[outside..], &opened);
            scopes.splice(outside..outside, fixtures);
        }
        let in_class = member || class.is_some() || scopes.iter().skip(1).any(|scope| !scope.is_empty() && self.is_class(scope));
        let blocks: Vec<&Using> = blocks.iter().map(|&i| &self.usings.blocks[i]).collect();
        for using in blocks.iter().filter(|u| u.is_glob()) {
            let starts = self.usings.starts(&scopes[0], &unalias(&blocks, using.module), Some(&opened));
            for start in starts {
                match start {
                    Start::In(scope, unknown) => self.usings.open(&mut opened, if unknown.is_empty() { &scope } else { &unknown }),
                    Start::Opened(unknown) => self.usings.open(&mut opened, &unknown),
                }
            }
        }
        let site = Site { scopes, blocks, opened, in_class };
        // A call means a type only when nothing callable has the name.
        let types = !(r.kind == EdgeKind::Calls && pool.has_types && self.has_callable(pool));
        let (set, found) = match r.qualifier.as_deref() {
            None => self.bare(pool, &r.name, &site, types),
            Some("this") => (self.member(pool, &r.name, &site, types), Found::Name),
            Some(".") => (Set::Every(&pool.all, Which::Methods), Found::Name),
            Some(path) => self.path(pool, path, &r.name, &site, types, r.kind == EdgeKind::Calls),
        };
        self.pick(pool, set, found, types)
    }

    /// The qualified name of the node `id` of `file`: for an out-of-line definition, the name it
    /// was paired to.
    fn scope<'s>(&'s self, file: &str, id: &'s str) -> &'s str {
        if let Some(paired) = self.resolver.paired.get(id) {
            return paired;
        }
        let inside = id.strip_prefix(file).and_then(|s| s.strip_prefix("::")).unwrap_or_default();
        match inside.rsplit_once('#') {
            Some((name, n)) if n.parse::<usize>().is_ok() => name,
            _ => inside,
        }
    }

    /// Step 1: the nodes of `r`'s name that it may mean at all, shared by every file.
    fn pool(&self, r: &RawRef) -> SharedPool<'a> {
        let key = (r.kind.as_str(), r.name.clone());
        let slot = self.resolver.pools.read().unwrap_or_else(PoisonError::into_inner).get(&key).cloned();
        let slot = slot.unwrap_or_else(|| self.resolver.pools.write().unwrap_or_else(PoisonError::into_inner).entry(key).or_default().clone());
        // Built once, whichever threads ask first.
        slot.get_or_init(|| {
            let named = self.resolver.by_name.get(Some(FAMILY), &r.name);
            self.resolver.count(named.len());
            Pool::new(
                format!("{} {}", r.kind.as_str(), r.name),
                named.iter().copied().filter(|n| fits(r.kind, n.kind) && !n.marks.constructor).collect(),
            )
        });
        slot
    }

    fn has_callable(&self, pool: &Pool) -> bool {
        pool.callable
            || share(&pool.internal_callables, &self.visible)
            || !pool.internal_callables.is_empty() && share(&pool.internal_callables, self.before_in_c())
            || !pool.source_macros.is_empty()
                && [&*self.visible, self.includers(), self.before()].iter().any(|files| share(&pool.source_macros, files))
    }

    fn includers(&self) -> &HashSet<&'r str> {
        self.includers.get_or_init(|| self.includes.includers(self.file))
    }

    /// The files whose macros the file can use as they are compiled before it.
    fn before(&self) -> &HashSet<&'r str> {
        self.before[0].get_or_init(|| self.includes.before(self.file, is_source_file))
    }

    /// Those whose `static`s it can use. In C++ too, but there names are mostly not told apart by
    /// file: all tests of a program in one, each with a `Foo` of its own.
    fn before_in_c(&self) -> &HashSet<&'r str> {
        self.before[1].get_or_init(|| self.includes.before(self.file, |from| from.ends_with(".c")))
    }

    /// Whether this file can name `n`: not a `static` of a file it doesn't see, nor a macro of a
    /// source file that neither sees the other, nor a type when only callables are meant.
    fn usable(&self, n: &Key, types: bool) -> bool {
        let hidden = || match is_source_macro(n) {
            true => !self.includers().contains(n.file) && !self.before().contains(n.file),
            false => n.marks.internal && !self.before_in_c().contains(n.file),
        };
        (types || is_callable(n.kind)) && (self.visible.contains(n.file) || !hidden())
    }

    /// The candidates whose qualified name is `name`, if there are any.
    fn named<'p>(&self, pool: &'p Pool<'a>, name: &str, types: bool) -> Option<&'p Group<'a>> {
        pool.qualified(name).filter(|group| self.any_usable(group, types))
    }

    /// Whether this file can name one of `group`.
    fn any_usable(&self, group: &Group, types: bool) -> bool {
        let in_file = |file: &str| {
            self.resolver.count(1);
            group.in_file(file).iter().any(|n| self.usable(n, types))
        };
        // A file is asked about only if there is no other way to tell: there may be a `static` of
        // this name in each.
        group.open[usize::from(!types)]
            || self.visible.iter().chain(self.before()).any(|f| in_file(f))
            || group.has_source_macros && group.files().keys().any(|f| in_file(f))
    }

    /// Whether the file sees one of `group`.
    fn sees(&self, group: &Group) -> bool {
        let files = group.files();
        if files.len() < self.visible.len() {
            files.keys().any(|f| self.visible.contains(f))
        } else {
            self.visible.iter().any(|f| files.contains_key(f))
        }
    }

    fn is_class(&self, qual_name: &str) -> bool {
        let named = self.resolver.by_qual_name.get(Some(FAMILY), qual_name);
        named.iter().any(|n| matches!(n.kind, NodeKind::Struct | NodeKind::Class | NodeKind::Union))
    }

    /// Step 2 for `this->name`: what it means in the innermost enclosing scope that has any.
    fn member<'p>(&self, pool: &'p Pool<'a>, name: &str, site: &Site, types: bool) -> Set<'p, 'a> {
        let mut inside = site.scopes.iter().filter(|scope| !scope.is_empty());
        match inside.find_map(|scope| self.named(pool, &join(scope, name), types)) {
            Some(group) => Set::Every(group, Which::Any),
            None => Set::Every(&pool.all, Which::Methods),
        }
    }

    /// Step 2 for a bare name.
    fn bare<'p>(&self, pool: &'p Pool<'a>, name: &str, site: &Site, types: bool) -> (Set<'p, 'a>, Found) {
        // Scope by scope, inside out. A using-declaration says what the name is from its scope
        // on: if that isn't indexed, nothing else is meant.
        let block = site.innermost(|u| u.declaration && u.local == name);
        if !block.is_empty() {
            let modules: Vec<String> = block.iter().map(|u| site.unalias(u.module)).collect();
            return self.used(pool, name, &site.scopes[0], &modules, site, types);
        }
        for scope in &site.scopes {
            let own = self.named(pool, &join(scope, name), types);
            if let (Some(own), false) = (own, scope.is_empty()) {
                return (Set::Every(own, Which::Any), Found::Name);
            }
            let mut declared: Vec<&str> = self.usings.declared(scope, name).collect();
            if self.usings.is_class(scope) {
                declared.retain(|module| !self.inherits_constructors(module, scope, name));
            }
            // The global scope's own is looked for below, with what is as far out. Any file may
            // have one: only one the file sees may be meant although the file says the name is
            // another's, and that only if the file doesn't see the other.
            if own.is_some_and(|own| self.sees(own)) {
                let mut hits = self.declared_in(pool, name, scope, &declared, site, types);
                hits.found.retain(|group| self.sees(group));
                match self.known(pool, &hits, Found::Name, types) {
                    Some(known) if !declared.is_empty() => return known,
                    _ => break,
                }
            }
            if !declared.is_empty() {
                return self.used(pool, name, scope, &declared, site, types);
            }
        }

        let hits = self.find(pool, site.outermost(name), site, types);
        if !hits.declared.is_empty() {
            return self.settle(pool, hits, Found::Unspaced, true, types);
        }
        if !hits.found.is_empty() {
            return (self.all_of(hits.found, types), Found::Name);
        }

        // An inherited method is called bare only from inside a class.
        (Set::Every(&pool.all, if site.in_class { Which::Any } else { Which::NotMethods }), Found::Name)
    }

    /// Whether `using module::name;` in the class `scope` is of constructors: `module` is a class of
    /// that name, whatever it is called there (`using Super::Base;`).
    fn inherits_constructors(&self, module: &str, scope: &str, name: &str) -> bool {
        let classes = self.classes(self.type_in(module, scope));
        if !classes.is_empty() {
            return classes.iter().any(|class| class.name == name);
        }
        // An alias of a class that isn't indexed, or one that is inherited itself.
        let aliases = self.resolver.by_name.get(Some(FAMILY), last_segment(module)).iter().filter(|n| n.kind == NodeKind::TypeAlias);
        aliases.filter_map(|n| self.resolver.aliased.get(n.id)?.first()).any(|r| r.name == name)
    }

    /// The types that `path`, written in the class or namespace `scope`, names: those the file
    /// sees, if any.
    fn type_in(&self, path: &str, scope: &str) -> Vec<&'a Key<'a>> {
        let (scope, path) = self.usings.unalias(scope, path);
        let around = scopes(&scope);
        self.nearest(self.types(&path, &around, &self.usings.opened_by(&around)).0)
    }

    /// Those of `nodes` in a file seen, else all.
    fn nearest(&self, nodes: Vec<&'a Key<'a>>) -> Vec<&'a Key<'a>> {
        let seen: Vec<_> = nodes.iter().copied().filter(|n| self.visible.contains(n.file)).collect();
        if seen.is_empty() { nodes } else { seen }
    }

    /// `types` with the classes that the aliases among them name in their place.
    fn classes(&self, types: Vec<&'a Key<'a>>) -> Vec<&'a Key<'a>> {
        let mut queue = types;
        let mut seen = HashSet::new();
        let mut classes = Vec::new();
        // The aliases gone through while each led to one other: all are of the same classes.
        let mut line = Vec::new();
        let mut in_line = true;
        while let Some(node) = queue.pop() {
            in_line &= queue.is_empty();
            if !seen.insert(node.id) {
                continue;
            }
            if node.kind != NodeKind::TypeAlias {
                classes.push(node);
                continue;
            }
            if in_line {
                line.push(node.id);
            }
            if let Some(known) = self.classes.borrow().get(node.id) {
                classes.extend(known.iter().filter(|class| seen.insert(class.id)));
                continue;
            }
            self.resolver.count(1);
            if let Some(r) = self.resolver.aliased.get(node.id).and_then(|refs| refs.first()) {
                // The others are its template arguments.
                queue.extend(self.type_of(r, node));
            }
        }
        let known: Classes = classes.as_slice().into();
        self.classes.borrow_mut().extend(line.into_iter().map(|id| (id, known.clone())));
        classes
    }

    /// The types that `r`, a reference in the declaration of the type `node`, means.
    fn type_of(&self, r: &RawRef, node: &Key) -> Vec<&'a Key<'a>> {
        let outer = before(node.qual_name, node.name).unwrap_or_default();
        let path = join(r.qualifier.as_deref().unwrap_or_default(), &r.name);
        let found = self.type_in(&path, outer);
        // `using K = b::K;` is of the `K` the file sees, where a macro opened `b`.
        let sees = |n: &&Key| self.visible.contains(n.file);
        if node.kind == NodeKind::TypeAlias && node.name == r.name && !found.iter().any(sees) && !in_std(&path) {
            let named = |end| Types(self.resolver).named(end).into_iter().filter(|n| n.id != node.id && sees(n)).collect::<Vec<_>>();
            let mut ends = path.match_indices("::").map(|(at, _)| named(&path[at + 2..]));
            return ends.find(|types| !types.is_empty()).unwrap_or(found);
        }
        found
    }

    /// What `name` is in the class that `module`, written in the class `scope`, names: what the
    /// class declares, or else each of its bases has.
    fn inherited<'p>(&self, pool: &'p Pool<'a>, module: &str, name: &str, scope: &str, types: bool) -> Vec<&'p Group<'a>> {
        let classes = self.classes(self.type_in(module, scope));
        let found: BTreeSet<&str> = classes.into_iter().flat_map(|class| self.members(pool, class, name, types).to_vec()).collect();
        found.into_iter().filter_map(|name| self.named(pool, name, types)).collect()
    }

    /// The qualified names of what `class` declares as `name`, or else of what its bases have. Those
    /// of each class on the way are remembered: a line of them may be long, with a
    /// using-declaration in each.
    fn members(&self, pool: &Pool<'a>, class: &'a Key<'a>, name: &str, types: bool) -> Members<'a> {
        struct Class<'a> {
            id: &'a str,
            /// Those yet to be looked in.
            bases: Vec<&'a Key<'a>>,
            found: Vec<&'a str>,
        }
        let enter = |class: &'a Key<'a>| {
            self.resolver.count(1);
            // A base is called by its own name in what is derived from it.
            let itself = || self.named(pool, class.qual_name, types).filter(|_| class.name == name);
            match self.named(pool, &join(class.qual_name, name), types).or_else(itself) {
                Some(group) => Class { id: class.id, bases: Vec::new(), found: vec![group.nodes[0].qual_name] },
                None => {
                    let bases = self.resolver.bases.get(class.id).into_iter().flatten();
                    Class { id: class.id, bases: self.classes(bases.flat_map(|base| self.type_of(base, class)).collect()), found: Vec::new() }
                }
            }
        };
        let key = (pool.key.clone(), types);
        let mut known = self.members.borrow_mut().remove(&key).unwrap_or_default();
        if !known.contains_key(class.id) {
            let mut inside = HashSet::from([class.id]);
            let mut line = vec![enter(class)];
            // Classes that are each other's bases, which only a mistake makes them.
            let mut in_ring = false;
            let mut new = Vec::new();
            while let Some(last) = line.last_mut() {
                if let Some(base) = last.bases.pop() {
                    if let Some(members) = known.get(base.id) {
                        last.found.extend(members.iter());
                    } else if inside.insert(base.id) {
                        line.push(enter(base));
                    } else {
                        in_ring = true;
                    }
                    continue;
                }
                let Some(Class { id, mut found, .. }) = line.pop() else { break };
                found.sort_unstable();
                found.dedup();
                if let Some(derived) = line.last_mut() {
                    derived.found.extend(&found);
                }
                inside.remove(id);
                new.push(id);
                known.insert(id, found.into());
            }
            if in_ring {
                // Only the first has all of a ring's.
                let of_class = known[class.id].clone();
                new.into_iter().for_each(|id| drop(known.remove(id)));
                known.insert(class.id, of_class);
            }
        }
        let members = known[class.id].clone();
        self.members.borrow_mut().insert(key, known);
        members
    }

    /// The candidates that the paths `starts`, each from a scope, can stand for.
    fn find<'p>(&self, pool: &'p Pool<'a>, starts: Vec<Start>, site: &Site, types: bool) -> Candidates<'p, 'a> {
        let hits = self.usings.find(starts, &site.opened, &Named { view: self, pool, types });
        Candidates { found: hits.found.iter().filter_map(|name| self.named(pool, name, types)).collect(), declared: hits.declared }
    }

    /// The candidates in any of `groups`.
    fn all_of<'p>(&self, groups: Vec<&'p Group<'a>>, types: bool) -> Set<'p, 'a> {
        if let [group] = groups[..] {
            return Set::Every(group, Which::Any);
        }
        let mut all: Vec<_> = groups.iter().flat_map(|g| g.nodes.iter().copied()).filter(|n| self.usable(n, types)).collect();
        all.sort_by_key(|n| n.id);
        all.dedup_by_key(|n| n.id);
        Set::These(all)
    }

    /// What using-declarations in `scope` of `name` in one of `modules` mean.
    fn used<'p, M: AsRef<str>>(&self, pool: &'p Pool<'a>, name: &str, scope: &str, modules: &[M], site: &Site, types: bool) -> (Set<'p, 'a>, Found) {
        let hits = self.declared_in(pool, name, scope, modules, site, types);
        // In a block or a namespace, it is of a namespace.
        let of_namespace = scope == site.scopes[0] || !self.usings.is_class(scope);
        if !of_namespace && hits.found.is_empty() {
            let mut inherited: Vec<_> = modules.iter().flat_map(|module| self.inherited(pool, module.as_ref(), name, scope, types)).collect();
            if !inherited.is_empty() {
                inherited.sort_by_key(|group| group.nodes[0].qual_name);
                inherited.dedup_by_key(|group| group.nodes[0].qual_name);
                return (self.all_of(inherited, types), Found::Name);
            }
        }
        // At file scope the name is as good as declared there.
        let unspaced = if scope.is_empty() { Found::Name } else { Found::Unspaced };
        self.settle(pool, hits, unspaced, of_namespace, types)
    }

    /// What there is of `name` in `modules`, as using-declarations in `scope` say it is.
    fn declared_in<'p, M: AsRef<str>>(
        &self,
        pool: &'p Pool<'a>,
        name: &str,
        scope: &str,
        modules: &[M],
        site: &Site,
        types: bool,
    ) -> Candidates<'p, 'a> {
        let starts = modules.iter().flat_map(|m| self.starts(scope, m.as_ref(), name, site)).collect();
        let mut hits = self.find(pool, starts, site, types);
        hits.declared.extend(modules.iter().map(|m| join(&self.usings.unalias(scope, m.as_ref()).1, name)));
        hits
    }

    /// What a name means when using-declarations say it is one of `hits.declared`, of a namespace or
    /// else of a class, and `hits.found` is what there is under those names.
    ///
    /// A macro may have opened the outer namespaces, or closed them early, which the index doesn't
    /// know. What the file sees under the rest of the path comes before what it doesn't see, and
    /// was found as `unspaced` says; at global scope only what is of a namespace, and nothing else has.
    fn settle<'p>(&self, pool: &'p Pool<'a>, hits: Candidates<'p, 'a>, unspaced: Found, of_namespace: bool, types: bool) -> (Set<'p, 'a>, Found) {
        if let Some(known) = self.known(pool, &hits, unspaced, types) {
            return known;
        }
        let declared = hits.declared;
        let ending = self.ending(pool, &declared, types);
        let last = |path: &String| self.named(pool, last_segment(path), types).filter(|global| self.sees(global));
        if ending.is_empty()
            && of_namespace
            && !declared.iter().any(|path| in_std(path))
            && let Some(global) = declared.first().and_then(last)
        {
            return (Set::Every(global, Which::Any), unspaced);
        }
        (ending, Found::Name)
    }

    /// What there is under the names that using-declarations give, or that the file sees under the
    /// rest of one.
    fn known<'p>(&self, pool: &'p Pool<'a>, hits: &Candidates<'p, 'a>, unspaced: Found, types: bool) -> Option<(Set<'p, 'a>, Found)> {
        if !hits.found.iter().any(|group| self.sees(group)) {
            let inner: Vec<_> = hits.declared.iter().filter_map(|path| self.inner(pool, path, types)).collect();
            if !inner.is_empty() {
                return Some((self.all_of(inner, types), unspaced));
            }
        }
        (!hits.found.is_empty()).then(|| (self.all_of(hits.found.clone(), types), Found::Name))
    }

    /// What the file sees under the longest end of `path` that has a scope in it: `b::f` of
    /// `a::b::f`. Nobody opens `std` with a macro.
    fn inner<'p>(&self, pool: &'p Pool<'a>, path: &str, types: bool) -> Option<&'p Group<'a>> {
        if in_std(path) {
            return None;
        }
        let ends = path.match_indices("::").map(|(at, _)| &path[at + 2..]).filter(|end| end.contains("::"));
        ends.filter_map(|end| self.named(pool, end, types)).find(|group| self.sees(group))
    }

    /// Where to look for `name` in `module`, written in `scope`.
    fn starts(&self, scope: &str, module: &str, name: &str, site: &Site) -> Vec<Start> {
        let starts = self.usings.starts(scope, module, Some(&site.opened));
        starts.into_iter().map(|start| start.then(name)).collect()
    }

    /// The candidates whose qualified name ends in one of `paths`.
    fn ending<'p>(&self, pool: &'p Pool<'a>, paths: &[String], types: bool) -> Set<'p, 'a> {
        // A path of one segment is a global name, which isn't the end of any other.
        let paths: BTreeSet<&String> = paths.iter().filter(|p| p.contains("::")).collect();
        let groups = paths.into_iter().filter_map(|p| pool.ending(p));
        self.all_of(groups.filter(|g| self.any_usable(g, types)).collect(), types)
    }

    /// What `name` is in the class that `path` is an alias of, in the innermost of `scopes` that has
    /// it or else in what is `opened`: maybe nothing. None if it is no alias, nor `followed` one.
    fn aliased<'p>(
        &self,
        pool: &'p Pool<'a>,
        (path, followed): (&str, bool),
        name: &str,
        scopes: &[&str],
        opened: &Opened,
        types: bool,
    ) -> Option<Set<'p, 'a>> {
        let mut named = self.types(path, scopes, opened).0;
        named.retain(|n| self.visible.contains(n.file));
        let is_alias = named.iter().any(|n| n.kind == NodeKind::TypeAlias);
        if !is_alias && !followed {
            return None;
        }
        // `typedef struct K K;` is a class too.
        let only_alias = is_alias && named.iter().all(|n| n.kind == NodeKind::TypeAlias);
        let found: BTreeSet<&str> = self.classes(named).into_iter().flat_map(|class| self.members(pool, class, name, types).to_vec()).collect();
        let groups: Vec<_> = found.into_iter().filter_map(|name| self.named(pool, name, types)).collect();
        (only_alias || !groups.is_empty()).then(|| self.all_of(groups, types))
    }

    /// Step 2 for a path `path::name`, of a call if `calls`.
    fn path<'p>(&self, pool: &'p Pool<'a>, path: &str, name: &str, site: &Site, types: bool, calls: bool) -> (Set<'p, 'a>, Found) {
        let Some(followed) = &untyped(&site.blocks, path) else { return (Set::These(Vec::new()), Found::Path) };
        let (path, followed) = (followed, followed != path);
        let look = |starts: Vec<Start>| {
            let found = self.find(pool, starts, site, types).found;
            (!found.is_empty()).then(|| (self.all_of(found, types), Found::Path))
        };
        let scope = &site.scopes[0];
        let (base, real) = self.usings.unalias(scope, &site.unalias(path));
        let target = join(&real, name);
        if calls {
            // What a namespace alias names is looked up from where that is.
            let around = if real == *path { site.scopes.iter().map(String::as_str).collect() } else { scopes(&base) };
            if let Some(found) = self.aliased(pool, (&real, followed), name, &around, &site.opened, types) {
                return (found, Found::Path);
            }
        }
        if path.starts_with("::") {
            return look(vec![Start::In(String::new(), target)]).unwrap_or((Set::These(Vec::new()), Found::Path));
        }
        // What an alias names is looked up from where the alias is.
        if real != *path
            && let Some(found) = look(self.starts(&base, &real, name, site))
        {
            return found;
        }
        // A type that a using-declaration in a block names.
        let (first, _) = split_first(&real);
        let block = site.innermost(|u| u.declaration && u.local == first);
        let declared = block.iter().flat_map(|u| self.starts(scope, &site.unalias(u.module), &target, site)).collect();
        if let Some(found) = look(declared) {
            return found;
        }
        for scope in site.scopes.iter().filter(|s| !s.is_empty()) {
            if let Some(found) = look(vec![Start::In(scope.clone(), target.clone())]) {
                return found;
            }
        }
        let hits = self.find(pool, site.outermost(&target), site, types);
        if !hits.found.is_empty() {
            return (self.all_of(hits.found, types), Found::Path);
        }
        // Else what a using-declaration in the scope named says it is.
        let used = real != *path || !hits.declared.is_empty();
        let paths = if hits.declared.is_empty() { vec![target] } else { hits.declared };
        let ending = self.ending(pool, &paths, types);
        if ending.is_empty() && used {
            // An alias or using-declaration of what a macro opened; here the last name alone would be
            // too little to go by: `namespace b = boost::json;` and some global `parse`.
            return self.settle(pool, Candidates { found: Vec::new(), declared: paths }, Found::Unspaced, false, types);
        }
        (ending, Found::Suffix)
    }

    /// The types that `name` means in the innermost of `scopes` that has one, or else in what is
    /// `opened`; and what using-declarations say that it is.
    fn types(&self, name: &str, scopes: &[&str], opened: &Opened) -> (Vec<&'a Key<'a>>, Vec<String>) {
        let names = Types(self.resolver);
        let name = name.trim_start_matches("::");
        let inside = scopes.iter().map(|s| Start::In(s.to_string(), name.to_string()));
        let mut declared = Vec::new();
        for start in inside.chain([Start::Opened(name.to_string())]) {
            let hits = self.usings.find(vec![start], opened, &names);
            if !hits.found.is_empty() {
                return (hits.found.iter().flat_map(|name| names.named(name)).collect(), hits.declared);
            }
            declared.extend(hits.declared);
        }
        (Vec::new(), declared)
    }

    /// The classes a `TEST_F` of `fixture` is in: the fixture, or what it is another name for.
    /// `outer` are the scopes around the test, and `opened` the namespaces open there.
    fn fixtures(&self, fixture: &str, outer: &[String], opened: &Opened) -> Vec<String> {
        let outer: Vec<&str> = outer.iter().map(String::as_str).collect();
        let (mut queue, declared) = self.types(fixture, &outer, opened);
        let mut seen = HashSet::new();
        let mut classes = Vec::new();
        while let Some(node) = queue.pop() {
            if !seen.insert(node.id) {
                continue;
            }
            if node.kind != NodeKind::TypeAlias {
                classes.push(node.qual_name.to_string());
                continue;
            }
            let around = &scopes(node.qual_name)[1..];
            let opened = self.usings.opened_by(around);
            for r in self.resolver.aliased.get(node.id).into_iter().flatten() {
                queue.extend(self.types(&join(r.qualifier.as_deref().unwrap_or_default(), &r.name), around, &opened).0);
            }
        }
        if classes.is_empty() {
            // A fixture that isn't indexed still says whose members its tests name.
            classes = declared.into_iter().chain(outer.iter().map(|s| join(s, fixture))).take(1).collect();
        }
        classes.sort();
        classes.dedup();
        classes
    }

    /// Steps 3 and 4: the edges to the nearest of `set`, declarations replaced by definitions.
    fn pick(&self, pool: &Pool<'a>, set: Set<'_, 'a>, found: Found, types: bool) -> Vec<(&'a Key<'a>, f32)> {
        // A macro that only wraps a function declared under the same name is not a target.
        let wrapper = |n: &Key| {
            let mut among = pool.qualified(n.qual_name).into_iter().flat_map(|g| &g.nodes);
            n.kind == NodeKind::Macro && among.any(|f| f.kind == NodeKind::Function && f.marks.declaration && self.usable(f, types))
        };
        let is_target = |n: &&'a Key<'a>| {
            self.resolver.count(1);
            match &set {
                Set::These(_) => !wrapper(n),
                Set::Every(_, which) => which.has(n.kind) && self.usable(n, types) && !wrapper(n),
            }
        };
        let own: Vec<_> = match &set {
            Set::These(set) => set.iter().copied().filter(|n| n.file == self.file).filter(is_target).collect(),
            Set::Every(group, _) => group.in_file(self.file).iter().copied().filter(is_target).collect(),
        };
        let (taken, near, bare_confidence) = if !own.is_empty() {
            (own, true, CONFIDENCE_SAME_FILE)
        } else {
            let seen: Vec<_> = match &set {
                Set::These(set) => set.iter().copied().filter(is_target).filter(|n| self.visible.contains(n.file)).collect(),
                // From the files' side, or the name's, whichever is smaller.
                Set::Every(group, _) if group.files().len() < self.visible.len() => {
                    group.files().iter().filter(|(f, _)| self.visible.contains(*f)).flat_map(|(_, nodes)| nodes).copied().filter(is_target).collect()
                }
                Set::Every(group, _) => self.visible.iter().flat_map(|f| group.in_file(f)).copied().filter(is_target).collect(),
            };
            if seen.is_empty() { (Vec::new(), false, CONFIDENCE_UNIQUE) } else { (seen, true, CONFIDENCE_GLOB_IMPORT) }
        };
        let confidence = match found {
            Found::Name => bare_confidence,
            Found::Path if near => CONFIDENCE_IMPORT,
            Found::Path => CONFIDENCE_QUALIFIED,
            Found::Suffix => CONFIDENCE_MODULE,
            Found::Unspaced => CONFIDENCE_UNIQUE,
        };

        // A set has all there is of each qualified name in it.
        let group = |qual_name: &str| -> Vec<&'a Key<'a>> {
            pool.qualified(qual_name).into_iter().flat_map(|g| &g.nodes).copied().filter(|n| self.usable(n, types)).filter(is_target).collect()
        };
        let targets = if !taken.is_empty() {
            self.stand_for(&taken, &group)
        } else {
            let elsewhere = |n: &&'a Key<'a>| !is_source_macro(n) && !n.marks.internal && is_target(n);
            let targets = match &set {
                Set::These(set) => self.stand_for(&set.iter().copied().filter(elsewhere).collect::<Vec<_>>(), &group),
                // Worked out once for all the files that see none of them.
                Set::Every(all, which) => {
                    let far = &all.far[*which as usize * 2 + usize::from(types)];
                    // Built once, whichever threads ask first.
                    let targets = far.get_or_init(|| {
                        let nodes: Vec<_> = all.nodes.iter().copied().filter(elsewhere).collect();
                        let mut targets = self.stand_for(&nodes, &group);
                        targets.sort_by(|a, b| a.id.cmp(b.id));
                        // Unless there is one, how many there are beyond the cap doesn't matter.
                        targets.truncate(MAX_CANDIDATES);
                        targets
                    });
                    targets.clone()
                }
            };
            if targets.is_empty() {
                // A header may use a macro that a source file defines before including it, and what is
                // compiled as one source file its `static`s too.
                let around = |f: &str| self.before().contains(f) || pool.source_macros.contains(f) && self.includers().contains(f);
                let hidden: Vec<_> = match &set {
                    Set::These(set) => set.iter().copied().filter(|n| around(n.file)).filter(is_target).collect(),
                    Set::Every(all, _) => {
                        let files = self.before().iter().chain(&pool.source_macros).collect::<BTreeSet<_>>();
                        files.into_iter().filter(|f| around(f)).flat_map(|f| all.in_file(f)).copied().filter(is_target).collect()
                    }
                };
                self.stand_for(&hidden, &group)
            } else {
                targets
            }
        };
        match targets.as_slice() {
            [] => Vec::new(),
            [only] => vec![(only, confidence)],
            _ => ambiguous(targets),
        }
    }

    /// What the `taken` nodes stand for, an entity at a time; `group` gives all of an entity's.
    fn stand_for(&self, taken: &[&'a Key<'a>], group: &dyn Fn(&str) -> Vec<&'a Key<'a>>) -> Vec<&'a Key<'a>> {
        by_entity(taken)
            .into_iter()
            .flat_map(|((qual_name, of), taken)| {
                let entity: Vec<_> = group(qual_name).into_iter().filter(|n| class(n.kind) == of).collect();
                self.definitions(&taken, &entity)
            })
            .collect()
    }

    /// What the `taken` nodes of an entity stand for: its definitions among them, else any of
    /// all its nodes, `entity`; one declaration if it has none.
    fn definitions(&self, taken: &[&'a Key<'a>], entity: &[&'a Key<'a>]) -> Vec<&'a Key<'a>> {
        let mut found: Vec<_> = taken.iter().copied().filter(|n| !n.marks.declaration).collect();
        if found.is_empty() {
            // A `static` prototype is defined in its own file or nowhere.
            let anywhere = taken.iter().any(|d| !d.marks.internal);
            let files: HashSet<&str> = taken.iter().map(|d| d.file).collect();
            found = entity.iter().copied().filter(|n| !n.marks.declaration && (anywhere || files.contains(n.file))).collect();
        }
        if found.is_empty() {
            return taken.iter().copied().min_by_key(|n| n.id).into_iter().collect();
        }
        if found.len() > 1 {
            let declared: Vec<&str> = entity.iter().filter(|n| n.marks.declaration).map(|n| n.file).collect();
            found = beside(found, &declared);
            found = self.first_of_each_file(found);
        }
        found
    }

    /// Of several definitions in one file, the first: they are `#ifdef` branches. C++ functions
    /// are all kept, as they may be overloads.
    fn first_of_each_file(&self, mut found: Vec<&'a Key<'a>>) -> Vec<&'a Key<'a>> {
        found.sort_by_key(|n| (n.file, position(n.id)));
        let overloads =
            |n: &Key| matches!(n.kind, NodeKind::Function | NodeKind::Method) && self.resolver.lang(n.file).is_some_and(|l| l.id() == "cpp");
        found.dedup_by(|later, first| later.file == first.file && !overloads(later));
        found
    }
}

/// The candidates that were found, and what using-declarations say of the name.
struct Candidates<'p, 'a> {
    found: Vec<&'p Group<'a>>,
    /// See [`Hits::declared`](spaces::Hits::declared).
    declared: Vec<String>,
}

/// The names of the candidates of a pool.
struct Named<'v, 'r, 'p, 'a> {
    view: &'v View<'r, 'a>,
    pool: &'p Pool<'a>,
    types: bool,
}

impl Names for Named<'_, '_, '_, '_> {
    fn has(&self, qual_name: &str) -> bool {
        self.view.named(self.pool, qual_name, self.types).is_some()
    }

    fn scopes_of(&self, path: &str, most: usize) -> Option<Vec<&str>> {
        let Some(group) = self.pool.ending(path) else { return Some(Vec::new()) };
        (group.nodes.len() <= most).then(|| group.nodes.iter().filter_map(|n| before(n.qual_name, path)).collect())
    }

    fn matters(&self, qual_name: &str) -> bool {
        in_std(qual_name) || self.pool.ending(qual_name).is_some() || self.view.inner(self.pool, qual_name, self.types).is_some()
    }

    fn key(&self) -> String {
        format!("{} {}", self.pool.key, self.types)
    }
}

/// The names of the C and C++ types.
struct Types<'r, 'a>(&'r Resolver<'a>);

impl<'a> Types<'_, 'a> {
    fn named(&self, qual_name: &str) -> Vec<&'a Key<'a>> {
        self.0.by_qual_name.get(Some(FAMILY), qual_name).iter().copied().filter(|n| n.kind.is_type()).collect()
    }
}

impl Names for Types<'_, '_> {
    fn has(&self, qual_name: &str) -> bool {
        !self.named(qual_name).is_empty()
    }

    fn scopes_of(&self, path: &str, most: usize) -> Option<Vec<&str>> {
        let named = self.0.by_name.get(Some(FAMILY), last_segment(path));
        (named.len() <= most).then(|| named.iter().filter_map(|n| before(n.qual_name, path)).collect())
    }

    /// Only the first is asked for.
    fn matters(&self, _: &str) -> bool {
        false
    }

    fn key(&self) -> String {
        "types".to_string()
    }
}

/// Whether `path` starts in `std`, whose names are never somewhere else.
fn in_std(path: &str) -> bool {
    split_first(path.trim_start_matches("::")).0 == "std"
}

/// Whether a `reference` edge may point at a C or C++ node of kind `target`.
fn fits(reference: EdgeKind, target: NodeKind) -> bool {
    use NodeKind::*;
    match reference {
        EdgeKind::Calls => matches!(target, Function | Method | Macro | Struct | Union | Enum | Class),
        EdgeKind::Implements => matches!(target, Struct | Class | Trait | TypeAlias),
        EdgeKind::References => target.is_type() || matches!(target, Constant | Static | Variable),
        EdgeKind::Imports | EdgeKind::Marks => false,
    }
}

/// The nodes of each entity among `nodes`: a qualified name, and whether it is callable, a
/// type or a value.
fn by_entity<'a>(nodes: &[&'a Key<'a>]) -> BTreeMap<(&'a str, u8), Vec<&'a Key<'a>>> {
    let mut entities: BTreeMap<(&str, u8), Vec<&Key>> = BTreeMap::new();
    for &node in nodes {
        entities.entry((node.qual_name, class(node.kind))).or_default().push(node);
    }
    entities
}

/// The fixture of GoogleTest's `ns::TEST_F(Fixture, Name)`, whose body is that of a method of a
/// class derived from the fixture. A plain `TEST` has none.
fn fixture(name: &str) -> Option<&str> {
    let (before, arguments) = name.split_once('(')?;
    let test = before.rsplit("::").next()?;
    if !test.ends_with("TEST_F") && !test.ends_with("TEST_P") && test != "TYPED_TEST" {
        return None;
    }
    Some(arguments.split([',', ')']).next()?.trim())
}

/// A file's directory and stem.
fn dir_stem(file: &str) -> (&str, Option<&std::ffi::OsStr>) {
    (parent(file), Path::new(file).file_stem())
}

/// Of `found`, those beside one of the `declared` files (same directory and stem), else those
/// with the stem of one, else all.
fn beside<'a>(found: Vec<&'a Key<'a>>, declared: &[&str]) -> Vec<&'a Key<'a>> {
    let places: HashSet<_> = declared.iter().map(|d| dir_stem(d)).collect();
    let mut kept: Vec<_> = found.iter().copied().filter(|n| places.contains(&dir_stem(n.file))).collect();
    if kept.is_empty() {
        let stems: HashSet<_> = places.iter().map(|(_, stem)| *stem).collect();
        kept = found.iter().copied().filter(|n| stems.contains(&dir_stem(n.file).1)).collect();
    }
    if kept.is_empty() { found } else { kept }
}

/// Where a node is among those of its name in its file: the id's `#n`.
fn position(id: &str) -> usize {
    id.rsplit_once('#').and_then(|(_, n)| n.parse().ok()).unwrap_or(1)
}

/// Whether replacing the references of `files` (now `before`) with those of `upserts` changes what
/// any C or C++ file includes or brings into scope with `using`. Files that include it, however
/// indirectly, may then resolve differently though nothing they name changed.
pub fn visibility_changed(before: &[RawRef], upserts: &[FileIndex], files: &HashSet<String>) -> bool {
    let ours: HashSet<&str> = files.iter().map(String::as_str).filter(|f| is_c_file(f)).collect();
    if ours.is_empty() {
        return false;
    }
    imports_of(before.iter(), &ours) != imports_of(upserts.iter().flat_map(|u| &u.refs), &ours)
}

/// The names that a using-declaration in some class gives to what one of `names`, a type, has or
/// inherits: which that is, or whether it is one, may depend on the types of those names, whatever
/// file the using-declaration is in and whichever files see it. And the names of all types that
/// depend on those: a call by a path with one of them (`Alias::f()`) does too.
pub fn declared_through<'r>(keys: &[Key<'r>], refs: &'r [RawRef], names: &HashSet<&'r str>) -> (HashSet<&'r str>, HashSet<&'r str>) {
    let in_class = |r: &'r RawRef| -> Option<(&'r str, &'r str)> {
        let module = r.qualifier.as_deref().filter(|q| r.kind == EdgeKind::Imports && !q.starts_with(['"', '<']) && is_c_file(&r.file))?;
        // A using-declaration's has the name after it, as an import of a symbol does.
        let (module, _) = module.split_once('\t')?;
        let (module, place) = pair::placed(module);
        matches!(place, Place::Scope(scope) if !scope.is_empty()).then(|| (last_segment(module), r.name.as_str()))
    };
    let usings: Vec<(&str, &str)> = refs.iter().filter_map(in_class).collect();
    // The types that each type decides something about: its aliases, and what is derived from it.
    let types: HashMap<&str, &str> = keys.iter().filter(|k| k.kind.is_type() && is_c_file(k.file)).map(|k| (k.id, k.name)).collect();
    let mut leads: HashMap<&str, Vec<&str>> = HashMap::new();
    for r in refs.iter().filter(|r| matches!(r.kind, EdgeKind::References | EdgeKind::Implements)) {
        if let Some(&to) = types.get(r.from.as_str()) {
            leads.entry(&r.name).or_default().push(to);
        }
    }
    // The aliases in blocks are no nodes.
    for r in refs.iter().filter(|r| r.kind == EdgeKind::Imports && is_c_file(&r.file)) {
        if let Some(path) = r.qualifier.as_deref().and_then(|q| q.strip_prefix("typename ")) {
            leads.entry(last_segment(pair::placed(path).0)).or_default().push(&r.name);
        }
    }
    let mut reached: HashSet<&str> = names.clone();
    let mut queue: Vec<&str> = names.iter().copied().collect();
    while let Some(name) = queue.pop() {
        for &to in leads.get(name).into_iter().flatten() {
            if reached.insert(to) {
                queue.push(to);
            }
        }
    }
    let declared = usings.into_iter().filter(|(module, _)| reached.contains(module)).map(|(_, name)| name).collect();
    (declared, reached)
}

/// Whether replacing the nodes of `files` (now `before`) with those of `upserts` changes which
/// namespaces those files open: what a `using namespace` anywhere means may depend on it.
pub fn namespaces_changed(before: &[Node], upserts: &[FileIndex], files: &HashSet<String>) -> bool {
    fn opened<'n>(nodes: impl Iterator<Item = &'n Node>, files: &HashSet<String>) -> HashSet<(&'n str, &'n str)> {
        nodes.filter(|n| n.kind == NodeKind::Module && files.contains(&n.file) && is_c_file(&n.file)).map(|n| (&*n.file, &*n.qual_name)).collect()
    }
    opened(before.iter(), files) != opened(upserts.iter().flat_map(|u| &u.nodes), files)
}

/// What `refs` say `files` import, as (file, name, qualifier); and what they include, in order, which
/// tells what is compiled before what ([`Includes::before`]).
fn imports_of<'r>(refs: impl Iterator<Item = &'r RawRef>, files: &HashSet<&str>) -> (HashSet<ImportOf<'r>>, HashMap<&'r str, Vec<&'r str>>) {
    let mut included: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut imports = HashSet::new();
    for r in refs.filter(|r| r.kind == EdgeKind::Imports && files.contains(r.file.as_str()) && !pair::in_block(r)) {
        match r.qualifier.as_deref() {
            Some(path) if path.starts_with(['"', '<']) => included.entry(&r.file).or_default().push(path),
            module => {
                imports.insert((r.file.as_str(), r.name.as_str(), module));
            }
        }
    }
    (imports, included)
}

type ImportOf<'r> = (&'r str, &'r str, Option<&'r str>);

#[cfg(test)]
mod tests {
    use super::super::{CONFIDENCE_AMBIGUOUS, Changes, resolve, resolve_changed};
    use super::*;
    use crate::lang::Languages;
    use crate::model::{Edge, Import, Marks, Node, NodeKey, Span, node_id};
    use NodeKind::{Class, Function, Method, Struct};

    const HALF: f32 = CONFIDENCE_AMBIGUOUS / 2.0;

    /// An index as the resolver sees it.
    #[derive(Clone, Default)]
    struct Repo {
        nodes: Vec<Node>,
        refs: Vec<RawRef>,
        /// How many nodes there are of an id without its ordinal.
        named: HashMap<String, usize>,
    }

    impl Repo {
        fn add(mut self, file: &str, qual_name: &str, kind: NodeKind, marks: Marks) -> Repo {
            let count = self.named.entry(node_id(file, qual_name, 0)).or_default();
            let n = *count;
            *count += 1;
            let node = Node {
                id: node_id(file, qual_name, n),
                kind,
                name: qual_name.rsplit("::").next().unwrap().to_string(),
                qual_name: qual_name.to_string(),
                file: file.to_string(),
                span: Span { start_line: 1, end_line: 1, start_byte: 0, end_byte: 1 },
                signature: String::new(),
                doc: None,
            };
            self.refs.extend(marks.to_raw_ref(&node));
            self.nodes.push(node);
            self
        }

        fn def(self, file: &str, qual_name: &str, kind: NodeKind) -> Repo {
            self.add(file, qual_name, kind, Marks::default())
        }

        fn decl(self, file: &str, qual_name: &str, kind: NodeKind) -> Repo {
            self.add(file, qual_name, kind, Marks { declaration: true, ..Marks::default() })
        }

        fn stat(self, file: &str, qual_name: &str) -> Repo {
            self.add(file, qual_name, Function, Marks { internal: true, ..Marks::default() })
        }

        fn import(mut self, file: &str, local: &str, module: &str, symbol: Option<&str>) -> Repo {
            let import = Import { local: local.into(), module: module.into(), symbol: symbol.map(String::from), line: 1 };
            self.refs.push(import.to_raw_ref(file));
            self
        }

        fn include(self, file: &str, header: &str) -> Repo {
            let module = format!("\"{header}\"");
            self.import(file, &module, &module, None)
        }

        fn using_namespace(self, file: &str, namespace: &str) -> Repo {
            self.import(file, Import::GLOB, namespace, None)
        }

        fn refer(mut self, kind: EdgeKind, file: &str, from: &str, name: &str, qualifier: Option<&str>) -> Repo {
            let from = format!("{file}::{from}");
            self.refs.push(RawRef { kind, from, name: name.into(), qualifier: qualifier.map(String::from), file: file.into(), line: 2 });
            self
        }

        fn call(self, file: &str, from: &str, name: &str, qualifier: Option<&str>) -> Repo {
            self.refer(EdgeKind::Calls, file, from, name, qualifier)
        }

        fn full(&self) -> Vec<Edge> {
            let keys: Vec<NodeKey> = self
                .nodes
                .iter()
                .map(|n| NodeKey { id: n.id.clone(), kind: n.kind, name: n.name.clone(), qual_name: n.qual_name.clone(), file: n.file.clone() })
                .collect();
            resolve(&keys, &self.refs, &Languages::all())
        }

        /// The targets of every edge, with their confidence.
        fn found(&self) -> Vec<(String, f32)> {
            self.full().into_iter().map(|e| (e.to, e.confidence)).collect()
        }

        fn files(&self) -> HashSet<&str> {
            self.nodes.iter().map(|n| n.file.as_str()).chain(self.refs.iter().map(|r| r.file.as_str())).collect()
        }
    }

    fn repo() -> Repo {
        Repo::default()
    }

    fn one(to: &str, confidence: f32) -> Vec<(String, f32)> {
        vec![(to.to_string(), confidence)]
    }

    fn two(a: &str, b: &str) -> Vec<(String, f32)> {
        vec![(a.to_string(), HALF), (b.to_string(), HALF)]
    }

    fn header_and_source(qual_name: &str, kind: NodeKind) -> Repo {
        repo().decl("foo.h", qual_name, kind).def("foo.c", qual_name, kind)
    }

    #[test]
    fn a_call_means_the_definition_not_the_prototype() {
        let base = header_and_source("foo", Function).call("main.c", "main", "foo", None);
        assert_eq!(base.clone().include("main.c", "foo.h").found(), one("foo.c::foo", CONFIDENCE_GLOB_IMPORT));
        assert_eq!(base.found(), one("foo.c::foo", CONFIDENCE_UNIQUE));
    }

    #[test]
    fn a_method_declared_in_a_header() {
        let base = header_and_source("ns::Foo::bar", Method);
        let value = base.clone().call("main.cpp", "main", "bar", Some("."));
        assert_eq!(value.clone().include("main.cpp", "foo.h").found(), one("foo.c::ns::Foo::bar", CONFIDENCE_GLOB_IMPORT));
        assert_eq!(value.found(), one("foo.c::ns::Foo::bar", CONFIDENCE_UNIQUE));
        let path = base.call("main.cpp", "main", "bar", Some("ns::Foo"));
        assert_eq!(path.clone().include("main.cpp", "foo.h").found(), one("foo.c::ns::Foo::bar", CONFIDENCE_IMPORT));
        assert_eq!(path.found(), one("foo.c::ns::Foo::bar", CONFIDENCE_QUALIFIED));
    }

    #[test]
    fn a_declaration_is_the_target_only_without_a_definition() {
        let only = repo().decl("foo.h", "foo", Function).call("main.c", "main", "foo", None);
        assert_eq!(only.found(), one("foo.h::foo", CONFIDENCE_UNIQUE));
        assert_eq!(only.decl("bar.h", "foo", Function).found(), one("bar.h::foo", CONFIDENCE_UNIQUE));
    }

    #[test]
    fn forward_declarations_and_local_prototypes_lead_elsewhere() {
        let forward = repo().decl("a.h", "S", Struct).def("s.h", "S", Struct).refer(EdgeKind::References, "m.c", "main", "S", None);
        assert_eq!(forward.include("m.c", "a.h").found(), one("s.h::S", CONFIDENCE_GLOB_IMPORT));
        let local = repo().decl("main.c", "foo", Function).def("foo.c", "foo", Function).call("main.c", "main", "foo", None);
        assert_eq!(local.found(), one("foo.c::foo", CONFIDENCE_SAME_FILE));
    }

    #[test]
    fn static_functions_stay_in_their_file() {
        let base = repo().stat("a.c", "helper").stat("b.c", "helper");
        let own = base.clone().call("a.c", "main", "helper", None);
        assert_eq!(own.found(), one("a.c::helper", CONFIDENCE_SAME_FILE));
        assert!(base.call("c.c", "main", "helper", None).found().is_empty());
        let header = repo().stat("u.h", "helper").include("c.c", "u.h").call("c.c", "main", "helper", None);
        assert_eq!(header.found(), one("u.h::helper", CONFIDENCE_GLOB_IMPORT));
        // A `static` prototype is not defined by another file's function.
        let prototype = repo()
            .add("a.c", "f", Function, Marks { declaration: true, internal: true, ..Marks::default() })
            .def("b.c", "f", Function)
            .call("a.c", "main", "f", None);
        assert_eq!(prototype.found(), one("a.c::f", CONFIDENCE_SAME_FILE));
    }

    #[test]
    fn ifdef_twins_are_the_first_and_overloads_are_ambiguous() {
        let c = repo().def("a.c", "foo", Function).def("a.c", "foo", Function).call("a.c", "main", "foo", None);
        assert_eq!(c.found(), one("a.c::foo", CONFIDENCE_SAME_FILE));
        let cpp = repo().def("a.cpp", "foo", Function).def("a.cpp", "foo", Function).call("a.cpp", "main", "foo", None);
        assert_eq!(cpp.found(), two("a.cpp::foo", "a.cpp::foo#2"));
    }

    #[test]
    fn the_definition_beside_the_header_wins() {
        let base = repo().decl("net/foo.h", "foo", Function).def("net/foo.c", "foo", Function).def("test/foo.c", "foo", Function);
        assert_eq!(base.call("main.c", "main", "foo", None).found(), one("net/foo.c::foo", CONFIDENCE_UNIQUE));
        let stem = repo().decl("include/foo.h", "foo", Function).def("src/foo.c", "foo", Function).def("src/bar.c", "foo", Function);
        assert_eq!(stem.call("main.c", "main", "foo", None).found(), one("src/foo.c::foo", CONFIDENCE_UNIQUE));
    }

    #[test]
    fn namespaces_scopes_and_usings() {
        let base = repo().def("n.cpp", "ns::f", Function).def("n.cpp", "ns::Foo::bar", Method).def("g.cpp", "f", Function);
        let inside = base.clone().call("m.cpp", "ns::run", "f", None);
        assert_eq!(inside.found(), one("n.cpp::ns::f", CONFIDENCE_UNIQUE), "the inner scope wins");
        assert_eq!(base.clone().call("m.cpp", "main", "f", None).found(), one("g.cpp::f", CONFIDENCE_UNIQUE));
        assert_eq!(base.clone().call("m.cpp", "ns::run", "f", Some("::")).found(), one("g.cpp::f", CONFIDENCE_QUALIFIED));
        assert_eq!(base.clone().call("m.cpp", "main", "f", Some("ns")).found(), one("n.cpp::ns::f", CONFIDENCE_QUALIFIED));
        assert_eq!(base.clone().call("m.cpp", "ns::run", "bar", Some("Foo")).found(), one("n.cpp::ns::Foo::bar", CONFIDENCE_QUALIFIED));

        // Without the global `f`, a used namespace's is as good as any.
        let ns = repo().def("n.cpp", "ns::f", Function).def("o.cpp", "other::f", Function).def("n.cpp", "ns::Foo::bar", Method);
        let call = ns.clone().call("m.cpp", "main", "f", None);
        assert_eq!(call.found(), two("n.cpp::ns::f", "o.cpp::other::f"));
        assert_eq!(call.clone().using_namespace("m.cpp", "ns").found(), one("n.cpp::ns::f", CONFIDENCE_UNIQUE));
        let header = call.clone().include("m.cpp", "u.h").using_namespace("u.h", "ns");
        assert_eq!(header.found(), one("n.cpp::ns::f", CONFIDENCE_UNIQUE));
        assert_eq!(call.import("m.cpp", "f", "ns", Some("f")).found(), one("n.cpp::ns::f", CONFIDENCE_UNIQUE));
        let used = ns.clone().using_namespace("m.cpp", "ns").call("m.cpp", "main", "bar", Some("Foo"));
        assert_eq!(used.found(), one("n.cpp::ns::Foo::bar", CONFIDENCE_QUALIFIED));
        let alias = ns.clone().import("m.cpp", "n", "ns", None).call("m.cpp", "main", "f", Some("n"));
        assert_eq!(alias.found(), one("n.cpp::ns::f", CONFIDENCE_QUALIFIED));
        // A path may leave out an outer namespace.
        let outer = ns.call("m.cpp", "main", "bar", Some("Foo"));
        assert_eq!(outer.found(), one("n.cpp::ns::Foo::bar", CONFIDENCE_MODULE));
    }

    #[test]
    fn an_unmatched_path_makes_no_edge() {
        let base = repo().def("a.cpp", "move", Function).def("b.cpp", "ns::move", Function);
        assert!(base.call("m.cpp", "main", "move", Some("std")).found().is_empty());
        let outside = repo().def("a.c", "f", Function).include("m.c", "stdio.h").call("m.c", "main", "f", None);
        assert_eq!(outside.found(), one("a.c::f", CONFIDENCE_UNIQUE));
    }

    #[test]
    fn member_calls_and_constructors() {
        let free = repo().def("a.cpp", "f", Function);
        assert!(free.clone().call("m.cpp", "main", "f", Some(".")).found().is_empty());
        assert!(free.call("m.cpp", "A::g", "f", Some("this")).found().is_empty());
        let methods = repo().def("a.cpp", "A::f", Method).def("b.cpp", "B::f", Method);
        assert_eq!(methods.clone().call("m.cpp", "A::g", "f", Some("this")).found(), one("a.cpp::A::f", CONFIDENCE_UNIQUE));
        assert!(methods.call("m.cpp", "main", "f", None).found().is_empty(), "no bare method call outside a class");
        let ctor = repo().def("a.cpp", "Foo", Class).add("a.cpp", "Foo::Foo", Method, Marks { constructor: true, ..Marks::default() });
        assert_eq!(ctor.call("m.cpp", "main", "Foo", None).found(), one("a.cpp::Foo", CONFIDENCE_UNIQUE));
    }

    #[test]
    fn includes_are_transitive_cyclic_and_not_namespaces() {
        let chain = repo()
            .stat("c.h", "f")
            .include("m.c", "a.h")
            .include("a.h", "b.h")
            .include("b.h", "c.h")
            .include("c.h", "a.h")
            .call("m.c", "main", "f", None);
        assert_eq!(chain.found(), one("c.h::f", CONFIDENCE_GLOB_IMPORT));
        let mixed = repo().def("ns/f.h", "f", Function).include("m.cpp", "ns/f.h").call("m.cpp", "main", "f", Some("ns"));
        assert!(mixed.found().is_empty());
    }

    /// Replace `file` in `before` with what `after` has of it, resolve incrementally as the store
    /// does, and check that against a full resolve.
    fn incremental(before: &Repo, after: &Repo, file: &str) -> Vec<(String, f32)> {
        let langs = Languages::all();
        assert_eq!(before.files(), after.files(), "a changed file set would be a full resolve");
        let files = HashSet::from([file.to_string()]);
        let upsert = FileIndex {
            file: None,
            nodes: after.nodes.iter().filter(|n| n.file == file).cloned().collect(),
            refs: after.refs.iter().filter(|r| r.file == file).cloned().collect(),
        };
        let names = before.nodes.iter().chain(&after.nodes).filter(|n| n.file == file).map(|n| n.name.clone()).collect();
        let full = visibility_changed(&before.refs, &[upsert], &files);
        let changes = Changes { full, files, names, ..Changes::default() };
        let got = resolve_changed(&after.nodes, &after.refs, before.full(), &changes, &langs);
        assert_eq!(got, after.full());
        got.into_iter().map(|e| (e.to, e.confidence)).collect()
    }

    #[test]
    fn resolve_changed_equals_a_full_resolve() {
        // main.c includes a.h; `keep` holds each file in the index whatever else it loses.
        let main = || repo().include("main.c", "a.h").call("main.c", "main", "foo", None);
        let keep = |r: Repo| r.def("a.h", "keep_a", Function).def("foo.h", "keep_h", Function).def("foo.c", "keep_c", Function);
        let declared = keep(main()).decl("foo.h", "foo", Function);
        let defined = declared.clone().def("foo.c", "foo", Function);

        assert_eq!(incremental(&defined, &declared, "foo.c"), one("foo.h::foo", CONFIDENCE_UNIQUE));
        let bare = keep(main()).def("foo.c", "foo", Function);
        assert_eq!(incremental(&bare, &defined, "foo.h"), one("foo.c::foo", CONFIDENCE_UNIQUE));
        assert_eq!(incremental(&defined, &defined, "foo.c"), one("foo.c::foo", CONFIDENCE_UNIQUE));

        let included = defined.clone().include("a.h", "foo.h");
        assert_eq!(incremental(&defined, &included, "a.h"), one("foo.c::foo", CONFIDENCE_GLOB_IMPORT));

        let spaced = keep(main()).def("foo.c", "ns::foo", Function).def("foo.h", "other::foo", Function);
        let used = spaced.clone().using_namespace("a.h", "ns");
        assert_eq!(incremental(&used, &spaced, "a.h"), two("foo.c::ns::foo", "foo.h::other::foo"));

        let hidden = declared.clone().stat("foo.c", "foo");
        assert_eq!(incremental(&defined, &hidden, "foo.c"), one("foo.h::foo", CONFIDENCE_UNIQUE));
    }

    #[test]
    fn visibility_changes_with_what_a_c_file_imports() {
        let changed = |before: &Repo, after: &Repo, file: &str| {
            let upsert = FileIndex { file: None, nodes: Vec::new(), refs: after.refs.clone() };
            visibility_changed(&before.refs, &[upsert], &HashSet::from([file.to_string()]))
        };
        let one = repo().include("a.c", "a.h").call("a.c", "main", "f", None);
        let mut moved = one.clone();
        moved.refs[0].line = 9;
        assert!(!changed(&one, &moved, "a.c"));
        assert!(changed(&one, &one.clone().using_namespace("a.c", "ns"), "a.c"));
        assert!(changed(&one, &repo(), "a.c"), "a removed file");
        let python = repo().import("a.py", "os", "os", None);
        assert!(!changed(&python, &repo(), "a.py"));
    }

    /// How many candidates resolving `repo` looks through.
    fn work(repo: &Repo) -> usize {
        let langs = Languages::all();
        let marks = super::super::marks_of(&repo.refs);
        let keys: Vec<Key> = repo
            .nodes
            .iter()
            .map(|n| {
                let marks = marks.get(n.id.as_str()).copied().unwrap_or_default();
                Key { id: &n.id, kind: n.kind, name: &n.name, qual_name: &n.qual_name, file: &n.file, marks }
            })
            .collect();
        let selected: Vec<&RawRef> = repo.refs.iter().filter(|r| r.kind.is_reference()).collect();
        let paired = HashMap::new();
        let resolver = Resolver::new(&keys, &repo.refs, &langs, &[], &[], &paired);
        assert!(!resolver.edges(&selected).is_empty());
        let count = |work: &std::sync::atomic::AtomicUsize| work.load(std::sync::atomic::Ordering::Relaxed);
        count(&resolver.work) + count(&resolver.namespaces.work)
    }

    /// Twice the repository must be about twice the work, not four times.
    fn assert_linear(shape: fn(usize) -> Repo) {
        let (small, large) = (work(&shape(200)), work(&shape(400)));
        assert!(large < small * 5 / 2, "{small} then {large}");
    }

    /// `classes` classes, each declared in its header and defined in its source file.
    fn classes(n: usize) -> Repo {
        (0..n).fold(repo(), |repo, i| {
            let (header, class) = (format!("c{i}.h"), format!("C{i}::get"));
            repo.decl(&header, &class, Method).def(&format!("c{i}.cpp"), &class, Method)
        })
    }

    #[test]
    fn a_common_method_name_is_not_looked_through_for_every_call() {
        // One file that sees every class and calls from everywhere in it.
        assert_linear(|n| {
            (0..n).fold(classes(n), |repo, i| repo.include("main.cpp", &format!("c{i}.h")).call("main.cpp", &format!("f{i}"), "get", Some(".")))
        });
        // Files that each see one class, or none.
        assert_linear(|n| {
            (0..n).fold(classes(n), |repo, i| {
                let source = format!("c{i}.cpp");
                repo.include(&source, &format!("c{i}.h")).call(&source, &format!("C{i}::run"), "get", Some("."))
            })
        });
        assert_linear(|n| (0..n).fold(classes(n), |repo, i| repo.call(&format!("m{i}.cpp"), "main", "get", Some("."))));
    }

    /// `n` headers, each of which opens one of two namespaces, all seen by one file and more.
    #[test]
    fn a_repeated_using_namespace_is_read_once() {
        assert_linear(|n| {
            (0..n).fold(repo(), |repo, i| {
                let (header, source) = (format!("h{i}.h"), format!("s{i}.cpp"));
                let repo = repo.def(&header, "a", NodeKind::Module).def(&header, "b", NodeKind::Module).decl(&header, &format!("b::f{i}"), Function);
                let repo = repo.using_namespace(&header, ["a", "b"][i % 2]).include("all.h", &header);
                repo.include(&source, "all.h").call(&source, "g", &format!("f{i}"), None)
            })
        });
    }

    #[test]
    fn the_end_of_a_common_path_is_not_looked_through_for_every_file() {
        // Each file's call may mean any of the `n`; or sees one; or there are two depths of them.
        assert_linear(|n| {
            (0..n).fold(repo(), |repo, i| {
                let repo = repo.decl(&format!("h{i}.h"), &format!("C{i}::Builder::make"), Method);
                repo.call(&format!("s{i}.cpp"), "g", "make", Some("Builder"))
            })
        });
        assert_linear(|n| {
            (0..n).fold(repo(), |repo, i| {
                let (header, source) = (format!("h{i}.h"), format!("s{i}.cpp"));
                let repo = repo.decl(&header, &format!("C{i}::Builder::make"), Method).include(&source, &header);
                repo.call(&source, "g", "make", Some("Builder"))
            })
        });
        assert_linear(|n| {
            (0..n).fold(repo(), |repo, i| {
                let repo = repo.decl(&format!("h{i}.h"), &format!("n{i}::C::Builder::make"), Method);
                repo.call(&format!("s{i}.cpp"), "g", "make", Some(["Builder", "C::Builder"][i % 2]))
            })
        });
    }

    #[test]
    fn many_definitions_of_one_name_are_not_looked_through_for_every_file() {
        assert_linear(|n| {
            (0..n).fold(repo(), |repo, i| {
                let repo = repo.decl(&format!("h{i}.h"), "Builder::make", Method);
                repo.call(&format!("s{i}.cpp"), "g", "make", Some("Builder"))
            })
        });
    }

    /// How many names pairing the out-of-line definitions of `repo` looks at.
    fn pairing_work(repo: &Repo) -> usize {
        let marks = super::super::marks_of(&repo.refs);
        let key = |n: &'_ Node| marks.get(n.id.as_str()).copied().unwrap_or_default();
        let keys: Vec<Key> = repo
            .nodes
            .iter()
            .map(|n| Key { id: &n.id, kind: n.kind, name: &n.name, qual_name: &n.qual_name, file: &n.file, marks: key(n) })
            .collect();
        let paired = pairings(&keys, repo.refs.iter(), &[], None);
        assert!(!paired.names.is_empty());
        paired.work
    }

    /// A source file that opens `namespaces` namespaces and defines `methods` methods of a class
    /// in the last of them.
    fn opening(namespaces: usize, methods: usize) -> Repo {
        let last = namespaces - 1;
        let repo = (0..namespaces).fold(repo().include("s.cpp", "all.h"), |repo, i| {
            repo.def("all.h", &format!("n{i}"), NodeKind::Module).using_namespace("s.cpp", &format!("n{i}"))
        });
        (0..methods).fold(repo.def("all.h", &format!("n{last}::C"), Class), |repo, i| {
            let repo = repo.decl("all.h", &format!("n{last}::C::m{i}"), Method);
            repo.add("s.cpp", &format!("C::m{i}"), Method, Marks { written: 1, ..Marks::default() })
        })
    }

    #[test]
    fn pairing_looks_once_in_each_namespace_a_file_opens() {
        let work = |namespaces, methods| pairing_work(&opening(namespaces, methods));
        let (small, more_namespaces, more_methods) = (work(20, 20), work(40, 20), work(20, 40));
        assert!(more_namespaces < small * 5 / 2, "{small} then {more_namespaces}");
        assert!(more_methods < small * 5 / 2, "{small} then {more_methods}");
        // Every one of them in every method's way, and little more.
        assert!(small < 20 * 20 * 2, "{small}");
    }

    #[test]
    fn namespaces_that_open_each_other_are_worked_out_once() {
        // A ring, each opening the next; and a chain, each inside the one before it.
        let ring = |n: usize| {
            let repo = opening(1, 20).using_namespace("s.cpp", "r0");
            (0..n).fold(repo, |repo, i| {
                let repo = repo.def("all.h", &format!("r{i}"), NodeKind::Module);
                repo.using_namespace("all.h", &format!("r{}@r{i}", (i + 1) % n))
            })
        };
        let (small, large) = (pairing_work(&ring(100)), pairing_work(&ring(200)));
        assert!(large < small * 5 / 2, "{small} then {large}");
        let nested = |methods: usize| {
            let mut path = String::from("n0");
            let mut repo = opening(1, methods);
            for i in 1..8 {
                path += &format!("::d{i}");
                repo = repo.def("all.h", &path, NodeKind::Module).using_namespace("s.cpp", &format!("d{i}"));
            }
            pairing_work(&repo)
        };
        assert!(nested(400) < nested(200) * 5 / 2);
    }

    #[test]
    fn opening_another_namespace_in_a_file_changes_what_others_see() {
        let changed = |before: &Repo, after: &Repo| {
            let upsert = FileIndex { file: None, nodes: after.nodes.clone(), refs: Vec::new() };
            namespaces_changed(&before.nodes, &[upsert], &HashSet::from(["a.h".to_string()]))
        };
        let one = repo().def("a.h", "n", NodeKind::Module).def("a.h", "n::f", Function);
        assert!(!changed(&one, &one.clone().def("a.h", "n::g", Function).def("a.h", "n", NodeKind::Module)));
        assert!(changed(&one, &one.clone().def("a.h", "n::m", NodeKind::Module)));
        assert!(changed(&one, &repo().def("a.h", "f", Function)));
        assert!(!changed(&repo().def("a.rs", "n", NodeKind::Module), &repo()));
    }

    /// `n` namespaces in one file, each opening what `opens` says by number.
    fn web(n: usize, opens: impl Fn(usize) -> Vec<String>) -> Repo {
        (0..n).fold(repo().def("a.cpp", "m", NodeKind::Module), |repo, i| {
            let repo = repo.def("a.cpp", &format!("n{i}"), NodeKind::Module).def("a.cpp", &format!("n{i}::f{i}"), Function);
            opens(i).iter().fold(repo, |repo, directive| repo.using_namespace("a.cpp", directive))
        })
    }

    /// `n` namespaces, each opening the next and the last the first.
    fn cycle(n: usize) -> Repo {
        web(n, |i| vec![format!("n{}@n{i}", (i + 1) % n)])
    }

    /// `n` namespaces that one opens, each opening that one.
    fn dense(n: usize) -> Repo {
        web(n, |i| vec![format!("n{i}@m"), format!("m@n{i}")])
    }

    /// `of` with, for each number, a reference to `name` from `from`, by the path `path`.
    fn calling(n: usize, of: Repo, call: impl Fn(usize) -> (String, String, Option<String>)) -> Repo {
        (0..n).fold(of, |repo, i| {
            let (from, name, path) = call(i);
            repo.call("a.cpp", &from, &name, path.as_deref())
        })
    }

    #[test]
    fn a_cycle_of_using_directives_is_not_gone_through_for_every_call() {
        assert_linear(|n| calling(n, cycle(n).using_namespace("a.cpp", "n0"), |i| ("g".into(), format!("f{i}"), None)));
        // Names that are only elsewhere.
        assert_linear(|n| {
            let lost = (0..n).fold(cycle(n), |repo, i| repo.def("z.cpp", &format!("z::lost{i}"), Function));
            calling(n, lost.using_namespace("a.cpp", "n0"), |i| ("g".into(), format!("lost{i}"), None))
        });
        // From inside each, and by the path of one.
        assert_linear(|n| calling(n, cycle(n), |i| (format!("n{i}::g"), format!("f{}", i * 7 % 100), None)));
        assert_linear(|n| calling(n, cycle(n), |i| ("g".into(), format!("f{i}"), Some("n0".into()))));
        let mut found = calling(50, cycle(50).using_namespace("a.cpp", "n0"), |i| ("g".into(), format!("f{i}"), None)).found();
        found.sort_by_key(|(to, _)| to.rsplit('f').next().and_then(|i| i.parse::<usize>().ok()));
        assert_eq!(found, (0..50).map(|i| (format!("a.cpp::n{i}::f{i}"), CONFIDENCE_SAME_FILE)).collect::<Vec<_>>());
    }

    #[test]
    fn namespaces_that_all_open_each_other_are_not_gone_through_for_every_call() {
        assert_linear(|n| calling(n, dense(n).using_namespace("a.cpp", "m"), |i| ("g".into(), format!("f{i}"), None)));
        assert_linear(|n| calling(n, dense(n), |i| (format!("n{i}::g"), format!("f{}", (i + 1) % n), None)));
        assert_linear(|n| calling(n, dense(n), |i| ("g".into(), format!("f{i}"), Some("m".into()))));
        // Definitions of what is declared in them.
        let methods = |n: usize| {
            (0..n).fold(dense(n).using_namespace("a.cpp", "m"), |repo, i| {
                let repo = repo.def("a.cpp", &format!("n{i}::C{i}"), Class).decl("a.cpp", &format!("n{i}::C{i}::get"), Method);
                repo.add("a.cpp", &format!("C{i}::get"), Method, Marks { written: 1, ..Marks::default() })
            })
        };
        let (small, large) = (pairing_work(&methods(200)), pairing_work(&methods(400)));
        assert!(large < small * 5 / 2, "{small} then {large}");
    }

    /// `n` scopes of a `kind`, each with a using-declaration of `f` for each of those before it that
    /// `from` says, and calls of every one's `f`.
    fn declaring(n: usize, kind: NodeKind, last: &str, from: impl Fn(usize) -> Vec<String>) -> Repo {
        let repo = (0..n).fold(repo().def("a.cpp", last, Function), |repo, i| {
            let repo = repo.def("a.cpp", &format!("n{i}"), kind);
            from(i).iter().fold(repo, |repo, module| repo.import("a.cpp", "f", &format!("{module}@n{i}"), Some("f")))
        });
        calling(n, repo, |i| ("g".into(), "f".into(), Some(format!("n{i}"))))
    }

    fn the_one_before(i: usize) -> Vec<String> {
        i.checked_sub(1).map(|i| format!("n{i}")).into_iter().collect()
    }

    #[test]
    fn a_chain_of_using_declarations_is_followed_once() {
        assert_linear(|n| declaring(n, NodeKind::Module, "n0::f", the_one_before));
        // Of classes; from inside each; one with nothing at its end, and one with no end.
        assert_linear(|n| declaring(n, Class, "n0::f", the_one_before));
        assert_linear(|n| {
            let chain = declaring(n, NodeKind::Module, "n0::f", the_one_before);
            calling(n, chain, |i| (format!("n{i}::g"), "f".into(), None))
        });
        assert_linear(|n| declaring(n, NodeKind::Module, "z::f", the_one_before).call("a.cpp", "g", "f", Some("z")));
        assert_linear(|n| declaring(n, NodeKind::Module, "z::f", |i| vec![format!("n{}", (i + 1) % n)]).call("a.cpp", "g", "f", Some("z")));
        // Two ways to each.
        assert_linear(|n| {
            declaring(n, NodeKind::Module, "n0::f", |i| [1, 2].iter().filter_map(|back| i.checked_sub(*back)).map(|i| format!("n{i}")).collect())
        });
        let found = declaring(50, NodeKind::Module, "n0::f", the_one_before).found();
        assert!(found.iter().all(|e| *e == ("a.cpp::n0::f".to_string(), CONFIDENCE_IMPORT)), "{found:?}");
        assert!(!found.is_empty());
    }

    /// `n` headers with a directive each, all seen by `n` source files, each with a call and a
    /// definition out of line.
    fn sharing(n: usize) -> Repo {
        let headers = (0..n).fold(repo(), |repo, i| {
            let (h, m) = (format!("h{i}.h"), format!("m{i}"));
            let repo = repo.include("all.h", &h).def(&h, &m, NodeKind::Module).decl(&h, &format!("{m}::q{i}"), Function);
            repo.def(&h, &format!("w{i}"), NodeKind::Module).using_namespace(&h, &format!("{m}@w{i}"))
        });
        (0..n).fold(headers.def("all.h", "deep", NodeKind::Module).def("all.h", "deep::C", Class), |repo, i| {
            let s = format!("s{i}.cpp");
            let repo = repo.include(&s, "all.h").using_namespace(&s, "deep").decl("all.h", &format!("deep::C::r{i}"), Method);
            let repo = repo.add(&s, &format!("C::r{i}"), Method, Marks { written: 1, ..Marks::default() });
            repo.call(&s, &format!("C::r{i}"), &format!("q{i}"), Some(&format!("w{i}")))
        })
    }

    #[test]
    fn directives_in_a_shared_header_are_not_worked_out_for_every_file() {
        assert_linear(sharing);
        let (small, large) = (pairing_work(&sharing(200)), pairing_work(&sharing(400)));
        assert!(large < small * 5 / 2, "{small} then {large}");
        let found = sharing(20).found();
        assert!(found.len() == 20 && found.iter().all(|(_, confidence)| *confidence == CONFIDENCE_IMPORT), "{found:?}");
    }

    #[test]
    fn a_static_of_every_file_is_not_looked_through_for_each() {
        assert_linear(|n| {
            (0..n).fold(repo(), |repo, i| {
                let file = format!("f{i}.c");
                repo.stat(&file, "init").def(&file, &format!("use{i}"), Function).call(&file, &format!("use{i}"), "init", None)
            })
        });
    }

    /// `n` classes, each derived from the one before, and one with a using-declaration of what the
    /// last of them has from the first.
    fn bases(n: usize) -> Repo {
        let repo = repo().def("a.cpp", "c0", Class).def("a.cpp", "c0::f", Method);
        let repo = (1..n).fold(repo, |repo, i| {
            let class = format!("c{i}");
            repo.def("a.cpp", &class, Class).refer(EdgeKind::Implements, "a.cpp", &class, &format!("c{}", i - 1), None)
        });
        let module = format!("c{}@D", n - 1);
        repo.import("a.cpp", "f", &module, Some("f")).def("a.cpp", "D", Class).call("a.cpp", "D::g", "f", None)
    }

    #[test]
    fn a_long_line_of_bases_is_gone_through_once_for_a_name() {
        assert_linear(bases);
        // And with one in each, by an alias of its own.
        assert_linear(|n| {
            (1..n).fold(bases(n), |repo, i| {
                let (class, alias) = (format!("c{i}"), format!("c{i}::Super"));
                let repo = repo.def("a.cpp", &alias, NodeKind::TypeAlias).refer(EdgeKind::References, "a.cpp", &alias, &format!("c{}", i - 1), None);
                repo.import("a.cpp", "f", &format!("Super@{class}"), Some("f")).call("a.cpp", &format!("{class}::g"), "f", None)
            })
        });
        assert!(bases(50_000).found().contains(&("a.cpp::c0::f".to_string(), CONFIDENCE_SAME_FILE)));
    }

    /// `n` aliases, each of the one before and the first of a class, and a call through each.
    fn aliases(n: usize) -> Repo {
        let repo = repo().def("a.cpp", "K", Class).def("a.cpp", "K::t", Method);
        (0..n).fold(repo, |repo, i| {
            let (alias, of) = (format!("T{i}"), if i == 0 { "K".to_string() } else { format!("T{}", i - 1) });
            let repo = repo.def("a.cpp", &alias, NodeKind::TypeAlias).refer(EdgeKind::References, "a.cpp", &alias, &of, None);
            // The longest way first.
            let caller = format!("g{:05}", n - i);
            repo.def("a.cpp", &caller, Function).call("a.cpp", &caller, "t", Some(&alias))
        })
    }

    #[test]
    fn a_chain_of_aliases_is_gone_through_once() {
        assert_linear(aliases);
        assert_eq!(aliases(20).found().iter().filter(|(to, _)| to.ends_with("K::t")).count(), 20);
    }
}
