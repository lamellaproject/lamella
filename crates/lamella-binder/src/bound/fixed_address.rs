use super::{Binder, BoundExpr, BoundExprKind, MemberResolution, ScopeId, without_parentheses};
use crate::conversion::has_implicit_conversion;
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::special::SpecialType;
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::vec::Vec;
use lamella_syntax::ast::{Expr, ExprKind, Parameter, Stmt};
use lamella_syntax::span::Span;
use lamella_syntax::version::{Feature, LanguageVersion};

#[derive(Debug, Default)]
pub(super) struct LocalAddresses {
    by_reference: bool,
    pub(super) captured: bool,
    pinned: Vec<Span>,
    first_unpinned: Option<Span>,
}

impl Binder {
    /// Check the whole method because the address and the anonymous method
    /// can occur in separate blocks.
    pub(super) fn method_contains_unsafe_code(&self, expression: Span) -> bool {
        let body = self.method_body_scopes[1]
            .and_then(|scope| self.scope_span(scope))
            .unwrap_or(expression);
        self.current_method.is_some() && self.unsafe_regions.as_ref().is_none_or(|regions| {
            regions.iter().any(|region| region.start < body.end && body.start < region.end)
        })
    }

    /// An outer variable becomes moveable when an anonymous method captures
    /// it (ECMA-334 4th ed 14.5.15.3.1, Captured outer variables, and 27.5.4,
    /// The address-of operator). Bind the block in its own scope to distinguish
    /// references to outer variables from uses of its parameters and locals.
    pub(super) fn record_anonymous_captures(&mut self, parameters: &[Parameter], body: &Stmt) {
        self.quietly(|binder| {
            binder.enter_scope();
            binder.push_function_frame(None, false);
            for parameter in parameters {
                let ty = binder.resolve_type_ref(&parameter.ty);
                binder.declare_local(&parameter.name, ty);
            }
            let handlers = binder.enter_function_body();
            binder.merge_next_scope_into_current();
            binder.bind_statement(body);
            binder.exit_function_body(handlers);
            binder.pop_function_frame();
            binder.exit_scope();
        });
    }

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

    /// A fixed initializer can pin the variable that follows its leading
    /// ampersand (ECMA-334 2nd ed 25.6, The fixed statement).
    pub(crate) fn check_fixed_address(&mut self, syntax: &Expr, init: &BoundExpr) {
        let address = without_parentheses(syntax);
        let (ExprKind::AddressOf(_), BoundExprKind::AddressOf { operand }) =
            (&address.kind, &init.kind)
        else {
            return;
        };
        self.check_address_storage(operand, address.span, true);
    }

    /// A struct field shares the storage of its receiver. Follow the receiver
    /// to decide whether the variable needs pinning (ECMA-334 2nd ed 25.3,
    /// Fixed and moveable variables, and 25.6, The fixed statement).
    pub(super) fn check_address_storage(&mut self, mut variable: &BoundExpr, span: Span, pinning: bool) {
        loop {
            match &variable.kind {
                BoundExprKind::Checked(inner) | BoundExprKind::Unchecked(inner) => variable = inner,
                BoundExprKind::FieldAccess { receiver, field: Some(field), .. }
                    if !field.is_static && self.is_value_type(&receiver.ty) =>
                {
                    variable = receiver;
                }
                _ => break,
            }
        }
        if variable.ty.is_error() {
            return;
        }
        let moveable = match &variable.kind {
            BoundExprKind::Local(name) => {
                let Some((depth, declaration)) = self.local_declaration(name) else {
                    return;
                };
                if declaration.constant.is_some() {
                    return;
                }
                if declaration.reference.is_some() {
                    true
                } else {
                    let local = self
                        .fixed_addresses
                        .entry(self.scope_ids[depth])
                        .or_default()
                        .entry(name.clone())
                        .or_default();
                    if pinning {
                        local.pinned.push(span);
                        return;
                    }
                    if local.first_unpinned.is_none_or(|first| span.start < first.start) {
                        local.first_unpinned = Some(span);
                    }
                    local.by_reference
                }
            }
            BoundExprKind::Dereference { operand }
            | BoundExprKind::ElementAccess { receiver: operand, .. } => {
                !matches!(operand.ty, TypeSymbol::Pointer(_))
            }
            BoundExprKind::FieldAccess { .. } | BoundExprKind::This | BoundExprKind::RefValue { .. } => true,
            _ => return,
        };
        if moveable && !pinning {
            self.report(Diagnostic::new(DiagnosticKind::MoveableVariableAddress, span));
        } else if !moveable && pinning {
            self.report(Diagnostic::new(DiagnosticKind::AlreadyFixedAddress, span));
        }
    }

