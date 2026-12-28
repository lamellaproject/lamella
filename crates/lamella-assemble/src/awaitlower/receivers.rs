//! Take an address after the last suspension and keep it in a local of MoveNext.

use super::*;

// An accessor saves the receiver's address in a sequence of its own.
// A compound indexer can save that sequence again for its two calls.
fn saved_address(expr: &BoundExpr) -> Option<&BoundExpr> {
    if let BoundExprKind::Sequence { spilled, value } = &expr.kind
        && matches!(value.kind, BoundExprKind::Temp(0)) && matches!(value.ty, TypeSymbol::ByRef(_))
        && let [address] = spilled.as_slice() && matches!(address.kind, BoundExprKind::Ref { .. })
    {
        return Some(address);
    }
    None
}

pub(super) fn ref_invocation(mut operand: &BoundExpr) -> bool {
    while let BoundExprKind::Sequence { value, .. } = &operand.kind {
        if saved_address(operand).is_some() {
            return true;
        }
        operand = value;
    }
    matches!(operand.kind, BoundExprKind::Call { .. }) && matches!(operand.ty, TypeSymbol::ByRef(_))
}

impl Rewriter<'_> {
    pub(super) fn awaited_ref_call(
        &mut self, expr: &BoundExpr, call: &BoundExpr, pre: &mut Vec<BoundStmt>, routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        Ok(BoundExpr {
            ty: expr.ty.clone(),
            kind: BoundExprKind::Dereference { operand: Box::new(self.expression(call, pre, routes)?) },
        })
    }

    // A sequence evaluates its operands in written order (ECMA-334
    // 7th ed 12.6.2.3, Run-time evaluation of argument lists). An await in
    // the expression that produces an address precedes the address itself.
    pub(super) fn local_receiver_suffix(
        &mut self, spilled: &[BoundExpr], value: &BoundExpr,
        pre: &mut Vec<BoundStmt>, routes: &mut Vec<AwaitRoute>,
    ) -> Option<Result<BoundExpr, EmitError>> {
        let first_ref = spilled.iter().position(|e| matches!(e.kind, BoundExprKind::Ref { .. }) || saved_address(e).is_some())?;
        let last = spilled.iter().rposition(expr_contains_await)?;
        if last > first_ref || expr_contains_await(value) {
            return None;
        }
        Some(self.local_receiver_slots(spilled, last, value, pre, routes))
    }

    fn local_receiver_slots(
        &mut self, spilled: &[BoundExpr], last: usize, value: &BoundExpr,
        pre: &mut Vec<BoundStmt>, routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        let mut slots = Vec::with_capacity(spilled.len());
        for operand in &spilled[..last] {
            let kept = self.operand(operand, true, pre, routes)?;
            slots.push(match kept.kind {
                BoundExprKind::FieldAccess { name, .. } => BoundExprKind::Local(name),
                kind => kind,
            });
        }
        slots.push(self.local_receiver_operand(&spilled[last], pre, routes)?);
        let rest = &spilled[last + 1..];
        let count = rest.iter().filter(|operand| !operand.ty.is_void()).count();
        slots.extend((0..count).map(|index| BoundExprKind::Temp(index as u32)));
        let value = with_temps(value, &slots);
        if rest.is_empty() {
            return Ok(value);
        }
        Ok(BoundExpr {
            ty: value.ty.clone(),
            kind: BoundExprKind::Sequence { spilled: rest.to_vec(), value: Box::new(value) },
        })
    }

    // Emit the last suspended operand's initializer here. Its variables
    // already refer to state machine fields. Only the new local and the
    // untouched suffix go through the caller's variable mapping.
    fn local_receiver_operand(
        &mut self, operand: &BoundExpr, pre: &mut Vec<BoundStmt>, routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExprKind, EmitError> {
        let name: Box<str> = format!("<>receiver__{}", self.temp_count).into();
        self.temp_count += 1;
        let span = Span::empty_at(0);
        let operand = saved_address(operand).unwrap_or(operand);
        if let BoundExprKind::Ref { operand: place, out } = &operand.kind {
            let variable = self.variable(place, false, pre, routes)?;
            let init = BoundExpr {
                ty: operand.ty.clone(),
                kind: BoundExprKind::Ref { operand: Box::new(variable), out: *out },
            };
            let ty = TypeSymbol::ByRef(Box::new(place.ty.clone()));
            pre.push(declare_local(&name, &ty, Some(init), span));
            let local = BoundExpr { ty: place.ty.clone(), kind: BoundExprKind::Local(name) };
            Ok(BoundExprKind::AddressOf { operand: Box::new(local) })
        } else {
            let init = self.expression(operand, pre, routes)?;
            pre.push(declare_local(&name, &operand.ty, Some(init), span));
            Ok(BoundExprKind::Local(name))
        }
    }
}
