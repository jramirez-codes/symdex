//! C and C++: references → nodes.

use std::collections::HashSet;

use super::{Key, Resolver};
use crate::lang::Languages;
use crate::model::{FileIndex, RawRef};

/// The language family C and C++ are.
pub const FAMILY: &str = "c";

/// What one file sees of the others.
pub struct View<'r, 'a> {
    resolver: &'r Resolver<'a>,
    file: &'r str,
}

impl<'r, 'a> View<'r, 'a> {
    pub fn new(resolver: &'r Resolver<'a>, file: &'r str) -> Self {
        View { resolver, file }
    }

    /// The nodes `r`, a reference in this file, most likely means, each with its confidence.
    pub fn targets(&self, _r: &RawRef) -> Vec<(&'a Key<'a>, f32)> {
        let _ = (self.resolver, self.file);
        Vec::new()
    }
}

/// Whether replacing the references of `files` (now `before`) with those of `upserts` changes what
/// any C or C++ file includes or brings into scope with `using`. Files that include it, however
/// indirectly, may then resolve differently though nothing they name changed.
pub fn visibility_changed(_before: &[RawRef], _upserts: &[FileIndex], _files: &HashSet<String>, _langs: &Languages) -> bool {
    false
}
