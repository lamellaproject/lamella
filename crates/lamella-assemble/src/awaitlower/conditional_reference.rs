//! Preserve the selected variable when an index or receiver suspends
//! (ECMA-334 7th ed 12.18, Conditional operator, and 12.9.8.4,
//! Run-time evaluation of await expressions).

use super::*;
use crate::expr::conditional_reference::Choice;
pub(super) use crate::expr::conditional_reference::choice;

impl Rewriter<'_> {
    pub(super) fn variable_choice<'a>(&self, expr: &'a BoundExpr, keep: bool) -> Option<Choice<'a>> {
        let place = match &expr.kind {
            BoundExprKind::FieldAccess { receiver, .. } if keep && self.binder.is_value_type(&receiver.ty) => receiver,
            _ => expr,
        };
        let BoundExprKind::Dereference { operand } = &place.kind else { return None };
        choice(operand)
    }

    pub(super) fn lower_choice_variable(
        &mut self, expr: &BoundExpr, choice: Choice<'_>, keep: bool,
        pre: &mut Vec<BoundStmt>, routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        // The store must reach the field of the selected struct even
        // when evaluation of the right operand replaces the original
        // array (ECMA-334 7th ed 12.21.2, Simple assignment).
        if let BoundExprKind::FieldAccess { receiver, name, field } = &expr.kind {
            let selected = self.lower_choice(receiver, choice, true, pre, routes)?;
            return Ok(BoundExpr {
                kind: BoundExprKind::FieldAccess {
                    receiver: Box::new(selected), name: name.clone(), field: field.clone(),
                },
                ty: expr.ty.clone(),
            });
        }
        // A later await can preserve the value of an implicit input.
        // The binder rejects an explicit reference in this position.
        if keep { return self.operand(expr, true, pre, routes); }
        self.lower_choice(expr, choice, false, pre, routes)
    }

    pub(super) fn lower_choice(
        &mut self, expr: &BoundExpr, choice: Choice<'_>, keep: bool,
        pre: &mut Vec<BoundStmt>, routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        if !keep && !expr_contains_await(expr) { return Ok(self.map_variables(expr)); }

        let mut condition = self.expression(choice.condition, pre, routes)?;
        let mut then_branch = Vec::new();
        let mut else_branch = Vec::new();
        let yes = self.reference_arm(choice.yes, keep, &mut then_branch, routes)?;
        let no = self.reference_arm(choice.no, keep, &mut else_branch, routes)?;
        let span = Span::empty_at(0);
        if keep || !then_branch.is_empty() || !else_branch.is_empty() {
            condition = self.spill(condition, pre, span)?;
        }
        if !then_branch.is_empty() || !else_branch.is_empty() {
            // Both branches use the same saved decision. The first branch
            // runs only the selected preparations. The second takes the
            // address after resumption, so no field holds a managed pointer.
            pre.push(stmt(BoundStmtKind::If {
                condition: condition.clone(),
                then_branch: Box::new(stmt(BoundStmtKind::Block(then_branch), span)),
                else_branch: Some(Box::new(stmt(BoundStmtKind::Block(else_branch), span))),
            }, span));
        }
        let address = BoundExpr {
            ty: TypeSymbol::ByRef(Box::new(expr.ty.clone())),
            kind: BoundExprKind::Conditional {
                condition: Box::new(condition),
                when_true: Box::new(yes),
                when_false: Box::new(no),
            },
        };
        Ok(BoundExpr {
            ty: expr.ty.clone(),
            kind: BoundExprKind::Dereference { operand: Box::new(address) },
        })
    }

    fn reference_arm(
        &mut self, place: &BoundExpr, keep: bool, pre: &mut Vec<BoundStmt>, routes: &mut Vec<AwaitRoute>,
    ) -> Result<BoundExpr, EmitError> {
        let variable = match &place.kind {
            BoundExprKind::Dereference { operand } if let Some(inner) = choice(operand) =>
                self.lower_choice(place, inner, keep, pre, routes)?,
            BoundExprKind::Dereference { .. } if keep => return Err(EmitError::Unsupported(
                "a field of a conditional reference returned by a call across an await",
            )),
            BoundExprKind::Dereference { operand } if matches!(operand.kind, BoundExprKind::Call { .. }) =>
                BoundExpr {
                    ty: place.ty.clone(),
                    kind: BoundExprKind::Dereference { operand: Box::new(self.expression(operand, pre, routes)?) },
                },
            _ => self.variable(place, keep, pre, routes)?,
        };
        if keep && matches!(variable.kind, BoundExprKind::ElementAccess { .. } | BoundExprKind::FieldAccess { .. }) {
            // Check the selected receiver and indices before the assignment
            // evaluates its right operand (ECMA-334 7th ed 12.21.2, Simple
            // assignment, 12.8.7.1, General, and 12.8.11.2, Array access).
            // Discard the address. The saved operands let us take it again
            // after the await without repeating their side effects.
            let address = BoundExpr {
                ty: TypeSymbol::ByRef(Box::new(variable.ty.clone())),
                kind: BoundExprKind::AddressOf { operand: Box::new(variable.clone()) },
            };
            pre.push(stmt(BoundStmtKind::Expression(address), Span::empty_at(0)));
        }
        Ok(BoundExpr {
            ty: variable.ty.clone(),
            kind: BoundExprKind::Ref { out: false, operand: Box::new(variable) },
        })
    }
}
