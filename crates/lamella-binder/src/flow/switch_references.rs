//! Check the address of a reference local on every path into a switch
//! section (ECMA-334 7th ed 9.4.4.7, Switch statements).

use super::*;

impl Analyzer<'_> {
    // The flow walk often has the span of a whole statement. Pair each
    // bound use with its source position and keep the pair on a second
    // visit through a jump.
    fn switch_site(&mut self, expr: &BoundExpr, span: Span) -> Option<(String, Span)> {
        if self.reassignments.as_ref()?.sites.switch_uses.is_empty() {
            return None;
        }
        let path = self.variable_path(expr)?;
        let cursor = self.reassignments.as_mut()?;
        let id = core::ptr::from_ref(expr).addr();
        let interval = Span::empty_at(span.start)..Span::empty_at(span.end);
        for (&at, site) in cursor.sites.switch_uses.range(interval) {
            if at.end <= span.end && &*site.name == root(&path)
                && *cursor.switch_uses.entry(at).or_insert(id) == id
            {
                return Some((path, at));
            }
        }
        None
    }

    // Passing the referent as an output requires the address of the
    // variable to write (ECMA-334 7th ed 9.7.1, General).
    pub(super) fn check_switch_address(&mut self, expr: &BoundExpr, assigned: &Assigned, span: Span) -> bool {
        let Some((path, at)) = self.switch_site(expr, span) else { return false };
        if !matches!(expr.kind, BoundExprKind::Local(_)) {
            return false;
        }
        if !covered(&path, assigned) {
            self.diagnostics.push(Diagnostic::new(self.unassigned_variable(&path), at));
        }
        true
    }

    pub(super) fn read_switch_reference(&mut self, expr: &BoundExpr, assigned: &Assigned, span: Span) -> bool {
        if matches!(expr.kind, BoundExprKind::Local(_)) {
            return self.check_switch_address(expr, assigned, span);
        }
        let Some((path, at)) = self.switch_site(expr, span) else { return false };
        self.read(&path, &expr.ty, assigned, at);
        true
    }

    // An ordinary assignment writes through the reference. Only a ref
    // assignment replaces the address (ECMA-334 7th ed 9.7.1, General,
    // and 12.21.3, Ref assignment).
    pub(super) fn switch_store(
        &mut self,
        operator: AssignmentOperator,
        target: &BoundExpr,
        value: &BoundExpr,
        assigned: &mut Assigned,
        span: Span,
    ) -> bool {
        let Some((path, at)) = self.switch_site(target, span) else { return false };
        if matches!(target.kind, BoundExprKind::Local(_)) {
            let missing = !covered(&path, assigned);
            self.expression(value, assigned, span);
            if missing {
                self.diagnostics.push(Diagnostic::new(self.unassigned_variable(&path), at));
            }
            return true;
        }
        // Track a struct's fields separately (ECMA-334 7th ed 9.4.1,
        // General). A compound assignment also reads the field.
        if operator == AssignmentOperator::Assign {
            return false;
        }
        self.read(&path, &target.ty, assigned, at);
        self.expression(value, assigned, span);
        assigned.insert(path.into());
        true
    }

    // A jump can replace all diagnostics for a section. Suppress repeated
    // reports only after the assignment states of the sections agree.
    pub(super) fn finish_switch_references(&mut self) {
        let Some(cursor) = &self.reassignments else { return };
        let uses = &cursor.sites.switch_uses;
        if uses.is_empty() {
            return;
        }
        let mut reported = BTreeSet::new();
        self.diagnostics.retain(|d| {
            if let DiagnosticKind::UseOfUnassignedLocal { name } = &d.kind
                && let Some(site) = uses.get(&d.span)
                && *name == site.name
            {
                return !site.used_early && reported.insert(site.declaration);
            }
            true
        });
    }
}
