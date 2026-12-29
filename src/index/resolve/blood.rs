//! Blood references. There are no imports: a name of another namespace is written whole
//! (`std.BitSet.new`), and a bare one is of the namespace the reference is in, or of `std`'s
//! prelude. The first of these that finds anything decides:
//!
//! 1. The whole name, as written ([`CONFIDENCE_IMPORT`]).
//! 2. The name in the reference's own namespace: [`CONFIDENCE_QUALIFIED`] with a qualifier, else
//!    [`CONFIDENCE_SAME_FILE`] or [`CONFIDENCE_SAME_MODULE`]. `Self` is the type around it.
//! 3. The name in `std`, whose prelude every file sees ([`CONFIDENCE_GLOB_IMPORT`]).
//! 4. A method called on a value (`line.total()`): any method of that name, as for the other `.`
//!    languages, else a function of `std.text`, whose functions are `str`'s methods.
//!
//! Several programs in one repository may each have a `namespace app`: of several symbols with one
//! name, those nearest to the reference's file are meant.
//!
//! Each step finds only nodes called what the reference is, which is what `resolve_changed` relies
//! on.

use super::*;
use crate::lang::blood::{VALUE, is_constant_name, is_type_name};

/// The language's id, and its family's.
pub(super) const FAMILY: &str = "blood";

impl<'a> Resolver<'a> {
    /// The nodes `r`, in a Blood file, most likely means, each with its confidence.
    pub(super) fn in_blood(&self, r: &RawRef, lang: Option<&dyn Language>) -> Vec<(&'a Key<'a>, f32)> {
        let written = r.qualifier.as_deref().unwrap_or_default();
        let on_value = |resolver: &Self| {
            let methods = resolver.by_name(r, lang, &[], true);
            if methods.is_empty() { spread(resolver.nearest(r, &join(&["std.text"], &r.name)), CONFIDENCE_UNIQUE) } else { methods }
        };
        if written == VALUE {
            return on_value(self);
        }
        let imports = self.imports.get(r.file.as_str()).map_or(&[][..], Vec::as_slice);
        // The namespace opened last above the reference.
        let opened = imports.iter().map(|i| &i.import).filter(|i| i.line <= r.line).max_by_key(|i| i.line);
        let namespace = opened.map_or("", |i| i.module.as_str());
        let segments = split_path(written);

        if let Some((&("Self" | "self"), rest)) = segments.split_first() {
            let scope = r.from.strip_prefix(r.file.as_str()).and_then(|id| id.strip_prefix("::")).and_then(|name| name.rsplit_once('.'));
            let found = scope.map(|(scope, _)| self.nearest(r, &join(&[scope, &rest.join(".")], &r.name))).unwrap_or_default();
            return if found.is_empty() { on_value(self) } else { spread(found, CONFIDENCE_QUALIFIED) };
        }
        if !written.is_empty() || namespace.is_empty() {
            let found = self.nearest(r, &join(&[written], &r.name));
            if !found.is_empty() {
                return spread(found, if written.is_empty() { CONFIDENCE_SAME_FILE } else { CONFIDENCE_IMPORT });
            }
        }
        let found = self.nearest(r, &join(&[namespace, written], &r.name));
        if let Some(first) = found.first() {
            let bare = if first.file == r.file { CONFIDENCE_SAME_FILE } else { CONFIDENCE_SAME_MODULE };
            return spread(found, if written.is_empty() { bare } else { CONFIDENCE_QUALIFIED });
        }
        let found = self.nearest(r, &join(&["std", written], &r.name));
        if !found.is_empty() {
            return spread(found, CONFIDENCE_GLOB_IMPORT);
        }
        match segments.last() {
            // `f()` may be a closure in a variable, and `Status.Paid(1)` a variant: neither is a
            // symbol, nor is what `std` has when it isn't in the index.
            Some(last) if r.kind == EdgeKind::Calls && (is_constant_name(last) || segments[0] != "std" && !is_type_name(last)) => on_value(self),
            _ => Vec::new(),
        }
    }

    /// The nodes `r` may target whose qualified name is `qual_name`: those in `r`'s own file, else
    /// those sharing the most directories with it.
    fn nearest(&self, r: &RawRef, qual_name: &str) -> Vec<&'a Key<'a>> {
        let mut found = self.lookup(&self.by_qual_name, r, qual_name);
        if found.len() > 1 {
            let shared = |file: &str| {
                let dirs = |f: &str| f.split('/').map(String::from).collect::<Vec<_>>();
                let same = dirs(file).iter().zip(&dirs(&r.file)).take_while(|(a, b)| a == b).count();
                if file == r.file { usize::MAX } else { same }
            };
            let most = found.iter().map(|n| shared(n.file)).max();
            found.retain(|n| Some(shared(n.file)) == most);
        }
        found
    }
}

/// `scopes` (those not empty) and `name`, joined with dots.
fn join(scopes: &[&str], name: &str) -> String {
    let parts: Vec<&str> = scopes.iter().copied().filter(|s| !s.is_empty()).chain([name]).collect();
    parts.join(".")
}
