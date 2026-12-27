//! C and C++: references → nodes.
//!
//! There is no build configuration, so what a file sees is read from its `#include`s: the file
//! itself and everything it includes, transitively, with all their `using`s and namespace
//! aliases ([`View`]). A reference is then resolved in these steps:
//!
//! 1. Candidates: the nodes of the reference's name whose kind it may mean. Never a
//!    constructor (`Foo` means the class), never a `static` (or anonymous-namespace) symbol of
//!    a file not seen, and for a call no type when something callable has the name.
//! 2. Which of them the name means, by qualified name. A bare name is looked for in the
//!    enclosing scopes, inside out, then in using-declarations (which end the search, found or
//!    not), then at global scope and in the used namespaces, then anywhere (a method only from
//!    inside a class, whichever file declares it). `this->f` looks in
//!    the enclosing scopes, then like `obj.f`, which means any method. A path `a::f` is looked
//!    for in the enclosing scopes and the used namespaces, then as the end of a longer name; a
//!    path nothing matches makes no edge, so `std::move` is never some unrelated `move`.
//! 3. The nearest of those: in the reference's file, else in the files it sees, else any.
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
//! file is seen. A `TEST_F` is inside its fixture, by whatever name it calls it.
//!
//! A common name is indexed once for all files ([`Pool`]), so that resolving stays linear.
//!
//! Before all this, an out-of-line definition takes the qualified name of what it defines
//! ([`pairings`]).
//!
//! The body of a GoogleTest `TEST_F(Fixture, Name)` is in the class `Fixture`.
//!
//! Every lookup is by the reference's own name, which is what lets
//! [`resolve_changed`](super::resolve_changed) redo only the references of changed names. What
//! a file sees is the exception: see [`visibility_changed`].

mod pair;
mod pool;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::PoisonError;

pub use pair::{Includes, is_c_file, pairings, settle_kinds};
use pair::{Place, class, join, placed};
use pool::is_callable;
pub use pool::{Pool, SharedPool};

use super::{
    CONFIDENCE_GLOB_IMPORT, CONFIDENCE_IMPORT, CONFIDENCE_MODULE, CONFIDENCE_QUALIFIED, CONFIDENCE_SAME_FILE, CONFIDENCE_UNIQUE, Key, MAX_CANDIDATES,
    Resolver, ambiguous,
};
use crate::lang::modules::parent;
use crate::model::{EdgeKind, FileIndex, Import, NodeKind, RawRef};

/// The language family C and C++ are.
pub const FAMILY: &str = "c";

/// What one file sees of the others.
pub struct View<'r, 'a> {
    resolver: &'r Resolver<'a>,
    file: &'r str,
    /// The file and everything it includes, transitively.
    visible: HashSet<&'r str>,
    /// Its `using`s and namespace aliases and those of what it includes, but for the ones in a
    /// block of another file.
    usings: Vec<Using<'r>>,
    /// Which of `usings` are in a block: they hold for some of its lines only.
    blocks: Vec<usize>,
    /// What references already resolved here mean, by all that decides it: many calls of a
    /// common name cost one lookup.
    cache: RefCell<HashMap<Lookup, Vec<(&'a Key<'a>, f32)>>>,
}

/// A `using namespace`, using-declaration or namespace alias, and where it holds.
struct Using<'r> {
    /// The name it declares; [`Import::GLOB`] for `using namespace`.
    local: &'r str,
    /// Whether it is a using-declaration, not an alias.
    declaration: bool,
    module: &'r str,
    place: Place<'r>,
    line: u32,
}

impl Using<'_> {
    fn is_glob(&self) -> bool {
        self.local == Import::GLOB
    }
}

/// A reference's kind, qualifier and name, the scope it is in, whether that is in a class, and
/// the block `using`s that hold where it is.
type Lookup = (&'static str, Option<String>, String, String, bool, Vec<usize>);

/// Where a reference is written, as far as a lookup cares.
struct Site<'s> {
    /// Its scopes, innermost first, ending with the global one.
    scopes: Vec<String>,
    /// The `using`s and aliases that hold there.
    usings: Vec<&'s Using<'s>>,
    in_class: bool,
}

