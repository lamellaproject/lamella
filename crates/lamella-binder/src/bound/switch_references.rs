//! Keep the identity of a reference local across switch sections
//! (ECMA-334 7th ed 7.7.1, General).

use super::*;
use lamella_syntax::ast::{StmtKind, SwitchSection};

#[derive(Debug)]
pub(super) struct SwitchFrame {
    block: usize,
    names: BTreeMap<Box<str>, u32>,
}

#[derive(Debug)]
pub(crate) struct SwitchUse {
    pub(crate) name: Box<str>,
    pub(crate) declaration: u32,
    pub(crate) used_early: bool,
}

impl Binder {
    // A label leaves its statement in the switch block. A nested block
    // has its own local variables (ECMA-334 7th ed 7.7.1, General).
    pub(super) fn push_switch_references(&mut self, sections: &[SwitchSection]) {
        let mut names = BTreeMap::new();
        for mut stmt in sections.iter().flat_map(|s| &s.statements) {
            while let StmtKind::Labeled { statement, .. } = &stmt.kind {
                stmt = statement;
            }
            if let StmtKind::LocalDeclaration { ty, declarators, .. } = &stmt.kind
                && matches!(ty.kind, TypeRefKind::ByRef { .. })
            {
                for local in declarators {
                    names.entry(local.name.clone()).or_insert(local.span.start);
                }
            }
        }
        self.reassignment_sites.switch_frames.push(SwitchFrame {
            block: self.scopes.len() - 1,
            names,
        });
    }

    pub(super) fn pop_switch_references(&mut self) {
        self.reassignment_sites.switch_frames.pop();
    }

    // An early use needs the position of the later declarator. Leave name
    // conflicts to the declaration check when it reaches that declarator.
    pub(super) fn pending_switch_reference(&self, name: &str) -> Option<(usize, u32)> {
        self.reassignment_sites.switch_frames.iter().rev().find_map(|frame| {
            frame.names.get(name).map(|&at| (frame.block, at))
        })
    }

    fn switch_position(&self, name: &str, depth: usize) -> Option<(usize, u32)> {
        let (block, at) = self.pending_switch_reference(name)?;
        (depth == block || depth == block + 1).then_some((block, at))
    }

    pub(super) fn can_lift_switch_local(&self, name: &str) -> bool {
        self.ref_local(name).is_none() || self.switch_position(name, self.scopes.len() - 1).is_some()
    }

    pub(super) fn switch_reference_declaration(&self, name: &str) -> Option<LocalDeclaration> {
        let local = self.scopes.last()?.get(name)?;
        local.reference.map(|_| local.clone())
    }

    pub(super) fn restore_switch_reference(&mut self, name: &str, reference: Option<LocalDeclaration>) {
        if let Some(local) = reference && let Some(slot) = self.declared_here(name) {
            *slot = local;
        }
    }

    pub(super) fn record_switch_reference(&mut self, name: &str, depth: usize, span: Span) {
        let Some((block, declaration)) = self.switch_position(name, depth) else { return };
        if self.ref_local(name).is_none() {
            return;
        }
        let used_early = self.scope_spans.get(&self.scope_ids[block]).is_some_and(|scope| {
            self.diagnostics.iter().any(|d| {
                scope.start <= d.span.start && d.span.start < declaration && matches!(&d.kind,
                    DiagnosticKind::LocalBeforeDeclaration(written)
                    | DiagnosticKind::LocalBeforeDeclarationHidesField { name: written, .. }
                        if written.trim_start_matches('@') == name)
            })
        });
        self.reassignment_sites.switch_uses.insert(span, SwitchUse {
            name: name.into(),
            declaration,
            used_early,
        });
    }
}
