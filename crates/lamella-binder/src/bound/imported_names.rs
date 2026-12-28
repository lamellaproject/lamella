//! Resolve names that a using static directive brings into scope.

use super::{Binder, MemberResolution, NamespaceScope};
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::vec::Vec;

impl Binder {
    // The active namespace declarations form a chain. Each inner namespace
    // has a longer qualified name than its parent. A repeated import counts
    // at the innermost level where it appears.
    pub(super) fn import_level(&self, target: &str, name: &str, static_only: bool) -> usize {
        self.imported_namespaces
            .iter()
            .filter_map(|entry| {
                let NamespaceScope::Import {
                    declared_in,
                    target: path,
                    is_static,
                } = entry
                else {
                    return None;
                };
                if static_only && !is_static {
                    return None;
                }
                let matches = path.as_ref() == target
                    || (path.starts_with("<extern:")
                        && self
                            .model
                            .rooted_types(path, name)
                            .any(|info| info.namespace.as_ref() == target));
                matches.then_some(declared_in.len())
            })
            .max()
            .unwrap_or(0)
    }

    /// Keep the members from the nearest level that supplies the name
    /// (ECMA-334 6th ed 11.7.4, Simple names). Return None when a type wins.
    /// A type competes with a member only if both are imported at that level
    /// (ECMA-334 6th ed 13.5.3, Using namespace directives).
    pub(super) fn nearest_static_imports(
        &self,
        name: &str,
        type_hits: &[(Box<str>, bool)],
        members: &mut Vec<(TypeSymbol, MemberResolution)>,
    ) -> Option<bool> {
        if members.len() <= 1 && type_hits.is_empty() {
            return Some(false);
        }
        let level = |owner: &TypeSymbol| self.static_import_level(owner, name);
        let nearest = members.iter().map(|(owner, _)| level(owner)).max()?;
        members.retain(|(owner, _)| level(owner) == nearest);
        let competing_type = match type_hits.first() {
            Some((scope, true)) => {
                let type_level = self.import_level(scope, name, false);
                (type_level <= nearest).then_some(type_level == nearest)?
            }
            Some((scope, false)) => {
                if scope.len() >= nearest
                    || self
                        .model
                        .get(scope, name)
                        .is_some_and(|ty| ty.enclosing.is_some())
                {
                    return None;
                }
                false
            }
            None => false,
        };
        let group = self.combine_imported_methods(name, members);
        Some(competing_type && !group)
    }
}
