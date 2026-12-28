//! A conditional reference selects storage. The use of that storage determines
//! whether both alternatives must allow writes (ECMA-334 7th ed 12.18, Conditional operator).

use super::reference_assignment::RefAssignmentSite;
use super::*;

mod suspension;

fn marked(arm: &Expr) -> Option<&Expr> {
    match &arm.kind {
        ExprKind::RefArgument { operand, .. } => Some(operand),
        _ => None,
    }
}

impl Binder {
    pub(super) fn reference_arms(left: &Expr, right: &Expr) -> bool {
        marked(left).is_some() || marked(right).is_some()
    }

    // A lone ref leaves the whole expression without a storage location.
    // The outer ref has its own diagnostic in addition to the missing marker.
    pub(super) fn check_mixed_reference(&mut self, expr: &Expr) {
        if let ExprKind::RefArgument { operand, position, .. } = &expr.kind
            && let choice = address_place_syntax(operand)
            && let ExprKind::Conditional { when_true, when_false, .. } = &choice.kind
            && marked(when_true).is_some() != marked(when_false).is_some()
        {
            self.report(Diagnostic::new(Self::no_storage_code(*position), choice.span));
        }
    }

    pub(super) fn bind_reference_choice(&mut self, test: &Expr, left: &Expr, right: &Expr) -> BoundExpr {
        let condition = self.bind_condition(test);
        let span = Span::new(test.span.start, right.span.end);
        let (left, right) = match (marked(left), marked(right)) {
            (Some(a), Some(b)) => (a, b),
            (Some(arm), None) | (None, Some(arm)) => {
                self.report(Diagnostic::new(DiagnosticKind::MixedConditionalReference, arm.span));
                return error_expr();
            }
            (None, None) => unreachable!(),
        };
        let yes = self.bind_choice_variable(left);
        let no = self.bind_choice_variable(right);
        if yes.ty.is_error() || no.ty.is_error() {
            return error_expr();
        }
        if yes.ty != no.ty {
            let kind = DiagnosticKind::ConditionalReferenceType(self.short_type_display(&yes.ty).into());
            self.report(Diagnostic::new(kind, right.span));
            return error_expr();
        }
        let ty = yes.ty.merge_tuple_names(&no.ty);
        self.choice_scopes(&yes, &no, left, right, span);
        self.reassignment_sites.operations.insert(span, RefAssignmentSite {
            target: None,
            left: address_place_syntax(left).span,
            right: address_place_syntax(right).span,
            struct_choice: self.is_value_type(&ty),
        });
        let address = BoundExpr {
            ty: TypeSymbol::ByRef(Box::new(ty.clone())),
            kind: BoundExprKind::Conditional {
                condition: Box::new(condition),
                when_true: Box::new(Self::choice_arm(yes)),
                when_false: Box::new(Self::choice_arm(no)),
            },
        };
        BoundExpr { ty, kind: BoundExprKind::Dereference { operand: Box::new(address) } }
    }

    fn bind_choice_variable(&mut self, written: &Expr) -> BoundExpr {
        let enclosed = variable_in_overflow_context(written);
        let syntax = enclosed.as_ref().unwrap_or(written);
        let before = self.diagnostic_count();
        let variable = self.bind_expression(syntax);
        if !self.errors_since(before) {
            self.check_ref_operand(&variable, syntax, RefPosition::ReadOnlyInitializer);
        }
        variable
    }

    fn choice_arm(variable: BoundExpr) -> BoundExpr {
        BoundExpr {
            ty: variable.ty.clone(),
            kind: BoundExprKind::Ref { out: false, operand: Box::new(variable) },
        }
    }

    pub(super) fn choice_variables(expr: &BoundExpr) -> Option<(&BoundExpr, &BoundExpr)> {
        let BoundExprKind::Dereference { operand } = &expr.kind else { return None };
        let BoundExprKind::Conditional { when_true, when_false, .. } = &operand.kind else { return None };
        let BoundExprKind::Ref { out: false, operand: left } = &when_true.kind else { return None };
        let BoundExprKind::Ref { out: false, operand: right } = &when_false.kind else { return None };
        Some((left, right))
    }

    pub(super) fn choice_has_array(&self, expr: &BoundExpr) -> bool {
        Self::choice_variables(expr).is_some_and(|(left, right)| {
            self.readonly_array_reference(left, RefPosition::ReadOnlyInitializer)
                || self.readonly_array_reference(right, RefPosition::ReadOnlyInitializer)
        })
    }

