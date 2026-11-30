//! Flow analysis (ECMA-334 1st ed, clause 12).

use crate::bound::{
    constant_value, literal_int_value, BoundExpr, BoundExprKind, BoundInitializer,
    BoundInitializerTarget, BoundMemberInitializerValue,
};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::statement::{BoundLabel, BoundStmt, BoundStmtKind, BoundSwitchLabel, BoundSwitchSection};
use crate::special::SpecialType;
use crate::symbols::{Model, TypeKind};
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
use lamella_syntax::ast::{AssignmentOperator, BinaryOperator, Literal, UnaryOperator};
use lamella_syntax::span::Span;

/// Whether executing `stmt` always transfers control away rather than reaching its endpoint
/// (ECMA-334 2nd ed 15.1; 4th ed 15.1; C# 3.0 spec, 8.1; C# 4.0 spec, 8.1;
/// ECMA-334 5th ed 13.2; 6th ed 12.2; 7th ed 13.2), given that its start is reached.
/// A reachable `goto` reaches its target inside `stmt`, so `{ goto L; L: F(); }`
/// reaches its end.
/// Codegen consumes this form to decide whether a branch over an `else`, or a `leave` out of a
/// protected region, is needed; the `CS0161` test uses [`method_body_always_exits`].
#[must_use]
pub fn always_exits(stmt: &BoundStmt) -> bool {
    exits(stmt, &Jumps::reaching(stmt, BTreeSet::new(), None))
}

/// The `CS0161` endpoint test for a whole method body. An undefined-label `goto`
/// receives `CS0159` and leaves the endpoint reachable for this check. The model
/// identifies constant switch values and the sections they can enter
/// (ECMA-334 2nd ed 15.7.2 and 4th ed 15.7.2,
/// C# 3.0 spec, 8.7.2; C# 4.0 spec, 8.7.2; ECMA-334 5th ed 13.8.3;
/// 6th ed 12.8.3; 7th ed 13.8.3).
#[must_use]
pub fn method_body_always_exits(body: &BoundStmt, model: &Model) -> bool {
    exits(body, &Jumps::reaching(body, undefined_goto_labels(body), Some(model)))
}

/// What the endpoint test knows about the `goto`s inside the statement it was asked about.
struct Jumps<'a> {
    /// Type information for the method endpoint's constant switch analysis.
    model: Option<&'a Model>,
    /// The labels a `goto` names that no statement declares (`CS0159`): such a `goto` cannot jump.
    undefined: BTreeSet<BoundLabel>,
    /// The labels a REACHABLE `goto` targets. A statement carrying one is reached through the jump
    /// even when the statement before it never completes.
    reached: BTreeSet<BoundLabel>,
}

impl<'a> Jumps<'a> {
    /// The jumps of `stmt`, its start taken as reached. A `goto` can leave a block but never enter
    /// one (ECMA-334 2nd ed 15.9.3; 4th ed 15.9.3; C# 3.0 spec, 8.9.3;
    /// C# 4.0 spec, 8.9.3; ECMA-334 5th ed 13.10.4; 6th ed 12.10.4; 7th ed 13.10.4).
    /// Every `goto` that targets a label inside `stmt` therefore lies inside it as
    /// well, and `stmt` alone decides which of its labels are reached.
    ///
    /// Which labels are reached depends on which `goto`s are, and that depends on which labels
    /// are: the set grows from empty, one walk at a time, until a walk adds nothing.
    fn reaching(
        stmt: &BoundStmt,
        undefined: BTreeSet<BoundLabel>,
        model: Option<&'a Model>,
    ) -> Jumps<'a> {
        let mut jumps = Jumps {
            model,
            undefined,
            reached: BTreeSet::new(),
        };
        loop {
            let mut found = BTreeSet::new();
            jumps.reachable_gotos(stmt, &mut found);
            let before = jumps.reached.len();
            jumps.reached.extend(found);
            if jumps.reached.len() == before {
                return jumps;
            }
        }
    }

    /// Records in `found` the label of every `goto` that control reaches inside `stmt`, its start
    /// taken as reached. A statement list is reached in order ([`Jumps::sequence_gotos`]); every
    /// other statement's children are taken as reached when it is.
    fn reachable_gotos(&self, stmt: &BoundStmt, found: &mut BTreeSet<BoundLabel>) {
        match &stmt.kind {
            BoundStmtKind::Goto(label) => {
                found.insert(label.clone());
            }
            BoundStmtKind::Block(statements) => self.sequence_gotos(statements, found),
            BoundStmtKind::Switch { expression, sections, .. } => {
                let reachable = self
                    .model
                    .and_then(|model| switch_section_reachability(expression, sections, model));
                for (index, section) in sections.iter().enumerate() {
                    if reachable.as_ref().is_some_and(|r| !r[index]) {
                        continue;
                    }
                    self.sequence_gotos(&section.statements, found);
                }
            }
            _ => {
                for child in stmt.children() {
                    self.reachable_gotos(child, found);
                }
            }
        }
    }

    /// [`Jumps::reachable_gotos`] over a statement list run in order: a statement is reached when
    /// the one before it completes, or when a reached label marks it.
    fn sequence_gotos(&self, statements: &[BoundStmt], found: &mut BTreeSet<BoundLabel>) {
        let mut reachable = true;
        for statement in statements {
            reachable |= self.marks(statement);
            if reachable {
                self.reachable_gotos(statement, found);
                reachable = !exits(statement, self);
            }
        }
    }

    /// Whether control reaches the end of `statements`, run in order from a reached start: the
    /// end of the last statement is reachable, counting a statement that a reached label marks
    /// as reached whatever precedes it.
    fn sequence_completes(&self, statements: &[BoundStmt]) -> bool {
        let mut reachable = true;
        for statement in statements {
            reachable |= self.marks(statement);
            if reachable && exits(statement, self) {
                reachable = false;
            }
        }
        reachable
    }

    /// Whether a reached statement can break out of its enclosing switch. A break exits
    /// the nearest enclosing switch, while, do, for or foreach statement (ECMA-334
    /// 2nd ed 15.9.1, 4th ed 15.9.1, C# 3.0 spec, 8.9.1, C# 4.0 spec, 8.9.1,
    /// ECMA-334 5th ed 13.10.2, 6th ed 12.10.2 and 7th ed 13.10.2). A label can
    /// restore reachability after a preceding jump.
    fn breaks_switch(&self, stmt: &BoundStmt) -> bool {
        use BoundStmtKind as Kind;
        match &stmt.kind {
            Kind::Break => true,
            Kind::While { .. }
            | Kind::DoWhile { .. }
            | Kind::For { .. }
            | Kind::ForEach { .. }
            | Kind::Switch { .. }
            | Kind::LocalFunction(_) => false,
            Kind::Block(statements) => self.sequence_breaks_switch(statements),
            Kind::Try { finally: Some(finally), .. } if exits(finally, self) => false,
            _ => stmt.children().into_iter().any(|child| self.breaks_switch(child)),
        }
    }

    fn sequence_breaks_switch(&self, statements: &[BoundStmt]) -> bool {
        let mut reachable = true;
        for statement in statements {
            reachable |= self.marks(statement);
            if reachable {
                if self.breaks_switch(statement) {
                    return true;
                }
                reachable = !exits(statement, self)
                    && !matches!(statement.kind, BoundStmtKind::Continue);
            }
        }
        false
    }

    /// Whether `stmt` carries a label a reachable `goto` targets -- its own, or one on the labeled
    /// statement it labels in turn (`A: B: F();`).
    fn marks(&self, stmt: &BoundStmt) -> bool {
        let mut current = stmt;
        while let BoundStmtKind::Labeled { label, body } = &current.kind {
            if self.reached.contains(label) {
                return true;
            }
            current = body;
        }
        false
    }
}

/// The `goto` targets in `body` that name no declared label -- exactly the labels [`check_labels`]
/// reports `CS0159` for. Comparing the identities resolved during binding, rather than spellings,
/// keeps the exit analysis and CS0159 in agreement even when disjoint scopes reuse a name.
fn undefined_goto_labels(body: &BoundStmt) -> BTreeSet<BoundLabel> {
    let mut declared: BTreeSet<BoundLabel> = BTreeSet::new();
    visit_statements(body, &mut |stmt| {
        if let BoundStmtKind::Labeled { label, .. } = &stmt.kind {
            declared.insert(label.clone());
        }
    });
    let mut undefined: BTreeSet<BoundLabel> = BTreeSet::new();
    visit_statements(body, &mut |stmt| {
        if let BoundStmtKind::Goto(label) = &stmt.kind {
            if !declared.contains(label) {
                undefined.insert(label.clone());
            }
        }
    });
    undefined
}

/// The core endpoint-reachability test: whether `stmt` always transfers control away rather than
/// reaching its endpoint, given the `goto`s [`Jumps`] found inside the statement the question was
/// first asked about.
fn exits(stmt: &BoundStmt, jumps: &Jumps<'_>) -> bool {
    use BoundStmtKind as Kind;
    match &stmt.kind {
        Kind::Return(_) | Kind::Throw(_) => true,
        Kind::Goto(label) => !jumps.undefined.contains(label),
        Kind::GotoCase(_) | Kind::GotoCaseString(_) | Kind::GotoDefault => true,
        Kind::Block(statements) => !jumps.sequence_completes(statements),
        Kind::If {
            then_branch,
            else_branch: Some(else_branch),
            ..
        } => exits(then_branch, jumps) && exits(else_branch, jumps),
        Kind::While { condition, body } => is_const_true(condition) && !loop_breaks(body),
        Kind::For {
            condition, body, ..
        } => condition.as_ref().is_none_or(is_const_true) && !loop_breaks(body),
        Kind::DoWhile { body, condition } => {
            exits(body, jumps) || (is_const_true(condition) && !loop_breaks(body))
        }
        Kind::Lock { body, .. } | Kind::Using { body, .. } | Kind::Fixed { body, .. } => {
            exits(body, jumps)
        }
        Kind::Checked(inner) | Kind::Unchecked(inner) => exits(inner, jumps),
        Kind::Labeled { body, .. } => exits(body, jumps),
        Kind::Try {
            body,
            catches,
            finally,
        } => {
            finally
                .as_ref()
                .is_some_and(|block| exits(block, jumps))
                || (exits(body, jumps)
                    && catches
                        .iter()
                        .all(|catch| exits(&catch.body, jumps)))
        }
        // A constant switch has no unmatched path when it selects a section. Only
        // reachable sections contribute to its endpoint (ECMA-334 2nd ed 15.7.2;
        // 4th ed 15.7.2; C# 3.0 spec, 8.7.2; C# 4.0 spec, 8.7.2;
        // ECMA-334 5th ed 13.8.3; 6th ed 12.8.3; 7th ed 13.8.3).
        Kind::Switch { expression, sections, .. } => {
            if let Some(reachable) = jumps
                .model
                .and_then(|model| switch_section_reachability(expression, sections, model))
            {
                return reachable.iter().any(|&reached| reached)
                    && sections.iter().zip(&reachable).all(|(section, reached)| {
                        !reached
                            || (!jumps.sequence_breaks_switch(&section.statements)
                                && !jumps.sequence_completes(&section.statements))
                    });
            }
            let has_default = sections
                .iter()
                .any(|section| section.labels.iter().any(matches_every_value));
            has_default
                && sections
                    .iter()
                    .all(|section| !jumps.sequence_completes(&section.statements))
        }
        _ => false,
    }
}

/// Whether an expression is the constant `true` -- the condition of a loop that only a `break`
/// can end. The code generator asks the same question, so a loop this analysis calls endless is
/// written with no exit test.
#[must_use]
pub fn is_const_true(expr: &BoundExpr) -> bool {
    matches!(&expr.kind, BoundExprKind::Literal(Literal::Boolean(true)))
}

/// Whether an expression is the constant `false`.
fn is_const_false(expr: &BoundExpr) -> bool {
    matches!(&expr.kind, BoundExprKind::Literal(Literal::Boolean(false)))
}

/// The variables definitely assigned at a program point, each named by its PATH: a local or a
/// parameter by its name, and an instance variable of a struct-type variable by the path of the
/// variable containing it, [`MEMBER`] and the field's name (`lo.A.X`).
///
/// The instance variables of a struct-type variable are tracked "individually as well as
/// collectively" (ECMA-334 2nd ed 12.3, Definite assignment): an instance variable is definitely
/// assigned when the variable containing it is, and a struct-type variable when each
/// of its instance variables is. So a path in the set stands for every instance variable under it
/// as well ([`covered`]), and a struct-type variable whose path is not in the set is assigned when
/// each of its instance variables is (`Analyzer::is_assigned`).
type Assigned = BTreeSet<Box<str>>;

/// What joins a variable's path to the name of one of its instance variables. An identifier never
/// holds it (ECMA-334 2nd ed 9.4.2, Identifiers), so a path splits at it unambiguously.
const MEMBER: char = '.';

/// Whether `path` is definitely assigned by `set` without asking about its instance variables:
/// `path` is in it, or a variable containing it is.
fn covered(path: &str, set: &Assigned) -> bool {
    let mut end = path.len();
    loop {
        if set.contains(&path[..end]) {
            return true;
        }
        match path[..end].rfind(MEMBER) {
            Some(at) => end = at,
            None => return false,
        }
    }
}

/// The variable a path starts from: the local or parameter itself.
fn root(path: &str) -> &str {
    path.split(MEMBER).next().unwrap_or(path)
}

