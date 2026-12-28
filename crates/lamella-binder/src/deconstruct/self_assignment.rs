//! A deconstruction assigns elements in pairs (ECMA-334 7th ed 12.21.2,
//! Simple assignment). Check each pair before saving the source in a local.

use super::*;

impl Binder {
    pub(super) fn warn_self_assignments(
        &mut self,
        targets: &[DeconstructionTarget],
        destinations: &[Destination],
        elements: &[Element<'_>],
        steps: &Steps<'_>,
    ) {
        for ((syntax, destination), element) in targets.iter().zip(destinations).zip(elements) {
            let at = match (syntax, destination, element) {
                (
                    DeconstructionTarget::Nested { targets, .. },
                    Destination::Nested { targets: inner, .. },
                    Element::Tuple(values),
                ) => {
                    self.warn_self_assignments(targets, inner, values, steps);
                    continue;
                }
                // The source cannot bind to a pending declaration. Check
                // the written name so the warning can accompany the error.
                (_, Destination::Declared { ty: Some(_), name, span, .. }, Element::Value(_, expr))
                    if matches!(&without_parentheses(expr).kind, ExprKind::Name { name: read, .. } if read == name) =>
                {
                    *span
                }
                (_, Destination::Existing { target, span, .. }, Element::Value(value, _))
                    if same_variable(target, value, steps) =>
                {
                    match syntax {
                        DeconstructionTarget::Expression(expr) => without_parentheses(expr).span,
                        _ => *span,
                    }
                }
                _ => continue,
            };
            self.report(Diagnostic::new(DiagnosticKind::SelfAssignment, at));
        }
    }
}

fn same_variable(target: &BoundExpr, mut value: &BoundExpr, steps: &Steps<'_>) -> bool {
    while let BoundExprKind::Cast { operand, .. } = &value.kind
        && operand.ty == value.ty
    {
        value = operand;
    }
    match (&target.kind, &value.kind) {
        (BoundExprKind::Local(left), BoundExprKind::Local(right)) => left == right,
        (BoundExprKind::This | BoundExprKind::Base, BoundExprKind::This | BoundExprKind::Base) => true,
        (
            BoundExprKind::FieldAccess { field: Some(left), receiver: x, .. },
            BoundExprKind::FieldAccess { field: Some(right), receiver: y, .. },
        ) => left == right && (left.is_static || same_variable(original_receiver(x, steps), y, steps)),
        _ => false,
    }
}

/// A field target can hold its receiver in a temporary. Inspect the initializer
/// of that temporary without binding or evaluating the receiver again.
fn original_receiver<'a>(receiver: &'a BoundExpr, steps: &'a Steps<'_>) -> &'a BoundExpr {
    if let BoundExprKind::Local(name) = &receiver.kind
        && name.starts_with("<deconstruct>")
    {
        for statement in &steps.elements {
            if let BoundStmtKind::Local { declarators, .. } = &statement.kind
                && let [declaration] = declarators.as_slice()
                && &declaration.name == name
                && let Some(value) = &declaration.initializer
            {
                return value;
            }
        }
    }
    receiver
}
