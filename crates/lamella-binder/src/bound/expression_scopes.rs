//! Track local names introduced by declaration expressions while the binder
//! determines their types (ECMA-334 7th ed 12.17, Declaration expressions).

use super::{Binder, BoundExpr, BoundExprKind, Diagnostic, DiagnosticKind, MemberResolution, Span};
use crate::deconstruct::Destination;
use crate::statement::{BoundStmt, BoundStmtKind};
use crate::top_level::{VariableNames, expression_variables, statement_list_names};
use lamella_syntax::ast::{Stmt, StmtKind};
use lamella_syntax::version::LanguageVersion;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use core::ops::Range;

#[derive(Clone, Copy, Debug)]
enum Declaration {
    Inferred,
    Explicit,
    Local,
}

/// Even a local whose type is still unknown hides an outer declaration
/// (ECMA-334 7th ed 7.7.1, General). Keep the scope depth so a parameter
/// inside a lambda can still take precedence over a pending declaration.
#[derive(Clone, Debug)]
pub(super) struct DeconstructionNames {
    source: Span,
    depth: usize,
    declarations: BTreeMap<Box<str>, Declaration>,
    references: BTreeMap<Span, Box<str>>,
}

impl DeconstructionNames {
    fn record(&mut self, targets: &[Destination]) {
        for target in targets {
            let (name, declaration) = match target {
                Destination::Declared { name, ty: None, .. } => (name, Declaration::Inferred),
                Destination::Declared { name, ty: Some(_), .. } => (name, Declaration::Explicit),
                Destination::Existing { target, is_new: true, .. } => {
                    let BoundExprKind::Local(name) = &target.kind else { continue };
                    (name, Declaration::Local)
                }
                Destination::Nested { targets, .. } => {
                    self.record(targets);
                    continue;
                }
                _ => continue,
            };
            self.declarations.insert(name.clone(), declaration);
        }
    }
}

impl Binder {
    /// A generated Deconstruct output and its later read share a source
    /// span. Infer the output type, but reserve positions in the argument
    /// list only for names in the source (ECMA-334 7th ed 12.7,
    /// Deconstruction, and 12.17, Declaration expressions).
    pub(super) fn written_output_scope(&self, name: &str) -> Option<super::ScopeId> {
        self.innermost_scope_id().filter(|_| !name.starts_with('<'))
    }

    pub(crate) fn push_declarations(&mut self, targets: &[Destination], source: Span) {
        let mut names = DeconstructionNames {
            source,
            depth: self.scopes.len().saturating_sub(1),
            declarations: BTreeMap::new(),
            references: BTreeMap::new(),
        };
        names.record(targets);
        self.deconstruction_names.push(names);
    }

    pub(crate) fn pop_declarations(&mut self) {
        self.deconstruction_names.pop();
    }

    pub(super) fn hides_deconstruction(&self, name: &str, enclosing: Range<usize>) -> bool {
        self.deconstruction_names.iter().any(|names| {
            enclosing.contains(&names.depth) && names.declarations.contains_key(name)
        })
    }

    /// The prohibition covers both reads and writes in the assignment
    /// (ECMA-334 7th ed 12.17, Declaration expressions).
    pub(super) fn invalid_deconstruction_reference(&mut self, name: &str, span: Span) -> bool {
        let Some(index) = self.deconstruction_names.iter().rposition(|names| {
            names.source.start <= span.start && span.end <= names.source.end
                && names.declarations.contains_key(name)
        }) else {
            return false;
        };
        let names = &self.deconstruction_names[index];
        if self.lookup_local_depth(name).is_some_and(|(depth, _)| depth > names.depth) {
            return false;
        }
        let kind = match names.declarations[name] {
            Declaration::Local => {
                self.deconstruction_names[index].references.insert(span, name.into());
                return false;
            }
            Declaration::Inferred => DiagnosticKind::LocalBeforeDeclaration(name.into()),
            Declaration::Explicit => {
                if let Some(current) = &self.current_type
                    && let MemberResolution::Field(_) = self.simple_name_member(current, name, &mut None, Some)
                {
                    DiagnosticKind::UseOfUnassignedLocal { name: name.into() }
                } else {
                    DiagnosticKind::NameNotFound { name: name.into() }
                }
            }
        };
        self.report(Diagnostic::new(kind, span));
        true
    }