/// The type definition `ty` names: an instantiation's generic definition, a by-reference type's
/// referent's, and any other type itself.
fn definition_of(ty: &TypeSymbol) -> TypeSymbol {
    match ty {
        TypeSymbol::ByRef(referent) => definition_of(referent),
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => crate::symbols::definition_symbol(definition, arguments.len()),
        other => other.clone(),
    }
}

/// What two ways of reaching one point both definitely assign. A path survives when the other way
/// assigns it, or a variable containing it: one way assigning `p` whole and the other only `p.X`
/// leave `p.X` assigned, and not `p`.
fn meet(left: &Assigned, right: &Assigned) -> Assigned {
    let mut both: Assigned = left.iter().filter(|path| covered(path, right)).cloned().collect();
    both.extend(right.iter().filter(|path| covered(path, left)).cloned());
    both
}

/// The definite-assignment state a BOOLEAN expression leaves, split by the value it produced
/// (12.3.1). `if (o is string s)` assigns `s` on the true branch and nothing on the false one, and
/// one set cannot say that.
///
///
struct BoolState {
    /// What is definitely assigned where the expression produced `true`, or `None` where it
    /// cannot produce `true` at all.
    when_true: Option<Assigned>,
    /// The same for `false`.
    when_false: Option<Assigned>,
}

impl BoolState {
    /// The state for an expression whose result says nothing about what it assigned -- both
    /// halves reachable, with the same set. Every expression that is not a `&&`, `||`, `!`,
    /// boolean `?:` or boolean constant is one.
    fn same(assigned: Assigned) -> Self {
        Self {
            when_true: Some(assigned.clone()),
            when_false: Some(assigned),
        }
    }

    /// What holds whichever way the expression went: the state after it, used for its VALUE.
    fn meet(self) -> Assigned {
        both(self.when_true, self.when_false).unwrap_or_default()
    }

    /// The state a branch taken on `true` starts from. An UNREACHABLE half falls back to the
    /// entry state rather than to everything: the branch is dead, so what it contributes to the
    /// merge is discarded either way, and the entry state is what makes the diagnostics inside it
    /// the ones csc reports.
    fn on_true(self, entry: &Assigned) -> Assigned {
        self.when_true.unwrap_or_else(|| entry.clone())
    }

    /// [`Self::on_true`] for the `false` branch.
    fn on_false(self, entry: &Assigned) -> Assigned {
        self.when_false.unwrap_or_else(|| entry.clone())
    }
}

/// Two ways of reaching one program point, combined: only what both assign survives, and a way
/// that cannot happen constrains nothing.
fn both(left: Option<Assigned>, right: Option<Assigned>) -> Option<Assigned> {
    match (left, right) {
        (None, other) | (other, None) => other,
        (Some(left), Some(right)) => Some(meet(&left, &right)),
    }
}

/// The flow that leaves a statement: it either reaches its endpoint with a given
/// definitely-assigned set, or transfers control away (and the endpoint is
/// unreachable).
enum Flow {
    Reaches(Assigned),
    Exits,
}

/// Reports `CS0168`/`CS0219` for a declared local that no use reads. Uses are resolved to a
/// specific DECLARATION by lexical scope (see [`UnusedScan`]), not matched by bare name, so a
/// shadowed or duplicated outer local that is assigned-never-read is caught even though another
/// local of the same name is read. `CS0219` "assigned but its value is never used" fires only when
/// the initializer is a compile-time CONSTANT -- csc does not warn a local initialized with a
/// non-constant expression (`s.Length`, `M()`), whose evaluation may matter -- and `CS0168`
/// "declared but never used" when there is no initializer at all. A local of an unresolved type
/// already carries CS0246, so it is tracked for scope resolution but never itself warned.
#[must_use]
pub fn check_unused_locals(
    body: &BoundStmt,
    also_used: &BTreeSet<Box<str>>,
    unused_functions: &[crate::local_function::LocalFunctionId],
    model: &Model,
) -> Vec<Diagnostic> {
    let mut scan = UnusedScan {
        model,
        scopes: alloc::vec![BTreeMap::new()],
        declared: Vec::new(),
        used: BTreeSet::new(),
        unused_functions,
    };
    scan.statement(body);
    let seeded: Vec<usize> = scan
        .declared
        .iter()
        .enumerate()
        .filter(|(_, decl)| also_used.contains(&decl.name))
        .map(|(index, _)| index)
        .collect();
    scan.used.extend(seeded);
    let UnusedScan { declared, used, .. } = scan;
    declared
        .into_iter()
        .enumerate()
        .filter(|(index, decl)| decl.warnable && !used.contains(index))
        .filter_map(|(_, decl)| {
            if decl.function {
                return Some(Diagnostic::new(
                    DiagnosticKind::LocalFunctionNeverUsed { name: decl.name },
                    decl.span,
                ));
            }
            let kind = match decl.initializer {
                Some(true) => DiagnosticKind::UnusedLocalValue { name: decl.name },
                None => DiagnosticKind::UnusedLocal { name: decl.name },
                Some(false) => return None,
            };
            Some(Diagnostic::new(kind, decl.span))
        })
        .collect()
}

/// One declared local for the unused-local scan.
struct LocalDecl {
    name: Box<str>,
    span: Span,
    /// `None` = no initializer (CS0168), `Some(true)` = a constant initializer (CS0219),
    /// `Some(false)` = a non-constant initializer (no warning -- matching csc).
    initializer: Option<bool>,
    /// Whether this declaration is a warning candidate. A local of an unresolved type (already
    /// CS0246) is tracked for scope resolution -- so a use of its name resolves to it rather than
    /// leaking to an outer local -- but is never itself warned.
    warnable: bool,
    /// Whether this is a LOCAL FUNCTION nothing refers to (`CS8321`), recorded in declaration
    /// order among the locals so the warnings come out in csc's order.
    function: bool,
}

/// Resolves each local USE to the declaration it reads -- the innermost in-scope local of that name,
/// the FIRST declaration winning within a single scope (csc's recovery for a duplicate) -- so a
/// declaration is warned only when NO use resolves to IT, not merely when its name is reused. Every
/// use of a uniquely-named local still resolves to its one declaration, so this is identical to
/// name-keying on all code without repeated names; it differs only for a shadow (CS0136), a
/// duplicate (CS0128), or a valid same-name reuse across disjoint scopes -- exactly the cases csc
/// keys per-declaration.
struct UnusedScan<'a> {
    model: &'a Model,
    /// A stack of lexical scopes, innermost last; each maps a local name to the index in `declared`
    /// of the first declaration of that name in the scope.
    scopes: Vec<BTreeMap<Box<str>, usize>>,
    declared: Vec<LocalDecl>,
    /// The indices in `declared` that some use resolves to.
    used: BTreeSet<usize>,
    /// The local functions nothing refers to, which the binder counted as it resolved names.
    unused_functions: &'a [crate::local_function::LocalFunctionId],
}

impl UnusedScan<'_> {
    /// The declaration a use of `name` reads: the innermost scope that declares it.
    fn resolve(&self, name: &str) -> Option<usize> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
    }

    /// Marks the declaration a use of `name` reads (if any) used.
    fn use_local(&mut self, name: &str) {
        if let Some(index) = self.resolve(name) {
            self.used.insert(index);
        }
    }

    /// Records a local in the current (innermost) scope. A later same-name declaration in the same
    /// scope (a duplicate) does not displace the first for resolution, but is still tracked so it can
    /// be warned as the dead one.
    fn declare(&mut self, name: &str, span: Span, initializer: Option<bool>, warnable: bool) {
        let index = self.declared.len();
        self.declared.push(LocalDecl {
            name: name.into(),
            span,
            initializer,
            warnable,
            function: false,
        });
        self.scopes
            .last_mut()
            .expect("a scope is always open")
            .entry(name.into())
            .or_insert(index);
    }

    /// Resolves every local use in `expr` against the current scopes.
    fn uses(&mut self, expr: &BoundExpr) {
        visit_local_uses(expr, &mut |name| self.use_local(name));
    }

    /// Walks `statements` as one fresh lexical scope (a block, a `switch` body).
    fn block(&mut self, statements: &[BoundStmt]) {
        self.scopes.push(BTreeMap::new());
        for statement in statements {
            self.statement(statement);
        }
        self.scopes.pop();
    }

    /// Walks `stmt`, declaring the locals it introduces into the current scope and resolving the
    /// uses it contains. Only a block and the `for`/`using`/`switch` bodies open a new scope; an
    /// embedded non-block statement cannot declare a local, so it needs none.
    fn statement(&mut self, stmt: &BoundStmt) {
        match &stmt.kind {
            BoundStmtKind::Local { ty, declarators } => {
                let warnable = !ty.is_error() && !ty.is_void();
                for declarator in declarators {
                    let initializer = declarator
                        .initializer
                        .as_ref()
                        .map(|init| constant_value(init, self.model).is_some());
                    self.declare(&declarator.name, stmt.span, initializer, warnable);
                    if let Some(init) = &declarator.initializer {
                        self.uses(init);
                    }
                }
            }
            BoundStmtKind::Block(statements) => self.block(statements),
            BoundStmtKind::Expression(expr) => self.uses(expr),
            BoundStmtKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.uses(condition);
                self.statement(then_branch);
                if let Some(else_branch) = else_branch {
                    self.statement(else_branch);
                }
            }
            BoundStmtKind::While { condition, body } | BoundStmtKind::DoWhile { condition, body } => {
                self.uses(condition);
                self.statement(body);
            }
            BoundStmtKind::For {
                initializer,
                condition,
                iterators,
                body,
            } => {
                self.scopes.push(BTreeMap::new());
                for statement in initializer {
                    self.statement(statement);
                }
                if let Some(condition) = condition {
                    self.uses(condition);
                }
                for iterator in iterators {
                    self.uses(iterator);
                }
                self.statement(body);
                self.scopes.pop();
            }
            BoundStmtKind::ForEach {
                collection, body, ..
            } => {
                self.uses(collection);
                self.statement(body);
            }
            BoundStmtKind::Return(value) | BoundStmtKind::Throw(value) => {
                if let Some(value) = value {
                    self.uses(value);
                }
            }
            BoundStmtKind::Try {
                body,
                catches,
                finally,
            } => {
                self.statement(body);
                for catch in catches {
                    if let Some(filter) = &catch.filter {
                        self.uses(filter);
                    }
                    self.statement(&catch.body);
                }
                if let Some(finally) = finally {
                    self.statement(finally);
                }
            }
            BoundStmtKind::Switch {
                expression,
                sections,
                ..
            } => {
                self.uses(expression);
                self.scopes.push(BTreeMap::new());
                for section in sections {
                    for (test, guard) in section.labels.iter().filter_map(pattern_label_parts) {
                        test.into_iter().chain(guard).for_each(|part| self.uses(part));
                    }
                    for statement in &section.statements {
                        self.statement(statement);
                    }
                }
                self.scopes.pop();
            }
            BoundStmtKind::Lock { expression, body } => {
                self.uses(expression);
                self.statement(body);
            }
            BoundStmtKind::Fixed { init, body, .. } => {
                self.uses(init);
                self.statement(body);
            }
            BoundStmtKind::Using { resource, body } => {
                self.scopes.push(BTreeMap::new());
                for statement in resource {
                    self.statement(statement);
                }
                self.statement(body);
                self.scopes.pop();
            }
            BoundStmtKind::Checked(inner)
            | BoundStmtKind::Unchecked(inner)
            | BoundStmtKind::Labeled { body: inner, .. } => self.statement(inner),
            BoundStmtKind::LocalFunction(function) => {
                if self.unused_functions.contains(&function.id) {
                    self.declared.push(LocalDecl {
                        name: function.name.clone(),
                        span: function.name_span,
                        initializer: None,
                        warnable: true,
                        function: true,
                    });
                }
                self.scopes.push(BTreeMap::new());
                for (name, _) in &function.parameters {
                    self.declare(name, stmt.span, None, false);
                }
                self.statement(&function.body);
                self.scopes.pop();
            }
            BoundStmtKind::Empty
            | BoundStmtKind::Error
            | BoundStmtKind::Break
            | BoundStmtKind::Continue
            | BoundStmtKind::Goto(_)
            | BoundStmtKind::GotoCase(_)
            | BoundStmtKind::GotoCaseString(_)
            | BoundStmtKind::GotoDefault => {}
        }
    }
}

/// Whether evaluating `expr` never yields a value because control leaves first.
///
fn never_completes(expr: &BoundExpr) -> bool {
    match &expr.kind {
        BoundExprKind::Throw(_) => true,
        BoundExprKind::Checked(inner) | BoundExprKind::Unchecked(inner) => never_completes(inner),
        BoundExprKind::Conditional {
            when_true,
            when_false,
            ..
        } => never_completes(when_true) && never_completes(when_false),
        _ => false,
    }
}

/// Visits every local USE in `expr` -- a `Local` reference in any position, an assignment target
/// included (counting a target as a use only makes the unused check more conservative) -- calling
/// `f` with each local's name. Shared by [`collect_uses`], which gathers the names, and
/// [`UnusedScan`], which resolves each name to its declaration.
/// The local uses in an object or collection initializer's values, which [`visit_local_uses`]
/// reaches through the object creation that holds them.
fn visit_initializer_local_uses(initializer: &BoundInitializer, f: &mut dyn FnMut(&str)) {
    match initializer {
        BoundInitializer::Object(members) => {
            for member in members {
                match &member.value {
                    BoundMemberInitializerValue::Expression(value) => visit_local_uses(value, f),
                    BoundMemberInitializerValue::Nested(nested) => {
                        visit_initializer_local_uses(nested, f);
                    }
                }
            }
        }
        BoundInitializer::Collection(elements) => {
            for element in elements {
                for argument in &element.arguments {
                    visit_local_uses(argument, f);
                }
            }
        }
    }
}

