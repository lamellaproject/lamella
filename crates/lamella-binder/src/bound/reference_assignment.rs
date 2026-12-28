//! Bind the variable produced by a reference assignment
//! (ECMA-334 7th ed 12.21.3, Ref assignment).

use super::*;

#[derive(Debug, Default)]
pub(crate) struct RefSites {
    pub(crate) operations: BTreeMap<Span, RefAssignmentSite>,
    pub(crate) switch_uses: BTreeMap<Span, switch_references::SwitchUse>,
    pub(super) switch_frames: Vec<switch_references::SwitchFrame>,
}

#[derive(Debug)]
pub(crate) struct RefAssignmentSite {
    pub(crate) target: Option<Box<str>>,
    pub(crate) left: Span,
    pub(crate) right: Span,
    pub(crate) struct_choice: bool,
}

pub(super) enum ReadonlyResult<'a> {
    Local,
    Input(&'a str),
}

impl Binder {
    pub(super) fn finish_reassignment(
        &mut self,
        mut bound: BoundExpr,
        left: &Expr,
        right: &Expr,
        span: Span,
        checkpoint: usize,
    ) -> BoundExpr {
        if let ExprKind::RefArgument { position: RefPosition::Reassignment, operand, .. } = &right.kind
            && let BoundExprKind::Assignment { operator: AssignmentOperator::Assign, target, value, .. } = &bound.kind
            && matches!(value.kind, BoundExprKind::Ref { out: false, .. })
        {
            let left = address_place_syntax(left).span;
            let BoundExprKind::Local(name) = &target.kind else {
                for error in &mut self.diagnostics[checkpoint..] {
                    if error.span == span && matches!(error.kind, DiagnosticKind::RefAssignTargetNotRef) {
                        error.span = left;
                    }
                }
                return bound;
            };
            // Binding a candidate more than once still gives one site in the source.
            self.reassignment_sites.operations.insert(span, RefAssignmentSite {
                target: Some(name.clone()),
                left,
                right: address_place_syntax(operand).span,
                struct_choice: false,
            });
            // Preserve the address even during error recovery. The emitter
            // binds the checked body again without the list of ref and out
            // parameters that the first pass uses to validate the target.
            let ty = bound.ty.clone();
            bound.ty = TypeSymbol::ByRef(Box::new(ty.clone()));
            return BoundExpr { kind: BoundExprKind::Dereference { operand: Box::new(bound) }, ty };
        }
        bound
    }

    /// The left operand controls writes. The right operand determines how
    /// far the result can escape (ECMA-334 7th ed 12.21.3, Ref assignment,
    /// and 9.7.2.5, Operators).
    pub(super) fn reassignment_result(expr: &BoundExpr) -> Option<(&BoundExpr, &BoundExpr)> {
        let BoundExprKind::Dereference { operand } = &expr.kind else { return None };
        if let BoundExprKind::Assignment { operator: AssignmentOperator::Assign, target, value, .. } = &operand.kind
            && matches!(operand.ty, TypeSymbol::ByRef(_))
            && let BoundExprKind::Ref { out: false, operand } = &value.kind
        {
            return Some((target, operand));
        }
        None
    }

    fn assignment_in(&self, span: Span) -> bool {
        let interval = Span::empty_at(span.start)..Span::empty_at(span.end);
        self.reassignment_sites.operations.range(interval).any(|(site, _)| site.end <= span.end)
    }

    /// A field selected from the result shares its receiver's lifetime
    /// (ECMA-334 7th ed 9.7.2.4, Field ref safe context). Name the assignment
    /// for a local, but follow the right operand to a field or a call that
    /// limits the result. The assignment can itself be an argument.
    pub(super) fn report_reference_limit(&mut self, limit: RefCallLimit<'_>, syntax: &Expr) {
        if !self.assignment_in(syntax.span) {
            return self.report_ref_call_limit(limit, syntax);
        }
        let mut place = syntax;
        let call = loop {
            let mut root = place;
            while let ExprKind::MemberAccess { receiver, .. } = &address_place_syntax(root).kind {
                root = receiver;
            }
            let expr = address_place_syntax(root);
            let ExprKind::Assignment { value, .. } = &expr.kind else { break expr };
            let ExprKind::RefArgument { operand, position: RefPosition::Reassignment, .. } = &value.kind
                else { break expr };
            if matches!(limit, RefCallLimit::Variable(_, false)) {
                return self.report_ref_call_limit(limit, root);
            }
            place = address_place_syntax(operand);
        };
        if self.assignment_in(call.span)
            && let RefCallLimit::Call { method, parameter: slot, member, inner } = limit
        {
            let indexer = matches!(call.kind, ExprKind::ElementAccess { .. });
            let (name, parameter) = self.ref_call_display(method, slot, indexer);
            let argument = self.value_argument(call, method, slot, &parameter);
            self.report_reference_limit(*inner, address_place_syntax(argument));
            self.report(Diagnostic::new(DiagnosticKind::RefCallEscape {
                method: name, parameter, member,
            }, place.span));
        } else {
            self.report_ref_call_limit(limit, place);
        }
    }

    pub(super) fn readonly_reference_result<'a>(&self, expr: &'a BoundExpr) -> Option<ReadonlyResult<'a>> {
        if self.readonly_choice(expr) { return Some(ReadonlyResult::Local); }
        let (left, _) = Self::reassignment_result(expr)?;
        if self.writes_through_readonly_ref(left) {
            return Some(ReadonlyResult::Local);
        }
        let origin = self.readonly_origin(left)?;
        let ReadonlySource::Input(name) = origin.source else { return None };
        Some(ReadonlyResult::Input(name))
    }

    pub(super) fn check_result_write(&mut self, target: &BoundExpr, syntax: &Expr, position: WritePosition) -> bool {
        // A return or another reference assignment checks the destination
        // permission once the enclosing expression has been bound.
        matches!(position, WritePosition::Assignment | WritePosition::Step
            | WritePosition::Reference(RefPosition::ByValueInitializer))
            && self.reject_result_write(target, syntax.span, position)
    }

    pub(super) fn reject_result_write(&mut self, target: &BoundExpr, span: Span, position: WritePosition) -> bool {
        let Some((root, member)) = self.value_field_root(target) else { return false };
        if let Some(name) = self.local_result_source(root) {
            self.report_readonly_write(ReadonlySource::Method(&name), span, member, position.readonly_use());
            return true;
        }
        if let Some(rejected) = self.reject_choice_write(root, span, position) { return rejected; }
        match self.readonly_reference_result(root) {
            Some(ReadonlyResult::Local) => self.report(Diagnostic::new(position.not_a_variable(), span)),
            Some(ReadonlyResult::Input(name)) => {
                self.report_readonly_write(ReadonlySource::Input(name), span, false, position.readonly_use());
            }
            None => return false,
        }
        true
    }
}
