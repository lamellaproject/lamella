//! Select a delegate target from the methods of all participating imports.

use super::{
    Binder, BoundExpr, BoundExprKind, ClosedFrom, DelegateErrors, DiagnosticKind, MethodSymbol,
    TypeSymbol, best_candidate,
};
use alloc::{boxed::Box, vec::Vec};

impl Binder {
    pub(super) fn select_group_target(
        &self,
        argument: &BoundExpr,
        delegate: &TypeSymbol,
        filter_return: bool,
    ) -> Result<(TypeSymbol, MethodSymbol, Option<Box<ClosedFrom>>), DiagnosticKind> {
        let Some(declarations) = self.imported_declarations(argument) else {
            return self.select_delegate_target(argument, delegate, filter_return);
        };
        let no_match = || Self::no_delegate_target(argument, delegate);
        let invoke = self
            .delegate_invoke_signature(delegate)
            .ok_or_else(no_match)?;
        let BoundExprKind::MethodGroup { name, .. } = &argument.kind else {
            return Err(no_match());
        };
        let explicit = super::super::explicit_group_arguments(&argument.ty);
        let mut errors = DelegateErrors::default();
        let mut candidates = Vec::new();
        for (owner, methods) in declarations {
            for method in methods {
                if method
                    .signature_parameter_modes()
                    .ne(invoke.signature_parameter_modes())
                {
                    continue;
                }
                if let Some(candidate) = self.delegate_candidate(
                    &owner,
                    method,
                    &invoke,
                    None,
                    &invoke.parameters,
                    explicit,
                    filter_return,
                    &mut errors,
                ) {
                    candidates.push((owner.clone(), candidate));
                }
            }
        }
        if candidates.is_empty() {
            return Err(errors
                .constraint
                .or(errors.inference)
                .unwrap_or_else(no_match));
        }
        let methods: Vec<_> = candidates.iter().map(|(_, (method, _))| method).collect();
        let chosen = best_candidate(
            self,
            &methods,
            &invoke.parameters,
            &[],
            self.language_version,
        )
        .ok_or_else(|| DiagnosticKind::AmbiguousCall {
            method: name.clone(),
        })?;
        let index = methods
            .iter()
            .position(|&m| core::ptr::eq(m, chosen))
            .unwrap();
        let (owner, (method, origin)) = candidates.swap_remove(index);
        Ok((owner, method, origin))
    }
}
