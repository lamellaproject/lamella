//! What the parts of one type have to agree on: the accessibility that they state (ECMA-334 4th ed
//! 17.1.1, Class modifiers), the base class (17.1.2.1, Base classes), and the names and the
//! constraints of the type parameters (25.7, Constraints).
//!
//! The parts are compared by what they mean and not by how they are spelled. `object` and `Object`
//! are one base class where `using System;` is in effect, and one alias can name two types in two
//! files. So each part's names are resolved where that part is written, among its file's using
//! directives, the types around it and its own type parameters.
//!
//! A disagreement is reported once for the type, at the name in its first part. That part can stand
//! in an earlier file than the one that disagrees with it.

use crate::bind::bind_type;
use crate::bound::Binder;
use crate::declaration::{declared_type_name, is_notnull_constraint};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::program::{
    is_private_protected, named_symbol, part_name, special_base_name, type_parameter_names, written_accessibility,
};
use crate::symbols::{Accessibility, NestedTypeKind, TypeKind, TypeParameterConstraints};
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use lamella_syntax::ast::{TypeDecl, TypeKind as SyntaxTypeKind, TypeParameterConstraint};
use lamella_syntax::span::Span;

mod variance;

/// What one part states about its type.
pub(crate) struct StatedPart {
    kind: NestedTypeKind,
    /// Where the part's name stands: the number of its source file in the compilation, and the
    /// place there.
    site: (usize, Span),
    quoted: Box<str>,
    /// The accessibility that the part writes, and whether it is `private protected`.
    accessibility: Option<(Accessibility, bool)>,
    base: Option<TypeSymbol>,
    type_parameters: Vec<Box<str>>,
    /// The constraints of each type parameter that a clause of this part constrains, by the
    /// parameter's place in the list.
    constraints: BTreeMap<usize, StatedConstraints>,
    variance: Vec<crate::symbols::Variance>,
}

/// The constraints that one part gives a type parameter. The model's own constraints leave `notnull`
/// out: it is no flag and no type of the parameter's metadata (ECMA-335 6th ed II.23.1.7, Flags for
/// generic parameters, and II.22.21, GenericParamConstraint).
struct StatedConstraints {
    declared: TypeParameterConstraints,
    not_null: bool,
}

impl StatedPart {
    /// Reads one part of a type. The binder has the using directives around it in scope, and the
    /// type that contains it, if any, as its current type. `container` is that type's full name,
    /// or the namespace.
    pub(crate) fn of(binder: &mut Binder, container: &str, declaration: &TypeDecl) -> StatedPart {
        let declaring = named_symbol(container, &declared_type_name(declaration));
        let around = binder.enter_type_signature(&binder.current_type_or_error());
        let entered = binder.enter_declared_type_parameters(
            &declaring,
            &declaration.type_parameters,
            &declaration.constraints,
        );
        // A sealed class and the five classes that no class can derive from are errors where they are
        // written (ECMA-334 4th ed 17.1.1.2, Sealed classes, and 17.1.2.1, Base classes) and are no
        // base classes to compare. Neither is a name that means nothing, nor a class in the list of a
        // struct or an interface, which holds interfaces only (4th ed 18.1.2, Struct interfaces, and
        // 20.1.2, Base interfaces).
        let base = binder.in_type_header(&declaring, |binder| {
            let bases = declaration.bases.iter().filter(|_| declaration.kind == SyntaxTypeKind::Class);
            bases.map(|written| binder.canonicalize(&bind_type(written))).find(|ty| {
                special_base_name(binder, ty).is_none() && binder.model().get_by_symbol(ty)
                    .is_some_and(|info| info.kind == TypeKind::Class && !info.is_sealed)
            })
        });
        let constraints = declaration.type_parameters.iter().enumerate()
            .filter_map(|(index, parameter)| {
                let clause = declaration.constraints.iter().find(|clause| clause.parameter == parameter.name)?;
                let not_null = clause.constraints.iter().any(|constraint| {
                    matches!(constraint, TypeParameterConstraint::Type(written) if is_notnull_constraint(written))
                });
                let declared = binder.constraints_in_scope(&parameter.name)?.clone();
                Some((index, StatedConstraints { declared, not_null }))
            })
            .collect();
        binder.exit_type_parameters(entered);
        binder.exit_type_parameters(around);
        StatedPart {
            kind: NestedTypeKind::of(declaration),
            site: (binder.source_unit, declaration.name_span),
            quoted: part_name(binder, declaration),
            // The two words of `private protected` name one accessibility in either order.
            accessibility: if is_private_protected(&declaration.modifiers) {
                Some((Accessibility::Private, true))
            } else {
                written_accessibility(&declaration.modifiers).map(|accessibility| (accessibility, false))
            },
            base,
            type_parameters: type_parameter_names(declaration),
            constraints,
            variance: crate::program::variance::interface_variance(declaration, 0),
        }
    }
}

