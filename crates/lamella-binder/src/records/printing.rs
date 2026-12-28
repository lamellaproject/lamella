//! Select the stack check and the field receivers for a record's printer.

use super::matching_record_member;
use crate::symbols::{TypeInfo, TypeKind};
use crate::{Accessibility, Model, SpecialType, TypeSymbol};
use alloc::boxed::Box;
use alloc::collections::BTreeSet;

// Calling ToString on a boxed copy loses any writes to the receiver.
// Use the field itself when the printer can call the override directly.
// A method that hides ToString does not occupy that slot (C# 9 proposal,
// Records, Printing members).
pub(super) fn mutable_print_fields(model: &Model, record: &TypeInfo) -> BTreeSet<Box<str>> {
    let mut names = BTreeSet::new();
    for field in &record.fields {
        if field.is_static || field.is_readonly || field.accessibility != Accessibility::Public {
            continue;
        }
        let direct = match &field.ty {
            TypeSymbol::Parameter(parameter) => record.type_parameters.iter()
                .position(|p| p == parameter.as_ref())
                .and_then(|index| record.constraints_on(index))
                .is_some_and(|constraints| constraints.value_type),
            TypeSymbol::Named(_) | TypeSymbol::Instantiation { .. } => {
                model.get_by_symbol(&field.ty).is_some_and(|ty| {
                    ty.kind == TypeKind::Struct && ty.methods_named("ToString").any(|method| {
                        method.is_override && method.parameters.is_empty() && method.type_parameters.is_empty()
                    })
                })
            }
            _ => false,
        };
        if direct {
            names.insert(field.name.clone());
        }
    }
    names
}

pub(super) fn has_stack_guard(model: &Model) -> bool {
    let Some(helpers) = model.get("System.Runtime.CompilerServices", "RuntimeHelpers") else {
        return false;
    };
    let visible = |access| match access {
        Accessibility::Public => true,
        Accessibility::Internal | Accessibility::ProtectedInternal => {
            !helpers.is_external || helpers.internals_visible
        }
        _ => false,
    };
    visible(helpers.accessibility)
        && helpers
            .methods_named("EnsureSufficientExecutionStack")
            .any(|method| {
                matching_record_member(method)
                    && visible(method.accessibility)
                    && method.is_static
                    && method.parameters.is_empty()
                    && method.return_type == TypeSymbol::Special(SpecialType::Void)
            })
}
