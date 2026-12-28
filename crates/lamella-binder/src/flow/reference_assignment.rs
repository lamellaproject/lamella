//! Check the assignment state of both operands of a reference assignment
//! (ECMA-334 7th ed 12.21.3, Ref assignment).

use super::*;
use crate::bound::reference_assignment::RefSites;

pub(super) struct RefSiteCursor<'a> {
    pub(super) sites: &'a RefSites,
    targets: BTreeMap<Span, usize>,
    arms: BTreeMap<Span, usize>,
    pub(super) switch_uses: BTreeMap<Span, usize>,
}

impl<'a> RefSiteCursor<'a> {
    pub(super) fn for_body(sites: &'a RefSites) -> Option<Box<Self>> {
        if sites.operations.is_empty() && sites.switch_uses.is_empty() {
            return None;
        }
        Some(Box::new(Self {
            sites,
            targets: BTreeMap::new(),
            arms: BTreeMap::new(),
            switch_uses: BTreeMap::new(),
        }))
    }

    // Each assignment owns its boxed target throughout this walk. Record its
    // identity before visiting the source, so nested assignments take their
    // sites in source order and another visit uses the same two positions.
    fn reassignment_site(&mut self, span: Span, target: &BoundExpr, name: &str) -> (Span, Span) {
        let id = core::ptr::from_ref(target).addr();
        let interval = Span::empty_at(span.start)..Span::empty_at(span.end);
        for (&at, site) in self.sites.operations.range(interval) {
            if at.end <= span.end && site.target.as_deref() == Some(name) && *self.targets.entry(at).or_insert(id) == id {
                return (site.left, site.right);
            }
        }
        (span, span)
    }
}

impl<'a> Analyzer<'a> {
    // Each alternative starts with the state of its own path through the
    // condition (ECMA-334 7th ed 9.4.4.30, ?: expressions). The two boxes
    // identify the same alternatives on later visits through a loop.
    pub(super) fn choice_site(&mut self, expr: &BoundExpr, span: Span) -> Span {
        let BoundExprKind::Ref { out: false, .. } = expr.kind else { return span };
        let Some(cursor) = &mut self.reassignments else { return span };
        let id = core::ptr::from_ref(expr).addr();
        let interval = Span::empty_at(span.start)..Span::empty_at(span.end);
        for (&at, site) in cursor.sites.operations.range(interval) {
            if at.end <= span.end && site.target.is_none() {
                for arm in [site.left, site.right] {
                    if *cursor.arms.entry(arm).or_insert(id) == id {
                        return arm;
                    }
                }
            }
        }
        span
    }

    pub(super) fn flow_reassignment(
        &mut self,
        target: &BoundExpr,
        value: &BoundExpr,
        assigned: &mut Assigned,
        span: Span,
    ) -> bool {
        let BoundExprKind::Ref { out: false, operand } = &value.kind else { return false };
        let BoundExprKind::Local(name) = &target.kind else { return false };
        if self.summary.is_some() {
            return false;
        }
        let (left, right) = self.reassignments.as_mut()
            .map_or((span, span), |sites| sites.reassignment_site(span, target, name));
        let output = self.out_parameters.contains_key(name);
        let missing = output && !self.is_assigned(name, &target.ty, assigned);
        if let BoundExprKind::Local(source) = &operand.kind
            && self.out_parameters.contains_key(source)
            && !self.is_assigned(source, &operand.ty, assigned)
        {
            self.diagnostics.push(Diagnostic::new(
                DiagnosticKind::UseOfUnassignedOutput { name: source.clone() },
                right,
            ));
            assigned.insert(source.clone());
        } else {
            self.expression(value, assigned, right);
        }
        // The output must be assigned on entry (ECMA-334 7th ed 12.21.3,
        // Ref assignment). From C# 8 a write in the right operand also counts.
        if missing && (self.model.language_version <= LanguageVersion::CSharp7_3
            || !self.is_assigned(name, &target.ty, assigned))
        {
            self.diagnostics.push(Diagnostic::new(
                DiagnosticKind::OutParameterNotAssigned { parameter: name.clone() },
                left,
            ));
        }
        assigned.insert(name.clone());
        true
    }

    // A nested function starts with its own output parameters unassigned
    // (ECMA-334 7th ed 9.2.7, Output parameters). A path to a field can
    // carry the name of a parameter in the enclosing method.
    pub(super) fn analyze_local_outputs(&mut self, outer: &Self, body: &BoundStmt, mut start: Assigned) {
        self.reassignments = outer.reassignments.as_ref().and_then(|c| RefSiteCursor::for_body(c.sites));
        start.retain(|path| !self.out_parameters.contains_key(root(path)));
        self.function_body(body, start);
    }

    pub(super) fn flow_lambda_expression(
        &mut self,
        expression: &BoundExpr,
        outputs: &[(Box<str>, TypeSymbol)],
        assigned: &mut Assigned,
        span: Span,
    ) {
        let outer = core::mem::replace(&mut self.out_parameters, outputs.iter().cloned().collect());
        assigned.retain(|path| !self.out_parameters.contains_key(root(path)));
        self.expression(expression, assigned, span);
        self.out_parameters = outer;
    }
}
