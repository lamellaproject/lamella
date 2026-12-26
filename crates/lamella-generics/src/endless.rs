//! Whether a generic definition instantiates itself without end ([`Program::endless`]).
//!
//! `Depth<T>` that calls `Depth<Gate<T>>` needs one body more for each that it has. `Describe<T>` that calls
//! `Describe<Gate<Gate<string>>>` needs two in all, however deep that type nests. What tells them apart is no depth: it is
//! whether a type parameter comes back to its own place inside another type, by way of the code of each definition that it is given to. Each
//! further round then puts it one type deeper. ECMA-335 6th ed II.9.2 asks the same of the types that a type inherits, and calls such
//! a round an expanding cycle.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use lamella_metadata::tables::table;
use lamella_token::Token;

use crate::{Definition, Edges, Program, TypeArg};

/// A type parameter: the generic type or method that declares it, and its number there.
type Parameter = (Definition, u32);

/// What the code of one definition makes of its own type parameters: `(number, parameter, inside)` where the argument that it gives to
/// `parameter` has its parameter `number` in it, and `inside` says that it stands inside another type there.
type Uses = Vec<(u32, Parameter, bool)>;

impl Program<'_> {
    /// Whether `definition` instantiates itself without end, once it is instantiated at all.
    ///
    /// A generic method of a generic type has the type's parameters as well as its own.
    pub(crate) fn endless(&self, definition: &Definition) -> bool {
        let declaring = match definition {
            Definition::Type(_) => None,
            Definition::Method(owner, rid) => self.declaring_type((*owner, *rid)).and_then(|at| self.definition_at(at)),
        };
        let mut known = BTreeMap::new();
        let mut definitions = core::iter::once(definition.clone()).chain(declaring);
        definitions.any(|definition| {
            let own: BTreeSet<u32> = self.uses_in(&definition).iter().map(|&(number, ..)| number).collect();
            own.into_iter().any(|number| self.comes_back_deeper(&(definition.clone(), number), &mut known))
        })
    }

    /// Whether `parameter` comes back to its own place inside another type. `known` keeps what each definition's code makes of its parameters.
    fn comes_back_deeper(&self, parameter: &Parameter, known: &mut BTreeMap<Definition, Uses>) -> bool {
        let mut seen: BTreeSet<(Parameter, bool)> = BTreeSet::new();
        let mut waiting = alloc::vec![(parameter.clone(), false)];
        while let Some(((definition, number), inside)) = waiting.pop() {
            let uses = known.entry(definition.clone()).or_insert_with(|| self.uses_in(&definition));
            for (_, to, deeper) in uses.iter().filter(|&&(from, ..)| from == number) {
                let reached = (to.clone(), inside || *deeper);
                if reached.1 && reached.0 == *parameter {
                    return true;
                }
                if seen.insert(reached.clone()) {
                    waiting.push(reached);
                }
            }
        }
        false
    }

    /// The type at `TypeDef` row `row` of assembly `owner`, as a step of a walk names it.
    fn definition_at(&self, (owner, row): (usize, u32)) -> Option<Definition> {
        let name = self.name_of(&self.assemblies[owner], Token::new(table::TYPE_DEF, row))?;
        Some(Definition::Type(name.into_boxed_str()))
    }

    /// What the code of `definition` makes of its type parameters: a type's in its base types, its fields and all its methods, a method's in its
    /// signature and its body.
    fn uses_in(&self, definition: &Definition) -> Uses {
        let mut uses = Uses::new();
        match definition {
            Definition::Type(name) => {
                for (owner, row) in self.declarations(name) {
                    let (edges, calls) = self.named_in_type(owner, row);
                    self.take_uses(owner, &edges, &calls, false, &mut uses);
                }
            }
            Definition::Method(owner, rid) => {
                let assembly = &self.assemblies[*owner];
                let Some(method) = assembly.method(*rid) else {
                    return uses;
                };
                let (mut edges, mut calls) = (Edges::default(), Vec::new());
                self.body_edges(assembly, &method, &mut edges, &mut calls);
                self.take_uses(*owner, &edges, &calls, true, &mut uses);
                if method.is_virtual() {
                    let own = method.signature().map_or(0, |signature| signature.generic_param_count);
                    let answers = self.answers_at_any_arguments((*owner, *rid));
                    for answer in answers.into_iter().filter(|answer| *answer != (*owner, *rid)) {
                        let to = Definition::Method(answer.0, answer.1);
                        uses.extend((0..own).map(|number| (number, (to.clone(), number), false)));
                    }
                }
            }
        }
        uses.sort();
        uses.dedup();
        uses
    }

    /// Adds what the types in `edges` and the calls at the `MethodSpec` rows `calls`, all of assembly `owner`, make of the type parameters of a
    /// method, or of a type.
    fn take_uses(&self, owner: usize, edges: &Edges, calls: &[Token], of_a_method: bool, uses: &mut Uses) {
        for ty in &edges.types {
            uses_of(ty, of_a_method, uses);
        }
        let caller = &self.assemblies[owner];
        for &site in calls {
            let (Some(method), Some(supplied)) = (caller.method_spec_method(site), caller.method_spec_instantiation(site)) else {
                continue;
            };
            let Some((owner, rid)) = self.named_method(owner, method).ok().and_then(|named| named.declared) else {
                continue;
            };
            for (number, argument) in (0..).zip(&supplied) {
                if let Ok(argument) = self.from_sig(caller, argument) {
                    parameters_in(&argument, of_a_method, false, &mut |from, inside| {
                        uses.push((from, (Definition::Method(owner, rid), number), inside));
                    });
                }
            }
        }
    }
}

/// Adds what `ty`, and each constructed type inside it, makes of the type parameters of a method, or of a type.
fn uses_of(ty: &TypeArg, of_a_method: bool, uses: &mut Uses) {
    match ty {
        TypeArg::Instance { definition, arguments, .. } => {
            for (number, argument) in (0..).zip(arguments) {
                parameters_in(argument, of_a_method, false, &mut |from, inside| {
                    uses.push((from, (Definition::Type(definition.clone()), number), inside));
                });
                uses_of(argument, of_a_method, uses);
            }
        }
        TypeArg::SzArray(inner) | TypeArg::Array { element: inner, .. } | TypeArg::Pointer(inner) | TypeArg::ByRef(inner) => {
            uses_of(inner, of_a_method, uses);
        }
        TypeArg::Primitive(_) | TypeArg::Named { .. } | TypeArg::Var(_) | TypeArg::MVar(_) => {}
    }
}

/// Tells `found` of each type parameter in `argument` that is a method's, or a type's, by its number, and whether it stands inside another type.
fn parameters_in(argument: &TypeArg, of_a_method: bool, inside: bool, found: &mut dyn FnMut(u32, bool)) {
    match argument {
        TypeArg::Var(number) if !of_a_method => found(*number, inside),
        TypeArg::MVar(number) if of_a_method => found(*number, inside),
        TypeArg::Instance { arguments, .. } => {
            arguments.iter().for_each(|argument| parameters_in(argument, of_a_method, true, found));
        }
        TypeArg::SzArray(inner) | TypeArg::Array { element: inner, .. } | TypeArg::Pointer(inner) | TypeArg::ByRef(inner) => {
            parameters_in(inner, of_a_method, true, found);
        }
        TypeArg::Primitive(_) | TypeArg::Named { .. } | TypeArg::Var(_) | TypeArg::MVar(_) => {}
    }
}