    // Either location can receive a value through the same alias. Check
    // both directions, including a choice used only to read a value
    // (C# 11 proposal, Low Level Struct Improvements).
    fn choice_scopes(
        &mut self, yes: &BoundExpr, no: &BoundExpr, left: &Expr, right: &Expr, span: Span,
    ) {
        if !self.type_is_by_ref_like(&yes.ty) { return; }
        let a = self.referent_value(yes);
        let b = self.referent_value(no);
        if a != b {
            if a > b {
                self.check_value_copy(yes, left, b);
            } else {
                self.check_value_copy(no, right, a);
            }
            self.report(Diagnostic::new(DiagnosticKind::ConditionalReferenceScope, span));
        }
    }

    pub(super) fn check_choice_return(&mut self, operand: &BoundExpr, syntax: &Expr) -> bool {
        let Some((yes, no)) = Self::choice_variables(operand) else { return false };
        let ExprKind::Conditional { when_true, when_false, .. } = &address_place_syntax(syntax).kind
            else { return false };
        for (place, written) in [(yes, when_true), (no, when_false)] {
            if let Some(variable) = marked(written) {
                self.check_reference_return(place, address_place_syntax(variable));
            }
        }
        true
    }

    // The ordinary return check skips an expression that already has an
    // error. Incompatible value lifetimes still leave two addresses to
    // check (ECMA-334 7th ed 9.7.2.5, Operators).
    pub(super) fn check_mismatched_return(&mut self, value: &BoundExpr, written: &Expr) {
        if let BoundExprKind::Ref { operand, .. } = &value.kind
            && let ExprKind::RefArgument { operand: syntax, position: RefPosition::Return, .. } = &written.kind
            && let Some((yes, no)) = Self::choice_variables(operand)
            && self.referent_value(yes) != self.referent_value(no)
        {
            self.check_choice_return(operand, syntax);
        }
    }

    // A store must be safe for either destination, including the one
    // that can outlive the other (ECMA-334 7th ed 16.4.12.1, General).
    pub(super) fn check_choice_store(&mut self, target: &BoundExpr, value: &BoundExpr, written: &Expr) -> bool {
        let Some((yes, no)) = Self::choice_variables(target) else { return false };
        if !target.ty.is_error() || value.ty != yes.ty || !self.type_is_by_ref_like(&yes.ty) { return false; }
        let left = self.referent_value(yes);
        let right = self.referent_value(no);
        if left == right { return false; }
        self.check_value_copy(value, written, left.min(right));
        true
    }

    fn readonly_alternative(&self, place: &BoundExpr) -> bool {
        self.readonly_call_storage(place)
            || matches!(&place.kind, BoundExprKind::Local(name) if self.readonly_local_kind(name).is_some())
    }

    pub(super) fn readonly_choice(&self, expr: &BoundExpr) -> bool {
        Self::choice_variables(expr).is_some_and(|(left, right)| {
            self.readonly_alternative(left) || self.readonly_alternative(right)
        })
    }

    pub(super) fn reject_choice_write(
        &mut self, root: &BoundExpr, span: Span, position: WritePosition,
    ) -> Option<bool> {
        let (yes, no) = Self::choice_variables(root)?;
        let interval = Span::empty_at(span.start)..Span::empty_at(span.end);
        let (left, right) = self.reassignment_sites.operations.range(interval)
            .find(|(at, site)| at.end <= span.end && site.target.is_none())
            .map_or((span, span), |(_, site)| (site.left, site.right));
        let mut rejected = false;
        for (place, at) in [(yes, left), (no, right)] {
            if self.readonly_alternative(place) {
                self.reject_alternative(place, at, position);
                rejected = true;
            }
        }
        if rejected {
            self.report(Diagnostic::new(position.not_a_variable(), span));
        }
        Some(rejected)
    }

    fn reject_alternative(&mut self, place: &BoundExpr, span: Span, position: WritePosition) {
        if self.reject_result_write(place, span, position)
            || self.reject_readonly_write(place, span, false, position.readonly_use())
        {
            return;
        }
        let (root, member) = self.ref_storage_root(place);
        let kind = match &root.kind {
            BoundExprKind::FieldAccess { field: Some(field), .. } if field.is_readonly =>
                DiagnosticKind::ReadonlyFieldWrite {
                    field: qualified_field(field),
                    is_static: field.is_static,
                    member,
                    write: position.readonly_use(),
                },
            BoundExprKind::Local(name) if let Some(kind) = self.readonly_local_kind(name) =>
                DiagnosticKind::ReadonlyLocalWrite {
                    name: name.clone(), kind, member, write: position.readonly_use(),
                },
            _ => position.not_a_variable(),
        };
        self.report(Diagnostic::new(kind, span));
    }
}