fn visit_local_uses(expr: &BoundExpr, f: &mut dyn FnMut(&str)) {
    match &expr.kind {
        BoundExprKind::Local(name) => f(name),
        BoundExprKind::Lambda { captures, .. } => {
            for capture in captures {
                f(&capture.name);
            }
        }
        BoundExprKind::CachedDelegate { .. } => {}
        BoundExprKind::Literal(_)
        | BoundExprKind::This
        | BoundExprKind::Base
        | BoundExprKind::TypeReference(_)
        | BoundExprKind::NamespaceReference(_)
        | BoundExprKind::TypeOf(_)
        | BoundExprKind::SizeOf(_)
        | BoundExprKind::DefaultValue(_)
        | BoundExprKind::Temp(_)
        | BoundExprKind::Error => {}
        BoundExprKind::FieldAccess { receiver, .. }
        | BoundExprKind::PropertyAccess { receiver, .. }
        | BoundExprKind::MethodGroup { receiver, .. } => visit_local_uses(receiver, f),
        BoundExprKind::Ref { operand, .. }
        | BoundExprKind::Dereference { operand }
        | BoundExprKind::AddressOf { operand } => visit_local_uses(operand, f),
        BoundExprKind::MakeRef(operand) | BoundExprKind::RefType(operand) => {
            visit_local_uses(operand, f);
        }
        BoundExprKind::RefValue { reference, .. } => visit_local_uses(reference, f),
        BoundExprKind::ArgListValue => {}
        BoundExprKind::ArgListLiteral(arguments) => {
            for argument in arguments {
                visit_local_uses(argument, f);
            }
        }
        BoundExprKind::StackAlloc {
            count, initializer, ..
        } => {
            visit_local_uses(count, f);
            for element in initializer {
                visit_local_uses(element, f);
            }
        }
        BoundExprKind::Call {
            callee, arguments, ..
        } => {
            visit_local_uses(callee, f);
            for argument in arguments {
                visit_local_uses(argument, f);
            }
        }
        BoundExprKind::ElementAccess { receiver, indices } => {
            visit_local_uses(receiver, f);
            for index in indices {
                visit_local_uses(index, f);
            }
        }
        BoundExprKind::IndexerAccess {
            receiver, indices, ..
        } => {
            visit_local_uses(receiver, f);
            for index in indices {
                visit_local_uses(index, f);
            }
        }
        BoundExprKind::ArrayCreation { lengths, elements } => {
            for length in lengths {
                visit_local_uses(length, f);
            }
            for element in elements {
                visit_local_uses(element, f);
            }
        }
        BoundExprKind::ObjectCreation {
            arguments,
            initializer,
            ..
        } => {
            for argument in arguments {
                visit_local_uses(argument, f);
            }
            if let Some(initializer) = initializer {
                visit_initializer_local_uses(initializer, f);
            }
        }
        BoundExprKind::DelegateCreation { receiver, .. } => {
            if let Some(receiver) = receiver {
                visit_local_uses(receiver, f);
            }
        }
        BoundExprKind::Binary { left, right, .. } => {
            visit_local_uses(left, f);
            visit_local_uses(right, f);
        }
        BoundExprKind::Unary { operand, .. } | BoundExprKind::Postfix { operand, .. } => {
            visit_local_uses(operand, f);
        }
        BoundExprKind::Cast { operand, .. }
        | BoundExprKind::TypeTest { operand, .. }
        | BoundExprKind::Conversion { operand, .. }
        | BoundExprKind::Await { operand, .. } => visit_local_uses(operand, f),
        BoundExprKind::Checked(inner)
        | BoundExprKind::Unchecked(inner)
        | BoundExprKind::Throw(inner) => {
            visit_local_uses(inner, f);
        }
        BoundExprKind::SwitchExpression {
            governing,
            arms,
            fallback,
            ..
        } => {
            visit_local_uses(governing, f);
            for arm in arms {
                if let Some(test) = &arm.test {
                    visit_local_uses(test, f);
                }
                if let Some(guard) = &arm.guard {
                    visit_local_uses(guard, f);
                }
                visit_local_uses(&arm.value, f);
            }
            if let Some(fallback) = fallback {
                visit_local_uses(fallback, f);
            }
        }
        BoundExprKind::Conditional {
            condition,
            when_true,
            when_false,
        } => {
            visit_local_uses(condition, f);
            visit_local_uses(when_true, f);
            visit_local_uses(when_false, f);
        }
        BoundExprKind::NullCoalescing { left, right } => {
            visit_local_uses(left, f);
            visit_local_uses(right, f);
        }
        BoundExprKind::Sequence { spilled, value } => {
            for operand in spilled {
                visit_local_uses(operand, f);
            }
            visit_local_uses(value, f);
        }
        BoundExprKind::Assignment { target, value, .. } => {
            visit_local_uses(target, f);
            visit_local_uses(value, f);
        }
    }
}

/// Gathers every local name that appears anywhere in `expr` into `used`. Used by the binder to
/// record locals referenced in `switch` case-label expressions (which the bound tree folds to
/// constants) so [`check_unused_locals`] can seed them as used.
pub(crate) fn collect_uses(expr: &BoundExpr, used: &mut BTreeSet<Box<str>>) {
    visit_local_uses(expr, &mut |name| {
        used.insert(name.into());
    });
}

/// A set of `(declaring-type dotted name, field name)` pairs -- the key a field access and
/// a field declaration both reduce to, for the `CS0414` "assigned but never used" warning.
type FieldSet = BTreeSet<(Box<str>, Box<str>)>;

/// The dotted name of a field's declaring type, the key both a field access and a field
/// declaration reduce to.
///
///
/// Every other form -- an array, a pointer, a type parameter -- still yields `None`, which is
/// correct rather than merely safe: none of them declares a field.
pub(crate) fn field_type_key(ty: &TypeSymbol) -> Option<Box<str>> {
    match ty {
        TypeSymbol::Named(parts) => Some(dotted(parts)),
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => match crate::symbols::definition_symbol(definition, arguments.len()) {
            TypeSymbol::Named(parts) => Some(dotted(&parts)),
            _ => None,
        },
        _ => None,
    }
}

/// A named type's parts joined with `.` -- `["N", "C"]` -> `N.C`.
fn dotted(parts: &[Box<str>]) -> Box<str> {
    let mut name = String::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            name.push('.');
        }
        name.push_str(part);
    }
    name.into()
}

/// Records every field read and write in `stmt`, keyed by the field's declaring type and
/// name, for `CS0414`. A WRITE is a field that is the direct target of a simple `=` (an
/// initializer write is recorded at the declaration); every other field access -- a compound
/// `+=` target, a `ref`/`out` argument, any read position -- is a READ. Counting every
/// ambiguous position as a read keeps the warning a safe subset of csc (it under-warns rather
/// than risk a false positive).
pub(crate) fn collect_field_accesses(stmt: &BoundStmt, reads: &mut FieldSet, writes: &mut FieldSet) {
    match &stmt.kind {
        BoundStmtKind::Local { declarators, .. } => {
            for declarator in declarators {
                if let Some(initializer) = &declarator.initializer {
                    collect_field_uses(initializer, reads, writes);
                }
            }
        }
        BoundStmtKind::Empty
        | BoundStmtKind::Error
        | BoundStmtKind::Break
        | BoundStmtKind::Continue
        | BoundStmtKind::Goto(_)
        | BoundStmtKind::GotoCase(_)
        | BoundStmtKind::GotoCaseString(_)
        | BoundStmtKind::GotoDefault => {}
        BoundStmtKind::Block(statements) => {
            for statement in statements {
                collect_field_accesses(statement, reads, writes);
            }
        }
        BoundStmtKind::LocalFunction(function) => {
            collect_field_accesses(&function.body, reads, writes);
        }
        BoundStmtKind::Expression(expr) => collect_field_uses(expr, reads, writes),
        BoundStmtKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_field_uses(condition, reads, writes);
            collect_field_accesses(then_branch, reads, writes);
            if let Some(else_branch) = else_branch {
                collect_field_accesses(else_branch, reads, writes);
            }
        }
        BoundStmtKind::While { condition, body } | BoundStmtKind::DoWhile { condition, body } => {
            collect_field_uses(condition, reads, writes);
            collect_field_accesses(body, reads, writes);
        }
        BoundStmtKind::For {
            initializer,
            condition,
            iterators,
            body,
        } => {
            for statement in initializer {
                collect_field_accesses(statement, reads, writes);
            }
            if let Some(condition) = condition {
                collect_field_uses(condition, reads, writes);
            }
            for iterator in iterators {
                collect_field_uses(iterator, reads, writes);
            }
            collect_field_accesses(body, reads, writes);
        }
        BoundStmtKind::ForEach {
            collection, body, ..
        } => {
            collect_field_uses(collection, reads, writes);
            collect_field_accesses(body, reads, writes);
        }
        BoundStmtKind::Return(value) | BoundStmtKind::Throw(value) => {
            if let Some(value) = value {
                collect_field_uses(value, reads, writes);
            }
        }
        BoundStmtKind::Try {
            body,
            catches,
            finally,
        } => {
            collect_field_accesses(body, reads, writes);
            for catch in catches {
                if let Some(filter) = &catch.filter {
                    collect_field_uses(filter, reads, writes);
                }
                collect_field_accesses(&catch.body, reads, writes);
            }
            if let Some(finally) = finally {
                collect_field_accesses(finally, reads, writes);
            }
        }
        BoundStmtKind::Switch {
            expression,
            sections,
            ..
        } => {
            collect_field_uses(expression, reads, writes);
            for section in sections {
                for (test, guard) in section.labels.iter().filter_map(pattern_label_parts) {
                    for part in test.into_iter().chain(guard) {
                        collect_field_uses(part, reads, writes);
                    }
                }
                for statement in &section.statements {
                    collect_field_accesses(statement, reads, writes);
                }
            }
        }
        BoundStmtKind::Lock { expression, body } => {
            collect_field_uses(expression, reads, writes);
            collect_field_accesses(body, reads, writes);
        }
        BoundStmtKind::Fixed { init, body, .. } => {
            collect_field_uses(init, reads, writes);
            collect_field_accesses(body, reads, writes);
        }
        BoundStmtKind::Using { resource, body } => {
            for statement in resource {
                collect_field_accesses(statement, reads, writes);
            }
            collect_field_accesses(body, reads, writes);
        }
        BoundStmtKind::Checked(inner)
        | BoundStmtKind::Unchecked(inner)
        | BoundStmtKind::Labeled { body: inner, .. } => {
            collect_field_accesses(inner, reads, writes);
        }
    }
}

/// Records the field reads and writes in `expr` (see [`collect_field_accesses`]). Also the
/// entry point for a field initializer's own expression.
/// Records an initializer's field reads and writes.
///
/// **A member initializer is an ASSIGNMENT**, so a resolved field is a WRITE -- that is the whole
/// reason [`BoundMemberInitializer`] carries its `field`. A nested initializer both READS the
/// member (to reach the object it already refers to) and writes into that object's members, so it
/// recurses with the outer member recorded as read rather than written.
fn collect_initializer_uses(
    initializer: &BoundInitializer,
    reads: &mut FieldSet,
    writes: &mut FieldSet,
) {
    match initializer {
        BoundInitializer::Collection(elements) => {
            for element in elements {
                for argument in &element.arguments {
                    collect_field_uses(argument, reads, writes);
                }
            }
        }
        BoundInitializer::Object(members) => {
            for member in members {
                match &member.value {
                    BoundMemberInitializerValue::Expression(value) => {
                        if let BoundInitializerTarget::Field(field) = &member.target {
                            if let Some(key) = field_type_key(&field.declaring_type) {
                                writes.insert((key, field.name.clone()));
                            }
                        }
                        collect_field_uses(value, reads, writes);
                    }
                    BoundMemberInitializerValue::Nested(nested) => {
                        if let BoundInitializerTarget::Field(field) = &member.target {
                            if let Some(key) = field_type_key(&field.declaring_type) {
                                reads.insert((key, field.name.clone()));
                            }
                        }
                        collect_initializer_uses(nested, reads, writes);
                    }
                }
            }
        }
    }
}

/// Marks a field-access expression's field as WRITTEN. Used for the in-place assignment forms --
/// a compound `+=`, a `ref`/`out` argument, an address-of, and `++`/`--` -- so a field mutated only
/// that way is not mistaken for read-never-written (which CS0649 would otherwise flag on valid code).
fn mark_field_write(expr: &BoundExpr, writes: &mut FieldSet) {
    if let BoundExprKind::FieldAccess {
        field: Some(field), ..
    } = &expr.kind
    {
        if let Some(key) = field_type_key(&field.declaring_type) {
            writes.insert((key, field.name.clone()));
        }
    }
}

/// Marks every field on the RECEIVER CHAIN of an assignment target as written, not merely read.
///
///
fn mark_target_chain_written(receiver: &BoundExpr, writes: &mut FieldSet) {
    let BoundExprKind::FieldAccess {
        receiver: inner,
        field,
        ..
    } = &receiver.kind
    else {
        return;
    };
    if let Some(field) = field {
        if let Some(key) = field_type_key(&field.declaring_type) {
            writes.insert((key, field.name.clone()));
        }
    }
    mark_target_chain_written(inner, writes);
}