/// The nodes a name may mean, among a [`Pool`]'s.
enum Set<'a> {
    These(Vec<&'a Key<'a>>),
    /// All of them that are [`Which`].
    All(Which),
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
}

impl<'r, 'a> View<'r, 'a> {
    pub fn new(resolver: &'r Resolver<'a>, includes: &'r Includes<'r>, file: &'r str) -> Self {
        let visible = includes.closure(file);
        let mut usings = Vec::new();
        for &seen in &visible {
            for import in resolver.imports.get(seen).into_iter().flatten().map(|i| &i.import) {
                if import.module.starts_with(['"', '<']) {
                    continue;
                }
                let (module, place) = placed(&import.module);
                if seen != file && matches!(place, Place::Block(..)) {
                    continue;
                }
                let declaration = !import.is_glob() && import.symbol.is_some();
                usings.push(Using { local: &import.local, declaration, module, place, line: import.line });
            }
        }
        // The same whichever order the includes were walked in.
        usings.sort_by_key(|u| (u.local, u.module, u.line));
        let blocks = (0..usings.len()).filter(|&i| matches!(usings[i].place, Place::Block(..))).collect();
        View { resolver, file, visible, usings, blocks, cache: RefCell::default() }
    }

    /// The nodes `r`, a reference in this file, most likely means, each with its confidence.
    pub fn targets(&self, r: &RawRef) -> Vec<(&'a Key<'a>, f32)> {
        // A call on a value means the same wherever it is made from.
        let on_value = r.qualifier.as_deref() == Some(".");
        let from = if on_value { "" } else { self.scope(r) };
        let caller = if on_value { None } else { self.resolver.kinds.get(r.from.as_str()) };
        // By its kind, or by a class around it: not by its own name, which a struct may share.
        let member = matches!(caller, Some(NodeKind::Method | NodeKind::Struct | NodeKind::Class | NodeKind::Union));
        let holds = |&i: &usize| {
            let u = &self.usings[i];
            // A test's name has its arguments in it, which may hold a `::` or `#` of their own.
            let in_function = |name: &str| {
                let id = r.from.strip_prefix(r.file.as_str()).unwrap_or(&r.from);
                let id = id.rsplit_once('#').filter(|(_, n)| n.parse::<u32>().is_ok()).map_or(id, |(id, _)| id);
                id.replace(['@', '#'], "").strip_suffix(name).is_some_and(|scope| scope.ends_with("::"))
            };
            let here = matches!(u.place, Place::Block(end, f) if (u.line..=end).contains(&r.line) && (f.is_empty() || in_function(f)));
            here && !on_value
        };
        let blocks: Vec<usize> = self.blocks.iter().copied().filter(holds).collect();
        let lookup = (r.kind.as_str(), r.qualifier.clone(), r.name.clone(), from.to_string(), member, blocks);
        if let Some(found) = self.cache.borrow().get(&lookup) {
            return found.clone();
        }
        let found = self.look_up(r, from, member, &lookup.5);
        self.cache.borrow_mut().insert(lookup, found.clone());
        found
    }

