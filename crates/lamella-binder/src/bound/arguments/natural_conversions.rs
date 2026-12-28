//! Convert a function to a base class or interface of its delegate
//! (C# 10 proposal, Lambda improvements, Conversions).

use super::{
    BinaryOperator, Binder, BoundExpr, BoundExprKind, ConversionResult, Diagnostic, DiagnosticKind,
    Expr, ExprKind, Feature, LanguageVersion, Span, SpecialType, TypeSymbol, anonymous_function,
    error_expr, function_type_target, is_delegate_base_class, is_inferred_delegate_type,
    is_system_object, natural_groups::GroupFailure, type_symbol_in, without_parentheses,
};
use alloc::string::ToString;
use core::slice;

fn delegate_base(target: &TypeSymbol) -> bool {
    function_type_target(target) && !is_inferred_delegate_type(target)
}

impl Binder {
    /// During a trial the model has no declaration for a new delegate.
    /// Its declared base still determines the available conversions
    /// (C# 10 proposal, Lambda improvements, Conversions).
    fn function_base_conversion(&self, delegate: &TypeSymbol, target: &TypeSymbol) -> bool {
        self.builtin_implicit_conversion(delegate, target)
            || self.delegate_trials.info(delegate).is_some_and(|info| {
                info.base.as_ref().is_some_and(|base| self.builtin_implicit_conversion(base, target))
            })
    }

    /// Bind the body against the delegate's Invoke signature. The enclosing
    /// expression sees the destination type, including when a cast supplies it.
    pub(super) fn convert_function_base(&mut self, expr: &Expr, target: &TypeSymbol) -> Option<BoundExpr> {
        if self.language_version < LanguageVersion::CSharp10 || !delegate_base(target) {
            return None;
        }
        let site = match expr.kind {
            ExprKind::Lambda { arrow, .. } => arrow,
            _ => expr.span,
        };
        let value = self.realize_function(expr, site);
        if value.ty.is_error() {
            return Some(value);
        }
        if !self.function_base_conversion(&value.ty, target) {
            self.report(Diagnostic::new(DiagnosticKind::LambdaNeedsDelegateTarget {
                type_name: target.to_string().into(),
            }, site));
            return Some(error_expr());
        }
        Some(self.convert(value, target))
    }

    pub(in crate::bound) fn group_assignable(&self, value: &BoundExpr, target: &TypeSymbol) -> bool {
        if !delegate_base(target) {
            return self.method_group_matches_delegate(value, target);
        }
        self.language_version >= LanguageVersion::CSharp10
            && self.group_delegate(value).is_ok_and(|delegate| {
                self.function_base_conversion(&delegate, target)
                    && self.method_group_matches_delegate(value, &delegate)
            })
    }

    /// Each method group can convert to System.Delegate independently.
    /// The two signatures can differ (C# 10 proposal, Lambda improvements,
    /// Conversions).
    pub(in crate::bound) fn bind_natural_group_equality(
        &mut self,
        operator: BinaryOperator,
        left: &BoundExpr,
        right: &BoundExpr,
        span: Span,
    ) -> Option<BoundExpr> {
        let group = |value: &BoundExpr| matches!(value.kind, BoundExprKind::MethodGroup { .. });
        if self.language_version < LanguageVersion::CSharp10 || !(group(left) || group(right)) {
            return None;
        }
        let target = type_symbol_in("System", "Delegate");
        for value in [left, right] {
            if group(value) {
                if !self.group_assignable(value, &target) {
                    return None;
                }
            } else if !is_delegate_base_class(&value.ty) && value.ty != TypeSymbol::Special(SpecialType::Null) {
                return None;
            }
        }
        let mut operand = |value: &BoundExpr| {
            if group(value) {
                self.check_assignable(value, &target, span);
                self.convert(value.clone(), &target)
            } else {
                value.clone()
            }
        };
        let left = operand(left);
        let right = operand(right);
        Some(self.bind_delegate_equality(operator, left, right))
    }

    pub(in crate::bound) fn check_element_assignment(
        &mut self,
        value: &BoundExpr,
        syntax: &Expr,
        target: &TypeSymbol,
    ) {
        let span = without_parentheses(syntax).span;
        if matches!(value.kind, BoundExprKind::MethodGroup { .. }) && delegate_base(target) {
            self.with_delegate_conversion_span(span, Some(syntax), |binder| {
                binder.check_assignable(value, target, span)
            });
        } else {
            self.check_assignable(value, target, span);
        }
    }

    /// A missing signature points at the method name. The warning for an
    /// implicit conversion to object covers the group with its receiver
    /// (C# 10 proposal, Lambda improvements, Conversions).
    pub(in crate::bound) fn check_group_base(
        &mut self,
        value: &BoundExpr,
        target: &TypeSymbol,
        span: Span,
    ) -> bool {
        let BoundExprKind::MethodGroup { name, .. } = &value.kind else { return false; };
        if !delegate_base(target) {
            self.delegate_trials.publish(&mut self.model, target);
            return false;
        }
        let site = match self.delegate_operand_span {
            Some((context, written)) if context == span => written,
            _ => span,
        };
        if self.language_version >= LanguageVersion::CSharp10 {
            match self.group_delegate(value) {
                Ok(delegate) if self.function_base_conversion(&delegate, target) => {
                    self.check_assignable(value, &delegate, span);
                    if is_system_object(target) {
                        self.report(Diagnostic::new(DiagnosticKind::MethodGroupToObject(name.clone()), span));
                    }
                    return true;
                }
                Err(GroupFailure::NeedsDelegate) => {
                    self.gate_feature(Feature::InferredDelegateType, site);
                    return true;
                }
                Err(_) => {
                    self.report(Diagnostic::new(DiagnosticKind::LambdaTypeNotInferred, site));
                    return true;
                }
                Ok(_) => {}
            }
        }
        self.report(Diagnostic::new(DiagnosticKind::MethodGroupToNonDelegate {
            method: name.clone(),
            target: target.to_string().into(),
        }, site));
        true
    }