pub(crate) fn collect_field_uses(expr: &BoundExpr, reads: &mut FieldSet, writes: &mut FieldSet) {
    match &expr.kind {
        BoundExprKind::Lambda { body, .. } => match &**body {
            crate::statement::BoundLambdaBody::Expression(expression) => {
                collect_field_uses(expression, reads, writes);
            }
            crate::statement::BoundLambdaBody::Block(block) => {
                collect_field_accesses(block, reads, writes);
            }
        },
        BoundExprKind::CachedDelegate { .. } => {}
        BoundExprKind::SwitchExpression {
            governing,
            arms,
            fallback,
            ..
        } => {
            collect_field_uses(governing, reads, writes);
            for arm in arms {
                if let Some(test) = &arm.test {
                    collect_field_uses(test, reads, writes);
                }
                if let Some(guard) = &arm.guard {
                    collect_field_uses(guard, reads, writes);
                }
                collect_field_uses(&arm.value, reads, writes);
            }
            if let Some(fallback) = fallback {
                collect_field_uses(fallback, reads, writes);
            }
        }
        BoundExprKind::Assignment {
            operator,
            target,
            value,
            ..
        } => {
            if matches!(operator, AssignmentOperator::Assign) {
                if let BoundExprKind::FieldAccess {
                    receiver,
                    field: Some(field),
                    ..
                } = &target.kind
                {
                    if let Some(key) = field_type_key(&field.declaring_type) {
                        writes.insert((key, field.name.clone()));
                    }
                    mark_target_chain_written(receiver, writes);
                    collect_field_uses(receiver, reads, writes);
                    collect_field_uses(value, reads, writes);
                    return;
                }
            } else {
                mark_field_write(target, writes);
            }
            collect_field_uses(target, reads, writes);
            collect_field_uses(value, reads, writes);
        }
        BoundExprKind::FieldAccess {
            receiver, field, ..
        } => {
            if let Some(field) = field {
                if let Some(key) = field_type_key(&field.declaring_type) {
                    reads.insert((key, field.name.clone()));
                }
            }
            collect_field_uses(receiver, reads, writes);
        }
        BoundExprKind::Literal(_)
        | BoundExprKind::This
        | BoundExprKind::Base
        | BoundExprKind::Local(_)
        | BoundExprKind::TypeReference(_)
        | BoundExprKind::NamespaceReference(_)
        | BoundExprKind::TypeOf(_)
        | BoundExprKind::SizeOf(_)
        | BoundExprKind::DefaultValue(_)
        | BoundExprKind::Temp(_)
        | BoundExprKind::Error => {}
        BoundExprKind::PropertyAccess { receiver, .. }
        | BoundExprKind::MethodGroup { receiver, .. } => collect_field_uses(receiver, reads, writes),
        BoundExprKind::Ref { operand, .. } | BoundExprKind::AddressOf { operand } => {
            mark_field_write(operand, writes);
            collect_field_uses(operand, reads, writes);
        }
        BoundExprKind::Dereference { operand } => collect_field_uses(operand, reads, writes),
        BoundExprKind::MakeRef(operand) | BoundExprKind::RefType(operand) => {
            collect_field_uses(operand, reads, writes);
        }
        BoundExprKind::RefValue { reference, .. } => collect_field_uses(reference, reads, writes),
        BoundExprKind::ArgListValue => {}
        BoundExprKind::ArgListLiteral(arguments) => {
            for argument in arguments {
                collect_field_uses(argument, reads, writes);
            }
        }
        BoundExprKind::StackAlloc {
            count, initializer, ..
        } => {
            collect_field_uses(count, reads, writes);
            for element in initializer {
                collect_field_uses(element, reads, writes);
            }
        }
        BoundExprKind::Call {
            callee, arguments, ..
        } => {
            collect_field_uses(callee, reads, writes);
            for argument in arguments {
                collect_field_uses(argument, reads, writes);
            }
        }
        BoundExprKind::ElementAccess { receiver, indices } => {
            collect_field_uses(receiver, reads, writes);
            for index in indices {
                collect_field_uses(index, reads, writes);
            }
        }
        BoundExprKind::IndexerAccess {
            receiver, indices, ..
        } => {
            collect_field_uses(receiver, reads, writes);
            for index in indices {
                collect_field_uses(index, reads, writes);
            }
        }
        BoundExprKind::ArrayCreation { lengths, elements } => {
            for length in lengths {
                collect_field_uses(length, reads, writes);
            }
            for element in elements {
                collect_field_uses(element, reads, writes);
            }
        }
        BoundExprKind::ObjectCreation {
            arguments,
            initializer,
            ..
        } => {
            for argument in arguments {
                collect_field_uses(argument, reads, writes);
            }
            if let Some(initializer) = initializer {
                collect_initializer_uses(initializer, reads, writes);
            }
        }
        BoundExprKind::DelegateCreation { receiver, .. } => {
            if let Some(receiver) = receiver {
                collect_field_uses(receiver, reads, writes);
            }
        }
        BoundExprKind::Binary { left, right, .. } => {
            collect_field_uses(left, reads, writes);
            collect_field_uses(right, reads, writes);
        }
        BoundExprKind::Postfix { operand, .. } => {
            mark_field_write(operand, writes);
            collect_field_uses(operand, reads, writes);
        }
        BoundExprKind::Unary { operator, operand, .. } => {
            if matches!(
                operator,
                UnaryOperator::PreIncrement | UnaryOperator::PreDecrement
            ) {
                mark_field_write(operand, writes);
            }
            collect_field_uses(operand, reads, writes);
        }
        BoundExprKind::Await { operand, .. } => collect_field_uses(operand, reads, writes),
        BoundExprKind::Cast { operand, .. }
        | BoundExprKind::TypeTest { operand, .. }
        | BoundExprKind::Conversion { operand, .. } => collect_field_uses(operand, reads, writes),
        BoundExprKind::Checked(inner)
        | BoundExprKind::Unchecked(inner)
        | BoundExprKind::Throw(inner) => {
            collect_field_uses(inner, reads, writes);
        }
        BoundExprKind::Conditional {
            condition,
            when_true,
            when_false,
        } => {
            collect_field_uses(condition, reads, writes);
            collect_field_uses(when_true, reads, writes);
            collect_field_uses(when_false, reads, writes);
        }
        BoundExprKind::NullCoalescing { left, right } => {
            collect_field_uses(left, reads, writes);
            collect_field_uses(right, reads, writes);
        }
        BoundExprKind::Sequence { spilled, value } => {
            for operand in spilled {
                collect_field_uses(operand, reads, writes);
            }
            collect_field_uses(value, reads, writes);
        }
    }
}

/// Reports `CS0162` for the first statement in each block whose start point cannot be
/// reached (8.1). This is deliberately conservative: a statement is flagged only when
/// control *definitely* cannot reach it -- after a `return`/`throw`/`break`/
/// `continue`/`goto`, after a constant-true loop with no `break` that targets it, or
/// after an `if` all of whose branches leave. Constant `if` conditions, `switch`
/// ends, and `try` ends are treated as reachable, so the analysis under-reports
/// rather than risk flagging reachable code.
#[must_use]
pub fn check_unreachable(body: &BoundStmt) -> Vec<Diagnostic> {
    let mut goto_targets: BTreeSet<BoundLabel> = BTreeSet::new();
    visit_statements(body, &mut |stmt| {
        if let BoundStmtKind::Goto(label) = &stmt.kind {
            goto_targets.insert(label.clone());
        }
    });
    let mut check = Unreachable {
        diagnostics: Vec::new(),
        goto_targets,
    };
    check.statement(body);
    check.diagnostics
}

struct Unreachable {
    diagnostics: Vec<Diagnostic>,
    /// The labels that some `goto` targets; a labeled statement among them is a jump landing
    /// point, so it is reachable even after a statement whose control does not fall through.
    goto_targets: BTreeSet<BoundLabel>,
}

impl Unreachable {
    /// Processes a statement list, flagging only the first unreachable statement (as
    /// csc does). Returns whether control can reach the end of the list.
    fn block(&mut self, statements: &[BoundStmt]) -> bool {
        let mut reachable = true;
        for statement in statements {
            if !reachable && self.is_goto_target(statement) {
                reachable = true;
            }
            if !reachable {
                if let BoundStmtKind::LocalFunction(function) = &statement.kind {
                    self.diagnostics.extend(check_unreachable(&function.body));
                    continue;
                }
            }
            if !reachable {
                self.diagnostics.push(Diagnostic::new(
                    DiagnosticKind::UnreachableCode,
                    statement.span,
                ));
                return false;
            }
            reachable = self.statement(statement);
        }
        reachable
    }

    /// Whether `stmt` is a labeled statement whose label some `goto` targets.
    fn is_goto_target(&self, stmt: &BoundStmt) -> bool {
        matches!(&stmt.kind, BoundStmtKind::Labeled { label, .. } if self.goto_targets.contains(label))
    }

    /// Whether control can reach the end point of `stmt`, given its start is reached.
    fn statement(&mut self, stmt: &BoundStmt) -> bool {
        use BoundStmtKind as Kind;
        match &stmt.kind {
            Kind::Return(_)
            | Kind::Throw(_)
            | Kind::Break
            | Kind::Continue
            | Kind::Goto(_)
            | Kind::GotoCase(_)
            | Kind::GotoCaseString(_)
            | Kind::GotoDefault => false,
            Kind::Expression(_) | Kind::Local { .. } | Kind::Empty | Kind::Error => true,
            Kind::Block(statements) => self.block(statements),
            Kind::If {
                then_branch,
                else_branch,
                ..
            } => {
                let then_reaches = self.statement(then_branch);
                let else_reaches = match else_branch {
                    Some(else_branch) => self.statement(else_branch),
                    None => true,
                };
                then_reaches || else_reaches
            }
            Kind::While { condition, body } => {
                self.statement(body);
                !is_const_true(condition) || loop_breaks(body)
            }
            Kind::For {
                condition, body, ..
            } => {
                self.statement(body);
                let endless = condition.as_ref().is_none_or(is_const_true);
                !endless || loop_breaks(body)
            }
            Kind::ForEach { body, .. } | Kind::DoWhile { body, .. } => {
                self.statement(body);
                true
            }
            Kind::Switch { sections, .. } => {
                for section in sections {
                    self.block(&section.statements);
                }
                true
            }
            Kind::Try {
                body,
                catches,
                finally,
            } => {
                self.statement(body);
                for catch in catches {
                    self.statement(&catch.body);
                }
                if let Some(finally) = finally {
                    self.statement(finally);
                }
                true
            }
            Kind::Lock { body, .. } | Kind::Using { body, .. } | Kind::Fixed { body, .. } => {
                self.statement(body)
            }
            Kind::Checked(inner) | Kind::Unchecked(inner) | Kind::Labeled { body: inner, .. } => {
                self.statement(inner)
            }
            Kind::LocalFunction(function) => {
                self.diagnostics.extend(check_unreachable(&function.body));
                true
            }
        }
    }
}

/// Whether `stmt` contains a `break` that targets the immediately enclosing loop --
/// that is, one not captured by a nested loop or `switch`. Over-approximates (treats
/// anything it is unsure about as not-a-break by structure, but never misses a break
/// reachable through `if`/`try`/`block`), so an endless loop is only declared endless
/// when it truly has no escaping `break`.
fn loop_breaks(stmt: &BoundStmt) -> bool {
    use BoundStmtKind as Kind;
    match &stmt.kind {
        Kind::Break => true,
        Kind::While { .. }
        | Kind::DoWhile { .. }
        | Kind::For { .. }
        | Kind::ForEach { .. }
        | Kind::Switch { .. } => false,
        Kind::Block(statements) => {
            for statement in statements {
                if loop_breaks(statement) {
                    return true;
                }
                if always_exits(statement) {
                    return false;
                }
            }
            false
        }
        Kind::If {
            then_branch,
            else_branch,
            ..
        } => {
            loop_breaks(then_branch)
                || else_branch
                    .as_ref()
                    .is_some_and(|branch| loop_breaks(branch))
        }
        Kind::Try {
            body,
            catches,
            finally,
        } => {
            loop_breaks(body)
                || catches.iter().any(|catch| loop_breaks(&catch.body))
                || finally.as_ref().is_some_and(|finally| loop_breaks(finally))
        }
        Kind::Lock { body, .. } | Kind::Using { body, .. } | Kind::Fixed { body, .. } => {
            loop_breaks(body)
        }
        Kind::Checked(inner) | Kind::Unchecked(inner) | Kind::Labeled { body: inner, .. } => {
            loop_breaks(inner)
        }
        Kind::Return(_)
        | Kind::Throw(_)
        | Kind::Continue
        | Kind::Goto(_)
        | Kind::GotoCase(_)
        | Kind::GotoCaseString(_)
        | Kind::GotoDefault
        | Kind::Expression(_)
        | Kind::Local { .. }
        | Kind::Empty
        | Kind::Error
        | Kind::LocalFunction(_) => false,
    }
}