/// The first part of a type, completed by what later parts state and it does not, with the
/// disagreements that have been reported.
struct FirstPart {
    part: StatedPart,
    accessibility: bool,
    base: bool,
    names: bool,
    constraints: BTreeSet<usize>,
}

/// The parts of the types that share one name and one number of type parameters. A class and a
/// struct of one name are two types, and their clash is an error of its own.
#[derive(Default)]
pub(crate) struct Parts(Vec<FirstPart>);

impl Parts {
    /// Whether a type of this kind has a part already.
    pub(crate) fn holds(&self, kind: NestedTypeKind) -> bool {
        self.0.iter().any(|first| first.part.kind == kind)
    }

    /// Adds the next part in the order of the source, and answers the errors that it brings.
    pub(crate) fn add(&mut self, part: StatedPart) -> Vec<(usize, Diagnostic)> {
        let Some(first) = self.0.iter_mut().find(|first| first.part.kind == part.kind) else {
            self.0.push(FirstPart {
                part, accessibility: false, base: false, names: false, constraints: BTreeSet::new(),
            });
            return Vec::new();
        };
        let mut kinds = Vec::new();
        first.check_partial_variance(&part, &mut kinds);
        let name = &first.part.quoted;
        if disagree(&mut first.part.accessibility, part.accessibility, PartialEq::eq) && !first.accessibility {
            first.accessibility = true;
            kinds.push(DiagnosticKind::PartialDeclarationsConflictingAccessibility { name: name.clone() });
        }
        if first.part.type_parameters != part.type_parameters && !first.names {
            first.names = true;
            kinds.push(DiagnosticKind::PartialDeclarationsTypeParameterNames { name: name.clone() });
        }
        if disagree(&mut first.part.base, part.base, same_type) && !first.base {
            first.base = true;
            kinds.push(DiagnosticKind::PartialDeclarationsDifferentBases { name: name.clone() });
        }
        // A part may leave out the constraints altogether. Two parts that write any have to
        // constrain the same type parameters, each one alike.
        if first.part.constraints.is_empty() {
            first.part.constraints = part.constraints;
        } else if !part.constraints.is_empty() {
            for (index, parameter) in first.part.type_parameters.iter().enumerate() {
                let alike = match (first.part.constraints.get(&index), part.constraints.get(&index)) {
                    (Some(first), Some(second)) => equivalent(first, second),
                    (first, second) => first.is_none() && second.is_none(),
                };
                if !alike && first.constraints.insert(index) {
                    kinds.push(DiagnosticKind::PartialDeclarationsInconsistentConstraints {
                        name: name.clone(),
                        parameter: parameter.clone(),
                    });
                }
            }
        }
        let (unit, span) = first.part.site;
        kinds.into_iter().map(|kind| (unit, Diagnostic::new(kind, span))).collect()
    }
}

/// Whether two parts state different things. What only the later one states counts for the type.
fn disagree<T>(first: &mut Option<T>, later: Option<T>, alike: impl Fn(&T, &T) -> bool) -> bool {
    let Some(later) = later else { return false };
    match first {
        Some(first) => !alike(first, &later),
        None => {
            *first = Some(later);
            false
        }
    }
}

/// Whether two parts name one type. Two tuple types whose elements have other names are two types,
/// although each converts to the other (ECMA-334 7th ed 10.2.2, Identity conversion).
fn same_type(first: &TypeSymbol, later: &TypeSymbol) -> bool {
    first == later && first.has_element_names_of(later)
}

/// Two sets of constraints are equivalent if they contain the same members (ECMA-334 4th ed 25.7,
/// Constraints).
fn equivalent(first: &StatedConstraints, second: &StatedConstraints) -> bool {
    let (one, other) = (&first.declared, &second.declared);
    let holds = |types: &[TypeSymbol], ty: &TypeSymbol| types.iter().any(|stated| same_type(stated, ty));
    first.not_null == second.not_null
        && one.reference_type == other.reference_type
        && one.value_type == other.value_type
        && one.unmanaged == other.unmanaged
        && one.default_constructor == other.default_constructor
        && one.types.iter().all(|ty| holds(&other.types, ty))
        && other.types.iter().all(|ty| holds(&one.types, ty))
}

pub(crate) fn method_constraints_agree(first: &TypeParameterConstraints, second: TypeParameterConstraints) -> bool {
    equivalent(
        &StatedConstraints { declared: first.clone(), not_null: false },
        &StatedConstraints { declared: second, not_null: false },
    )
}
