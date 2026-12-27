//! Which files a C or C++ file includes, and which declaration an out-of-line definition is of.
//!
//! `void Foo::bar() {}` under `using namespace ns` defines `ns::Foo::bar`, though its node is
//! named `Foo::bar`. [`pairings`] works out that longer name, from the enclosing
//! namespaces and the `using`s, aliases and declarations the file sees. The resolver
//! and name lookups both use it; node names and ids stay as they are.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::OnceLock;

use rayon::prelude::*;

use super::super::Key;
use super::reach::Opened;
use super::spaces::{Names, Namespaces, Start, Usings, Written, before, last_segment, scopes};
use crate::lang::{Language, c, modules::FileSet};
use crate::model::{EdgeKind, Import, Marks, Node, NodeKind, RawRef};

/// Whether `path` is a C or C++ file, by its extension.
pub fn is_c_file(path: &str) -> bool {
    let extension = Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or_default();
    c::C.extensions().contains(&extension) || c::CPP.extensions().contains(&extension)
}

/// Whether `path` is a source file, by its extension: not a header.
pub fn is_source_file(path: &str) -> bool {
    let extension = Path::new(path).extension();
    extension.is_some_and(|e| ["c", "cc", "cpp", "cxx", "c++"].iter().any(|s| e.eq_ignore_ascii_case(s)))
}

/// The files each file includes directly, worked out once.
pub struct Includes<'a> {
    direct: HashMap<&'a str, Vec<&'a str>>,
    /// The files that include each directly.
    includers: HashMap<&'a str, Vec<&'a str>>,
    /// Where in its list each file includes a source file, itself or through a header; few do.
    sources: HashMap<&'a str, Vec<usize>>,
}

impl<'a> Includes<'a> {
    /// From every file's `imports`. An include is followed only into a C or C++ file, and only
    /// into one of `known`: the others have nothing to see. `files` is every indexed file, so
    /// that a header with no symbols still wins over one of its name further away.
    pub fn new(imports: impl Iterator<Item = (&'a str, &'a Import)>, known: &HashSet<&'a str>, files: &FileSet) -> Self {
        let mut direct: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
        for (from, import) in imports.filter(|(from, i)| i.module.starts_with(['"', '<']) && is_c_file(from)) {
            let found = c::CPP.module_files(from, &import.module, files);
            direct.entry(from).or_default().extend(found.iter().filter(|f| is_c_file(f)).filter_map(|f| known.get(f.as_str()).copied()));
        }
        let mut includers: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
        for (&from, included) in &direct {
            for &file in included {
                includers.entry(file).or_default().push(from);
            }
        }
        // Everything that leads to a source file.
        let mut leading: HashSet<&'a str> = HashSet::new();
        let mut queue: Vec<&'a str> = includers.keys().copied().filter(|f| is_source_file(f)).collect();
        while let Some(file) = queue.pop() {
            if leading.insert(file) {
                queue.extend(includers.get(file).into_iter().flatten());
            }
        }
        let positions = |included: &Vec<&'a str>| (0..included.len()).filter(|&i| leading.contains(included[i])).collect();
        let sources = leading.iter().filter_map(|&f| Some((f, positions(direct.get(f)?)))).collect();
        Includes { direct, includers, sources }
    }

    /// What a file that includes `file` has included before it with source files, which is how
    /// several are compiled as one: `file` sees all that is in there. Only files that are a `unit`
    /// count.
    pub fn before<'s>(&'s self, file: &'s str, unit: impl Fn(&str) -> bool) -> HashSet<&'s str> {
        let mut before = HashSet::new();
        if self.sources.is_empty() {
            return before;
        }
        let mut seen = HashSet::from([file]);
        let mut queue = vec![file];
        while let Some(included) = queue.pop() {
            for &from in self.includers.get(included).into_iter().flatten() {
                if let Some(sources) = self.sources.get(from).filter(|_| unit(from)) {
                    let direct = &self.direct[from];
                    let at = direct.iter().rposition(|&f| f == included).unwrap_or_default();
                    let mut first: Vec<&str> = sources.iter().filter(|&&i| i < at).map(|&i| direct[i]).collect();
                    while let Some(file) = first.pop() {
                        if before.insert(file) {
                            first.extend(self.direct.get(file).into_iter().flatten());
                        }
                    }
                }
                if seen.insert(from) {
                    queue.push(from);
                }
            }
        }
        before.remove(file);
        before
    }