/// Visits `stmt` and every statement nested within it, depth-first.
fn visit_statements<'a>(stmt: &'a BoundStmt, visit: &mut impl FnMut(&'a BoundStmt)) {
    use BoundStmtKind as K;
    visit(stmt);
    match &stmt.kind {
        K::Block(statements) => statements.iter().for_each(|s| visit_statements(s, visit)),
        K::If {
            then_branch,
            else_branch,
            ..
        } => {
            visit_statements(then_branch, visit);
            if let Some(else_branch) = else_branch {
                visit_statements(else_branch, visit);
            }
        }
        K::While { body, .. } | K::DoWhile { body, .. } | K::ForEach { body, .. } => {
            visit_statements(body, visit);
        }
        K::For {
            initializer, body, ..
        } => {
            initializer.iter().for_each(|s| visit_statements(s, visit));
            visit_statements(body, visit);
        }
        K::Try {
            body,
            catches,
            finally,
        } => {
            visit_statements(body, visit);
            catches.iter().for_each(|c| visit_statements(&c.body, visit));
            if let Some(finally) = finally {
                visit_statements(finally, visit);
            }
        }
        K::Switch { sections, .. } => sections
            .iter()
            .for_each(|s| s.statements.iter().for_each(|s| visit_statements(s, visit))),
        K::Lock { body, .. } | K::Fixed { body, .. } => visit_statements(body, visit),
        K::Using { resource, body } => {
            resource.iter().for_each(|s| visit_statements(s, visit));
            visit_statements(body, visit);
        }
        K::Checked(inner) | K::Unchecked(inner) | K::Labeled { body: inner, .. } => {
            visit_statements(inner, visit);
        }
        _ => {}
    }
}

/// Whether a switch SECTION's statement list can complete normally -- control reaching the end of
/// the section, to fall into the next one (`CS0163`) or out of the switch entirely (`CS8070`).
///
#[must_use]
pub fn switch_section_completes(statements: &[BoundStmt]) -> bool {
    !statements.iter().any(section_transfers)
}

/// Whether a statement definitely transfers control away from its switch section.
fn section_transfers(stmt: &BoundStmt) -> bool {
    use BoundStmtKind as Kind;
    match &stmt.kind {
        Kind::Break | Kind::Continue => true,
        Kind::If {
            then_branch,
            else_branch: Some(else_branch),
            ..
        } => section_transfers(then_branch) && section_transfers(else_branch),
        Kind::If { .. } => false,
        Kind::Block(statements) => statements.iter().any(section_transfers),
        Kind::Checked(inner) | Kind::Unchecked(inner) | Kind::Labeled { body: inner, .. } => {
            section_transfers(inner)
        }
        Kind::Lock { body, .. } | Kind::Using { body, .. } | Kind::Fixed { body, .. } => {
            section_transfers(body)
        }
        Kind::Try {
            body,
            catches,
            finally,
        } => {
            finally.as_ref().is_some_and(|block| always_exits(block))
                || (section_transfers(body)
                    && catches.iter().all(|catch| section_transfers(&catch.body)))
        }
        _ => always_exits(stmt),
    }
}

/// Reports `CS0140` for overlapping label declarations and `CS0159` for unresolved jumps.
/// Binding gives disjoint declarations distinct identities and resolves jumps only within the
/// label's block or a nested block of the same function (ECMA-334 15.4).
#[must_use]
pub fn check_labels(body: &BoundStmt) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let mut labels: BTreeSet<BoundLabel> = BTreeSet::new();
    let mut label_decls: Vec<(BoundLabel, Span)> = Vec::new();
    visit_statements(body, &mut |stmt| {
        if let BoundStmtKind::Labeled { label, .. } = &stmt.kind {
            if labels.insert(label.clone()) {
                label_decls.push((label.clone(), stmt.span));
            } else {
                diagnostics.push(Diagnostic::new(
                    DiagnosticKind::DuplicateLabel {
                        label: label.name().into(),
                    },
                    stmt.span,
                ));
            }
        }
    });
    let mut goto_targets: BTreeSet<BoundLabel> = BTreeSet::new();
    visit_statements(body, &mut |stmt| {
        if let BoundStmtKind::Goto(label) = &stmt.kind {
            goto_targets.insert(label.clone());
            if !labels.contains(label) {
                diagnostics.push(Diagnostic::new(
                    DiagnosticKind::UndefinedLabel {
                        label: label.name().into(),
                    },
                    stmt.span,
                ));
            }
        }
    });
    let nested_targets = local_function_gotos(body);
    for (label, span) in label_decls {
        if !goto_targets.contains(&label) && !nested_targets.contains(label.name()) {
            diagnostics.push(Diagnostic::new(DiagnosticKind::UnreferencedLabel, span));
        }
    }
    diagnostics
}

/// The label of every `goto` written in a local function's body inside `body`, nested functions
/// included.
fn local_function_gotos(body: &BoundStmt) -> BTreeSet<Box<str>> {
    let mut found = BTreeSet::new();
    let mut pending: Vec<&BoundStmt> = Vec::new();
    visit_statements(body, &mut |stmt| {
        if let BoundStmtKind::LocalFunction(function) = &stmt.kind {
            pending.push(&function.body);
        }
    });
    while let Some(function_body) = pending.pop() {
        visit_statements(function_body, &mut |stmt| match &stmt.kind {
            BoundStmtKind::Goto(label) => {
                found.insert(label.name().into());
            }
            BoundStmtKind::LocalFunction(function) => pending.push(&function.body),
            _ => {}
        });
    }
    found
}

/// The section indices of a switch that a jump can land in: a `goto case`/`goto default`
/// reaching a labeled section, or a `goto label` reaching a named label declared inside one.
/// Under a constant governing value a section the constant does not select is still reachable
/// -- and so still contributes to the switch's definite-assignment intersection -- when a jump
/// targets it. Keeping a jump-targeted section is the conservative direction (it matches the
/// analysis's prior, jump-blind behavior); only a section that NO jump can reach and no case
/// selects is dropped. Nested switches are descended for `goto case`/`goto default` too, which
/// can only over-attribute (keep a section that a constant would otherwise drop), never the
/// reverse -- so it cannot turn a real diagnostic into a false one.
fn switch_jump_targets(sections: &[BoundSwitchSection]) -> BTreeSet<usize> {
    let mut case_section: BTreeMap<i64, usize> = BTreeMap::new();
    let mut default_section: Option<usize> = None;
    let mut label_section: BTreeMap<BoundLabel, usize> = BTreeMap::new();
    for (index, section) in sections.iter().enumerate() {
        for label in &section.labels {
            match label {
                BoundSwitchLabel::Case(value) => {
                    case_section.insert(*value, index);
                }
                BoundSwitchLabel::Default => default_section = Some(index),
                _ => {}
            }
        }
        for statement in &section.statements {
            visit_statements(statement, &mut |stmt| {
                if let BoundStmtKind::Labeled { label, .. } = &stmt.kind {
                    label_section.insert(label.clone(), index);
                }
            });
        }
    }
    let mut targets = BTreeSet::new();
    for section in sections {
        for statement in &section.statements {
            visit_statements(statement, &mut |stmt| match &stmt.kind {
                BoundStmtKind::GotoCase(value) => {
                    if let Some(&index) = case_section.get(value) {
                        targets.insert(index);
                    }
                }
                BoundStmtKind::GotoDefault => {
                    if let Some(index) = default_section {
                        targets.insert(index);
                    }
                }
                BoundStmtKind::Goto(label) => {
                    if let Some(&index) = label_section.get(label) {
                        targets.insert(index);
                    }
                }
                _ => {}
            });
        }
    }
    targets
}

/// Whether a switch label is taken for every value the switch can have: `default`, or a pattern
/// label the binder found matching everything. A switch with one leaves no way past itself.
fn matches_every_value(label: &BoundSwitchLabel) -> bool {
    matches!(
        label,
        BoundSwitchLabel::Default | BoundSwitchLabel::Pattern { catch_all: true, .. }
    )
}

/// A pattern switch's label as its TEST and GUARD -- `None` for a label of a switch of constants,
/// which tests nothing a flow analysis has to walk.
fn pattern_label_parts(
    label: &BoundSwitchLabel,
) -> Option<(Option<&BoundExpr>, Option<&BoundExpr>)> {
    match label {
        BoundSwitchLabel::Pattern { test, guard, .. } => Some((test.as_ref(), guard.as_ref())),
        _ => None,
    }
}

/// Which `switch` sections are statically reachable when the governing value is a compile-time
/// constant: the section the constant selects (its `case`, else the `default`),
/// plus every section a `goto case`/`goto default` targets. `None` means the value is not a
/// constant, so every section is reachable. A returned `Some(v)` has one entry per section, in
/// order; `v[i] == false` marks section `i` unreachable. Definite assignment drops an unreachable
/// section from its intersection (its assignments cannot count), and debug emission gives it
/// hidden sequence points (a debugger steps over its dead statements, as csc does) -- both read
/// this one computation so the two agree on exactly which sections a constant switch can enter
/// (ECMA-334 2nd ed 15.7.2; 4th ed 15.7.2; C# 3.0 spec, 8.7.2;
/// C# 4.0 spec, 8.7.2; ECMA-334 5th ed 13.8.3; 6th ed 12.8.3; 7th ed 13.8.3).
#[must_use]
pub fn switch_section_reachability(
    expression: &BoundExpr,
    sections: &[BoundSwitchSection],
    model: &Model,
) -> Option<Vec<bool>> {
    if sections
        .iter()
        .any(|section| section.labels.iter().any(|label| pattern_label_parts(label).is_some()))
    {
        return None;
    }
    let value = constant_value(expression, model).as_ref().and_then(literal_int_value)?;
    let has_default = sections
        .iter()
        .any(|section| section.labels.contains(&BoundSwitchLabel::Default));
    let entry = sections
        .iter()
        .position(|section| {
            section
                .labels
                .iter()
                .any(|label| matches!(label, BoundSwitchLabel::Case(v) if *v == value))
        })
        .or_else(|| {
            has_default.then(|| {
                sections
                    .iter()
                    .position(|section| section.labels.contains(&BoundSwitchLabel::Default))
                    .expect("has_default")
            })
        });
    Some(match entry {
        None => alloc::vec![false; sections.len()],
        Some(entry) => {
            let targets = switch_jump_targets(sections);
            (0..sections.len())
                .map(|index| index == entry || targets.contains(&index))
                .collect()
        }
    })
}

/// Reports `CS0165` for every read of a local that is not definitely assigned on
/// all paths to it, and `CS0170` for every read of a field of a struct local that is not
/// (ECMA-334 2nd ed 12.3, Definite assignment). `parameters` start definitely assigned; each of
/// `out_parameters`, given with its type, must be definitely assigned wherever control leaves the
/// body normally (`CS0177`; 2nd ed 12.1.6, Output parameters).
/// `model` distinguishes a struct (whose fields are its instance variables, each assigned in
/// place) from a reference type (whose field assignment reads the local).
#[must_use]
pub fn check_definite_assignment(
    body: &BoundStmt,
    parameters: &[Box<str>],
    out_parameters: &[(Box<str>, TypeSymbol)],
    model: &Model,
    functions: &[crate::local_function::BoundLocalFunction],
) -> Vec<Diagnostic> {
    let summaries = local_function_summaries(functions, model);
    let mut analyzer = Analyzer::new(model, &summaries, out_parameters);
    let mut assigned: Assigned = parameters.iter().cloned().collect();
    for (out, _) in out_parameters {
        assigned.remove(out);
    }
    let flow = analyzer.statement(body, assigned);
    if let Flow::Reaches(final_assigned) = flow {
        analyzer.record_unassigned_out(&final_assigned);
    }
    let unassigned: Vec<Box<str>> = analyzer.unassigned_out.iter().cloned().collect();
    for parameter in unassigned {
        analyzer.diagnostics.push(Diagnostic::new(
            DiagnosticKind::OutParameterNotAssigned { parameter },
            body.span,
        ));
    }
    analyzer.diagnostics
}

/// What a local function does to the variables it captures, as a call to it sees it (ECMA-334
/// 7th ed 9.4.4.33, Rules for variables in local functions).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct FunctionSummary {
    /// The captured variables it reads before it assigns them -- through the functions it calls
    /// too -- each of which must be definitely assigned before every call and conversion. Each is
    /// a path, with its type: a read of a field of a captured struct names that field.
    reads: BTreeMap<Box<str>, TypeSymbol>,
    /// The captured variables definitely assigned at every point that leaves it normally, which
    /// a CALL leaves definitely assigned. A conversion to a delegate assigns nothing.
    writes: Assigned,
}

/// The parameters a local function's body starts with assigned: every one not passed `out`.
fn entry_assigned(function: &crate::local_function::BoundLocalFunction) -> Assigned {
    function
        .parameters
        .iter()
        .zip(&function.parameter_modes)
        .filter(|(_, mode)| **mode != crate::symbols::ParameterMode::Out)
        .map(|((name, _), _)| name.clone())
        .collect()
}

