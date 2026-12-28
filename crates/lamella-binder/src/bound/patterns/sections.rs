//! Keep the switch block's locals available across sections.

use super::{
    BTreeMap, BTreeSet, Binder, BoundExpr, BoundExprKind, Box, Diagnostic, DiagnosticKind, Literal,
    Span, TypeSymbol, Vec,
};
use crate::statement::{BoundStmt, BoundStmtKind};
use lamella_syntax::ast::Stmt;

#[derive(Debug, Default)]
pub(super) struct SectionBody {
    labels: BTreeMap<Box<str>, Span>,
    constants: BTreeMap<Box<str>, Option<Literal>>,
}

struct SwitchLocal {
    ty: TypeSymbol,
    names: Vec<Option<Box<str>>>,
    unavailable: Vec<Option<Box<str>>>,
    reference: Option<crate::bound::LocalDeclaration>,
}

impl Binder {
    /// A label declares its variables in the section. A declaration directly
    /// in the statement list belongs to the enclosing switch block, even if
    /// the label comes first (ECMA-334 7th ed 7.3, Declarations).
    pub(in crate::bound) fn check_section_name(&mut self, name: &str, span: Span) -> bool {
        if self.switch_depth == 0 && self.switch_scopes.sections.is_empty() {
            self.remember_child_declaration(name, span);
            return false;
        }
        let Some(scope) = self.innermost_scope_id() else { return false };
        if self.switch_scopes.arms.contains_key(&scope) {
            return false;
        }
        let sites = self.switch_scopes.declarations.entry(scope).or_default();
        if sites.contains_key(name) {
            return false;
        }
        sites.insert(name.into(), span);
        let Some(body) = self.switch_scopes.sections.get_mut(&scope) else { return false };
        if let Some(site) = body.labels.remove(name) {
            self.report(Diagnostic::new(
                DiagnosticKind::LocalShadowsEnclosing { name: name.into() }, site,
            ));
            return true;
        }
        if let Some(parent) = self.scope_parent(scope)
            && self.switch_scopes.declarations.get(&parent).is_some_and(|d| d.contains_key(name))
        {
            self.report(Diagnostic::new(DiagnosticKind::DuplicateLocal { name: name.into() }, span));
            return true;
        }
        false
    }

    pub(in crate::bound) fn record_section_constant(&mut self, name: &str, value: &Option<Literal>) {
        if let Some(scope) = self.innermost_scope_id()
            && let Some(body) = self.switch_scopes.sections.get_mut(&scope)
        {
            body.constants.insert(name.into(), value.clone());
        }
    }

    fn section_local(&mut self, name: &str) -> SwitchLocal {
        let local = BoundExpr {
            ty: self.lookup_local_type(name),
            kind: BoundExprKind::Local(name.into()),
        };
        SwitchLocal {
            names: self.tuple_names_of(&local),
            unavailable: self.unavailable_tuple_names_of(&local),
            ty: local.ty,
            reference: self.switch_reference_declaration(name),
        }
    }

    /// Bind the statements once with the labels in scope. Only the direct
    /// declarations stay visible to the next section (ECMA-334 7th ed
    /// 13.8.3, The switch statement). Keep the original initializers in
    /// their statements so that only a path through the declaration runs them.
    pub(crate) fn bind_pattern_section(
        &mut self,
        statements: &[Stmt],
        label_variables: &mut BTreeSet<Box<str>>,
    ) -> Vec<BoundStmt> {
        let scope = self.innermost_scope_id().expect("open switch section");
        let block = self.scope_parent(scope).expect("enclosing switch block");
        let labels = self.switch_scopes.declarations.remove(&scope).unwrap_or_default();
        label_variables.extend(labels.keys().cloned());
        self.switch_scopes.sections.insert(scope, SectionBody { labels, ..SectionBody::default() });
        let bound: Vec<_> = statements.iter().map(|s| self.bind_statement(s)).collect();
        let direct = self.switch_scopes.declarations.remove(&scope).unwrap_or_default();
        let mut locals = Vec::new();
        for (name, span) in direct {
            if self.local_in_current_scope(&name) {
                let local = self.can_lift_switch_local(&name).then(|| self.section_local(&name));
                locals.push((name, span, local));
            }
        }
        let section = self.switch_scopes.sections.get_mut(&scope).expect("open section body");
        self.switch_scopes.declarations.insert(scope, core::mem::take(&mut section.labels));
        self.exit_scope();
        let mut section = self.switch_scopes.sections.remove(&scope).expect("closed section body");
        for (name, span, local) in locals {
            self.check_nested_declarations(&name);
            self.switch_scopes.declarations.entry(block).or_default().insert(name.clone(), span);
            // A reference local also reserves its name in the switch block
            // (ECMA-334 7th ed 7.3, Declarations).
            // Preserve the name even if we could not bind its declaration.
            let Some(local) = local else {
                self.switch_scopes.ref_names.entry(block).or_default().insert(name);
                continue;
            };
            if let Some(value) = section.constants.remove(&name) {
                self.declare_const_local(&name, value, local.ty);
            } else {
                self.declare_local(&name, local.ty);
                self.restore_switch_reference(&name, local.reference);
            }
            self.record_local_tuple_names(&name, local.names);
            self.record_local_unavailable_tuple_names(&name, local.unavailable);
        }
        for statement in &bound {
            if let BoundStmtKind::Local { declarators, .. } = &statement.kind {
                for local in declarators {
                    self.note_stack_bound_local(&local.name, local.initializer.as_ref());
                }
            }
        }
        bound
    }
}