    /// `file` and everything it includes, transitively.
    pub fn closure<'s>(&'s self, file: &'s str) -> HashSet<&'s str> {
        walk(&self.direct, file)
    }

    /// `file` and everything that includes it, transitively.
    pub fn includers<'s>(&'s self, file: &'s str) -> HashSet<&'s str> {
        walk(&self.includers, file)
    }
}

/// `file` and all that `next` leads to from it.
fn walk<'s>(next: &'s HashMap<&'s str, Vec<&'s str>>, file: &'s str) -> HashSet<&'s str> {
    let mut seen = HashSet::from([file]);
    let mut queue = vec![file];
    while let Some(current) = queue.pop() {
        for &file in next.get(current).into_iter().flatten() {
            if seen.insert(file) {
                queue.push(file);
            }
        }
    }
    seen
}

/// Where a `using` or namespace alias holds. The extractor writes it after the module, so that
/// an import's record keeps its shape: `std@ns::Foo` inside a namespace or class, `std@#12` in a
/// block that ends on line 12, `std@f#12` when all of the function `f` around it is on that line
/// (`f` without any `@` or `#`, which the arguments of a `TEST("#1")` may have).
#[derive(Clone, Copy)]
pub enum Place<'a> {
    /// In the namespace or class of this qualified name, and all inside it; `""`, the whole file.
    Scope(&'a str),
    /// From its line to this one; in the function of this name only, unless that is `""`.
    Block(u32, &'a str),
}

/// An import's module, without where it holds.
pub fn placed(module: &str) -> (&str, Place<'_>) {
    let Some((module, place)) = module.rsplit_once('@') else { return (module, Place::Scope("")) };
    match place.rsplit_once('#').and_then(|(function, line)| Some((function, line.parse().ok()?))) {
        Some((function, end)) => (module, Place::Block(end, function)),
        None => (module, Place::Scope(place)),
    }
}

/// Whether `r` is an import that holds in a block only.
pub fn in_block(r: &RawRef) -> bool {
    r.qualifier.as_deref().is_some_and(|q| !q.starts_with(['"', '<']) && matches!(placed(q).1, Place::Block(..)))
}

/// The scope and the namespace of a `using namespace` that holds in all of the scope, as an inline
/// namespace does in the one around it.
pub fn opening(r: &RawRef) -> Option<(&str, &str)> {
    let module = r.qualifier.as_deref().filter(|q| r.kind == EdgeKind::Imports && r.name == Import::GLOB && !q.starts_with(['"', '<']))?;
    match placed(module) {
        (module, Place::Scope(scope)) if is_c_file(&r.file) => Some((scope, module)),
        _ => None,
    }
}

/// `name` inside `scope`.
pub fn join(scope: &str, name: &str) -> String {
    if scope.is_empty() { name.to_string() } else { format!("{scope}::{name}") }
}

/// The scope part of a node's qualified name.
fn scope_of<'a>(key: &Key<'a>) -> &'a str {
    key.qual_name.strip_suffix(key.name).unwrap_or_default().trim_end_matches("::")
}

/// Whether a node is a function (0), a type (1) or a value (2).
pub fn class(kind: NodeKind) -> u8 {
    match kind {
        NodeKind::Function | NodeKind::Method | NodeKind::Macro => 0,
        kind if kind.is_type() => 1,
        _ => 2,
    }
}

