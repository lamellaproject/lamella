//! Store a reference without reading the variable it designates
//! (ECMA-334 7th ed 12.21.3, Ref assignment).

use super::*;

pub(crate) fn reassignment(expr: &BoundExpr) -> Option<(&str, &BoundExpr)> {
    if let BoundExprKind::Assignment { operator: AssignmentOperator::Assign, target, value, .. } = &expr.kind
        && matches!(expr.ty, TypeSymbol::ByRef(_))
        && let BoundExprKind::Local(name) = &target.kind
        && matches!(value.kind, BoundExprKind::Ref { out: false, .. })
    {
        return Some((name, value));
    }
    None
}

pub(super) fn discarded_reassignment(expr: &BoundExpr) -> Option<&BoundExpr> {
    let BoundExprKind::Dereference { operand } = &expr.kind else { return None };
    reassignment(operand)?;
    Some(operand)
}

/// Leave the same address on the stack for the enclosing expression.
/// Only a consumer that needs the value loads through this address.
pub(crate) fn emit_reassignment_result(
    (name, value): (&str, &BoundExpr),
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<(), EmitError> {
    emit_argument(value, frame, tokens, out)?;
    out.push(Instruction::simple(Opcode::Dup));
    store_to(frame, name, out)
}
