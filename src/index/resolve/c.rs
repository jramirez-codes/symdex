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
//! Before all this, an out-of-line definition takes the qualified name of what it defines
//! ([`pairings`]).
//!
//! The body of a GoogleTest `TEST_F(Fixture, Name)` is in the class `Fixture`.
//!
//! Every lookup is by the reference's own name, which is what lets
//! [`resolve_changed`](super::resolve_changed) redo only the references of changed names. What
//! a file sees is the exception: see [`visibility_changed`].

mod pair;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

pub use pair::{Includes, is_c_file, pairings, settle_kinds};
use pair::{class, join};

use super::{
    CONFIDENCE_GLOB_IMPORT, CONFIDENCE_IMPORT, CONFIDENCE_MODULE, CONFIDENCE_QUALIFIED, CONFIDENCE_SAME_FILE, CONFIDENCE_UNIQUE, Key, Resolver,
    ambiguous,
};
use crate::lang::modules::parent;
use crate::model::{EdgeKind, FileIndex, NodeKind, RawRef};

/// The language family C and C++ are.
pub const FAMILY: &str = "c";

/// What one file sees of the others.
pub struct View<'r, 'a> {
    resolver: &'r Resolver<'a>,
    file: &'r str,
    /// The file and everything it includes, transitively.
    visible: HashSet<&'r str>,
    /// The namespaces of `using namespace`.
    namespaces: BTreeSet<&'r str>,
    /// Using-declarations, as (name, the scope it is from).
    usings: BTreeSet<(&'r str, &'r str)>,
    /// Namespace aliases, as (alias, namespace).
    aliases: BTreeSet<(&'r str, &'r str)>,
    /// What references already resolved here mean, by all that decides it: many calls of a
    /// common name cost one lookup.
    cache: RefCell<HashMap<Lookup, Vec<(&'a Key<'a>, f32)>>>,
}