    /// A variable's address, an array or a string supplies a pointer that must
    /// convert implicitly to the declared type (ECMA-334 2nd ed 25.6, The fixed
    /// statement). C# 7.3 adds the pinnable pattern for other types (ECMA-334
    /// 7th ed 23.7, The fixed statement). An initializer that matches none of
    /// these forms draws CS8385.
    ///
    pub(crate) fn check_fixed_initializer(
        &mut self,
        syntax: &Expr,
        init: &BoundExpr,
        target: &TypeSymbol,
    ) {
        let mut error_span = syntax.span;
        // A wrapped address first binds as an ordinary expression. Remove only
        // its own error so that an address inside an index keeps its diagnostic.
        if self.language_version >= LanguageVersion::CSharp8
            && matches!(syntax.kind, ExprKind::Parenthesized(_) | ExprKind::Cast { .. })
        {
            let outer = without_parentheses(syntax);
            let mut address = outer;
            while let ExprKind::Cast { operand, .. } = &address.kind {
                address = without_parentheses(operand);
            }
            if matches!(address.kind, ExprKind::AddressOf(_))
                && let Some(index) = self.diagnostics.iter().rposition(|d| {
                    d.span == address.span && matches!(d.kind, DiagnosticKind::MoveableVariableAddress)
                })
            {
                self.diagnostics.remove(index);
                error_span = outer.span;
            }
        }
        let pointer = match &init.ty {
            TypeSymbol::Error => return,
            TypeSymbol::Pointer(_) if matches!(init.kind, BoundExprKind::AddressOf { .. }) => {
                Some(init.ty.clone())
            }
            TypeSymbol::Array { element, .. } => {
                if element.is_error() {
                    return;
                }
                Some(TypeSymbol::Pointer(element.clone()))
            }
            TypeSymbol::Special(SpecialType::String) => {
                Some(TypeSymbol::Pointer(Box::new(TypeSymbol::Special(SpecialType::Char))))
            }
            _ => None,
        };
        if let Some(pointer) = pointer {
            let span = without_parentheses(syntax).span;
            if matches!(target, TypeSymbol::Pointer(element) if !element.is_error())
                && !has_implicit_conversion(&pointer, target)
                && !self.diagnostics.iter().any(|d| {
                    d.span == span && matches!(
                        d.kind,
                        DiagnosticKind::MoveableVariableAddress | DiagnosticKind::AlreadyFixedAddress
                    )
                })
            {
                self.report_no_implicit_conversion(&pointer, target, span);
            }
            return;
        }
        if self.has_pinnable_pattern(&init.ty, syntax.span) {
            self.gate_feature(Feature::ExtensibleFixedStatement, syntax.span);
        } else if self.language_version < LanguageVersion::CSharp8
            || !self.diagnostics.iter().any(|d| {
                syntax.span.start <= d.span.start && d.span.end <= syntax.span.end
                    && matches!(d.kind, DiagnosticKind::MoveableVariableAddress)
            })
        {
            self.report(Diagnostic::new(DiagnosticKind::NotFixable, error_span));
        }
    }

    /// Whether `ty` has the pinnable pattern: an accessible instance method `GetPinnableReference` that an empty
    /// argument list selects, with no parameters, returning a variable by reference (`ref` or `ref readonly`).
    fn has_pinnable_pattern(&mut self, ty: &TypeSymbol, span: Span) -> bool {
        const NAME: &str = "GetPinnableReference";
        self.quietly(|binder| {
            if !matches!(binder.resolve_member(ty, NAME), MemberResolution::MethodGroup) {
                return false;
            }
            let Some(method) = binder.resolve_instance_method(ty, NAME, span) else {
                return false;
            };
            if method.is_static
                || method.is_vararg
                || !method.parameters.is_empty()
                || !matches!(method.return_type, TypeSymbol::ByRef(_))
            {
                return false;
            }
            binder.type_info_of(&method.declaring_type).is_some_and(|info| {
                info.methods_named(NAME).any(|candidate| {
                    candidate.parameters.is_empty()
                        && !candidate.is_static
                        && binder.is_accessible(&method.declaring_type, candidate.accessibility)
                })
            })
        })
    }

    /// The binder can encounter an address before it sees the capture that
    /// makes the variable moveable (ECMA-334 4th ed 27.5.4, The address-of
    /// operator). C# 3 and 4 allow pinning the captured variable
    /// (C# 3.0 spec, 7.14.4.1, Captured outer variables).
    /// C# 5 forbids it again (ECMA-334 5th ed 12.16.6.2, Captured outer variables).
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
                for &span in &local.pinned {
                    // Only now do we know the local needs no pinning. Its address
                    // cannot serve as an initializer, so keep just the storage
                    // error at that address (ECMA-334 2nd ed 25.6, The fixed statement).
                    if let Some(error) = self.diagnostics.iter_mut().rev().find(|d| {
                        d.span == span && matches!(d.kind, DiagnosticKind::ExplicitConversionExists { .. })
                    }) {
                        error.kind = DiagnosticKind::AlreadyFixedAddress;
                    } else {
                        self.report(Diagnostic::new(DiagnosticKind::AlreadyFixedAddress, span));
                    }
                }
            }
            if !local.captured {
                continue;
            }
            let can_pin = matches!(version, LanguageVersion::CSharp3 | LanguageVersion::CSharp4);
            let forbidden = local.pinned.iter().copied().filter(|_| !can_pin);
            if let Some(first) = forbidden.chain(local.first_unpinned).min_by_key(|span| span.start) {
                self.report(Diagnostic::new(
                    DiagnosticKind::AddressOfCapturedLocal(name),
                    first,
                ));
            }
        }
    }
}