/// Tell the functions of a namespace from the methods of a class among the C++ functions written
/// with a scope: whether `ns` in `void ns::f() {}` is a namespace, often only another file says.
/// It depends on all of `nodes` and `refs` and nothing else, so an incremental index gives what a
/// full one does.
pub fn settle_kinds(nodes: &mut [Node], refs: &[RawRef]) {
    let written: HashSet<&str> =
        refs.iter().filter(|r| is_c_file(&r.file) && Marks::from_raw_ref(r).is_some_and(|m| m.written > 0)).map(|r| r.from.as_str()).collect();
    if written.is_empty() {
        return;
    }
    // Namespaces and classes, by bare name; and what each file calls a namespace itself.
    let mut namespaces: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut classes: HashMap<&str, HashSet<&str>> = HashMap::new();
    for n in nodes.iter().filter(|n| is_c_file(&n.file)) {
        let of = match n.kind {
            NodeKind::Module => &mut namespaces,
            NodeKind::Struct | NodeKind::Class | NodeKind::Union => &mut classes,
            _ => continue,
        };
        of.entry(&n.name).or_default().insert(&n.qual_name);
    }
    let own: HashSet<(&str, String)> = refs
        .iter()
        .filter(|r| is_c_file(&r.file))
        .filter_map(|r| Some((r.file.as_str(), Import::from_raw_ref(r)?)))
        .filter(|(_, i)| i.symbol.is_none() && !i.module.starts_with(['"', '<']) && !i.module.starts_with("typename "))
        .map(|(file, i)| (file, if i.is_glob() { i.module } else { i.local }))
        .collect();

    // Outer namespaces may be left out of what is written.
    let has = |among: &HashMap<&str, HashSet<&str>>, scope: &str| {
        let last = scope.rsplit("::").next().unwrap_or(scope);
        among
            .get(last)
            .is_some_and(|quals| quals.contains(scope) || quals.iter().any(|q| q.strip_suffix(scope).is_some_and(|outer| outer.ends_with("::"))))
    };
    let kinds: Vec<(usize, NodeKind)> = nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| matches!(n.kind, NodeKind::Function | NodeKind::Method) && written.contains(n.id.as_str()))
        .filter_map(|(i, n)| {
            let scope = n.qual_name.strip_suffix(n.name.as_str())?.trim_matches(':');
            let on_namespace = !has(&classes, scope) && (has(&namespaces, scope) || own.contains(&(n.file.as_str(), scope.to_string())));
            Some((i, if on_namespace { NodeKind::Function } else { NodeKind::Method }))
        })
        .collect();
    for (i, kind) in kinds {
        nodes[i].kind = kind;
    }
}

/// What the definitions of a file can be paired through.
struct Scope<'k, 'a> {
    by_qual: &'k HashMap<&'a str, Vec<&'k Key<'a>>>,
    /// The qualified names by their last segment and by their last two, worked out when asked.
    by_name: &'k OnceLock<HashMap<&'a str, Vec<&'a str>>>,
    /// The files it sees.
    seen: Rc<HashSet<&'k str>>,
    usings: Usings<'k>,
    written: &'k Written<'k>,
    /// What [`Written::apart`] gives.
    apart: &'k HashMap<&'k str, HashSet<&'k str>>,
}

