use super::{Binder, BoundExpr, BoundExprKind, ScopeId, without_parentheses};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::types::TypeSymbol;
use alloc::vec::Vec;
use lamella_syntax::ast::{Expr, ExprKind};
use lamella_syntax::span::Span;
use lamella_syntax::version::LanguageVersion;

#[derive(Debug, Default)]
pub(super) struct LocalAddresses {
    by_reference: bool,
    pub(super) captured: bool,
    spans: Vec<Span>,
}

impl Binder {
    pub(super) fn record_fixed_reference_parameters(&mut self) {
        let (Some(scope), Some(method)) = (self.innermost_scope_id(), &self.current_method) else {
            return;
        };
        for name in method
            .ref_parameter_names
            .iter()
            .chain(&method.out_parameter_names)
        {
            self.fixed_addresses
                .entry(scope)
                .or_default()
                .entry(name.clone())
                .or_default()
                .by_reference = true;
        }
    }

    /// Classifies the variable under the address operator (ECMA-334 2nd ed 25.3 and
    /// 25.6, 4th ed 27.3 and 27.6, C# 3.0 spec, 18.3 and 18.6, C# 4.0 spec, 18.3
    /// and 18.6, ECMA-334 5th ed 23.4 and 23.7, 6th ed 22.4 and 22.7, and
    /// 7th ed 23.4 and 23.7).
    pub(crate) fn check_fixed_address(&mut self, syntax: &Expr, init: &BoundExpr) {
        let syntax = without_parentheses(syntax);
        let (ExprKind::AddressOf(_), BoundExprKind::AddressOf { operand }) =
            (&syntax.kind, &init.kind)
        else {
            return;
        };
        let mut variable = operand.as_ref();
        while let BoundExprKind::FieldAccess {
            receiver,
            field: Some(field),
            ..
        } = &variable.kind
        {
            if field.is_static || !self.is_value_type(&receiver.ty) {
                return;
            }
            variable = receiver;
        }
        match &variable.kind {
            BoundExprKind::Local(name) => {
                let Some((depth, _)) = self.lookup_local_depth(name) else {
                    return;
                };
                if self
                    .const_locals
                    .get(name.as_ref())
                    .is_some_and(|(_, _, level)| *level == depth + 1)
                    || self
                        .ref_locals
                        .get(name.as_ref())
                        .is_some_and(|(_, level)| *level == depth + 1)
                {
                    return;
                }
                let local = self
                    .fixed_addresses
                    .entry(self.scope_ids[depth])
                    .or_default()
                    .entry(name.clone())
                    .or_default();
                local.spans.push(syntax.span);
            }
            BoundExprKind::Dereference { operand }
            | BoundExprKind::ElementAccess {
                receiver: operand, ..
            } if matches!(operand.ty, TypeSymbol::Pointer(_)) => {
                self.report(Diagnostic::new(
                    DiagnosticKind::AlreadyFixedAddress,
                    syntax.span,
                ));
            }
            _ => {}
        }
    }

    /// A later capture can change the storage of an earlier address. C# 3.0 spec,
    /// 7.14.4.1 and C# 4.0 spec, 7.15.5.1 permit pinning that storage. ECMA-334
    /// 4th ed 27.6, 5th ed 23.7, 6th ed 22.7 and 7th ed 23.7 prohibit it.
    pub(super) fn finish_fixed_addresses(&mut self, scope: ScopeId) {
        let Some(locals) = self.fixed_addresses.remove(&scope) else {
            return;
        };
        let version = self.language_version();
        for (name, local) in locals {
            if local.by_reference {
                continue;
            }
            if !local.captured || version >= LanguageVersion::CSharp8 {
                for &span in &local.spans {
                    self.report(Diagnostic::new(DiagnosticKind::AlreadyFixedAddress, span));
                }
            }
            if local.captured
                && !matches!(version, LanguageVersion::CSharp3 | LanguageVersion::CSharp4)
                && let Some(&first) = local.spans.iter().min_by_key(|span| span.start)
            {
                self.report(Diagnostic::new(
                    DiagnosticKind::AddressOfCapturedLocal(name),
                    first,
                ));
            }
        }
    }
}
