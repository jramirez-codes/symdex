//! Which files a C or C++ file includes, and which declaration an out-of-line definition is of.
//!
//! `void Foo::bar() {}` under `using namespace ns` defines `ns::Foo::bar`, though its node is
//! named `Foo::bar`. [`pairings`] works out that longer name, from the defining file's own
//! `using`s, aliases and enclosing namespaces and the declarations the file sees. The resolver
//! and name lookups both use it; node names and ids stay as they are.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use super::super::Key;
use crate::lang::{Language, c, modules::FileSet};
use crate::model::{Import, Marks, Node, NodeKind, RawRef};

/// Whether `path` is a C or C++ file, by its extension.
pub fn is_c_file(path: &str) -> bool {
    let extension = Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or_default();
    c::C.extensions().contains(&extension) || c::CPP.extensions().contains(&extension)
}

/// The files each file includes directly, worked out once.
pub struct Includes<'a> {
    direct: HashMap<&'a str, Vec<&'a str>>,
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
        Includes { direct }
    }

    /// `file` and everything it includes, transitively.
    pub fn closure<'s>(&'s self, file: &'s str) -> HashSet<&'s str> {
        let mut seen = HashSet::from([file]);
        let mut queue = vec![file];
        while let Some(current) = queue.pop() {
            for &included in self.direct.get(current).into_iter().flatten() {
                if seen.insert(included) {
                    queue.push(included);
                }
            }
        }
        seen
    }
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
        .filter(|(_, i)| i.symbol.is_none() && !i.module.starts_with(['"', '<']))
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

/// What a definition can be paired through.
struct Scope<'k, 'a> {
    by_qual: HashMap<&'a str, Vec<&'k Key<'a>>>,
    imports: HashMap<&'a str, Vec<&'k Import>>,
}

impl Scope<'_, '_> {
    /// Whether the files `seen` declare the `qual_name` that `definition` could define: a
    /// declaration of it, or for what has none of its own (a static member, a nested type) the
    /// class it is in.
    fn declares(&self, definition: &Key, qual_name: &str, seen: &HashSet<&str>) -> bool {
        let sees = |name: &str, what: &dyn Fn(&Key) -> bool| {
            self.by_qual.get(name).into_iter().flatten().any(|n| n.id != definition.id && seen.contains(n.file) && what(n))
        };
        if sees(qual_name, &|n| n.marks.declaration && class(n.kind) == class(definition.kind)) {
            return true;
        }
        let member_of = qual_name.strip_suffix(definition.name).unwrap_or_default().trim_end_matches("::");
        class(definition.kind) != 0 && sees(member_of, &|n| matches!(n.kind, NodeKind::Struct | NodeKind::Class | NodeKind::Union))
    }

    /// The qualified name `definition` defines, if a declaration says it is one other than
    /// could be told from its file alone.
    fn pair(&self, definition: &Key, seen: &HashSet<&str>) -> Option<String> {
        let scope: Vec<&str> = scope_of(definition).split("::").filter(|s| !s.is_empty()).collect();
        let (enclosing, written) = scope.split_at(scope.len().checked_sub(definition.marks.written.into())?);
        // The `using`s and aliases that hold where the definition is written.
        let around: Vec<String> = (0..=enclosing.len()).map(|depth| enclosing[..depth].join("::")).collect();
        let imports: Vec<(&Import, &str)> = self
            .imports
            .get(definition.file)
            .into_iter()
            .flatten()
            .filter(|i| !i.module.starts_with(['"', '<']))
            .filter_map(|&i| match placed(&i.module) {
                (module, Place::Scope(scope)) if around.iter().any(|a| a == scope) => Some((i, module.trim_start_matches("::"))),
                _ => None,
            })
            .collect();
        let mut path = written.join("::");
        if let Some((_, namespace)) = imports.iter().find(|(i, _)| !i.is_glob() && i.symbol.is_none() && written.first() == Some(&i.local.as_str())) {
            path = join(namespace, &written[1..].join("::")).trim_end_matches("::").to_string();
        }
        let name = join(&path, definition.name);

        // The innermost enclosing namespace that declares it wins.
        for scope in around.iter().rev().filter(|s| !s.is_empty()) {
            let inside = join(scope, &name);
            if self.declares(definition, &inside, seen) {
                return Some(inside);
            }
        }

        // The namespaces whose names are in reach: each `using namespace` may name one inside
        // another.
        let used: Vec<&str> = imports.iter().filter(|(i, _)| i.is_glob()).map(|&(_, module)| module).collect();
        let mut reach: BTreeSet<String> = around.iter().cloned().collect();
        for _ in 0..used.len().min(3) {
            let more: Vec<String> = reach.iter().flat_map(|outer| used.iter().map(move |n| join(outer, n))).collect();
            reach.extend(more);
        }
        let mut names: BTreeSet<String> = reach.iter().map(|scope| join(scope, &name)).collect();
        for (import, module) in &imports {
            if !import.is_glob() && import.symbol.is_some() && path.split("::").next() == Some(import.local.as_str()) {
                names.extend(reach.iter().map(|scope| join(scope, &join(module, &name))));
            }
        }
        let mut declared = names.into_iter().filter(|n| self.declares(definition, n, seen));
        let only = declared.next()?;
        declared.next().is_none().then_some(only)
    }
}

