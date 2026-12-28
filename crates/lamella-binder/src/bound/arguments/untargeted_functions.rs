//! Bind functions in contexts that supply no delegate type.

use super::{
    Binder, BoundExpr, BoundExprKind, Diagnostic, DiagnosticKind, Expr, ExprKind, Span, anonymous_function,
    error_expr, without_parentheses,
};

impl Binder {
    /// A discard takes its type from the right side (ECMA-334 7th ed
    /// 12.17, Declaration expressions). Function types do not participate
    /// in this inference (C# 10 proposal, Lambda improvements).
    pub(in crate::bound) fn discarded_value(&mut self, value: &Expr, site: Span) -> BoundExpr {
        if anonymous_function(value).is_none() {
            let result = self.bind_expression(value);
            if !matches!(result.kind, BoundExprKind::MethodGroup { .. }) {
                return result;
            }
        }
        self.report(Diagnostic::new(DiagnosticKind::DiscardWithoutType, site));
        error_expr()
    }

    /// The call needs a method group or a delegate value (C# 3.0 spec,
    /// 7.5.5, Invocation expressions). A lambda alone supplies neither,
    /// even when it has a natural type (C# 10 proposal, Lambda improvements).
    pub(in crate::bound) fn bind_expression_or_invalid_call(&mut self, expr: &Expr) -> BoundExpr {
        if let ExprKind::Invocation { receiver, .. } = &expr.kind
            && matches!(without_parentheses(receiver).kind, ExprKind::Lambda { .. })
        {
            self.report(Diagnostic::new(DiagnosticKind::MethodNameExpected, receiver.span));
            return error_expr();
        }
        self.bind_expression_with_arity(expr, None)
    }
}
