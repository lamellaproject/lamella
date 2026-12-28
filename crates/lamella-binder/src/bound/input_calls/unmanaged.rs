//! Unmanaged entry points require unmanaged parameter and return types
//! (C# 9 proposal, Function Pointers).

use crate::bound::{Binder, BoundAttribute};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::types::TypeSymbol;
use lamella_syntax::ast::{Member, ParameterModifier, TypeRefKind};
use lamella_syntax::version::LanguageVersion;

impl Binder {
    /// Check the resolved attribute and constructor so aliases work and a
    /// different attribute with the same simple name has no effect.
    pub(crate) fn check_unmanaged_references(&mut self, member: &Member, attribute: &BoundAttribute) {
        let Member::Method { return_type, parameters, .. } = member else { return };
        // Earlier versions treat this as an ordinary attribute
        // (ECMA-334 7th ed 22.5.1, General).
        if self.language_version() < LanguageVersion::CSharp8 || !attribute.constructor.parameters.is_empty() {
            return;
        }
        let TypeSymbol::Named(parts) = &attribute.class else { return };
        if !parts.iter().map(|part| &**part).eq([
            "System", "Runtime", "InteropServices", "UnmanagedCallersOnlyAttribute",
        ]) {
            return;
        }
        if matches!(return_type.kind, TypeRefKind::ByRef { .. }) {
            self.report(Diagnostic::new(DiagnosticKind::UnmanagedCallersOnlyReference, return_type.span));
        }
        for parameter in parameters {
            if matches!(parameter.modifier, Some(ParameterModifier::In | ParameterModifier::Ref | ParameterModifier::Out)) {
                self.report(Diagnostic::new(DiagnosticKind::UnmanagedCallersOnlyReference, parameter.span));
            }
        }
    }
}