    fn look_up(&self, r: &RawRef, from: &str, member: bool, blocks: &[usize]) -> Vec<(&'a Key<'a>, f32)> {
        let shared = self.pool(r);
        let pool = shared.get().expect("built by `pool`");
        if pool.nodes.is_empty() {
            return Vec::new();
        }
        let mut scopes: Vec<String> = scopes(from).into_iter().map(String::from).collect();
        let usings: Vec<&Using> = (0..self.usings.len())
            .filter(|&i| match self.usings[i].place {
                Place::Scope(scope) => scope.is_empty() || scopes.iter().any(|s| s == scope),
                Place::Block(..) => blocks.contains(&i),
            })
            .map(|i| &self.usings[i])
            .collect();
        if let Some(fixture) = fixture(from) {
            // Between the test and the namespace it is in.
            let outside = scopes.iter().position(|s| !s.contains('(')).unwrap_or(scopes.len());
            let fixtures = self.fixtures(&fixture, &scopes[outside..], &usings);
            scopes.splice(outside..outside, fixtures);
        }
        let in_class = member || scopes.iter().skip(1).any(|scope| !scope.is_empty() && self.is_class(scope));
        let site = Site { scopes, usings, in_class };
        // A call means a type only when nothing callable has the name.
        let types = !(r.kind == EdgeKind::Calls && pool.has_types && self.has_callable(pool));
        let (set, found) = match r.qualifier.as_deref() {
            None => (self.bare(pool, &r.name, &site, types), Found::Name),
            Some("this") => (self.member(pool, &r.name, &site, types), Found::Name),
            Some(".") => (Set::All(Which::Methods), Found::Name),
            Some(path) => self.path(pool, path, &r.name, &site, types),
        };
        self.pick(pool, set, found, types)
    }

