//! Which constructed interface or delegate stands for which by variance.
//!
//! An interface and a delegate can declare a type parameter covariant (`out T`) or contravariant (`in T`). An `IOut<Cat>` is then an
//! `IOut<Animal>`, and an `IIn<Animal>` an `IIn<Cat>` (ECMA-335 6th ed II.9.5, Generics variance; I.8.7.1, Assignment compatibility for
//! signature types). A type argument has to convert as a reference for it: an `IOut<int>` is no `IOut<object>`.
//!
//! All the constructions that a program names are known when it is loaded. [`relate`] finds each pair of them once and records it in
//! the module ([`Module::add_variant`]). Every type test, cast and store then finds the second as if the first extended it, whether
//! the program is loaded or baked. What a call through such an interface runs is settled beside the other calls ([`super::settle`]).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use lamella_cil_runtime::{CastElem, Module, TypeId};
use lamella_generics::RowAt;
use lamella_metadata::Assembly;

use super::settle::Constructed;

/// How a type parameter varies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Variance {
    Invariant,
    Covariant,
    Contravariant,
}

/// The variance of each type parameter of the `TypeDef` row `row` of `assembly`, which is called `name`. Empty where none varies.
pub(crate) fn declared(assembly: &Assembly<'_>, row: u32, name: &str) -> Vec<Variance> {
    let owner = row << 1; // a TypeOrMethodDef coded index, whose clear low bit names a TypeDef (II.24.2.6)
    let mut parameters: Vec<(u32, Variance)> = assembly
        .generic_params()
        .filter(|&(_, _, of, _)| of == owner)
        .map(|(number, flags, ..)| {
            let variance = match flags & 0x0003 {
                1 => Variance::Covariant,
                2 => Variance::Contravariant,
                _ => Variance::Invariant,
            };
            (number, variance)
        })
        .collect();
    parameters.sort_unstable_by_key(|&(number, _)| number);
    let mut declared: Vec<Variance> = parameters.into_iter().map(|(_, variance)| variance).collect();
    if declared.iter().all(|&variance| variance == Variance::Invariant) {
        in_the_class_library(name, &mut declared);
    }
    if declared.iter().all(|&variance| variance == Variance::Invariant) {
        declared.clear();
    }
    declared
}

/// The variance that the interface or delegate `name` of the class library has in .NET.
fn in_the_class_library(name: &str, parameters: &mut [Variance]) {
    use Variance::{Contravariant, Covariant};
    let Some(name) = name.strip_prefix("System.") else {
        return;
    };
    let (every, last) = match name.strip_prefix("Collections.Generic.").unwrap_or(name).split('`').next() {
        Some("IEnumerable" | "IEnumerator" | "IReadOnlyCollection" | "IReadOnlyList") => (Covariant, Covariant),
        Some("IComparer" | "IEqualityComparer" | "IComparable" | "Predicate" | "Comparison" | "Action") => (Contravariant, Contravariant),
        Some("Func" | "Converter") => (Contravariant, Covariant),
        _ => return,
    };
    parameters.fill(every);
    if let Some(parameter) = parameters.last_mut() {
        *parameter = last;
    }
}

/// Each constructed interface or delegate that stands for another one by variance, with that one.
pub(crate) type Related = BTreeSet<(TypeId, TypeId)>;

/// Records for each of `constructed` the others of its definition that it stands for, and returns all these pairs.
///
/// One pair can depend on another: an `IOut<IOut<Cat>>` is an `IOut<IOut<Animal>>` once an `IOut<Cat>` is an `IOut<Animal>`. So it
/// goes over those that have such a type for an argument until a round finds nothing new.
pub(crate) fn relate(module: &mut Module, constructed: &[Constructed]) -> Related {
    let mut varying: BTreeSet<TypeId> = BTreeSet::new();
    varying.extend(constructed.iter().filter(|made| !made.varying.is_empty()).map(|made| made.type_id));
    let mut of_one_definition: BTreeMap<RowAt, Vec<(&Constructed, bool)>> = BTreeMap::new();
    for made in constructed.iter().filter(|made| !made.varying.is_empty()) {
        let holds_one = made.varying.iter().any(|(_, argument)| ends_in(module, argument, &varying));
        of_one_definition.entry(made.definition).or_default().push((made, holds_one));
    }
    let mut related = Related::new();
    let mut is_first = true;
    loop {
        let known = related.len();
        for made in of_one_definition.values() {
            for (&(from, from_holds), &(to, to_holds)) in made.iter().flat_map(|from| made.iter().map(move |to| (from, to))) {
                let pair = (from.type_id, to.type_id);
                if (is_first || from_holds || to_holds)
                    && pair.0 != pair.1
                    && !related.contains(&pair)
                    && stands_for(module, &from.varying, &to.varying)
                {
                    related.insert(pair);
                    module.add_variant(pair.0, pair.1);
                }
            }
        }
        if related.len() == known {
            return related;
        }
        is_first = false;
    }
}

/// Whether `shape` is one of `types`, or an array of one.
fn ends_in(module: &Module, shape: &CastElem, types: &BTreeSet<TypeId>) -> bool {
    match shape {
        CastElem::Named(handle) => module.type_id_by_handle(*handle).is_some_and(|type_id| types.contains(&type_id)),
        CastElem::Array(element) | CastElem::MdArray { element, .. } => ends_in(module, element, types),
        _ => false,
    }
}

/// Whether a construction with the type arguments `from` stands for one of the same definition with the arguments `to`.
fn stands_for(module: &Module, from: &[(Variance, CastElem)], to: &[(Variance, CastElem)]) -> bool {
    from.iter().zip(to).all(|((variance, from), (_, to))| {
        module.is_same_type(from, to)
            || match variance {
                Variance::Invariant => false,
                Variance::Covariant => module.converts_as_a_reference(from, to),
                Variance::Contravariant => module.converts_as_a_reference(to, from),
            }
    })
}