impl<'k> Scope<'k, '_> {
    /// Whether the files seen declare the `qual_name` that `definition` could define: a
    /// declaration of it, or for what has none of its own (a static member, a nested type) the
    /// class it is in.
    fn declares(&self, definition: &Key, qual_name: &str) -> bool {
        let sees = |name: &str, what: &dyn Fn(&Key) -> bool| {
            self.by_qual.get(name).into_iter().flatten().any(|n| n.id != definition.id && self.seen.contains(n.file) && what(n))
        };
        if sees(qual_name, &|n| n.marks.declaration && class(n.kind) == class(definition.kind)) {
            return true;
        }
        let member_of = qual_name.strip_suffix(definition.name).unwrap_or_default().trim_end_matches("::");
        class(definition.kind) != 0 && sees(member_of, &|n| matches!(n.kind, NodeKind::Struct | NodeKind::Class | NodeKind::Union))
    }

    /// The namespaces seen that `namespace scope` in `file` opens again, where it leaves out an
    /// inline one: none if there is one of that very name.
    fn reopened(&self, scope: &str, file: &str) -> Vec<&'k str> {
        let is_apart = self.apart.get(scope).is_some_and(|files| files.iter().any(|&f| f != file && self.seen.contains(f)));
        let may = if is_apart { &[] } else { self.written.short(scope) };
        may.iter().copied().filter(|n| self.usings.seen(n)).collect()
    }

    /// The qualified name `definition` defines, if a declaration says it is one other than
    /// could be told from its file alone.
    fn pair(&self, definition: &Key) -> Option<String> {
        let scope: Vec<&str> = scope_of(definition).split("::").filter(|s| !s.is_empty()).collect();
        let (enclosing, written) = scope.split_at(scope.len().checked_sub(definition.marks.written.into())?);
        let enclosing = enclosing.join("::");
        let around = scopes(&enclosing);
        let name = join(&written.join("::"), definition.name);
        if definition.marks.written == 0 {
            let is_own = self.declares(definition, definition.qual_name);
            return self.reopened(&enclosing, definition.file).into_iter().map(|s| join(s, &name)).find(|n| !is_own && self.declares(definition, n));
        }
        let declared = |starts, opened: &Opened| self.usings.find(starts, opened, &Declared { scope: self, definition }).found;

        // The innermost enclosing namespace that declares it wins, then whatever is in reach.
        let none = Opened::default();
        let each = around.iter().flat_map(|&s| std::iter::once(s).chain(self.reopened(s, definition.file)));
        let mut inside = each.filter(|s| !s.is_empty()).map(|s| declared(vec![Start::In(s.to_string(), name.clone())], &none));
        let mut found = inside.find(|names| !names.is_empty()).unwrap_or_else(|| {
            let starts = vec![Start::In(String::new(), name.clone()), Start::Opened(name.clone())];
            declared(starts, &self.usings.opened_by(&around))
        });
        // One that could be two things is neither.
        if found.len() == 1 { found.pop() } else { None }
    }
}
/// The last two segments of a path that has as many.
fn last_two(path: &str) -> Option<&str> {
    let (outer, _) = path.rsplit_once("::")?;
    Some(&path[outer.len() - last_segment(outer).len()..])
}

/// What `definition` may be the definition of.
struct Declared<'s, 'k, 'a> {
    scope: &'s Scope<'k, 'a>,
    definition: &'s Key<'s>,
}

impl Names for Declared<'_, '_, '_> {
    fn has(&self, qual_name: &str) -> bool {
        self.scope.declares(self.definition, qual_name)
    }

    /// Where a declaration is, or the class it could be in.
    fn scopes_of(&self, path: &str, most: usize) -> Option<Vec<&str>> {
        let (class, _) = path.rsplit_once("::")?;
        let by_name = self.scope.by_name.get_or_init(|| {
            let mut by_name: HashMap<&str, Vec<&str>> = HashMap::new();
            for &name in self.scope.by_qual.keys() {
                by_name.entry(last_segment(name)).or_default().push(name);
                if let Some(two) = last_two(name) {
                    by_name.entry(two).or_default().push(name);
                }
            }
            by_name
        });
        let named = |end: &str| by_name.get(end).map(Vec::as_slice).unwrap_or_default();
        let (own, classes) = (named(last_two(path)?), named(last_segment(class)));
        let scopes = || own.iter().filter_map(|n| before(n, path)).chain(classes.iter().filter_map(|n| before(n, class)));
        (own.len() + classes.len() <= most).then(|| scopes().collect())
    }

    fn matters(&self, _: &str) -> bool {
        false
    }

    /// A type may be the class of its own qualified name, which doesn't declare it.
    fn key(&self) -> String {
        let kind = class(self.definition.kind);
        format!("{kind} {}", if kind == 1 { self.definition.id } else { "" })
    }
}

/// What [`pairings`] found, and what that took.
#[derive(Default)]
pub struct Pairings {
    /// The qualified name of each definition whose own is another, by node id.
    pub names: HashMap<String, String>,
    /// How many files' includes were walked.
    pub walked: usize,
    /// How many names were looked at: what tests of speed count.
    #[cfg(test)]
    pub work: usize,
}

/// Whether `key` may define what is declared in a namespace that is written without an inline one
/// around it.
pub fn may_reopen(key: &Key) -> bool {
    let is_open = !key.marks.internal && !key.marks.declaration && key.kind != NodeKind::Module;
    is_open && is_c_file(key.file) && key.qual_name.contains("::")
}

