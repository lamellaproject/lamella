//! Track reads of a record's primary parameters across its partial declarations.

use super::{
    Binder, BoundExpr, BoundExprKind, Diagnostic, DiagnosticKind, ScopeId, Span, without_parentheses,
};
use crate::flow::field_type_key;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use lamella_syntax::ast::{AssignmentOperator, Expr, ExprKind, Member, Parameter, TypeDecl};
use lamella_syntax::parser::records::{RecordLayout, RecordRole};

#[derive(Debug)]
struct PendingParameter {
    owner: Box<str>,
    name: Box<str>,
    span: Span,
    unit: usize,
}

#[derive(Debug, Default)]
pub(super) struct RecordReads {
    pub(super) scope: Option<ScopeId>,
    sites: BTreeMap<Span, (Box<str>, Box<str>)>,
    read: BTreeSet<(Box<str>, Box<str>)>,
    pending: BTreeMap<usize, Vec<PendingParameter>>,
}

impl Binder {
    // The store into a generated property reads its parameter. For a written
    // member, an initializer in any part can supply the read (C# 9 proposal,
    // Records, Primary Constructor and Properties).
    pub(crate) fn expect_record_reads(
        &mut self,
        declaration: &TypeDecl,
        parameters: &[Parameter],
        layout: &RecordLayout,
    ) {
        let Some(owner) = self.current_type.as_ref().and_then(field_type_key) else {
            return;
        };
        let generated: BTreeSet<_> = declaration
            .members
            .iter()
            .zip(&layout.roles)
            .filter_map(|(member, role)| match (member, role) {
                (Member::Property { name, .. }, Some(RecordRole::Position)) => Some(name),
                _ => None,
            })
            .collect();
        for parameter in parameters {
            if !generated.contains(&parameter.name) {
                self.record_reads
                    .pending
                    .entry(layout.last_part_unit)
                    .or_default()
                    .push(PendingParameter {
                        owner: owner.clone(),
                        name: parameter.name.clone(),
                        span: parameter.name_span,
                        unit: self.source_unit,
                    });
            }
        }
    }

    // A base argument sees the primary constructor's parameters (C# 9
    // proposal, Records, Primary Constructor). Check the file and argument
    // list before using the scope so a secondary constructor can have a
    // parameter with the same name.
    fn record_parameter_scope(&self, span: Span) -> Option<ScopeId> {
        if self.in_field_initializer {
            return self.record_reads.scope;
        }
        if !self.in_constructor_initializer {
            return None;
        }
        let info = self.model.get_by_symbol(self.current_type.as_ref()?)?;
        let record = info.record.as_ref()?;
        let arguments = record.base_argument_span?;
        if record.generated_at.0 == self.source_unit
            && arguments.start <= span.start
            && span.end <= arguments.end
        {
            self.chain_scope
        } else {
            None
        }
    }

    pub(super) fn record_parameter_access(&mut self, expr: &Expr, bound: &BoundExpr) {
        if !self.in_field_initializer && !self.in_constructor_initializer {
            return;
        }
        let name = match &expr.kind {
            ExprKind::Name { name, .. } if matches!(bound.kind, BoundExprKind::Local(_)) => name,
            ExprKind::Assignment {
                operator: AssignmentOperator::Assign,
                target,
                ..
            }
            | ExprKind::RefArgument {
                out: true,
                operand: target,
                ..
            } => return self.exclude_record_write(target),
            _ => return,
        };
        let Some(scope) = self.record_parameter_scope(expr.span) else {
            return;
        };
        // A lambda may capture the parameter or declare its own local with
        // the same name. Compare the scope of the innermost declaration.
        let Some(depth) = self
            .scopes
            .iter()
            .rposition(|locals| locals.contains_key(name.as_ref()))
        else {
            return;
        };
        if self.scope_ids.get(depth) != Some(&scope) {
            return;
        }
        let Some(owner) = self.current_type.as_ref().and_then(field_type_key) else {
            return;
        };
        self.record_reads.sites.insert(expr.span, (owner, name.clone()));
    }

    // The binder visits a name before it knows that the parent only writes
    // it. Discard that occurrence alone so that X = X + 1 keeps its read.
    // Deconstruction binds each assignment target separately.
    pub(super) fn exclude_record_write(&mut self, written: &Expr) {
        if (self.in_field_initializer || self.in_constructor_initializer) && !self.record_reads.sites.is_empty() {
            self.record_reads.sites.remove(&without_parentheses(written).span);
        }
    }

    pub(super) fn report_unread_record_parameters(&mut self) {
        self.record_reads.scope = None;
        // Spans identify individual reads within this file. Keep only the
        // type and parameter names when combining reads from different files.
        self.record_reads
            .read
            .extend(core::mem::take(&mut self.record_reads.sites).into_values());
        let Some(parameters) = self.record_reads.pending.remove(&self.source_unit) else {
            return;
        };
        for PendingParameter {
            owner,
            name,
            span,
            unit,
        } in parameters
        {
            if self.record_reads.read.remove(&(owner, name.clone())) {
                continue;
            }
            self.report(Diagnostic::new(
                DiagnosticKind::UnreadRecordParameter { name, unit },
                span,
            ));
        }
    }
}

// A later part can read a parameter from an earlier file. Only the last
// part can settle the warning, but the span belongs to the header's file.
pub(crate) fn route_record_warnings(units: &mut [Vec<Diagnostic>]) {
    for index in 1..units.len() {
        let (earlier, current) = units.split_at_mut(index);
        let moved = current[0].extract_if(
            ..,
            |d| matches!(d.kind, DiagnosticKind::UnreadRecordParameter { unit, .. } if unit < index),
        );
        for diagnostic in moved {
            if let DiagnosticKind::UnreadRecordParameter { unit, .. } = diagnostic.kind {
                earlier[unit].push(diagnostic);
            }
        }
    }
}
