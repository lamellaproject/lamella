//! Check written copy constructors and mark generated copies that set required members.

use super::{RecordGroup, RecordLayout, RecordMemberChoices, RecordRole, TypeKey, named_symbol};
use crate::bound::{BoundExpr, MethodReference};
use crate::declaration::accessibility_of;
use crate::diagnostic::DiagnosticPhase;
use crate::{Accessibility, Binder, Diagnostic, DiagnosticKind, MethodSymbol, SpecialType, TypeSymbol};
use alloc::boxed::Box;
use alloc::vec::Vec;
use lamella_syntax::ast::{
    Attribute, AttributeSection, CompilationUnit, ConstructorInitializer, ConstructorInitializerKind, Member,
    Modifier, Parameter, QualifiedName, TypeDecl, TypeKind, alias_qualifier_part,
};
use lamella_syntax::span::Span;

// A primary constructor with one parameter of the record's own type
// conflicts with the synthesized copy constructor (C# 9 proposal, Records,
// Primary Constructor and Copy and Clone members). Compare the resolved
// parameter type even when the parameter is passed by reference.
pub(super) fn choose_copy_constructor(
    own: &TypeSymbol,
    primary: &MethodSymbol,
    group: &RecordGroup<'_>,
    units: &mut [CompilationUnit],
    choices: &mut RecordMemberChoices<'_>,
) {
    let [parameter] = primary.parameters.as_slice() else { return };
    let ty = match parameter {
        TypeSymbol::ByRef(element) => element.as_ref(),
        _ => parameter,
    };
    if ty != own || group.parts[0].declaration.kind != TypeKind::Class {
        return;
    }
    // A written copy can also duplicate the primary constructor. In that
    // case the duplicate error belongs to the written constructor alone.
    if !choices.written.insert(RecordRole::Copy)
        || (parameter == own && choices.written.contains(&RecordRole::Primary))
    {
        return;
    }
    let first = group.parts[0].in_copy(units);
    let layout = first.record.as_mut().unwrap().layout.as_mut().unwrap();
    layout.primary_copy_conflict = true;
}

pub(super) fn report_primary_conflict(binder: &mut Binder, declaration: &TypeDecl, layout: &RecordLayout) {
    if layout.primary_copy_conflict {
        binder.report(Diagnostic::new(DiagnosticKind::RecordPrimaryCopyConflict, declaration.name_span));
    }
}

// Put the marker on the generated declaration so binding and emission see
// the same constructor contract. A required member can come from another
// part or a base record (C# 11 proposal, Required Members, `SetsRequiredMembersAttribute`).
pub(super) fn mark_required_copy(
    binder: &Binder,
    (namespace, name): &TypeKey,
    group: &RecordGroup<'_>,
    units: &mut [CompilationUnit],
) {
    if !binder.has_required_members_in_chain(&named_symbol(namespace, name)) {
        return;
    }
    let ty = group.parts[group.primary.unwrap_or(0)].in_copy(units);
    let Some(layout) = ty.record.as_ref().and_then(|record| record.layout.as_ref()) else {
        return;
    };
    for (member, role) in ty.members.iter_mut().zip(&layout.roles).skip(layout.written) {
        if let (Member::Constructor { attributes, span, .. }, Some(RecordRole::Copy)) = (member, role) {
            attributes.push(required_copy_attribute(*span));
        }
    }
}

fn required_copy_attribute(span: Span) -> AttributeSection {
    let parts = alloc::vec![
        alias_qualifier_part("global"),
        "System".into(),
        "Diagnostics".into(),
        "CodeAnalysis".into(),
        "SetsRequiredMembersAttribute".into(),
    ];
    let name = QualifiedName {
        part_spans: alloc::vec![span; parts.len()],
        parts,
        last_verbatim: true,
        span,
    };
    AttributeSection {
        target: None,
        attributes: alloc::vec![Attribute {
            name,
            arguments: alloc::vec![],
            span,
        }],
        span,
    }
}

pub(super) fn check_record_copy(
    binder: &mut Binder,
    name: &str,
    modifiers: &[Modifier],
    initializer: Option<&ConstructorInitializer>,
    name_span: Span,
    sealed: bool,
) {
    let access = accessibility_of(modifiers);
    let signature = || {
        let owner = binder.short_type_display(&binder.current_type_as_value());
        alloc::format!("{owner}.{name}({owner})").into_boxed_str()
    };
    if !sealed && !matches!(access, Accessibility::Public | Accessibility::Protected) {
        binder.report(Diagnostic::new(
            DiagnosticKind::RecordCopyAccess {
                constructor: signature(),
            },
            name_span,
        ));
    } else if sealed && modifiers.contains(&Modifier::Protected) {
        binder.report(Diagnostic::new(
            DiagnosticKind::ProtectedMemberInSealedRecord { member: signature() },
            name_span,
        ));
    }

    // Only a root copy can omit the initializer and call object().
    // A derived copy needs the result of overload resolution for a
    // written call (C# 9 proposal, Records, Copy and Clone members).
    if has_base_record(binder, &binder.current_type_as_value()) {
        if initializer.is_none() {
            invalid_initializer(binder, name_span);
        }
    } else if let Some(init) = initializer
        && (init.kind == ConstructorInitializerKind::This || !init.arguments.is_empty())
    {
        invalid_initializer(binder, init.span);
    }
}

fn has_base_record(binder: &Binder, owner: &TypeSymbol) -> bool {
    binder
        .type_info_of(owner)
        .and_then(|info| info.base.clone())
        .is_some_and(|base| base.fold_builtin() != TypeSymbol::Special(SpecialType::Object))
}

fn invalid_initializer(binder: &mut Binder, span: Span) {
    binder.report(Diagnostic {
        kind: DiagnosticKind::RecordCopyInitializer,
        span,
        phase: DiagnosticPhase::Body,
    });
}

fn is_written_copy(declaration: &TypeDecl, initializer: &ConstructorInitializer) -> bool {
    let Some(layout) = declaration
        .record
        .as_ref()
        .and_then(|record| record.layout.as_ref())
    else {
        return false;
    };
    declaration.kind == TypeKind::Class
        && declaration
            .members
            .iter()
            .zip(&layout.roles)
            .take(layout.written)
            .any(|(member, role)| {
                *role == Some(RecordRole::Copy)
                    && matches!(member, Member::Constructor { initializer: Some(init), .. }
                    if core::ptr::eq(init, initializer))
            })
}

impl Binder {
    // An overload that takes the derived record can win over the base
    // copy. Check the selected constructor even for a single argument
    // (C# 9 proposal, Records, Copy and Clone members). A call to the
    // copy itself gets its own circular call diagnostic.
    pub(crate) fn bind_checked_chain(
        &mut self,
        enclosing: &TypeSymbol,
        declaration: &TypeDecl,
        parameters: &[(Box<str>, TypeSymbol)],
        syntax: &[Parameter],
        initializer: &ConstructorInitializer,
    ) -> Option<(MethodReference, Vec<BoundExpr>, Vec<BoundExpr>)> {
        let call = self.bind_chain_with_parameters(enclosing, parameters, syntax, initializer);
        if is_written_copy(declaration, initializer)
            && has_base_record(self, enclosing)
            && !call.as_ref().is_some_and(|(method, _, _)| {
                !method.is_vararg && method.parameters == core::slice::from_ref(&method.declaring_type)
            })
        {
            invalid_initializer(self, initializer.span);
        }
        call
    }
}
