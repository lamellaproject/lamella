//! The base classes of a lowering: which declared class derives from which constructed type.
//!
//! A class that derives from `List<string>` was laid out by the ordinary load, before that type existed. Its fields and
//! virtual methods stand behind the constructed type's, so it is laid out again, and a constructed type below it takes them
//! from there.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use lamella_cil_runtime::{Module, TypeId};

use super::super::{relink_one, GenericBaseHeir};
use super::{instantiation_of_spec, DefinitionSource, Emitted, Instantiation, SameNames, TYPE_SPEC};

/// The plain classes that stand below a constructed type, as `Low` does in `class Low : Base<int>`.
///
/// Such a class was laid out before `Base<int>` existed, and the loader lays it out again when the lowering is
/// over. A constructed type can stand below it in turn, `Lowest<string>` in `class Lowest<T> : Low`, and takes
/// its fields and its virtual methods from it, so there it is laid out again before that.
pub(super) struct PlainHeirs<'a, 'pe> {
    pub(super) heirs: &'a [GenericBaseHeir<'pe>],
    pub(super) bases: &'a BTreeMap<TypeId, TypeId>,
}

impl PlainHeirs<'_, '_> {
    /// The classes from `type_id` up to the constructed type above them, `type_id` first, each with its base.
    /// Empty when `type_id` is no such class.
    fn line(&self, module: &Module, type_id: TypeId) -> Vec<(&GenericBaseHeir<'_>, TypeId)> {
        let mut line = Vec::new();
        let mut at = type_id;
        while line.len() < self.heirs.len() {
            let heir = self.heirs.iter().find(|heir| heir.type_id == at);
            let base = self.bases.get(&at).copied().or_else(|| module.type_base(at));
            let (Some(heir), Some(base)) = (heir, base) else {
                break;
            };
            line.push((heir, base));
            at = base;
        }
        line
    }

    /// The type that `base` takes its fields and its virtual methods from in the end: the constructed type above
    /// the plain classes that begin at `base`, or `base` itself.
    pub(super) fn above(&self, module: &Module, base: TypeId) -> TypeId {
        self.line(module, base).last().map_or(base, |&(_, above)| above)
    }

    /// Lays the plain classes from `base` up to a constructed type out again, the highest first, from what the
    /// constructed type has by now.
    pub(super) fn lay_out(&self, module: &mut Module, base: TypeId) {
        for (heir, above) in self.line(module, base).into_iter().rev() {
            relink_one(module, heir, above);
        }
    }
}

/// The constructed base of each declared class that has one, which the module is told only after the lowering.
pub(super) fn constructed_bases(
    sources: &[DefinitionSource<'_>],
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    same_names: &SameNames<'_, '_>,
) -> BTreeMap<TypeId, TypeId> {
    let mut bases = BTreeMap::new();
    if emitted.is_empty() {
        return bases;
    }
    for (position, source) in sources.iter().enumerate() {
        let Some(offset) = source.type_offset else {
            continue;
        };
        for (row, type_def) in source.assembly.type_defs().enumerate() {
            let extends = type_def.extends();
            if extends.table() != TYPE_SPEC {
                continue;
            }
            let base =
                instantiation_of_spec(position, sources, position, extends, &[], instantiations, emitted, same_names);
            if let Some(base) = base {
                bases.insert((offset + row) as TypeId, base);
            }
        }
    }
    bases
}