/// A reference's kind, qualifier and name, and the scope it is in.
type Lookup = (&'static str, Option<String>, String, String);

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
        let mut view = View {
            resolver,
            file,
            visible: includes.closure(file),
            namespaces: BTreeSet::new(),
            usings: BTreeSet::new(),
            aliases: BTreeSet::new(),
            cache: RefCell::default(),
        };
        for seen in &view.visible {
            for import in resolver.imports.get(seen).into_iter().flatten().map(|i| &i.import) {
                if import.module.starts_with(['"', '<']) {
                    continue;
                }
                if import.is_glob() {
                    view.namespaces.insert(&import.module);
                } else if import.symbol.is_some() {
                    view.usings.insert((&import.local, &import.module));
                } else {
                    view.aliases.insert((&import.local, &import.module));
                }
            }
        }
        view
    }

    /// The nodes `r`, a reference in this file, most likely means, each with its confidence.
    pub fn targets(&self, r: &RawRef) -> Vec<(&'a Key<'a>, f32)> {
        // A call on a value means the same wherever it is made from.
        let from = if r.qualifier.as_deref() == Some(".") { "" } else { self.scope(r) };
        let lookup = (r.kind.as_str(), r.qualifier.clone(), r.name.clone(), from.to_string());
        if let Some(found) = self.cache.borrow().get(&lookup) {
            return found.clone();
        }
        let candidates = self.candidates(r);
        let found = if candidates.is_empty() {
            Vec::new()
        } else {
            let fixture = fixture(from);
            let mut scopes = scopes(from);
            if let Some(fixture) = &fixture {
                // Between the test and the namespace it is in.
                let outside = scopes.iter().position(|s| !s.contains('(')).unwrap_or(scopes.len());
                scopes.insert(outside, fixture);
            }
            let (set, found) = match r.qualifier.as_deref() {
                None => (self.bare(&candidates, &r.name, &scopes), Found::Name),
                Some("this") => (member(&candidates, &r.name, &scopes), Found::Name),
                Some(".") => (methods(&candidates), Found::Name),
                Some(path) => self.path(&candidates, path, &r.name, &scopes),
            };
            self.pick(&set, found)
        };
        self.cache.borrow_mut().insert(lookup, found.clone());
        found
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

    /// Step 1: the nodes of `r`'s name that it may mean at all.
    fn candidates(&self, r: &RawRef) -> Vec<&'a Key<'a>> {
        let mut found: Vec<&'a Key<'a>> = self
            .resolver
            .by_name
            .get(Some(FAMILY), &r.name)
            .iter()
            .copied()
            .filter(|n| fits(r.kind, n.kind) && !n.marks.constructor && (!n.marks.internal || self.visible.contains(n.file)))
            .collect();
        if r.kind == EdgeKind::Calls && found.iter().any(|n| is_callable(n.kind)) {
            found.retain(|n| is_callable(n.kind));
        }
        found
    }

    /// Step 2 for a bare name.
    fn bare(&self, candidates: &[&'a Key<'a>], name: &str, scopes: &[&str]) -> Vec<&'a Key<'a>> {
        let inner = in_scopes(candidates, name, scopes);
        if !inner.is_empty() {
            return inner;
        }

        // A using-declaration says what the name is: if that isn't indexed, nothing else is meant.
        let declared: Vec<String> = self
            .usings
            .iter()
            .filter(|(local, _)| *local == name)
            .map(|(_, module)| join(self.unalias(module).trim_start_matches("::"), name))
            .collect();
        if !declared.is_empty() {
            let mut names: Vec<String> = declared.iter().flat_map(|d| under(scopes, d)).collect();
            names.extend(self.namespaces.iter().flat_map(|n| declared.iter().map(|d| join(n.trim_start_matches("::"), d))));
            let found = named(candidates, &names);
            if !found.is_empty() {
                return found;
            }
            let ends = |n: &Key| declared.iter().any(|d| n.qual_name.strip_suffix(d.as_str()).is_some_and(|outer| outer.ends_with("::")));
            return candidates.iter().copied().filter(|n| ends(n)).collect();
        }

        let mut global = vec![name.to_string()];
        for namespace in &self.namespaces {
            global.extend(under(scopes, &join(namespace.trim_start_matches("::"), name)));
        }
        let global = named(candidates, &global);
        if !global.is_empty() {
            return global;
        }

        // An inherited method is called bare only from inside a class.
        let is_class = |scope: &str| {
            let named = self.resolver.by_qual_name.get(Some(FAMILY), scope);
            named.iter().any(|n| matches!(n.kind, NodeKind::Struct | NodeKind::Class | NodeKind::Union))
        };
        let in_class = scopes.iter().any(|scope| !scope.is_empty() && is_class(scope));
        candidates.iter().copied().filter(|n| in_class || n.kind != NodeKind::Method).collect()
    }

    /// Step 2 for a path `path::name`.
    fn path(&self, candidates: &[&'a Key<'a>], path: &str, name: &str, scopes: &[&str]) -> (Vec<&'a Key<'a>>, Found) {
        let path = self.unalias(path);
        if let Some(absolute) = path.strip_prefix("::") {
            return (named(candidates, &[join(absolute, name)]), Found::Path);
        }
        let target = join(&path, name);
        for scope in scopes.iter().filter(|s| !s.is_empty()) {
            let found = named(candidates, &[join(scope, &target)]);
            if !found.is_empty() {
                return (found, Found::Path);
            }
        }
        let mut global: Vec<String> = self.namespaces.iter().map(|n| join(n.trim_start_matches("::"), &target)).collect();
        global.push(target.clone());
        let found = named(candidates, &global);
        if !found.is_empty() {
            return (found, Found::Path);
        }
        let suffix = format!("::{target}");
        (candidates.iter().copied().filter(|n| n.qual_name.ends_with(&suffix)).collect(), Found::Suffix)
    }

    /// `path` with a leading namespace alias replaced by its namespace.
    fn unalias(&self, path: &str) -> String {
        let (root, relative) = match path.strip_prefix("::") {
            Some(relative) => ("::", relative),
            None => ("", path),
        };
        let (first, rest) = match relative.split_once("::") {
            Some((first, rest)) => (first, Some(rest)),
            None => (relative, None),
        };
        let Some(&(_, namespace)) = self.aliases.iter().find(|(alias, _)| *alias == first) else {
            return path.to_string();
        };
        let namespace = if root.is_empty() { namespace.to_string() } else { format!("::{}", namespace.trim_start_matches("::")) };
        match rest {
            Some(rest) => join(&namespace, rest),
            None => namespace,
        }
    }

    /// Steps 3 and 4: the edges to the nearest of `set`, declarations replaced by definitions.
    fn pick(&self, set: &[&'a Key<'a>], found: Found) -> Vec<(&'a Key<'a>, f32)> {
        let set = &without_wrappers(set);
        let own: Vec<_> = set.iter().copied().filter(|n| n.file == self.file).collect();
        let (taken, near, bare_confidence) = if !own.is_empty() {
            (own, true, CONFIDENCE_SAME_FILE)
        } else {
            let seen: Vec<_> = set.iter().copied().filter(|n| self.visible.contains(n.file)).collect();
            if seen.is_empty() { (set.to_vec(), false, CONFIDENCE_UNIQUE) } else { (seen, true, CONFIDENCE_GLOB_IMPORT) }
        };
        let confidence = match found {
            Found::Name => bare_confidence,
            Found::Path if near => CONFIDENCE_IMPORT,
            Found::Path => CONFIDENCE_QUALIFIED,
            Found::Suffix => CONFIDENCE_MODULE,
        };

        // Grouped once: with a common name there are as many entities as nodes.
        let all = by_entity(set);
        let targets: Vec<_> = by_entity(&taken).into_iter().flat_map(|(of, taken)| self.definitions(&taken, &all[&of])).collect();
        match targets.as_slice() {
            [] => Vec::new(),
            [only] => vec![(only, confidence)],
            _ => ambiguous(targets),
        }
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

fn is_callable(kind: NodeKind) -> bool {
    matches!(kind, NodeKind::Function | NodeKind::Method | NodeKind::Macro)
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
fn under(scopes: &[&str], name: &str) -> Vec<String> {
    scopes.iter().map(|scope| join(scope, name)).collect()
}

/// The candidates with one of the qualified names `names`.
fn named<'a>(candidates: &[&'a Key<'a>], names: &[String]) -> Vec<&'a Key<'a>> {
    candidates.iter().copied().filter(|n| names.iter().any(|name| name == n.qual_name)).collect()
}

/// The candidates `name` means in the innermost enclosing scope that has any.
fn in_scopes<'a>(candidates: &[&'a Key<'a>], name: &str, scopes: &[&str]) -> Vec<&'a Key<'a>> {
    scopes
        .iter()
        .filter(|scope| !scope.is_empty())
        .map(|scope| named(candidates, &[join(scope, name)]))
        .find(|found| !found.is_empty())
        .unwrap_or_default()
}

fn methods<'a>(candidates: &[&'a Key<'a>]) -> Vec<&'a Key<'a>> {
    candidates.iter().copied().filter(|n| n.kind == NodeKind::Method).collect()
}