    /// Only a direct conversion can use a function type. A conversion
    /// before a user-defined operator must be standard (C# 10 proposal,
    /// Lambda improvements, Conversions).
    pub(in crate::bound) fn convert_group_base(
        &self,
        group: &BoundExpr,
        target: &TypeSymbol,
        direct: bool,
    ) -> Option<ConversionResult> {
        if !direct || !matches!(group.kind, BoundExprKind::MethodGroup { .. }) || !delegate_base(target) {
            return None;
        }
        if self.language_version >= LanguageVersion::CSharp10
            && let Ok(delegate) = self.group_delegate(group)
            && self.function_base_conversion(&delegate, target)
        {
            let value = self.bind_delegate_creation(&delegate, slice::from_ref(group), Span::empty_at(0));
            return Some(self.convert_implicit(value, target, false));
        }
        Some(Ok(error_expr()))
    }

    pub(in crate::bound) fn bind_function_cast(
        &mut self,
        operand: BoundExpr,
        target: TypeSymbol,
        site: Span,
        cast: Span,
    ) -> BoundExpr {
        if !matches!(operand.kind, BoundExprKind::MethodGroup { .. }) || !delegate_base(&target) {
            return self.bind_cast(operand, target, site);
        }
        if self.language_version >= LanguageVersion::CSharp10 {
            match self.group_delegate(&operand) {
                Ok(delegate) if self.function_base_conversion(&delegate, &target) => {
                    self.check_assignable(&operand, &delegate, cast);
                    let value = self.bind_delegate_creation(&delegate, &[operand], cast);
                    return self.convert(value, &target);
                }
                Err(GroupFailure::NeedsDelegate) => {
                    self.gate_feature(Feature::InferredDelegateType, cast);
                    return error_expr();
                }
                _ => {}
            }
        }
        self.report(Diagnostic::new(DiagnosticKind::CannotCast {
            from: "method group".into(),
            to: target.to_string().into(),
        }, cast));
        error_expr()
    }

    /// A method group has no value type until it takes a delegate. Keep
    /// the bound receiver on the fallback branch so the null test still
    /// guards its evaluation (C# 10 proposal, Lambda improvements, Conversions).
    pub(in crate::bound) fn bind_group_coalescing(&mut self, expr: &Expr, syntax: &Expr) -> BoundExpr {
        let before = self.diagnostic_count();
        let mut bound = self.bind_expression_with_arity(expr, None);
        let BoundExprKind::NullCoalescing { left, right } = &mut bound.kind else { return bound; };
        if !matches!(right.kind, BoundExprKind::MethodGroup { .. }) || !delegate_base(&left.ty) {
            return bound;
        }
        // MulticastDelegate can reach the concrete delegate check even
        // though it has no Invoke signature. Keep its diagnostic only if
        // the group cannot supply a delegate of its own.
        let mismatch = self.diagnostics[before..].iter().position(|d| {
            d.span == expr.span && matches!(&d.kind, DiagnosticKind::OperatorNotApplicable { operator, .. }
                if &**operator == "??")
        });
        if !self.group_assignable(right, &left.ty) {
            if mismatch.is_none() && !self.errors_since(before) {
                let name = self.short_type_display(&left.ty);
                self.coalescing_mismatch(name, "method group".into(), expr.span);
            }
            return bound;
        }
        if let Some(index) = mismatch {
            self.diagnostics.remove(before + index);
        }
        self.check_element_assignment(right, syntax, &left.ty);
        **right = self.convert(core::mem::replace(right, error_expr()), &left.ty);
        bound.ty = left.ty.clone();
        bound
    }

    /// The assignment form also requires a conversion to the type of
    /// the location (C# 8 proposal, Null coalescing assignment, Detailed design).
    pub(in crate::bound) fn bind_coalescing_value(
        &mut self,
        syntax: &Expr,
        target: &TypeSymbol,
        span: Span,
    ) -> Option<BoundExpr> {
        if !delegate_base(target) {
            return self.bind_target_typed(syntax, target);
        }
        if anonymous_function(syntax).is_some() {
            return self.coalescing_callback(syntax, target).or_else(|| {
                let right = self.callback_tuple_display(syntax);
                self.report(Diagnostic::new(DiagnosticKind::OperatorNotApplicable {
                    operator: "??=".into(),
                    left: self.short_type_display(target),
                    right,
                }, span));
                Some(error_expr())
            });
        }
        let value = self.bind_target_typed(syntax, target).unwrap_or_else(|| self.bind_convertible(syntax));
        if matches!(value.kind, BoundExprKind::MethodGroup { .. }) && self.group_assignable(&value, target) {
            self.check_element_assignment(&value, syntax, target);
            return Some(self.convert(value, target));
        }
        Some(value)
    }
}