    /// The qualified name of what `r` is in: for an out-of-line definition, the name it was
    /// paired to.
    fn scope<'s>(&'s self, r: &'s RawRef) -> &'s str {
        if let Some(paired) = self.resolver.paired.get(&r.from) {
            return paired;
        }
        let inside = r.from.strip_prefix(r.file.as_str()).and_then(|s| s.strip_prefix("::")).unwrap_or_default();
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
            Pool::new(named.iter().copied().filter(|n| fits(r.kind, n.kind) && !n.marks.constructor).collect())
        });
        slot
    }

    fn has_callable(&self, pool: &Pool) -> bool {
        let internal = &pool.internal_callables;
        pool.callable
            || if internal.len() < self.visible.len() {
                internal.iter().any(|f| self.visible.contains(f))
            } else {
                self.visible.iter().any(|f| internal.contains(f))
            }
    }

    /// Whether this file can name `n`: not a `static` of a file it doesn't see, nor a type when
    /// only callables are meant.
    fn usable(&self, n: &Key, types: bool) -> bool {
        (!n.marks.internal || self.visible.contains(n.file)) && (types || is_callable(n.kind))
    }

    /// The candidates with one of the qualified names `names`.
    fn named(&self, pool: &Pool<'a>, names: &[String], types: bool) -> Vec<&'a Key<'a>> {
        let names: BTreeSet<&String> = names.iter().collect();
        let found = names.into_iter().flat_map(|name| pool.qualified(name).iter().copied());
        found.filter(|n| self.usable(n, types)).collect()
    }

    fn is_class(&self, qual_name: &str) -> bool {
        let named = self.resolver.by_qual_name.get(Some(FAMILY), qual_name);
        named.iter().any(|n| matches!(n.kind, NodeKind::Struct | NodeKind::Class | NodeKind::Union))
    }

    /// The candidates `name` means in the innermost enclosing scope that has any.
    fn in_scopes(&self, pool: &Pool<'a>, name: &str, site: &Site, types: bool) -> Vec<&'a Key<'a>> {
        let inside = site.scopes.iter().filter(|scope| !scope.is_empty());
        inside.map(|scope| self.named(pool, &[join(scope, name)], types)).find(|found| !found.is_empty()).unwrap_or_default()
    }

    /// Step 2 for `this->name`.
    fn member(&self, pool: &Pool<'a>, name: &str, site: &Site, types: bool) -> Set<'a> {
        let inner = self.in_scopes(pool, name, site, types);
        if inner.is_empty() { Set::All(Which::Methods) } else { Set::These(inner) }
    }

    /// The namespaces `using namespace` opens at `site`, and those named inside one of them.
    fn namespaces(&self, site: &Site) -> BTreeSet<String> {
        let used: Vec<&str> = site.usings.iter().filter(|u| u.is_glob()).map(|u| u.module.trim_start_matches("::")).collect();
        let mut all: BTreeSet<String> = used.iter().map(|n| n.to_string()).collect();
        all.extend(used.iter().flat_map(|outer| used.iter().filter(move |n| *n != outer).map(|n| join(outer, n))));
        all
    }

    /// Step 2 for a bare name.
    fn bare(&self, pool: &Pool<'a>, name: &str, site: &Site, types: bool) -> Set<'a> {
        // Scope by scope, inside out. A using-declaration says what the name is from its scope
        // on: if that isn't indexed, nothing else is meant.
        let declared = |holds: &dyn Fn(Place) -> bool| -> Vec<String> {
            let here = site.usings.iter().filter(|u| u.declaration && u.local == name && holds(u.place));
            here.map(|u| join(self.unalias(u.module, site).trim_start_matches("::"), name)).collect()
        };
        let block = declared(&|p| matches!(p, Place::Block(..)));
        if !block.is_empty() {
            return Set::These(self.used(pool, &block, site, types));
        }
        for scope in &site.scopes {
            if !scope.is_empty() {
                let found = self.named(pool, &[join(scope, name)], types);
                if !found.is_empty() {
                    return Set::These(found);
                }
            }
            let here = declared(&|p| matches!(p, Place::Scope(s) if s == scope));
            if !here.is_empty() {
                return Set::These(self.used(pool, &here, site, types));
            }
        }

        let mut global = vec![name.to_string()];
        for namespace in self.namespaces(site) {
            global.extend(under(&site.scopes, &join(&namespace, name)));
        }
        let global = self.named(pool, &global, types);
        if !global.is_empty() {
            return Set::These(global);
        }

        // An inherited method is called bare only from inside a class.
        Set::All(if site.in_class { Which::Any } else { Which::NotMethods })
    }

    /// What using-declarations of `declared` names mean.
    fn used(&self, pool: &Pool<'a>, declared: &[String], site: &Site, types: bool) -> Vec<&'a Key<'a>> {
        let mut names: Vec<String> = declared.iter().flat_map(|d| under(&site.scopes, d)).collect();
        names.extend(self.namespaces(site).iter().flat_map(|n| declared.iter().map(|d| join(n, d))));
        let found = self.named(pool, &names, types);
        if !found.is_empty() {
            return found;
        }
        let ends = declared.iter().flat_map(|d| pool.ending(d).iter().copied());
        ends.filter(|n| self.usable(n, types)).collect()
    }

    /// Step 2 for a path `path::name`.
    fn path(&self, pool: &Pool<'a>, path: &str, name: &str, site: &Site, types: bool) -> (Set<'a>, Found) {
        let path = self.unalias(path, site);
        if let Some(absolute) = path.strip_prefix("::") {
            return (Set::These(self.named(pool, &[join(absolute, name)], types)), Found::Path);
        }
        let target = join(&path, name);
        for scope in site.scopes.iter().filter(|s| !s.is_empty()) {
            let found = self.named(pool, &[join(scope, &target)], types);
            if !found.is_empty() {
                return (Set::These(found), Found::Path);
            }
        }
        let mut global: Vec<String> = self.namespaces(site).iter().map(|n| join(n, &target)).collect();
        global.push(target.clone());
        let found = self.named(pool, &global, types);
        if !found.is_empty() {
            return (Set::These(found), Found::Path);
        }
        let ends = pool.ending(&target).iter().copied().filter(|n| self.usable(n, types));
        (Set::These(ends.collect()), Found::Suffix)
    }

    /// `path` with a leading namespace alias replaced by its namespace.
    fn unalias(&self, path: &str, site: &Site) -> String {
        let (root, relative) = match path.strip_prefix("::") {
            Some(relative) => ("::", relative),
            None => ("", path),
        };
        let (first, rest) = match relative.split_once("::") {
            Some((first, rest)) => (first, Some(rest)),
            None => (relative, None),
        };
        let Some(alias) = site.usings.iter().find(|u| !u.declaration && !u.is_glob() && u.local == first) else {
            return path.to_string();
        };
        let namespace = if root.is_empty() { alias.module.to_string() } else { format!("::{}", alias.module.trim_start_matches("::")) };
        match rest {
            Some(rest) => join(&namespace, rest),
            None => namespace,
        }
    }

    /// The classes a `TEST_F` of `fixture` is in: the fixture, or what it is another name for.
    /// `outer` are the scopes around the test.
    fn fixtures(&self, fixture: &str, outer: &[String], usings: &[&Using]) -> Vec<String> {
        let opened: Vec<&str> = usings.iter().filter(|u| u.is_glob()).map(|u| u.module.trim_start_matches("::")).collect();
        let types = |name: &str, scopes: &[String]| -> Vec<&'a Key<'a>> {
            let names = scopes.iter().map(|s| join(s, name)).chain(opened.iter().map(|n| join(n, name)));
            let mut found = names.map(|n| {
                let named = self.resolver.by_qual_name.get(Some(FAMILY), &n);
                named.iter().copied().filter(|n| n.kind.is_type()).collect::<Vec<_>>()
            });
            found.find(|f| !f.is_empty()).unwrap_or_default()
        };
        let mut queue = types(fixture, outer);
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
            let around: Vec<String> = scopes(node.qual_name).into_iter().skip(1).map(String::from).collect();
            for r in self.resolver.aliased.get(node.id).into_iter().flatten() {
                let path = r.qualifier.as_deref().unwrap_or_default().trim_start_matches("::");
                queue.extend(types(&join(path, &r.name), &around));
            }
        }
        if classes.is_empty() {
            // A fixture that isn't indexed still says whose members its tests name.
            classes = outer.iter().map(|s| join(s, fixture)).take(1).collect();
        }
        classes.sort();
        classes.dedup();
        classes
    }

    /// Steps 3 and 4: the edges to the nearest of `set`, declarations replaced by definitions.
    fn pick(&self, pool: &Pool<'a>, set: Set<'a>, found: Found, types: bool) -> Vec<(&'a Key<'a>, f32)> {
        // A macro that only wraps a function declared under the same name is not a target.
        let wrapper = |n: &Key, among: &[&Key]| {
            n.kind == NodeKind::Macro && among.iter().any(|f| f.kind == NodeKind::Function && f.marks.declaration && f.qual_name == n.qual_name)
        };
        let is_target = |n: &&'a Key<'a>| match &set {
            Set::These(set) => !wrapper(n, set),
            Set::All(which) => which.has(n.kind) && self.usable(n, types) && !wrapper(n, pool.qualified(n.qual_name)),
        };
        let pick = |wanted: &dyn Fn(&Key) -> bool| -> Vec<&'a Key<'a>> {
            match &set {
                Set::These(set) => {
                    self.resolver.count(set.len());
                    set.iter().copied().filter(|n| wanted(n) && is_target(n)).collect()
                }
                // From the file's side, or the name's, whichever is smaller.
                Set::All(_) => {
                    let files: Vec<&str> = if pool.by_file.len() < self.visible.len() {
                        pool.by_file.keys().copied().collect()
                    } else {
                        self.visible.iter().copied().collect()
                    };
                    let nodes = files.iter().filter_map(|f| pool.by_file.get(f)).flatten().copied().inspect(|_| self.resolver.count(1));
                    nodes.filter(|n| wanted(n) && is_target(n)).collect()
                }
            }
        };
        let own: Vec<_> = match &set {
            Set::These(_) => pick(&|n| n.file == self.file),
            Set::All(_) => pool.by_file.get(self.file).into_iter().flatten().copied().filter(is_target).collect(),
        };
        let (taken, near, bare_confidence) = if !own.is_empty() {
            (own, true, CONFIDENCE_SAME_FILE)
        } else {
            let seen = pick(&|n| self.visible.contains(n.file));
            if seen.is_empty() { (Vec::new(), false, CONFIDENCE_UNIQUE) } else { (seen, true, CONFIDENCE_GLOB_IMPORT) }
        };
        self.resolver.count(taken.len());
        let confidence = match found {
            Found::Name => bare_confidence,
            Found::Path if near => CONFIDENCE_IMPORT,
            Found::Path => CONFIDENCE_QUALIFIED,
            Found::Suffix => CONFIDENCE_MODULE,
        };

        let group = |qual_name: &str| -> Vec<&'a Key<'a>> {
            let among = match &set {
                Set::These(set) => set.iter().copied().filter(|n| n.qual_name == qual_name).collect::<Vec<_>>(),
                Set::All(_) => pool.qualified(qual_name).to_vec(),
            };
            self.resolver.count(among.len());
            among.into_iter().filter(is_target).collect()
        };
        let targets = if !taken.is_empty() {
            self.stand_for(&taken, &group)
        } else {
            match &set {
                Set::These(set) => self.stand_for(&set.iter().copied().filter(is_target).collect::<Vec<_>>(), &group),
                // Worked out once for all the files that see none of them.
                Set::All(which) => {
                    let far = &pool.far[*which as usize * 2 + usize::from(types)];
                    // Built once, whichever threads ask first.
                    let targets = far.get_or_init(|| {
                        self.resolver.count(pool.nodes.len());
                        let all: Vec<_> = pool.nodes.iter().copied().filter(is_target).collect();
                        let mut targets = self.stand_for(&all, &group);
                        targets.sort_by(|a, b| a.id.cmp(b.id));
                        // Unless there is one, how many there are beyond the cap doesn't matter.
                        targets.truncate(MAX_CANDIDATES);
                        targets
                    });
                    targets.clone()
                }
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

/// `ns::Fixture` for something in GoogleTest's `ns::TEST_F(Fixture, Name)`, whose body is that of a
/// method of a class derived from the fixture. A plain `TEST` has none.
fn fixture(name: &str) -> Option<String> {
    let (before, arguments) = name.split_once('(')?;
    let (scope, test) = before.rsplit_once("::").unwrap_or(("", before));
    if !test.ends_with("TEST_F") && !test.ends_with("TEST_P") && test != "TYPED_TEST" {
        return None;
    }
    Some(join(scope, arguments.split([',', ')']).next()?.trim()))
}

/// A qualified name and those of the scopes around it, innermost first, ending with the global one.
fn scopes(mut scope: &str) -> Vec<&str> {
    let mut scopes = Vec::new();
    while !scope.is_empty() {
        scopes.push(scope);
        scope = scope.rsplit_once("::").map_or("", |(outer, _)| outer);
    }
    scopes.push("");
    scopes
}

/// `name` as written and under each scope.
fn under<S: AsRef<str>>(scopes: &[S], name: &str) -> Vec<String> {
    scopes.iter().map(|scope| join(scope.as_ref(), name)).collect()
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

/// What `refs` say `files` import, as (file, name, qualifier).
fn imports_of<'r>(refs: impl Iterator<Item = &'r RawRef>, files: &HashSet<&str>) -> HashSet<(&'r str, &'r str, Option<&'r str>)> {
    refs.filter(|r| r.kind == EdgeKind::Imports && files.contains(r.file.as_str()) && !pair::in_block(r))
        .map(|r| (r.file.as_str(), r.name.as_str(), r.qualifier.as_deref()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{CONFIDENCE_AMBIGUOUS, Changes, resolve, resolve_changed};
    use super::*;
    use crate::lang::Languages;
    use crate::model::{Edge, Marks, Node, NodeKey, Span, node_id};
    use NodeKind::{Class, Function, Method, Struct};

    const HALF: f32 = CONFIDENCE_AMBIGUOUS / 2.0;

    /// An index as the resolver sees it.
    #[derive(Clone, Default)]
    struct Repo {
        nodes: Vec<Node>,
        refs: Vec<RawRef>,
    }

    impl Repo {
        fn add(mut self, file: &str, qual_name: &str, kind: NodeKind, marks: Marks) -> Repo {
            let n = self.nodes.iter().filter(|n| n.file == file && n.qual_name == qual_name).count();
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
        resolver.work.load(std::sync::atomic::Ordering::Relaxed)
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
}
