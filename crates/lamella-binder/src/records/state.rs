//! Select the instance fields declared by the record's source parts.

use crate::bind::bind_type;
use crate::symbols::{TypeInfo, mangled_arity, unmangled_type_name};
use crate::{Binder, Diagnostic, DiagnosticKind, TypeSymbol};
use alloc::boxed::Box;
use alloc::vec::Vec;
use lamella_syntax::ast::{Member, Modifier, TypeDecl, TypeNamePart, TypeRef, TypeRefKind, is_auto_property};
use lamella_syntax::span::Span;

// Check the shared type once for all the names in a field declaration.
// Automatic properties, including positional ones, also declare storage.
// Only a pointer at the top level is forbidden (C# 9 proposal, Records,
// Members of a record type).
pub(super) fn check_pointer_fields(binder: &mut Binder, declaration: &TypeDecl) {
    for member in &declaration.members {
        let (modifiers, ty) = match member {
            Member::Field { modifiers, ty, .. } => (modifiers, ty),
            Member::Property {
                modifiers,
                ty,
                getter,
                setter,
                ..
            } if is_auto_property(modifiers, getter.as_ref(), setter.as_ref(), false) => (modifiers, ty),
            _ => continue,
        };
        if matches!(ty.kind, TypeRefKind::Pointer(_))
            && !modifiers.contains(&Modifier::Static)
            && !modifiers.contains(&Modifier::Const)
        {
            let pointer = binder.canonicalize(&bind_type(ty));
            let kind = DiagnosticKind::RecordPointerField {
                ty: crate::bound::type_display(&pointer),
            };
            binder.report(Diagnostic::new(kind, ty.span));
        }
    }
}

// The model includes the fields behind automatic properties and events.
// The primary signature is present here, but the generated properties
// still belong to the expansion of the header (C# 9 proposal, Records,
// Equality members and Copy and Clone members).
pub(super) fn record_state(
    info: &TypeInfo,
    span: Span,
    header_start: usize,
    choices: &mut super::RecordMemberChoices<'_>,
) {
    for (index, field) in info.fields.iter().enumerate() {
        if field.is_static {
            continue;
        }
        let Some(ty) = field_type(&field.ty, span) else { continue };
        // The declaration range counts static fields too. Only the fields
        // retained here can precede the generated backing fields.
        if index < header_start {
            choices.fields_before_positions += 1;
        }
        choices.fields.push((field.name.clone(), ty));
    }
}

// Use the type that matched the written members for every generated
// reference to the record (C# 9 proposal, Records, Equality members and
// Copy and Clone members). Even a record without type parameters needs
// the arguments of its enclosing types.
pub(super) fn record_self_type(own: &TypeSymbol, group: &super::RecordGroup<'_>) -> Option<TypeRef> {
    if !matches!(own, TypeSymbol::Instantiation { .. }) {
        return None;
    }
    let part = group.parts[group.primary.unwrap_or(0)].declaration;
    field_type(own, part.record.as_ref()?.keyword_span)
}

// The comparer is bound in the part that owns the generated bodies. Use
// the resolved type because the same alias can mean something else there.
pub(super) fn field_type(ty: &TypeSymbol, span: Span) -> Option<TypeRef> {
    let kind = match ty {
        TypeSymbol::Special(special) => {
            let (namespace, name) = special.full_name();
            TypeRefKind::Name(alloc::vec![namespace.into(), name.into()])
        }
        TypeSymbol::Named(parts) => TypeRefKind::Name(parts.to_vec()),
        TypeSymbol::Parameter(parameter) => TypeRefKind::Name(alloc::vec![parameter.name.clone()]),
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => {
            let mut parts = Vec::with_capacity(definition.len());
            let mut remaining = arguments.iter();
            for (i, part) in definition.iter().enumerate() {
                // The enclosing names carry their arities. The final name
                // has no suffix and takes the remaining arguments.
                let count = if i + 1 == definition.len() {
                    remaining.len()
                } else {
                    mangled_arity(part)
                };
                parts.push(TypeNamePart {
                    name: unmangled_type_name(part),
                    arguments: remaining
                        .by_ref()
                        .take(count)
                        .map(|arg| field_type(arg, span))
                        .collect::<Option<_>>()?,
                });
            }
            TypeRefKind::Generic { parts }
        }
        TypeSymbol::Array { element, rank } => TypeRefKind::Array {
            element: Box::new(field_type(element, span)?),
            rank: *rank,
        },
        TypeSymbol::Pointer(element) => TypeRefKind::Pointer(Box::new(field_type(element, span)?)),
        // The declaration reports the error. A comparer for an invalid
        // field would only add diagnostics in generated code.
        TypeSymbol::ByRef(_) | TypeSymbol::Error => return None,
    };
    Some(TypeRef {
        kind,
        span,
        verbatim_name: false,
    })
}
