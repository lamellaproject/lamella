//! Reserve storage for the locals that a deconstruction introduces inside an expression.

use super::*;
use alloc::borrow::Cow;

/// The frame distinguishes a value parameter from an argument passed by
/// reference even when the second binding of the method sees only its
/// value type. In the latter case, call Deconstruct on the saved input
/// and keep its changes there (C# 8 proposal, Recursive Pattern Matching).
pub(super) fn positional_effects<'a>(
    effects: &'a [BoundExpr],
    frame: &Frame,
) -> Cow<'a, [BoundExpr]> {
    if let [before @ .., call, store] = effects
        && let BoundExprKind::Assignment { target, value, .. } = &store.kind
        && let BoundExprKind::Local(saved) = &target.kind
        && (saved.starts_with("<pattern-input>") || saved.starts_with("<subject>"))
        && let BoundExprKind::Local(name) = &value.kind
        && frame.byref(name).is_some()
        && let Some(call) = on_saved_input(call, value, target)
    {
        let mut saved = before.to_vec();
        saved.push(call);
        return Cow::Owned(saved);
    }
    Cow::Borrowed(effects)
}

fn on_saved_input(call: &BoundExpr, input: &BoundExpr, saved: &BoundExpr) -> Option<BoundExpr> {
    let mut call = call.clone();
    let BoundExprKind::Call { callee, method: Some(method), arguments } = &mut call.kind else { return None };
    let place = if method.is_static {
        let BoundExprKind::Ref { out: false, operand } = &mut arguments.first_mut()?.kind else { return None };
        operand
    } else {
        let BoundExprKind::MethodGroup { receiver, .. } = &mut callee.kind else { return None };
        receiver
    };
    if **place != *input {
        return None;
    }
    **place = saved.clone();
    Some(call)
}

/// Save an address directly in its slot. A later assignment through the
/// same local has the referent's type and goes through the usual store.
pub(super) fn emit_holder(
    operand: &BoundExpr,
    frame: &Frame,
    tokens: &Tokens,
    out: &mut Vec<Instruction>,
) -> Result<bool, EmitError> {
    let BoundExprKind::Assignment { target, value, .. } = &operand.kind else { return Ok(false) };
    let BoundExprKind::Local(name) = &target.kind else { return Ok(false) };
    if !name.starts_with("<deconstruct>") {
        if let BoundExprKind::Local(source) = &value.kind
            && source.starts_with("<deconstruct>") && source.ends_with("$init")
        {
            frame.reserve_out_local(name, &target.ty);
        }
        return Ok(false);
    }
    if !matches!(target.ty, TypeSymbol::ByRef(_)) && frame.byref(name).is_some() {
        return Ok(false);
    }
    let slot = frame.declare_expression_local(name, &target.ty);
    emit_argument(value, frame, tokens, out)?;
    out.push(slot.store());
    Ok(true)
}
