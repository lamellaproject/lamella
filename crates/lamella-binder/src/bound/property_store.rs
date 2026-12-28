//! Keep the getter call when a constructor stores through a read-only
//! automatic property (ECMA-334 6th ed 14.7.4, Automatically implemented
//! properties).

use super::{
    AssignmentOperator, Binder, BoundExpr, BoundExprKind, DiagnosticKind, Span,
    compound_binary_operator, error_expr,
};
use alloc::string::ToString;

impl Binder {
    /// Compute the value before the caller replaces the destination with the
    /// backing field. The compound conversion can narrow the result even when
    /// a simple assignment would reject it (ECMA-334 6th ed 11.18.3,
    /// Compound assignment).
    pub(super) fn compound_auto_value(
        &mut self,
        mut bound: BoundExpr,
        operator: AssignmentOperator,
        span: Span,
        checkpoint: usize,
    ) -> BoundExpr {
        let Some(binary) = compound_binary_operator(operator) else {
            return bound;
        };
        let mut assignment = &mut bound;
        loop {
            match &mut assignment.kind {
                BoundExprKind::Sequence { value, .. } => assignment = value,
                BoundExprKind::Assignment {
                    operator,
                    target,
                    value,
                    ..
                } => {
                    // Some operators already have a converted value and a simple store.
                    if *operator == AssignmentOperator::Assign {
                        break;
                    }
                    if self.errors_since(checkpoint) {
                        // Point out the offending constant when the right operand
                        // cannot convert to the property type.
                        if let Some(number) = self.constant_out_of_range(value, &target.ty)
                            && let Some(error) =
                                self.diagnostics[checkpoint..].iter_mut().find(|d| {
                                    d.span == span
                                        && matches!(
                                            d.kind,
                                            DiagnosticKind::ExplicitConversionExists { .. }
                                        )
                                })
                        {
                            error.kind = DiagnosticKind::ConstantOutOfRange {
                                value: number,
                                to: target.ty.to_string().into(),
                            };
                        }
                        break;
                    }
                    let right = core::mem::replace(&mut **value, error_expr());
                    **value =
                        self.bind_compound_operator_value(binary, (**target).clone(), right, span);
                    *operator = AssignmentOperator::Assign;
                    break;
                }
                _ => unreachable!("the caller found the property assignment"),
            }
        }
        bound
    }
}