/// Step 2 for `this->name`.
fn member<'a>(candidates: &[&'a Key<'a>], name: &str, scopes: &[&str]) -> Vec<&'a Key<'a>> {
    let inner = in_scopes(candidates, name, scopes);
    if inner.is_empty() { methods(candidates) } else { inner }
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

/// `set` without the macros that only wrap a function declared under the same name.
fn without_wrappers<'a>(set: &[&'a Key<'a>]) -> Vec<&'a Key<'a>> {
    let declared: HashSet<&str> = set.iter().filter(|f| f.kind == NodeKind::Function && f.marks.declaration).map(|f| f.qual_name).collect();
    set.iter().copied().filter(|n| n.kind != NodeKind::Macro || !declared.contains(n.qual_name)).collect()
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
    refs.filter(|r| r.kind == EdgeKind::Imports && files.contains(r.file.as_str()))
        .map(|r| (r.file.as_str(), r.name.as_str(), r.qualifier.as_deref()))
        .collect()
}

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

    #[test]
    fn a_common_method_name_resolves_in_reasonable_time() {
        let mut repo = repo();
        for i in 0..2000 {
            let (header, class) = (format!("c{i}.h"), format!("C{i}::get"));
            repo = repo.decl(&header, &class, Method).def(&format!("c{i}.cpp"), &class, Method).include("main.cpp", &header);
        }
        for i in 0..1000 {
            repo = repo.call("main.cpp", &format!("f{i}"), "get", Some("."));
        }
        // Quadratic in the classes for every call, this took minutes.
        assert_eq!(repo.full().len(), 1000 * 5);
    }
}