/// [`FunctionSummary`] for every local function of `body`, computed as 9.4.4.33 describes:
/// each body analysed with its captures unassigned, a call inside it reading and writing what the
/// callee's summary says, to a fixpoint -- reads only grow and writes only shrink, from "every
/// capture", so recursion settles.
///
/// The clause's note admits exactly this: an implementation need not re-analyse a body at every
/// call, provided the results are the same.
fn local_function_summaries(
    functions: &[crate::local_function::BoundLocalFunction],
    model: &Model,
) -> BTreeMap<crate::local_function::LocalFunctionId, FunctionSummary> {
    let mut summaries: BTreeMap<_, _> = functions
        .iter()
        .map(|function| {
            let writes = function.captures.iter().map(|capture| capture.name.clone()).collect();
            (
                function.id,
                FunctionSummary {
                    reads: BTreeMap::new(),
                    writes,
                },
            )
        })
        .collect();
    for _ in 0..=functions.len() + 1 {
        let mut changed = false;
        for function in functions {
            let captures: Assigned =
                function.captures.iter().map(|capture| capture.name.clone()).collect();
            let snapshot = summaries.clone();
            let mut analyzer = Analyzer::new(model, &snapshot, &[]);
            analyzer.summary = Some(SummaryState {
                captures: captures.clone(),
                reads: BTreeMap::new(),
                writes: None,
            });
            let flow = analyzer.statement(&function.body, entry_assigned(function));
            if let Flow::Reaches(at_end) = flow {
                analyzer.record_summary_exit(&at_end);
            }
            let Some(state) = analyzer.summary.take() else {
                continue;
            };
            let summary = FunctionSummary {
                reads: state.reads,
                writes: state.writes.unwrap_or(captures),
            };
            if summaries.get(&function.id) != Some(&summary) {
                summaries.insert(function.id, summary);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    summaries
}

/// The state of an analysis that SUMMARIZES a local function's body rather than reporting on it.
struct SummaryState {
    /// The function's captures: a read of one unassigned is recorded, not reported.
    captures: Assigned,
    /// The captures read before they are assigned, by path, with their types.
    reads: BTreeMap<Box<str>, TypeSymbol>,
    /// The captures assigned at every exit seen so far, by path; `None` before the first.
    writes: Option<Assigned>,
}

struct Analyzer<'a> {
    diagnostics: Vec<Diagnostic>,
    model: &'a Model,
    /// The local functions' summaries, consulted at each call and conversion.
    functions: &'a BTreeMap<crate::local_function::LocalFunctionId, FunctionSummary>,
    /// Set while summarizing a local function's body; see [`SummaryState`].
    summary: Option<SummaryState>,
    /// A stack of break-target frames, one per enclosing `switch`/loop. A `break`
    /// records the definitely-assigned set at that point into the top frame; a `switch`
    /// then intersects its breaks (and fall-throughs) to know what is assigned after it.
    break_frames: Vec<Vec<Assigned>>,
    /// The method's `out` parameters, with their types, each of which must be assigned before
    /// every normal exit (CS0177; ECMA-334 2nd ed 12.1.6, Output parameters).
    out_parameters: BTreeMap<Box<str>, TypeSymbol>,
    /// The `out` parameters found unassigned at some exit (a `return` or the reachable endpoint),
    /// accumulated across the walk and reported once each at the end.
    unassigned_out: BTreeSet<Box<str>>,
}

impl<'a> Analyzer<'a> {
    fn new(
        model: &'a Model,
        functions: &'a BTreeMap<crate::local_function::LocalFunctionId, FunctionSummary>,
        out_parameters: &[(Box<str>, TypeSymbol)],
    ) -> Analyzer<'a> {
        Analyzer {
            diagnostics: Vec::new(),
            model,
            functions,
            summary: None,
            break_frames: Vec::new(),
            out_parameters: out_parameters.iter().cloned().collect(),
            unassigned_out: BTreeSet::new(),
        }
    }

    /// A read of the variable at `path`, of type `ty`, with `assigned` definitely assigned:
    /// CS0165 when a local or parameter is not definitely assigned, and CS0170 when an instance
    /// variable of a struct-type variable is not -- or, while a local function is being
    /// summarized, a read of one of its captures, recorded for its callers to answer for.
    fn read(&mut self, path: &str, ty: &TypeSymbol, assigned: &Assigned, span: Span) {
        if self.is_assigned(path, ty, assigned) {
            return;
        }
        if let Some(state) = &mut self.summary {
            if state.captures.contains(root(path)) {
                state.reads.insert(path.into(), ty.clone());
            }
            return;
        }
        let kind = match path.rfind(MEMBER) {
            Some(at) => DiagnosticKind::UseOfPossiblyUnassignedField {
                name: path[at + MEMBER.len_utf8()..].into(),
            },
            None => DiagnosticKind::UseOfUnassignedLocal { name: path.into() },
        };
        self.diagnostics.push(Diagnostic::new(kind, span));
    }

    /// An exit from the body being summarized, with `assigned` definitely assigned there.
    fn record_summary_exit(&mut self, assigned: &Assigned) {
        if let Some(state) = &mut self.summary {
            let here: Assigned = assigned
                .iter()
                .filter(|path| state.captures.contains(root(path)))
                .cloned()
                .collect();
            state.writes = Some(match state.writes.take() {
                Some(earlier) => meet(&earlier, &here),
                None => here,
            });
        }
    }

    /// A call to, or a conversion of, the local function `method` names: what it reads must be
    /// assigned here, and a call leaves what it writes assigned (9.4.4.33).
    fn local_function_reference(
        &mut self,
        method: &crate::bound::MethodReference,
        assigned: &mut Assigned,
        span: Span,
        call: bool,
    ) {
        let Some(id) = crate::local_function::LocalFunctionId::of(method) else {
            return;
        };
        let Some(summary) = self.functions.get(&id) else {
            return;
        };
        let (reads, writes) = (summary.reads.clone(), summary.writes.clone());
        for (path, ty) in &reads {
            self.read(path, ty, assigned, span);
        }
        if call {
            assigned.extend(writes);
        }
    }

    /// Whether `ty` is a struct, whose fields are assigned in place (12.x).
    fn is_struct(&self, ty: &TypeSymbol) -> bool {
        self.model
            .get_by_symbol(ty)
            .is_some_and(|info| info.kind == TypeKind::Struct)
    }

    /// The instance variables of a variable of type `ty`, each named and typed, when they are
    /// tracked one by one (ECMA-334 2nd ed 12.3, Definite assignment): the instance fields of a
    /// struct, an auto-property's backing field (C# 3.0 spec 10.7.3, Automatically implemented
    /// properties) and a field-like event's (2nd ed 17.7.1, Field-like events) among them,
    /// since each is one. `None` for every other type, whose variable is assigned only whole: a
    /// class, an enum, a type parameter, a predefined type (each simple type is a single variable
    /// in its own right), and a struct from a referenced assembly with an instance field this
    /// compilation cannot name, which no program here can assign field by field -- unless that
    /// field holds no instance variable ([`Self::holds_no_instance_variables`]), and so is
    /// definitely assigned with nothing assigned.
    fn instance_variables(&self, ty: &TypeSymbol) -> Option<Vec<(Box<str>, TypeSymbol)>> {
        let ty = match ty {
            TypeSymbol::ByRef(referent) => referent,
            other => other,
        };
        if matches!(ty, TypeSymbol::Special(_)) {
            return None;
        }
        let info = self.model.get_by_symbol(ty)?;
        if info.kind != TypeKind::Struct
            || !info
                .hidden_instance_field_types
                .iter()
                .all(|hidden| self.holds_no_instance_variables(hidden, &mut Vec::new()))
        {
            return None;
        }
        Some(
            info.fields
                .iter()
                .filter(|field| !field.is_static && field.constant.is_none())
                .map(|field| (field.name.clone(), field.ty.clone()))
                .collect(),
        )
    }

    /// Whether a variable of type `ty` has no instance variables, and so is definitely assigned
    /// with nothing assigned (ECMA-334 2nd ed 12.3, Definite assignment): it is a struct each of
    /// whose instance fields, the ones a referenced assembly hides included, is of such a type in
    /// turn -- an empty struct, or one holding only empty structs. `open` holds the struct
    /// definitions the walk is inside ([`Self::enters_layout_cycle`]).
    fn holds_no_instance_variables(&self, ty: &TypeSymbol, open: &mut Vec<TypeSymbol>) -> bool {
        if matches!(ty, TypeSymbol::Special(_)) {
            return false;
        }
        let Some(info) = self.model.get_by_symbol(ty) else {
            return false;
        };
        if info.kind != TypeKind::Struct || self.enters_layout_cycle(ty, open) {
            return false;
        }
        open.push(definition_of(ty));
        let none = info
            .fields
            .iter()
            .filter(|field| !field.is_static && field.constant.is_none())
            .map(|field| &field.ty)
            .chain(&info.hidden_instance_field_types)
            .all(|field| self.holds_no_instance_variables(field, open));
        open.pop();
        none
    }

    /// Whether the variable at `path`, of type `ty`, is definitely assigned by `assigned`: it is
    /// [`covered`], or it is a struct-type variable each of whose instance variables is
    /// definitely assigned (ECMA-334 2nd ed 12.3, Definite assignment) -- which a struct with none
    /// satisfies.
    fn is_assigned(&self, path: &str, ty: &TypeSymbol, assigned: &Assigned) -> bool {
        self.is_assigned_within(path, ty, assigned, &mut Vec::new())
    }

    /// [`Self::is_assigned`] inside the struct definitions in `open`, the ones the walk has
    /// entered and not yet left ([`Self::enters_layout_cycle`]).
    fn is_assigned_within(
        &self,
        path: &str,
        ty: &TypeSymbol,
        assigned: &Assigned,
        open: &mut Vec<TypeSymbol>,
    ) -> bool {
        if covered(path, assigned) {
            return true;
        }
        let Some(fields) = self.instance_variables(ty) else {
            return false;
        };
        if self.enters_layout_cycle(ty, open) {
            return false;
        }
        open.push(definition_of(ty));
        let each = fields.iter().all(|(name, field_ty)| {
            let mut field = String::from(path);
            field.push(MEMBER);
            field.push_str(name);
            self.is_assigned_within(&field, field_ty, assigned, open)
        });
        open.pop();
        each
    }

    /// Whether a walk down struct fields, inside the struct definitions in `open`, would loop at
    /// the struct `ty`: its definition is already open, and the definition holds itself by value,
    /// directly or through other structs or types constructed from it -- a layout cycle, refused
    /// as CS0523 (ECMA-334 5th ed 16.4.2, Value semantics). Over generic structs such a walk can
    /// meet a new constructed type at every level (`struct Loop<T> { Loop<Loop<T>> Next; }`), so
    /// the question is asked of the definition, where it has an answer; a definition met again
    /// without a cycle (`Node<Node<int>>` over `struct Node<T> { T Value; }`) is walked on, so a
    /// valid program's walk reaches its leaves at any depth.
    fn enters_layout_cycle(&self, ty: &TypeSymbol, open: &[TypeSymbol]) -> bool {
        let definition = definition_of(ty);
        open.contains(&definition)
            && self.model.get_by_symbol(&definition).is_some_and(|info| {
                crate::struct_layout::contains_itself(self.model, &info)
            })
    }

    /// The path of the variable `expr` denotes, when definite assignment tracks it: a local or a
    /// parameter, or an instance field of a struct-type variable it tracks, which is itself a
    /// variable (ECMA-334 2nd ed 12.3, Definite assignment). `None` for anything else -- a field of
    /// a class instance, an array element, a static field, a value no variable holds.
    fn variable_path(&self, expr: &BoundExpr) -> Option<String> {
        match &expr.kind {
            BoundExprKind::Local(name) => Some(String::from(&**name)),
            BoundExprKind::FieldAccess {
                receiver,
                field: Some(field),
                ..
            } if !field.is_static && self.is_struct(&receiver.ty) => {
                let mut path = self.variable_path(receiver)?;
                path.push(MEMBER);
                path.push_str(&field.name);
                Some(path)
            }
            _ => None,
        }
    }

    /// Walks the arguments of an invocation or an object creation in order, and returns the
    /// variables its output arguments name: one passed `out` is definitely assigned only after
    /// the whole expression (ECMA-334 2nd ed 12.3.3.21, Invocation expressions and object creation
    /// expressions), so a later argument reads it as it was before the call, and the caller adds
    /// them once the invocation has run. Every other argument is walked as it is anywhere else.
    fn arguments(
        &mut self,
        arguments: &[BoundExpr],
        assigned: &mut Assigned,
        span: Span,
    ) -> Vec<Box<str>> {
        let mut outputs = Vec::new();
        for argument in arguments {
            if let BoundExprKind::Ref { out: true, operand } = &argument.kind
                && let Some(path) = self.variable_path(operand)
            {
                outputs.push(Box::<str>::from(path));
                continue;
            }
            self.expression(argument, assigned, span);
        }
        outputs
    }

    /// Records every `out` parameter not definitely assigned by `assigned` as unassigned at this
    /// exit (CS0177). Only a normal exit counts: an out parameter is assigned at "the normal
    /// completion" of its invocation (ECMA-334 2nd ed 12.1.6, Output parameters), so it need not be
    /// assigned before a `throw`.
    fn record_unassigned_out(&mut self, assigned: &Assigned) {
        let unassigned: Vec<Box<str>> = self
            .out_parameters
            .iter()
            .filter(|(parameter, ty)| !self.is_assigned(parameter, ty, assigned))
            .map(|(parameter, _)| parameter.clone())
            .collect();
        self.unassigned_out.extend(unassigned);
    }

    fn statement(&mut self, stmt: &BoundStmt, assigned: Assigned) -> Flow {
        let span = stmt.span;
        match &stmt.kind {
            BoundStmtKind::Empty | BoundStmtKind::Error => Flow::Reaches(assigned),
            BoundStmtKind::LocalFunction(function) => {
                if self.summary.is_none() {
                    let outs: Vec<(Box<str>, TypeSymbol)> = function
                        .parameters
                        .iter()
                        .zip(&function.parameter_modes)
                        .filter(|(_, mode)| **mode == crate::symbols::ParameterMode::Out)
                        .map(|((name, ty), _)| (name.clone(), ty.clone()))
                        .collect();
                    let mut inner = Analyzer::new(self.model, self.functions, &outs);
                    let mut start = assigned.clone();
                    start.extend(function.captures.iter().map(|capture| capture.name.clone()));
                    start.extend(entry_assigned(function));
                    if let Flow::Reaches(at_end) = inner.statement(&function.body, start) {
                        inner.record_unassigned_out(&at_end);
                    }
                    let unassigned: Vec<Box<str>> = inner.unassigned_out.iter().cloned().collect();
                    for parameter in unassigned {
                        inner.diagnostics.push(Diagnostic::new(
                            DiagnosticKind::OutParameterNotAssigned { parameter },
                            function.body.span,
                        ));
                    }
                    self.diagnostics.extend(inner.diagnostics);
                }
                Flow::Reaches(assigned)
            }
            BoundStmtKind::Block(statements) => self.block(statements, assigned),
            BoundStmtKind::Local { declarators, .. } => {
                let mut assigned = assigned;
                for declarator in declarators {
                    if let Some(initializer) = &declarator.initializer {
                        self.expression(initializer, &mut assigned, span);
                        assigned.insert(declarator.name.clone());
                    }
                }
                Flow::Reaches(assigned)
            }
            BoundStmtKind::Expression(expr) => {
                let mut assigned = assigned;
                self.expression(expr, &mut assigned, span);
                Flow::Reaches(assigned)
            }
            BoundStmtKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let entry = assigned.clone();
                let state = self.condition(condition, assigned, span);
                let (on_true, on_false) = (state.when_true.clone(), state.when_false.clone());
                let then_flow = self.statement(then_branch, on_true.unwrap_or_else(|| entry.clone()));
                let on_false = on_false.unwrap_or_else(|| entry.clone());
                let else_flow = match else_branch {
                    Some(branch) => self.statement(branch, on_false),
                    None => Flow::Reaches(on_false),
                };
                if is_const_true(condition) {
                    then_flow
                } else if is_const_false(condition) {
                    else_flow
                } else {
                    merge(then_flow, else_flow)
                }
            }
            BoundStmtKind::While { condition, body } => {
                let entry = assigned.clone();
                let state = self.condition(condition, assigned, span);
                let on_false = state.when_false.clone().unwrap_or_else(|| entry.clone());
                let (_, breaks) = self.statement_in_loop(body, state.on_true(&entry));
                if is_const_true(condition) {
                    Self::after_endless_loop(breaks)
                } else {
                    Flow::Reaches(on_false)
                }
            }
            BoundStmtKind::DoWhile { body, condition } => {
                let (flow, breaks) = self.statement_in_loop(body, assigned);
                match flow {
                    Flow::Exits => Self::after_endless_loop(breaks),
                    Flow::Reaches(assigned) => {
                        let entry = assigned.clone();
                        let state = self.condition(condition, assigned, span);
                        if is_const_true(condition) {
                            Self::after_endless_loop(breaks)
                        } else {
                            Flow::Reaches(state.on_false(&entry))
                        }
                    }
                }
            }
            BoundStmtKind::For {
                initializer,
                condition,
                iterators,
                body,
            } => {
                let mut assigned = assigned;
                for init in initializer {
                    match self.statement(init, assigned) {
                        Flow::Reaches(set) => assigned = set,
                        Flow::Exits => return Flow::Exits,
                    }
                }
                let entry = assigned.clone();
                let (infinite, state) = match condition {
                    Some(condition) => (
                        is_const_true(condition),
                        self.condition(condition, assigned, span),
                    ),
                    None => (true, BoolState::same(assigned)),
                };
                let on_true = state.when_true.clone().unwrap_or_else(|| entry.clone());
                let on_false = state.when_false.clone().unwrap_or_else(|| entry.clone());
                let (_, breaks) = self.statement_in_loop(body, on_true.clone());
                for iterator in iterators {
                    let mut iterator_set = on_true.clone();
                    self.expression(iterator, &mut iterator_set, span);
                }
                if infinite {
                    Self::after_endless_loop(breaks)
                } else {
                    Flow::Reaches(on_false)
                }
            }
            BoundStmtKind::ForEach {
                name,
                collection,
                body,
                ..
            } => {
                let mut assigned = assigned;
                self.expression(collection, &mut assigned, span);
                let mut body_set = assigned.clone();
                body_set.insert(name.clone());
                let (_, _breaks) = self.statement_in_loop(body, body_set);
                Flow::Reaches(assigned)
            }
            BoundStmtKind::Return(value) => {
                let mut assigned = assigned;
                if let Some(value) = value {
                    self.expression(value, &mut assigned, span);
                }
                self.record_unassigned_out(&assigned);
                self.record_summary_exit(&assigned);
                Flow::Exits
            }
            BoundStmtKind::Throw(value) => {
                if let Some(value) = value {
                    let mut assigned = assigned;
                    self.expression(value, &mut assigned, span);
                }
                Flow::Exits
            }
            BoundStmtKind::Break => {
                if let Some(frame) = self.break_frames.last_mut() {
                    frame.push(assigned);
                }
                Flow::Exits
            }
            BoundStmtKind::Continue
            | BoundStmtKind::Goto(_)
            | BoundStmtKind::GotoCase(_)
            | BoundStmtKind::GotoCaseString(_)
            | BoundStmtKind::GotoDefault => Flow::Exits,
            BoundStmtKind::Switch {
                expression,
                sections,
                subject: Some(subject),
            } => {
                let mut assigned = assigned;
                self.expression(expression, &mut assigned, span);
                assigned.insert(subject.clone());
                self.break_frames.push(Vec::new());
                let mut after = Flow::Exits;
                let mut catch_all = false;
                for section in sections {
                    let mut entry: Option<Assigned> = None;
                    for label in &section.labels {
                        catch_all |= matches_every_value(label);
                        let state = match pattern_label_parts(label) {
                            None => assigned.clone(),
                            Some((test, guard)) => {
                                let state = match test {
                                    Some(test) => self
                                        .condition(test, assigned.clone(), span)
                                        .when_true
                                        .unwrap_or_else(|| assigned.clone()),
                                    None => assigned.clone(),
                                };
                                match guard {
                                    Some(guard) => {
                                        let guarded = self.condition(guard, state.clone(), span);
                                        guarded.when_true.unwrap_or(state)
                                    }
                                    None => state,
                                }
                            }
                        };
                        entry = Some(match entry {
                            None => state,
                            Some(previous) => meet(&previous, &state),
                        });
                    }
                    let entry = entry.unwrap_or_else(|| assigned.clone());
                    if let Flow::Reaches(set) = self.block(&section.statements, entry) {
                        after = merge(after, Flow::Reaches(set));
                    }
                }
                for set in self.break_frames.pop().unwrap_or_default() {
                    after = merge(after, Flow::Reaches(set));
                }
                if catch_all {
                    after
                } else {
                    merge(after, Flow::Reaches(assigned))
                }
            }
            BoundStmtKind::Switch {
                expression,
                sections,
                subject: None,
            } => {
                let mut assigned = assigned;
                self.expression(expression, &mut assigned, span);
                let has_default = sections
                    .iter()
                    .any(|section| section.labels.contains(&BoundSwitchLabel::Default));
                let reachable = switch_section_reachability(expression, sections, self.model);
                self.break_frames.push(Vec::new());
                let mut after = Flow::Exits;
                for (index, section) in sections.iter().enumerate() {
                    if reachable.as_ref().is_some_and(|r| !r[index]) {
                        continue;
                    }
                    if let Flow::Reaches(set) = self.block(&section.statements, assigned.clone()) {
                        after = merge(after, Flow::Reaches(set));
                    }
                }
                for set in self.break_frames.pop().unwrap_or_default() {
                    after = merge(after, Flow::Reaches(set));
                }
                let can_skip = match &reachable {
                    Some(reachable) => reachable.iter().all(|&reachable| !reachable),
                    None => !has_default,
                };
                if can_skip {
                    merge(after, Flow::Reaches(assigned))
                } else {
                    after
                }
            }
            BoundStmtKind::Try {
                body,
                catches,
                finally,
            } => {
                let mut end = self.statement(body, assigned.clone());
                for catch in catches {
                    let mut catch_set = assigned.clone();
                    if let Some(name) = &catch.name {
                        catch_set.insert(name.clone());
                    }
                    if let Some(filter) = &catch.filter {
                        self.expression(filter, &mut catch_set, catch.span);
                    }
                    let reached = self.statement(&catch.body, catch_set);
                    end = merge(end, reached);
                }
                match finally {
                    Some(finally) => match (end, self.statement(finally, assigned)) {
                        (Flow::Reaches(mut end), Flow::Reaches(finally)) => {
                            end.extend(finally);
                            Flow::Reaches(end)
                        }
                        _ => Flow::Exits,
                    },
                    None => end,
                }
            }
            BoundStmtKind::Lock { expression, body } => {
                let mut assigned = assigned;
                self.expression(expression, &mut assigned, span);
                self.statement(body, assigned)
            }
            BoundStmtKind::Fixed {
                name, init, body, ..
            } => {
                let mut assigned = assigned;
                self.expression(init, &mut assigned, span);
                assigned.insert(name.clone());
                self.statement(body, assigned)
            }
            BoundStmtKind::Using { resource, body } => {
                let mut assigned = assigned;
                for statement in resource {
                    match self.statement(statement, assigned) {
                        Flow::Reaches(set) => assigned = set,
                        Flow::Exits => return Flow::Exits,
                    }
                }
                self.statement(body, assigned)
            }
            BoundStmtKind::Checked(inner) | BoundStmtKind::Unchecked(inner) => {
                self.statement(inner, assigned)
            }
            BoundStmtKind::Labeled { body, .. } => self.statement(body, assigned),
        }
    }

    /// Analyzes a loop body inside its own break frame, so a `break` targeting this
    /// loop is captured here and does not leak into an enclosing switch's exit paths.
    /// The captured breaks are discarded -- a loop's endpoint reachability is decided by
    /// its condition, not its breaks (an over-approximation that never rejects).
    /// Analyzes a loop body and returns its flow together with the assigned set captured at each
    /// `break` that targets THIS loop. The frame was pushed and discarded before, which is what
    /// made an endless loop's exit path invisible: control leaves `while (true)` only through a
    /// break, so those sets are the only thing that says what is assigned afterwards.
    fn statement_in_loop(&mut self, body: &BoundStmt, assigned: Assigned) -> (Flow, Vec<Assigned>) {
        self.break_frames.push(Vec::new());
        let flow = self.statement(body, assigned);
        (flow, self.break_frames.pop().unwrap_or_default())
    }

    /// Where control lands after an ENDLESS loop: nowhere if nothing breaks out of it, else the
    /// merge of every break's assigned set -- so only a local assigned before EVERY break survives.
    fn after_endless_loop(breaks: Vec<Assigned>) -> Flow {
        let mut after = Flow::Exits;
        for set in breaks {
            after = merge(after, Flow::Reaches(set));
        }
        after
    }

    fn block(&mut self, statements: &[BoundStmt], assigned: Assigned) -> Flow {
        let mut assigned = assigned;
        for statement in statements {
            match self.statement(statement, assigned) {
                Flow::Reaches(set) => assigned = set,
                Flow::Exits => return Flow::Exits,
            }
        }
        Flow::Reaches(assigned)
    }

    /// Walks an expression left to right, reporting a read of an unassigned local
    /// and threading the assignments it makes.
    /// The definite-assignment state a boolean expression leaves, split by its result (12.3.1).
    ///
    /// **THE SHORT-CIRCUIT OPERATORS ARE THE WHOLE REASON THIS IS NOT `expression`.** `b` in
    /// `a && b` runs only where `a` was true, so it is analyzed from `a`'s TRUE state, and the
    /// combined false state is what BOTH ways of arriving at false agree on. Analyzing `b` from
    /// one shared set instead makes `a && b`'s operands look unconditional, which is how the union
    /// accepted `if (c || (v = 1) == 1) { } return v;`.
    fn condition(&mut self, expr: &BoundExpr, assigned: Assigned, span: Span) -> BoolState {
        match &expr.kind {
            BoundExprKind::Literal(Literal::Boolean(value)) => {
                let reached = Some(assigned);
                if *value {
                    BoolState { when_true: reached, when_false: None }
                } else {
                    BoolState { when_true: None, when_false: reached }
                }
            }
            BoundExprKind::Binary {
                operator: BinaryOperator::LogicalAnd,
                left,
                right,
                ..
            } => {
                let left = self.condition(left, assigned, span);
                let (right, reachable) = match left.when_true {
                    Some(after_left) => (self.condition(right, after_left, span), true),
                    None => (
                        self.condition(right, left.when_false.clone().unwrap_or_default(), span),
                        false,
                    ),
                };
                BoolState {
                    when_true: if reachable { right.when_true } else { None },
                    when_false: both(
                        left.when_false,
                        if reachable { right.when_false } else { None },
                    ),
                }
            }
            BoundExprKind::Binary {
                operator: BinaryOperator::LogicalOr,
                left,
                right,
                ..
            } => {
                let left = self.condition(left, assigned, span);
                let (right, reachable) = match left.when_false {
                    Some(after_left) => (self.condition(right, after_left, span), true),
                    None => (
                        self.condition(right, left.when_true.clone().unwrap_or_default(), span),
                        false,
                    ),
                };
                BoolState {
                    when_true: both(
                        left.when_true,
                        if reachable { right.when_true } else { None },
                    ),
                    when_false: if reachable { right.when_false } else { None },
                }
            }
            BoundExprKind::Unary {
                operator: UnaryOperator::Not,
                operand,
                ..
            } => {
                let inner = self.condition(operand, assigned, span);
                BoolState {
                    when_true: inner.when_false,
                    when_false: inner.when_true,
                }
            }
            BoundExprKind::Conditional {
                condition,
                when_true,
                when_false,
            } if matches!(expr.ty, TypeSymbol::Special(SpecialType::Boolean)) => {
                let outer = self.condition(condition, assigned, span);
                let entry = outer.when_true.clone().or(outer.when_false.clone());
                let entry = entry.unwrap_or_default();
                let on_true = outer.when_true.unwrap_or_else(|| entry.clone());
                let on_false = outer.when_false.unwrap_or(entry);
                let if_true = self.condition(when_true, on_true, span);
                let if_false = self.condition(when_false, on_false, span);
                let (if_true, if_false) =
                    match (never_completes(when_true), never_completes(when_false)) {
                        (true, true) => return BoolState { when_true: None, when_false: None },
                        (true, false) => (BoolState { when_true: None, when_false: None }, if_false),
                        (false, true) => (if_true, BoolState { when_true: None, when_false: None }),
                        (false, false) => (if_true, if_false),
                    };
                BoolState {
                    when_true: both(if_true.when_true, if_false.when_true),
                    when_false: both(if_true.when_false, if_false.when_false),
                }
            }
            BoundExprKind::TypeTest {
                operand,
                declares: Some(name),
                ..
            } => {
                let mut assigned = assigned;
                self.expression(operand, &mut assigned, span);
                let mut when_true = assigned.clone();
                when_true.insert(name.clone());
                BoolState {
                    when_true: Some(when_true),
                    when_false: Some(assigned),
                }
            }
            _ => {
                let mut assigned = assigned;
                self.expression(expr, &mut assigned, span);
                BoolState::same(assigned)
            }
        }
    }

    /// An object or collection initializer, after its constructor has run: each member initializer
    /// is processed as an assignment to its member, and each element as a call of `Add`, in the
    /// order written (C# 3.0 specification, 7.5.10.2 Object initializers and 7.5.10.3 Collection
    /// initializers; the C# 4.0 specification's 7.6.10.2 and 7.6.10.3), so each value is read in
    /// the state the values before it leave.
    fn initializer(&mut self, initializer: &BoundInitializer, assigned: &mut Assigned, span: Span) {
        match initializer {
            BoundInitializer::Object(members) => {
                for member in members {
                    match &member.value {
                        BoundMemberInitializerValue::Expression(value) => {
                            self.expression(value, assigned, span);
                        }
                        BoundMemberInitializerValue::Nested(nested) => {
                            self.initializer(nested, assigned, span);
                        }
                    }
                }
            }
            BoundInitializer::Collection(elements) => {
                for element in elements {
                    for argument in &element.arguments {
                        self.expression(argument, assigned, span);
                    }
                }
            }
        }
    }

    fn expression(&mut self, expr: &BoundExpr, assigned: &mut Assigned, span: Span) {
        match &expr.kind {
            BoundExprKind::Local(name) => self.read(name, &expr.ty, assigned, span),
            BoundExprKind::Lambda {
                captures,
                parameters,
                body,
                ..
            } => {
                for capture in captures {
                    // A captured struct is read through what the body reads of it, which (2)
                    // checks against the state here (ECMA-334 4th ed 12.3.3.27, Anonymous method
                    // expressions; for a lambda, C# 3.0 spec 5.3.3.29, Anonymous functions): a
                    // body that reads only `p.X` needs only `p.X` assigned, and one that reads `p`
                    // whole needs all of it -- a struct from a referenced assembly with a field
                    // this compilation cannot name as much as one declared here. A predefined type
                    // is a single variable, read here as any other capture is.
                    if self.is_struct(&capture.ty) && !matches!(capture.ty, TypeSymbol::Special(_)) {
                        continue;
                    }
                    self.read(&capture.name, &capture.ty, assigned, span);
                }
                let mut inner = assigned.clone();
                for (name, _) in parameters {
                    inner.insert(name.clone());
                }
                match &**body {
                    crate::statement::BoundLambdaBody::Expression(expression) => {
                        self.expression(expression, &mut inner, span);
                    }
                    crate::statement::BoundLambdaBody::Block(block) => {
                        self.statement(block, inner);
                    }
                }
            }
            BoundExprKind::CachedDelegate { .. } => {}
            BoundExprKind::Literal(_)
            | BoundExprKind::This
            | BoundExprKind::Base
            | BoundExprKind::TypeReference(_)
            | BoundExprKind::NamespaceReference(_)
            | BoundExprKind::TypeOf(_)
            | BoundExprKind::SizeOf(_)
            | BoundExprKind::DefaultValue(_)
            | BoundExprKind::Temp(_)
            | BoundExprKind::Error => {}
            // A field of a struct-type variable is a variable in its own right, read as such: the
            // struct on its left is not read (ECMA-334 2nd ed 12.3, Definite assignment), only the
            // field.
            BoundExprKind::FieldAccess { receiver, .. } => match self.variable_path(expr) {
                Some(path) => self.read(&path, &expr.ty, assigned, span),
                None => self.expression(receiver, assigned, span),
            },
            BoundExprKind::PropertyAccess { receiver, .. }
            | BoundExprKind::MethodGroup { receiver, .. } => {
                self.expression(receiver, assigned, span);
            }
            BoundExprKind::Dereference { operand } => {
                self.expression(operand, assigned, span);
            }
            BoundExprKind::AddressOf { operand } => match self.variable_path(operand) {
                Some(path) => {
                    assigned.insert(path.into());
                }
                None => self.expression(operand, assigned, span),
            },
            BoundExprKind::StackAlloc {
                count, initializer, ..
            } => {
                self.expression(count, assigned, span);
                for element in initializer {
                    self.expression(element, assigned, span);
                }
            }
            BoundExprKind::Call {
                callee,
                arguments,
                method,
            } => {
                self.expression(callee, assigned, span);
                let outputs = self.arguments(arguments, assigned, span);
                if let Some(method) = method {
                    self.local_function_reference(method, assigned, span, true);
                }
                assigned.extend(outputs);
            }
            BoundExprKind::ElementAccess { receiver, indices } => {
                self.expression(receiver, assigned, span);
                for index in indices {
                    self.expression(index, assigned, span);
                }
            }
            BoundExprKind::IndexerAccess {
                receiver, indices, ..
            } => {
                self.expression(receiver, assigned, span);
                for index in indices {
                    self.expression(index, assigned, span);
                }
            }
            BoundExprKind::ArrayCreation { lengths, elements } => {
                for length in lengths {
                    self.expression(length, assigned, span);
                }
                for element in elements {
                    self.expression(element, assigned, span);
                }
            }
            BoundExprKind::ObjectCreation {
                arguments,
                initializer,
                ..
            } => {
                let outputs = self.arguments(arguments, assigned, span);
                assigned.extend(outputs);
                if let Some(initializer) = initializer {
                    self.initializer(initializer, assigned, span);
                }
            }
            BoundExprKind::DelegateCreation {
                receiver, target, ..
            } => {
                if let Some(receiver) = receiver {
                    self.expression(receiver, assigned, span);
                }
                self.local_function_reference(target, assigned, span, false);
            }
            BoundExprKind::Binary {
                operator: BinaryOperator::LogicalAnd | BinaryOperator::LogicalOr,
                ..
            } => {
                let state = self.condition(expr, assigned.clone(), span);
                *assigned = state.meet();
            }
            BoundExprKind::Binary { left, right, .. } => {
                self.expression(left, assigned, span);
                self.expression(right, assigned, span);
            }
            BoundExprKind::Unary { operator, operand, .. } => {
                self.expression(operand, assigned, span);
                if matches!(
                    operator,
                    UnaryOperator::PreIncrement | UnaryOperator::PreDecrement
                ) {
                    if let Some(path) = self.variable_path(operand) {
                        assigned.insert(path.into());
                    }
                }
            }
            BoundExprKind::Await { operand, .. } => self.expression(operand, assigned, span),
            BoundExprKind::Ref { out, operand } => {
                if *out {
                    if let Some(path) = self.variable_path(operand) {
                        assigned.insert(path.into());
                    }
                } else {
                    self.expression(operand, assigned, span);
                    if let Some(path) = self.variable_path(operand) {
                        assigned.insert(path.into());
                    }
                }
            }
            BoundExprKind::Postfix { operand, .. } => {
                self.expression(operand, assigned, span);
                if let Some(path) = self.variable_path(operand) {
                    assigned.insert(path.into());
                }
            }
            BoundExprKind::Cast { operand, .. }
            | BoundExprKind::TypeTest { operand, .. }
            | BoundExprKind::Conversion { operand, .. } => {
                self.expression(operand, assigned, span);
            }
            BoundExprKind::Checked(inner) | BoundExprKind::Unchecked(inner) => {
                self.expression(inner, assigned, span);
            }
            BoundExprKind::MakeRef(operand) => {
                self.expression(operand, assigned, span);
                if let Some(path) = self.variable_path(operand) {
                    assigned.insert(path.into());
                }
            }
            BoundExprKind::RefType(reference) => {
                self.expression(reference, assigned, span);
            }
            BoundExprKind::RefValue { reference, .. } => {
                self.expression(reference, assigned, span);
            }
            BoundExprKind::ArgListValue => {}
            BoundExprKind::ArgListLiteral(arguments) => {
                for argument in arguments {
                    self.expression(argument, assigned, span);
                }
            }
            BoundExprKind::SwitchExpression {
                governing,
                subject,
                arms,
                fallback,
            } => {
                self.expression(governing, assigned, span);
                assigned.insert(subject.clone());
                if let Some(fallback) = fallback {
                    let mut throwing = assigned.clone();
                    self.expression(fallback, &mut throwing, span);
                }
                let mut merged: Option<Assigned> = None;
                for arm in arms {
                    let entry = match &arm.test {
                        Some(test) => {
                            let state = self.condition(test, assigned.clone(), span);
                            state.when_true.unwrap_or_else(|| assigned.clone())
                        }
                        None => assigned.clone(),
                    };
                    let mut entry = match &arm.guard {
                        Some(guard) => {
                            let state = self.condition(guard, entry.clone(), span);
                            state.when_true.unwrap_or(entry)
                        }
                        None => entry,
                    };
                    self.expression(&arm.value, &mut entry, span);
                    if never_completes(&arm.value) {
                        continue;
                    }
                    merged = Some(match merged {
                        None => entry,
                        Some(previous) => meet(&previous, &entry),
                    });
                }
                if let Some(merged) = merged {
                    *assigned = merged;
                }
            }
            BoundExprKind::Conditional {
                condition,
                when_true,
                when_false,
            } => {
                self.expression(condition, assigned, span);
                let mut if_true = assigned.clone();
                let mut if_false = assigned.clone();
                self.expression(when_true, &mut if_true, span);
                self.expression(when_false, &mut if_false, span);
                *assigned = match (never_completes(when_true), never_completes(when_false)) {
                    (true, true) => assigned.clone(),
                    (true, false) => if_false,
                    (false, true) => if_true,
                    (false, false) => meet(&if_true, &if_false),
                };
            }
            BoundExprKind::NullCoalescing { left, right } => {
                self.expression(left, assigned, span);
                let mut if_null = assigned.clone();
                self.expression(right, &mut if_null, span);
            }
            BoundExprKind::Sequence { spilled, value } => {
                let mut outputs = Vec::new();
                for operand in spilled {
                    // Taking an out argument's address does not assign it. Its invocation
                    // must finish before subsequent expressions may read the variable.
                    if let BoundExprKind::Ref { out: true, operand } = &operand.kind
                        && let Some(path) = self.variable_path(operand)
                    {
                        outputs.push(Box::<str>::from(path));
                        continue;
                    }
                    self.expression(operand, assigned, span);
                }
                self.expression(value, assigned, span);
                assigned.extend(outputs);
            }
            BoundExprKind::Throw(operand) => self.expression(operand, assigned, span),
            BoundExprKind::Assignment {
                operator,
                target,
                value,
                ..
            } => self.assignment(*operator, target, value, assigned, span),
        }
    }

    fn assignment(
        &mut self,
        operator: AssignmentOperator,
        target: &BoundExpr,
        value: &BoundExpr,
        assigned: &mut Assigned,
        span: Span,
    ) {
        if matches!(operator, AssignmentOperator::Assign) {
            self.expression(value, assigned, span);
            match self.variable_path(target) {
                // A local, or an instance variable of a struct local at any depth, is written
                // without being read, and so is the struct holding the field: it is the left
                // operand of a member access (ECMA-334 2nd ed 12.3, Definite assignment). The
                // field alone becomes assigned, and the struct once each of its instance variables
                // is.
                Some(path) => {
                    assigned.insert(path.into());
                }
                None => self.expression(target, assigned, span),
            }
        } else {
            match (&target.kind, self.variable_path(target)) {
                (BoundExprKind::Local(name), _) => {
                    if !self.is_assigned(name, &target.ty, assigned) {
                        self.diagnostics.push(Diagnostic::new(
                            DiagnosticKind::UseOfUnassignedLocal { name: name.clone() },
                            span,
                        ));
                    }
                    self.expression(value, assigned, span);
                    assigned.insert(name.clone());
                }
                // A field of a struct local is read as the variable it is (CS0170 while it is
                // unassigned), then written.
                (_, Some(path)) => {
                    self.read(&path, &target.ty, assigned, span);
                    self.expression(value, assigned, span);
                    assigned.insert(path.into());
                }
                (_, None) => {
                    self.expression(target, assigned, span);
                    self.expression(value, assigned, span);
                }
            }
        }
    }
}

/// Merges the flow of two branches: the endpoint is reachable if either branch
/// reaches it, with only the variables both branches assign ([`meet`]).
fn merge(left: Flow, right: Flow) -> Flow {
    match (left, right) {
        (Flow::Exits, other) | (other, Flow::Exits) => other,
        (Flow::Reaches(left), Flow::Reaches(right)) => Flow::Reaches(meet(&left, &right)),
    }
}
