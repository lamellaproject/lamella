//! Choose the ToString method for a derived record and locate diagnostics
//! on the declaration that supplies or inherits it.

use super::{RecordMemberChoices, RecordRole, matching_record_member};
use crate::symbols::TypeInfo;
use crate::{Binder, Diagnostic, DiagnosticKind, Model, TypeSymbol};
use lamella_syntax::ast::{Member, Modifier, TypeDecl};
use lamella_syntax::span::Span;
use lamella_syntax::version::{Feature, LanguageVersion};

// The first pass has only the written methods of local records. Walk
// through records that leave ToString to the compiler. Stop at the first
// declaration with the right signature, even if it leaves the slot open.
fn sealed_owner(model: &Model, base: &TypeSymbol) -> Option<TypeSymbol> {
    for (owner, info) in model.base_class_chain(base).resolved() {
        if let Some(method) = info.methods_named("ToString").find(|method| {
            matching_record_member(method) && !method.is_static && method.parameters.is_empty()
        }) {
            return method.is_sealed.then_some(owner);
        }
    }
    None
}

pub(super) fn inherit(model: &Model, info: &TypeInfo, choices: &mut RecordMemberChoices<'_>) {
    if info.base.as_ref().and_then(|base| sealed_owner(model, base)).is_some() {
        choices.written.insert(RecordRole::ToString);
    }
}

// A sealed record already prevents further overrides (C# 9 proposal,
// Records, Printing members, PrintMembers and ToString methods).
pub(super) fn check_method(
    binder: &mut Binder,
    role: RecordRole,
    sealed: bool,
    modifiers: &[Modifier],
    name: Span,
) {
    if role == RecordRole::ToString
        && !sealed
        && modifiers.contains(&Modifier::Sealed)
        && modifiers.contains(&Modifier::Override)
        && !modifiers.contains(&Modifier::Static)
    {
        binder.gate_feature(Feature::SealedRecordToString, name);
    }
}

// A local override gets the version diagnostic at its declaration.
// For a library override the only source location is in the client.
pub(super) fn check_base(binder: &mut Binder, declaration: &TypeDecl, base: &TypeSymbol) {
    if binder.language_version() == LanguageVersion::CSharp9
        && let Some(owner) = sealed_owner(binder.model(), base)
        && binder.model().get_by_symbol(&owner).is_some_and(|info| info.is_external)
    {
        binder.report(Diagnostic::new(DiagnosticKind::RecordInheritsSealedToString, declaration.name_span));
    }
}

pub(crate) fn override_span(declaration: &TypeDecl, member: &Member, fallback: Span) -> Span {
    if declaration.record.is_some()
        && let Member::Method { name, name_span, parameters, type_parameters, is_vararg: false, .. } = member
        && name.as_ref() == "ToString" && parameters.is_empty() && type_parameters.is_empty()
    {
        return *name_span;
    }
    fallback
}
