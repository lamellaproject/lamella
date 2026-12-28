//! Keep each imported type with the nested types from its own assembly.

use super::{Accessibility, Model, TypeInfo, mangled_arity, split_named, unmangled_type_name};
use crate::DiagnosticKind;
use alloc::boxed::Box;
use alloc::collections::btree_map::Entry;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

fn externally_visible(info: &TypeInfo) -> bool {
    info.accessibility == Accessibility::Public || info.internals_visible
}

fn conflicting_import(first: &TypeInfo, second: &TypeInfo) -> Option<DiagnosticKind> {
    let (a, b) = (first.assembly.as_ref()?, second.assembly.as_ref()?);
    if a == b {
        return None;
    }
    let mut name = unmangled_type_name(&first.name);
    let arity = mangled_arity(&first.name);
    if arity != 0 {
        name = crate::resolve::quote_candidate(&name, arity, &first.type_parameters);
    }
    Some(DiagnosticKind::TypeInTwoAssemblies {
        name,
        first: a.clone(),
        second: b.clone(),
    })
}

impl Model {
    // A source declaration can replace the imported type. Only follow
    // enclosing types while the name still denotes a reference.
    pub(crate) fn import_conflict(&self, parts: &[Box<str>]) -> Option<(&DiagnosticKind, usize)> {
        for end in (1..=parts.len()).rev() {
            let (scope, name) = split_named(&parts[..end]);
            let key = (scope, String::from(name));
            let info = self.types.get(&key)?;
            if !info.is_external {
                return None;
            }
            if info.enclosing.is_none() {
                return Some((self.import_conflicts.get(&key)?, parts.len() - end));
            }
        }
        None
    }

    /// A public nested type has the accessibility domain of its enclosing type
    /// (ECMA-334 2nd ed 10.5.2, Accessibility domains). Choose the top-level
    /// definition once, within the namespace key of the reference. If both
    /// definitions are visible, keep their origins for diagnostics at each use.
    pub(super) fn insert_visible_type(&mut self, key: (String, String), info: TypeInfo) {
        if info.is_external
            && let Some(owner) = &info.enclosing
            && self.other_import_owns(owner, &info)
        {
            return;
        }
        match self.types.entry(key) {
            Entry::Vacant(slot) => {
                slot.insert(Arc::new(info));
            }
            Entry::Occupied(mut slot) => {
                let previous = slot.get();
                if info.is_external
                    && previous.is_external
                    && info.enclosing.is_none()
                    && previous.enclosing.is_none()
                {
                    match (externally_visible(previous), externally_visible(&info)) {
                        (true, false) => return,
                        (false, true) => {
                            let hidden = slot.insert(Arc::new(info));
                            self.remove_nested_imports(hidden);
                            return;
                        }
                        (true, true) => {
                            if let Some(conflict) = conflicting_import(previous, &info) {
                                self.import_conflicts.entry(slot.key().clone()).or_insert(conflict);
                            }
                        }
                        (false, false) => {}
                    }
                }
                slot.insert(Arc::new(info));
            }
        }
    }

    // The enclosing definition comes first (ECMA-335 2nd ed II.21, Metadata
    // Logical Format: Tables). If an intermediate type belongs only to the
    // hidden assembly, walk back to the nearest owner that has a key.
    fn other_import_owns(&self, mut owner: &str, info: &TypeInfo) -> bool {
        loop {
            let (namespace, name) = owner.rsplit_once('.').unwrap_or(("", owner));
            if let Some(parent) = self.get(namespace, name) {
                return parent.is_external && parent.assembly != info.assembly;
            }
            if namespace.is_empty() {
                return false;
            }
            owner = namespace;
        }
    }

    // When the visible assembly comes second, a nested type unique to the
    // hidden definition has no replacement of its own.
    fn remove_nested_imports(&mut self, hidden: Arc<TypeInfo>) {
        let mut pending = Vec::from([hidden]);
        while let Some(parent) = pending.pop() {
            let owner = if parent.namespace.is_empty() {
                String::from(&*parent.name)
            } else {
                alloc::format!("{}.{}", parent.namespace, parent.name)
            };
            let children: Vec<_> = self
                .types
                .range((owner.clone(), String::new())..)
                .take_while(|((namespace, _), _)| *namespace == owner)
                .filter(|(_, ty)| {
                    ty.is_external && ty.enclosing.is_some() && ty.assembly == parent.assembly
                })
                .map(|(key, _)| key.clone())
                .collect();
            for key in children {
                if let Some(child) = self.types.remove(&key) {
                    pending.push(child);
                }
            }
        }
    }
}