/// The qualified name each out-of-line definition among `keys` defines, and each in a namespace
/// opened again without an inline one around it, where it isn't the
/// node's own; only of those in `only`, if given. `keys` has every namespace, `refs` holds the
/// files' imports (and may hold anything else), and `files` lists the indexed C and C++ files.
pub fn pairings<'a>(keys: &[Key<'a>], refs: impl Iterator<Item = &'a RawRef>, files: &'a [String], only: Option<&HashSet<&str>>) -> Pairings {
    let written = |k: &Key| k.marks.written > 0 && !k.marks.declaration && is_c_file(k.file);
    let mut definitions: Vec<&Key> = keys.iter().filter(|k| (written(k) || may_reopen(k)) && only.is_none_or(|o| o.contains(k.id))).collect();
    // Without a namespace there is none to open again.
    if definitions.is_empty() || !definitions.iter().any(|k| written(k)) && !keys.iter().any(|k| k.kind == NodeKind::Module && is_c_file(k.file)) {
        return Pairings::default();
    }
    let imports: Vec<(&str, Import)> =
        refs.filter(|r| is_c_file(&r.file)).filter_map(|r| Some((r.file.as_str(), Import::from_raw_ref(r)?))).collect();
    let spaces = namespaces(keys);
    let usings = Written::new(&spaces, imports.iter().map(|(file, import)| (*file, import)));
    definitions.retain(|k| written(k) || !usings.short(scope_of(k)).is_empty());
    if definitions.is_empty() {
        return Pairings::default();
    }
    definitions.sort_by_key(|k| (k.file, k.id));
    let known: HashSet<&str> = keys.iter().map(|k| k.file).chain(imports.iter().map(|(f, _)| *f)).collect();
    let all = FileSet::new(known.iter().copied().chain(files.iter().map(String::as_str)));
    let includes = Includes::new(imports.iter().map(|(f, i)| (*f, i)), &known, &all);
    let mut by_qual: HashMap<&str, Vec<&Key>> = HashMap::new();
    for key in keys.iter().filter(|k| is_c_file(k.file)) {
        by_qual.entry(key.qual_name).or_default().push(key);
    }
    let apart = usings.apart(|file| includes.closure(file));

    let by_name = OnceLock::new();
    // A file at a time, so that only as many files' includes are held as there are threads.
    let files: Vec<&[&Key]> = definitions.chunk_by(|a, b| a.file == b.file).collect();
    let found: Vec<Vec<(&Key, String)>> = files
        .par_iter()
        .map(|of_file| {
            let file = of_file[0].file;
            let seen = Rc::new(includes.closure(file));
            let scope = Scope {
                by_qual: &by_qual,
                by_name: &by_name,
                usings: Usings::new(&usings, file, seen.clone()),
                seen,
                written: &usings,
                apart: &apart,
            };
            of_file.iter().filter_map(|&key| Some((key, scope.pair(key).filter(|name| name != key.qual_name)?))).collect()
        })
        .collect();
    let walked = files.len();
    let mut paired = HashMap::new();
    // The types among them, by file and written name: their members are named under them.
    let mut types: HashMap<(&str, &str), String> = HashMap::new();
    for (key, name) in found.into_iter().flatten() {
        if key.kind.is_type() {
            types.insert((key.file, key.qual_name), name.clone());
        }
        paired.insert(key.id.to_string(), name);
    }
    if !types.is_empty() {
        for key in keys {
            let outer = key.qual_name.match_indices("::").find_map(|(at, _)| Some((at, types.get(&(key.file, &key.qual_name[..at]))?)));
            if let Some((at, name)) = outer {
                paired.entry(key.id.to_string()).or_insert_with(|| format!("{name}{}", &key.qual_name[at..]));
            }
        }
    }
    Pairings {
        names: paired,
        walked,
        #[cfg(test)]
        work: spaces.work.load(std::sync::atomic::Ordering::Relaxed),
    }
}

/// The C and C++ namespaces among `keys`.
pub fn namespaces<'a>(keys: &[Key<'a>]) -> Namespaces<'a> {
    Namespaces::new(keys.iter().filter(|k| k.kind == NodeKind::Module && is_c_file(k.file)).map(|k| (k.qual_name, k.file)))
}
