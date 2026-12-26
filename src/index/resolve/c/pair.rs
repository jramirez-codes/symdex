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
        let imports = self.imports.get(definition.file).map_or(&[][..], Vec::as_slice);
        let aliases = || imports.iter().filter(|i| !i.is_glob() && i.symbol.is_none() && !i.module.starts_with(['"', '<']));
        let mut path = written.join("::");
        if let Some(alias) = aliases().find(|a| written.first() == Some(&a.local.as_str())) {
            path = join(alias.module.trim_start_matches("::"), &written[1..].join("::"));
            path = path.trim_end_matches("::").to_string();
        }
        let name = join(&path, definition.name);

        // The innermost enclosing namespace that declares it wins.
        for depth in (1..=enclosing.len()).rev() {
            let inside = join(&enclosing[..depth].join("::"), &name);
            if self.declares(definition, &inside, seen) {
                return Some(inside);
            }
        }

        let mut names = BTreeSet::from([name.clone()]);
        for import in imports {
            let module = import.module.trim_start_matches("::");
            if import.is_glob() && !import.module.starts_with(['"', '<']) {
                names.extend((0..=enclosing.len()).map(|depth| join(&enclosing[..depth].join("::"), &join(module, &name))));
            } else if import.symbol.is_some() && path.split("::").next() == Some(import.local.as_str()) {
                names.insert(join(module, &name));
            }
        }
        let mut declared = names.into_iter().filter(|n| self.declares(definition, n, seen));
        let only = declared.next()?;
        declared.next().is_none().then_some(only)
    }
}

/// The qualified name each out-of-line definition among `keys` defines, by node id, where it
/// isn't the node's own. `refs` holds the files' imports (and may hold anything else), and
/// `files` lists the indexed C and C++ files.
pub fn pairings<'a>(keys: &[Key<'a>], refs: impl Iterator<Item = &'a RawRef>, files: &'a [String]) -> HashMap<String, String> {
    let written = |k: &Key| k.marks.written > 0 && !k.marks.declaration && is_c_file(k.file);
    if !keys.iter().any(written) {
        return HashMap::new();
    }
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

    let mut seen: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut paired = HashMap::new();
    // The types among them, by file and written name: their members are named under them.
    let mut types: HashMap<(&str, &str), String> = HashMap::new();
    for key in keys.iter().filter(|k| written(k)) {
        let seen = seen.entry(key.file).or_insert_with(|| includes.closure(key.file));
        if let Some(name) = scope.pair(key, seen).filter(|name| name != key.qual_name) {
            if key.kind.is_type() {
                types.insert((key.file, key.qual_name), name.clone());
            }
            paired.insert(key.id.to_string(), name);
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
    paired
}