/// The qualified name each out-of-line definition among `keys` defines, by node id, where it
/// isn't the node's own; only of those in `only`, if given. `refs` holds the files' imports (and
/// may hold anything else), and `files` lists the indexed C and C++ files. Also how many files'
/// includes were walked.
pub fn pairings<'a>(
    keys: &[Key<'a>],
    refs: impl Iterator<Item = &'a RawRef>,
    files: &'a [String],
    only: Option<&HashSet<&str>>,
) -> (HashMap<String, String>, usize) {
    let written = |k: &Key| k.marks.written > 0 && !k.marks.declaration && is_c_file(k.file) && only.is_none_or(|o| o.contains(k.id));
    let mut definitions: Vec<&Key> = keys.iter().filter(|k| written(k)).collect();
    if definitions.is_empty() {
        return (HashMap::new(), 0);
    }
    definitions.sort_by_key(|k| (k.file, k.id));
    let imports: Vec<(&str, Import)> =
        refs.filter(|r| is_c_file(&r.file)).filter_map(|r| Some((r.file.as_str(), Import::from_raw_ref(r)?))).collect();
    let known: HashSet<&str> = keys.iter().map(|k| k.file).chain(imports.iter().map(|(f, _)| *f)).collect();
    let all = FileSet::new(known.iter().copied().chain(files.iter().map(String::as_str)));
    let includes = Includes::new(imports.iter().map(|(f, i)| (*f, i)), &known, &all);
    let mut scope = Scope { by_qual: HashMap::new(), imports: HashMap::new() };
    for key in keys.iter().filter(|k| is_c_file(k.file)) {
        scope.by_qual.entry(key.qual_name).or_default().push(key);
    }
    for (file, import) in &imports {
        scope.imports.entry(file).or_default().push(import);
    }

    let mut walked = 0;
    let mut paired = HashMap::new();
    // The types among them, by file and written name: their members are named under them.
    let mut types: HashMap<(&str, &str), String> = HashMap::new();
    // A file at a time, so that only one file's includes are held.
    for of_file in definitions.chunk_by(|a, b| a.file == b.file) {
        let seen = includes.closure(of_file[0].file);
        walked += 1;
        for key in of_file {
            if let Some(name) = scope.pair(key, &seen).filter(|name| name != key.qual_name) {
                if key.kind.is_type() {
                    types.insert((key.file, key.qual_name), name.clone());
                }
                paired.insert(key.id.to_string(), name);
            }
        }
    }
    if !types.is_empty() {
        for key in keys {
            let outer = key.qual_name.match_indices("::").find_map(|(at, _)| Some((at, types.get(&(key.file, &key.qual_name[..at]))?)));
            if let Some((at, name)) = outer {
                paired.entry(key.id.to_string()).or_insert_with(|| format!("{name}{}", &key.qual_name[at..]));
            }
        }
    }
    (paired, walked)
}