    /// Flow analysis uses the start of the generated statement. If its
    /// operand names just one local once, point at the name even inside
    /// parentheses, a call or a lambda.
    pub(crate) fn deconstruction_site(&self, at: Span, value: &BoundExpr) -> Span {
        let Some(names) = self.deconstruction_names.last() else { return at };
        let mut sites = names.references.range(Span::empty_at(at.start)..Span::empty_at(at.end));
        let Some((&site, name)) = sites.next() else { return at };
        if site.end > at.end || sites.next().is_some() {
            return at;
        }
        let mut used = BTreeSet::new();
        crate::flow::collect_uses(value, &mut used);
        if used.len() == 1 && used.contains(name) { site } else { at }
    }
}

struct EmbeddedNames(bool);

impl VariableNames for EmbeddedNames {
    fn local_name(&mut self, _name: &str) {
        self.0 = true;
    }

    fn output_declaration(&mut self, name: &str, _at: Span) {
        self.0 |= name != "_";
    }
}

fn declares_in_statement(stmt: &Stmt) -> bool {
    let mut names = EmbeddedNames(false);
    match &stmt.kind {
        StmtKind::Switch { expression, .. } | StmtKind::Lock { expression, .. } => {
            expression_variables(expression, &mut names);
        }
        _ => statement_list_names(core::slice::from_ref(stmt), &mut names),
    }
    names.0
}

/// Keep the child's source position so closure lowering can find its
/// scope. Only the child contributes a sequence point.
fn scope_embedded(body: &mut Stmt) {
    let inner = core::mem::replace(body, Stmt::new(StmtKind::Empty, body.span));
    body.kind = StmtKind::Block(alloc::vec![inner]);
}

impl Binder {
    /// The expansion evaluates the collection once outside the iteration
    /// scope (ECMA-334 7th ed 7.7.1, General, and 13.9.5, The foreach
    /// statement). A fixed initializer also keeps its names through the
    /// body (ECMA-334 7th ed 23.7, The fixed statement). Use the header
    /// span to distinguish this outer block from the scope opened for
    /// the variable itself.
    fn bind_header_scope(&mut self, stmt: &Stmt) -> Option<BoundStmt> {
        let expression = match &stmt.kind {
            StmtKind::ForEach { collection, .. }
            | StmtKind::ForEachDeconstruction { collection, .. } => collection,
            StmtKind::Fixed { init, .. } => init,
            _ => return None,
        };
        let span = Span::new(stmt.span.start, expression.span.end);
        if self.innermost_scope_id().and_then(|id| self.scope_span(id)) == Some(span) {
            return None;
        }
        let mut names = EmbeddedNames(false);
        expression_variables(expression, &mut names);
        if !names.0 {
            return None;
        }
        self.enter_scope_at(span);
        let inner = self.bind_statement(stmt);
        self.exit_scope();
        Some(BoundStmt { kind: BoundStmtKind::Block(alloc::vec![inner]), span })
    }

    /// Each embedded statement outside a statement list has a separate
    /// declaration space (ECMA-334 7th ed 7.3, Declarations). A name in
    /// the condition of an if stays in the space containing the if.
    pub(crate) fn bind_statement_spaces(&mut self, stmt: &Stmt) -> Option<BoundStmt> {
        if self.language_version() < LanguageVersion::CSharp7 {
            return None;
        }
        if let Some(bound) = self.bind_header_scope(stmt) {
            return Some(bound);
        }
        let (body, other) = match &stmt.kind {
            StmtKind::If { then_branch, else_branch, .. } => (then_branch, else_branch.as_deref()),
            StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. }
            | StmtKind::For { body, .. } | StmtKind::ForEach { body, .. }
            | StmtKind::ForEachDeconstruction { body, .. }
            | StmtKind::Using { body, declaration: false, .. }
            | StmtKind::Lock { body, .. } | StmtKind::Fixed { body, .. } => (body, None),
            _ => return None,
        };
        let first = declares_in_statement(body);
        let second = other.is_some_and(declares_in_statement);
        if !first && !second {
            return None;
        }
        let mut scoped = stmt.clone();
        match &mut scoped.kind {
            StmtKind::If { then_branch, else_branch, .. } => {
                if first {
                    scope_embedded(then_branch);
                }
                if second && let Some(branch) = else_branch {
                    scope_embedded(branch);
                }
            }
            StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. }
            | StmtKind::For { body, .. } | StmtKind::ForEach { body, .. }
            | StmtKind::ForEachDeconstruction { body, .. } | StmtKind::Using { body, .. }
            | StmtKind::Lock { body, .. } | StmtKind::Fixed { body, .. } => scope_embedded(body),
            _ => unreachable!(),
        }
        Some(self.bind_statement(&scoped))
    }
}
