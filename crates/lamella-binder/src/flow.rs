//! Flow analysis (ECMA-334 1st ed, clause 12).

use crate::bound::{
    constant_literal_value, constant_value, literal_int_value, BoundExpr, BoundExprKind, BoundInitializer,
    BoundInitializerTarget, BoundMemberInitializerValue, OmittedCall,
};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::statement::{BoundLabel, BoundStmt, BoundStmtKind, BoundSwitchLabel, BoundSwitchSection};
use crate::symbols::{Model, TypeKind};
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use lamella_syntax::ast::{AssignmentOperator, BinaryOperator, Literal, UnaryOperator};
use lamella_syntax::span::Span;
use lamella_syntax::version::LanguageVersion;

mod pattern_reachability;
mod reference_assignment;
mod switch_references;
pub(crate) use pattern_reachability::constant_pattern_result;

/// Whether executing `stmt` always transfers control away rather than reaching its endpoint
/// (ECMA-334 2nd ed 15.1; 4th ed 15.1; C# 3.0 spec, 8.1; C# 4.0 spec, 8.1;
/// ECMA-334 5th ed 13.2; 6th ed 12.2; 7th ed 13.2), given that its start is reached.
/// A reachable `goto` reaches its target inside `stmt`, so `{ goto L; L: F(); }`
/// reaches its end.
/// Codegen consumes this form to decide whether a branch over an `else`, or a `leave` out of a
/// protected region, is needed; the `CS0161` test uses [`method_body_always_exits`].
#[must_use]
pub fn always_exits(stmt: &BoundStmt) -> bool {
    Jumps::reaching(stmt, BTreeSet::new(), None).exits_region(stmt)
}

/// The `CS0161` endpoint test for a whole method body. An undefined-label `goto`
/// receives `CS0159` and leaves the endpoint reachable for this check. The model
/// identifies constant switch values and the sections they can enter
/// (ECMA-334 2nd ed 15.7.2 and 4th ed 15.7.2,
/// C# 3.0 spec, 8.7.2; C# 4.0 spec, 8.7.2; ECMA-334 5th ed 13.8.3;
/// 6th ed 12.8.3; 7th ed 13.8.3).
#[must_use]
pub fn method_body_always_exits(body: &BoundStmt, model: &Model) -> bool {
    Jumps::reaching(body, undefined_goto_labels(body), Some(model)).exits_region(body)
}

/// What the endpoint test knows about the `goto`s inside the statement it was asked about.
struct Jumps<'a> {
    /// Type information for constant conditions and switch values: the method endpoint's test
    /// and the switch fall-through test supply it.
    model: Option<&'a Model>,
    loop_conditions: LoopConditions,
    /// The labels a `goto` names that no statement declares (`CS0159`): such a `goto` cannot jump.
    undefined: BTreeSet<BoundLabel>,
    /// The labels a REACHABLE `goto` targets. A statement carrying one is reached through the jump
    /// even when the statement before it never completes.
    reached: BTreeSet<BoundLabel>,
    /// Results for one set of reachable labels. Each address identifies a statement in the
    /// immutable bound tree for the duration of this analysis.
    results: RefCell<BTreeMap<(*const BoundStmt, FlowQuery), bool>>,
}

// The warning pass folds conditions both when it follows jumps and when
// it checks the next statement. The structural exit tests also serve the
// code generator, which omits the exit test for a literal true.
enum LoopConditions {
    Literal,
    Folded,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum JumpKind {
    Break,
    Continue,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FlowQuery {
    Exits,
    Reaches(JumpKind),
}

impl<'a> Jumps<'a> {
    fn cached(&self, stmt: &BoundStmt, query: FlowQuery, compute: impl FnOnce() -> bool) -> bool {
        let key = (core::ptr::from_ref(stmt), query);
        if let Some(&value) = self.results.borrow().get(&key) {
            return value;
        }
        let value = compute();
        self.results.borrow_mut().insert(key, value);
        value
    }

    /// The caller handles transfers to a loop or switch outside the region being tested.
    fn exits_region(&self, stmt: &BoundStmt) -> bool {
        exits(stmt, self)
            && !self.reaches_jump(stmt, JumpKind::Break)
            && !self.reaches_jump(stmt, JumpKind::Continue)
    }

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
        Self::reaching_sequence(core::slice::from_ref(stmt), undefined, model, LoopConditions::Literal)
    }

    fn reaching_sequence(
        statements: &[BoundStmt],
        undefined: BTreeSet<BoundLabel>,
        model: Option<&'a Model>,
        loop_conditions: LoopConditions,
    ) -> Jumps<'a> {
        let mut jumps = Jumps {
            model,
            loop_conditions,
            undefined,
            reached: BTreeSet::new(),
            results: RefCell::default(),
        };
        loop {
            let mut found = BTreeSet::new();
            jumps.sequence_gotos(statements, &mut found);
            let before = jumps.reached.len();
            jumps.reached.extend(found);
            if jumps.reached.len() == before {
                return jumps;
            }
            jumps.results.get_mut().clear();
        }
    }

    fn loop_condition(&self, condition: &BoundExpr) -> Option<bool> {
        match self.loop_conditions {
            LoopConditions::Folded => constant_condition(condition, self.model),
            LoopConditions::Literal => match &condition.kind {
                BoundExprKind::Literal(Literal::Boolean(value)) => Some(*value),
                _ => None,
            },
        }
    }

    /// Adds the targets of reachable jumps to `found`, starting at `stmt`.
    fn reachable_gotos(&self, stmt: &BoundStmt, found: &mut BTreeSet<BoundLabel>) {
        match &stmt.kind {
            BoundStmtKind::Goto(label) => {
                found.insert(label.clone());
            }
            BoundStmtKind::Block(statements) => self.sequence_gotos(statements, found),
            BoundStmtKind::Try { finally: Some(finally), .. } if exits(finally, self) => {
                // A jump can reach a label inside this try, but reaching an outside
                // label requires the finally block to finish (ECMA-334 2nd ed 15.4,
                // Labeled statements).
                let mut targets = BTreeSet::new();
                for child in stmt.children() {
                    self.reachable_gotos(child, &mut targets);
                }
                visit_statements(stmt, &mut |statement| {
                    if let BoundStmtKind::Labeled { label, .. } = &statement.kind {
                        if targets.contains(label) {
                            found.insert(label.clone());
                        }
                    }
                });
            }
            BoundStmtKind::If { condition, then_branch, else_branch } => {
                for branch in if_paths(condition, then_branch, else_branch.as_deref(), self.model).flatten() {
                    self.reachable_gotos(branch, found);
                }
            }
            BoundStmtKind::While { condition, .. } if self.loop_condition(condition) == Some(false) => {}
            BoundStmtKind::For { initializer, condition: Some(condition), .. }
                if self.loop_condition(condition) == Some(false) => {
                self.sequence_gotos(initializer, found);
            }
            BoundStmtKind::Switch { expression, sections, subject } => {
                for path in self.switch_paths(expression, sections, subject.as_deref()).flatten() {
                    self.sequence_gotos(path, found);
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

    /// A switch captures its own breaks. A continue inside it can reach an enclosing
    /// loop (ECMA-334 2nd ed 15.9.1, The break statement, and 15.9.2, The continue statement).
    fn reaches_jump(&self, stmt: &BoundStmt, jump: JumpKind) -> bool {
        self.cached(stmt, FlowQuery::Reaches(jump), || self.statement_reaches_jump(stmt, jump))
    }

    fn statement_reaches_jump(&self, stmt: &BoundStmt, jump: JumpKind) -> bool {
        use BoundStmtKind as Kind;
        match &stmt.kind {
            Kind::Break => jump == JumpKind::Break,
            Kind::Continue => jump == JumpKind::Continue,
            Kind::While { .. }
            | Kind::DoWhile { .. }
            | Kind::For { .. }
            | Kind::ForEach { .. }
            | Kind::LocalFunction(_) => false,
            Kind::Switch { expression, sections, subject } => {
                jump == JumpKind::Continue && self.switch_paths(expression, sections, subject.as_deref())
                    .flatten().any(|path| self.sequence_reaches_jump(path, jump))
            }
            Kind::Block(statements) => self.sequence_reaches_jump(statements, jump),
            Kind::If { condition, then_branch, else_branch } => {
                if_paths(condition, then_branch, else_branch.as_deref(), self.model)
                    .flatten().any(|branch| self.reaches_jump(branch, jump))
            }
            Kind::Try { finally: Some(finally), .. } if exits(finally, self) => false,
            _ => stmt.children().into_iter().any(|child| self.reaches_jump(child, jump)),
        }
    }

    fn sequence_reaches_jump(&self, statements: &[BoundStmt], jump: JumpKind) -> bool {
        let mut reachable = true;
        for statement in statements {
            reachable |= self.marks(statement);
            if reachable {
                if self.reaches_jump(statement, jump) {
                    return true;
                }
                reachable = !exits(statement, self);
            }
        }
        false
    }

    /// An empty path represents a switch value that reaches no section
    /// (ECMA-334 2nd ed 15.7.2, The switch statement).
    fn switch_paths<'b>(
        &self,
        expression: &BoundExpr,
        sections: &'b [BoundSwitchSection],
        subject: Option<&str>,
    ) -> impl Iterator<Item = Option<&'b [BoundStmt]>> {
        let (starts, unmatched) = if let (Some(subject), Some(model)) = (subject, self.model) {
            let (starts, unmatched) = self.pattern_paths(expression, subject, sections, model);
            (Some(starts), unmatched)
        } else {
            let reachable = self.model.and_then(|model| switch_section_reachability(expression, sections, model));
            let unmatched = match &reachable {
                Some(selected) => !selected.iter().any(|&value| value),
                None => !sections.iter().any(|section| section.labels.iter().any(matches_every_value)),
            };
            let starts = reachable.map(|values| values.into_iter().map(|v| v.then_some(0)).collect());
            (starts, unmatched)
        };
        sections.iter().enumerate()
            .filter_map(move |(index, section)| {
                let start = starts.as_ref().map_or(Some(0), |s| s[index])?;
                Some(Some(&section.statements[start..]))
            })
            .chain(unmatched.then_some(None))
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
    jumps.cached(stmt, FlowQuery::Exits, || statement_exits(stmt, jumps))
}

fn statement_exits(stmt: &BoundStmt, jumps: &Jumps<'_>) -> bool {
    use BoundStmtKind as Kind;
    match &stmt.kind {
        Kind::Yield(value, _) => value.is_none(),
        Kind::Return(_) | Kind::Throw(_) | Kind::Break | Kind::Continue => true,
        Kind::Goto(label) => !jumps.undefined.contains(label),
        Kind::GotoSwitch(_) => true,
        Kind::Block(statements) => !jumps.sequence_completes(statements),
        Kind::If { condition, then_branch, else_branch } => {
            if_paths(condition, then_branch, else_branch.as_deref(), jumps.model)
                .all(|path| path.is_some_and(|branch| exits(branch, jumps)))
        }
        // A loop whose condition is always true needs a reachable break
        // that exits this loop (ECMA-334 2nd ed 15.8.1, The while statement,
        // and 15.8.3, The for statement). A missing for condition counts as true.
        Kind::While { condition, body } | Kind::For { condition: Some(condition), body, .. } => {
            jumps.loop_condition(condition) == Some(true) && !jumps.reaches_jump(body, JumpKind::Break)
        }
        Kind::For { condition: None, body, .. } => !jumps.reaches_jump(body, JumpKind::Break),
        Kind::DoWhile { body, condition } => {
            // A continue can reach the test even when the body has no other
            // path to it (ECMA-334 2nd ed 15.8.2, The do statement).
            !jumps.reaches_jump(body, JumpKind::Break)
                && (jumps.loop_condition(condition) == Some(true)
                    || (exits(body, jumps) && !jumps.reaches_jump(body, JumpKind::Continue)))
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
        Kind::Switch { expression, sections, subject } => {
            jumps.switch_paths(expression, sections, subject.as_deref()).all(|path| path.is_some_and(|statements| {
                !jumps.sequence_reaches_jump(statements, JumpKind::Break)
                    && !jumps.sequence_completes(statements)
            }))
        }
        _ => false,
    }
}

/// The paths control can take through an if statement. A missing else leaves an empty
/// path when the condition can be false (ECMA-334 2nd ed 15.7.1, The if statement).
fn if_paths<'a>(
    condition: &BoundExpr,
    then_branch: &'a BoundStmt,
    else_branch: Option<&'a BoundStmt>,
    model: Option<&Model>,
) -> impl Iterator<Item = Option<&'a BoundStmt>> {
    let value = constant_condition(condition, model);
    let then_path = (value != Some(false)).then_some(Some(then_branch));
    let else_path = (value != Some(true)).then_some(else_branch);
    then_path.into_iter().chain(else_path)
}

fn constant_condition(condition: &BoundExpr, model: Option<&Model>) -> Option<bool> {
    let literal = match model {
        Some(model) => constant_value(condition, model),
        None => constant_literal_value(condition),
    };
    match literal {
        Some(Literal::Boolean(value)) => Some(value),
        _ => None,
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

// The empty path covers every variable. It represents definite assignment after
// an expression that always throws (ECMA-334 7th ed 9.4.4.32, Throw expressions).
const ALL_VARIABLES: &str = "";

// A path for the constructor's output that no local, including `@this`, can name.
const THIS: &str = "<this>";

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
            None => return set.contains(ALL_VARIABLES),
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

/// The variables definitely assigned for each outcome of a Boolean expression
/// (ECMA-334 2nd ed 12.3.3, Precise rules for determining definite assignment).
///
struct BoolState {
    /// The assignments for a true result. A path with no normal exit can leave this state absent.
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
        both(self.when_true, self.when_false)
            .unwrap_or_else(|| Assigned::from([ALL_VARIABLES.into()]))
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

/// The assignment and usage checks visit the same null tests even when
/// the emitter skips the entire statement.
fn statement_for_flow(stmt: &BoundStmt) -> &BoundStmt {
    match &stmt.kind {
        BoundStmtKind::Expression(BoundExpr {
            kind: BoundExprKind::OmittedCall(OmittedCall::NullTests(tests)),
            ..
        }) => tests,
        _ => stmt,
    }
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
        let stmt = statement_for_flow(stmt);
        match &stmt.kind {
            BoundStmtKind::Local { ty, declarators } => {
                let warnable = !ty.is_error() && !ty.is_void();
                for declarator in declarators {
                    let initializer = declarator
                        .initializer
                        .as_ref()
                        .map(|init| constant_value(init, self.model).is_some());
                    self.declare(&declarator.name, declarator.name_span, initializer, warnable);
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
                    self.statement(iterator);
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
            BoundStmtKind::Yield(value, _) | BoundStmtKind::Return(value) | BoundStmtKind::Throw(value) => {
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
            | BoundStmtKind::GotoSwitch(_) => {}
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
        BoundExprKind::PatternTest(test) => {
            for part in test.children() {
                visit_local_uses(part, f);
            }
        }
        BoundExprKind::OmittedCall(OmittedCall::Guarded(call)) => visit_local_uses(call, f),
        BoundExprKind::OmittedCall(_) => {}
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
        | BoundExprKind::BaseOf(_)
        | BoundExprKind::Initialize { .. }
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
    match &statement_for_flow(stmt).kind {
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
        | BoundStmtKind::GotoSwitch(_) => {}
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
                collect_field_accesses(iterator, reads, writes);
            }
            collect_field_accesses(body, reads, writes);
        }
        BoundStmtKind::ForEach {
            collection, body, ..
        } => {
            collect_field_uses(collection, reads, writes);
            collect_field_accesses(body, reads, writes);
        }
        BoundStmtKind::Yield(value, _) | BoundStmtKind::Return(value) | BoundStmtKind::Throw(value) => {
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
            // The buffer pin already accounts for its receiver in prepare_buffer_receiver,
            // where the binder can distinguish a struct from a class.
            if !matches!((&init.ty, &init.kind), (TypeSymbol::ByRef(_), BoundExprKind::AddressOf { .. })) {
                collect_field_uses(init, reads, writes);
            }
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
        BoundExprKind::PatternTest(test) => {
            for part in test.children() {
                collect_field_uses(part, reads, writes);
            }
        }
        BoundExprKind::OmittedCall(OmittedCall::Guarded(call)) => {
            collect_field_uses(call, reads, writes);
        }
        BoundExprKind::OmittedCall(_) => {}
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
        | BoundExprKind::BaseOf(_)
        | BoundExprKind::Initialize { .. }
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

/// Reports CS0162 on unreachable code in a standalone bound statement. As in
/// C# 1, any unreachable statement can require a warning (ECMA-334 2nd ed 15.1,
/// End points and reachability). Method binding also supplies type information
/// and the language version.
#[must_use]
pub fn check_unreachable(body: &BoundStmt) -> Vec<Diagnostic> {
    check_unreachable_in(body, None, &BTreeSet::new())
}

pub(crate) fn check_unreachable_in(
    body: &BoundStmt,
    model: Option<&Model>,
    constant_declarations: &BTreeSet<Span>,
) -> Vec<Diagnostic> {
    let mut check = Unreachable {
        diagnostics: Vec::new(),
        jumps: Jumps::reaching_sequence(
            core::slice::from_ref(body), BTreeSet::new(), model, LoopConditions::Folded,
        ),
        constant_declarations,
    };
    check.statement(body);
    check.diagnostics
}

struct Unreachable<'a> {
    diagnostics: Vec<Diagnostic>,
    jumps: Jumps<'a>,
    constant_declarations: &'a BTreeSet<Span>,
}

impl Unreachable<'_> {
    /// A reachable jump to a label ends a sequence of unreachable statements
    /// (ECMA-334 2nd ed 15.4, Labeled statements).
    fn block(&mut self, statements: &[BoundStmt]) -> bool {
        let mut reachable = true;
        let mut warned = false;
        for statement in statements {
            if reachable || self.jumps.marks(statement) {
                warned = false;
                reachable = self.statement(statement);
            } else {
                self.dead_statement(statement, &mut warned);
            }
        }
        reachable
    }

    /// A local function body has its own reachable entry, including when its
    /// declaration follows a return (ECMA-334 7th ed 13.6.4, Local function declarations).
    fn local_function(&mut self, body: &BoundStmt) {
        self.diagnostics.extend(check_unreachable_in(body, self.jumps.model, self.constant_declarations));
    }

    /// Reports the first warning in a sequence and checks any local functions inside it.
    fn dead_statement(&mut self, stmt: &BoundStmt, warned: &mut bool) {
        use BoundStmtKind as Kind;
        if let Kind::LocalFunction(function) = &stmt.kind {
            self.local_function(&function.body);
            return;
        }
        if let Kind::Block(statements) = &stmt.kind && !statements.is_empty() {
            for statement in statements {
                self.dead_statement(statement, warned);
            }
            return;
        }
        // Earlier editions require a warning for any unreachable statement
        // (ECMA-334 2nd ed 15.1, End points and reachability). From C# 6 a
        // throw, a block and an empty statement are exempt (ECMA-334 6th ed
        // 12.2, End points and reachability).
        let exempt = self.jumps.model.is_some_and(|model| model.language_version >= LanguageVersion::CSharp6)
            && match &stmt.kind {
                Kind::Throw(_) | Kind::Block(_) => true,
                Kind::Empty => !self.constant_declarations.contains(&stmt.span),
                _ => false,
            };
        if !*warned && !exempt {
            self.diagnostics.push(Diagnostic::new(DiagnosticKind::UnreachableCode, stmt.span));
            *warned = true;
        }
        for child in stmt.children() {
            self.dead_statement(child, warned);
        }
    }

    fn branch(&mut self, stmt: &BoundStmt, reachable: bool) -> bool {
        if reachable {
            self.statement(stmt)
        } else {
            self.dead_statement(stmt, &mut false);
            false
        }
    }

    /// Whether control can reach the end point of `stmt`, given its start is reached.
    fn statement(&mut self, stmt: &BoundStmt) -> bool {
        use BoundStmtKind as Kind;
        match &stmt.kind {
            Kind::Yield(value, _) => value.is_some(),
            Kind::Return(_)
            | Kind::Throw(_)
            | Kind::Break
            | Kind::Continue
            | Kind::Goto(_)
            | Kind::GotoSwitch(_) => false,
            Kind::Expression(_) | Kind::Local { .. } | Kind::Empty | Kind::Error => true,
            Kind::Block(statements) => self.block(statements),
            Kind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let value = constant_condition(condition, self.jumps.model);
                let then_reaches = self.branch(then_branch, value != Some(false));
                let can_skip_then = value != Some(true);
                let else_reaches = else_branch.as_deref()
                    .map_or(can_skip_then, |branch| self.branch(branch, can_skip_then));
                then_reaches || else_reaches
            }
            Kind::For { condition: Some(condition), iterators, body, .. } => {
                if self.jumps.loop_condition(condition) == Some(false) {
                    // Report the first unreachable statement in execution order.
                    // An empty block is exempt (ECMA-334 6th ed 12.2, End points
                    // and reachability), so the iterator can get the warning.
                    let mut warned = false;
                    self.dead_statement(body, &mut warned);
                    for iterator in iterators {
                        self.dead_statement(iterator, &mut warned);
                    }
                } else {
                    self.statement(body);
                }
                !exits(stmt, &self.jumps)
            }
            Kind::While { condition, body } => {
                self.branch(body, self.jumps.loop_condition(condition) != Some(false));
                !exits(stmt, &self.jumps)
            }
            Kind::For { condition: None, body, .. } | Kind::DoWhile { body, .. } => {
                self.statement(body);
                !exits(stmt, &self.jumps)
            }
            Kind::ForEach { body, .. } => {
                self.statement(body);
                true
            }
            Kind::Switch { expression, sections, subject: Some(subject) }
                if let Some(model) = self.jumps.model =>
            {
                self.pattern_sections(expression, subject, sections, model);
                !exits(stmt, &self.jumps)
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
                self.local_function(&function.body);
                true
            }
        }
    }
}

/// Visits `stmt` and every statement nested within it, depth-first.
pub(crate) fn visit_statements<'a>(stmt: &'a BoundStmt, visit: &mut impl FnMut(&'a BoundStmt)) {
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
            initializer, iterators, body, ..
        } => {
            initializer.iter().chain(iterators).for_each(|s| visit_statements(s, visit));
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

/// A switch section falls through when control reaches the end of its statement list,
/// including a path through a reachable label (ECMA-334 2nd ed 15.7.2, The switch statement).
/// The model identifies constant conditions and constant switch values, as for
/// [`method_body_always_exits`], so an `if` on a comparison of enum constants takes only the
/// branch its value selects (ECMA-334 2nd ed 14.15 and 15.7.1; 4th ed 14.16 and 15.7.1).
#[must_use]
pub fn switch_section_completes(statements: &[BoundStmt], model: &Model) -> bool {
    Jumps::reaching_sequence(statements, BTreeSet::new(), Some(model), LoopConditions::Literal)
        .sequence_completes(statements)
}

/// For iterator storage, follow a constant switch directly to its selected
/// section (ECMA-334 2nd ed 15.7.2, The switch statement). The iterator
/// graph follows jumps separately so each jump keeps the assignments it
/// takes through a finally. Some(None) skips the switch. None leaves
/// selection open because the value or a pattern needs a run-time test.
pub(crate) fn iterator_switch_entry(
    expression: &BoundExpr,
    sections: &[BoundSwitchSection],
    model: &Model,
) -> Option<Option<usize>> {
    if sections.iter().any(|section| section.labels.iter().any(|label| pattern_label_parts(label).is_some())) {
        return None;
    }
    constant_value(expression, model).map(|value| selected_switch_section(&value, sections))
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

/// Finds the sections that a switch jump or a named jump can enter. When the switch value
/// is constant, a jump can still reach a section that the value would skip
/// (ECMA-334 2nd ed 15.7.2, The switch statement).
fn switch_jump_targets(sections: &[BoundSwitchSection]) -> BTreeSet<usize> {
    let mut targets = BTreeSet::new();
    let mut label_section = BTreeMap::new();
    for (index, section) in sections.iter().enumerate() {
        if section.has_incoming_jump {
            targets.insert(index);
        }
        for statement in &section.statements {
            visit_statements(statement, &mut |stmt| {
                if let BoundStmtKind::Labeled { label, .. } = &stmt.kind {
                    label_section.insert(label.clone(), index);
                }
            });
        }
    }
    for section in sections {
        for statement in &section.statements {
            visit_statements(statement, &mut |stmt| {
                if let BoundStmtKind::Goto(label) = &stmt.kind
                    && let Some(&index) = label_section.get(label)
                {
                    targets.insert(index);
                }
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

/// Sections conservatively considered reachable for an integral constant switch:
/// its matching `case` or `default`, plus every section targeted by `goto case`,
/// `goto default`, or a labeled `goto`. ECMA-334 2nd ed 15.7.2 and 4th ed 15.7.2
/// count only a reachable `goto case` or `goto default`; counting every jump
/// keeps more sections reachable, never fewer (C# 3.0 spec, 8.7.2; C# 4.0 spec, 8.7.2;
/// ECMA-334 5th ed 13.8.3; 6th ed 12.8.3; 7th ed 13.8.3).
/// `None` means the value or labels cannot be analyzed here, so every section is
/// considered reachable. `Some(v)` has one entry per section; `v[i] == false`
/// marks section `i` unreachable. Definite assignment excludes those sections
/// from its intersection (ECMA-334 2nd ed 12.3.3.1; ECMA-334 4th ed 12.3.3.1).
/// Debug emission uses the same result to hide their sequence points.
/// `model` supplies each enum's underlying type and the language version for [`constant_value`].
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
    let value = constant_value(expression, model)?;
    literal_int_value(&value)?;
    Some(match selected_switch_section(&value, sections) {
        None => alloc::vec![false; sections.len()],
        Some(entry) => {
            let targets = switch_jump_targets(sections);
            (0..sections.len())
                .map(|index| index == entry || targets.contains(&index))
                .collect()
        }
    })
}

/// Finds the section a constant switch value enters directly. A jump to a
/// different section carries its own assignments (ECMA-334 2nd ed 15.7.2,
/// The switch statement).
fn selected_switch_section(value: &Literal, sections: &[BoundSwitchSection]) -> Option<usize> {
    let matching_case = sections.iter().position(|section| {
        section.labels.iter().any(|label| match label {
            BoundSwitchLabel::Case(n) => literal_int_value(value) == Some(*n),
            BoundSwitchLabel::CaseString(s) => matches!(value, Literal::String(text) if text == s),
            BoundSwitchLabel::CaseNull => matches!(value, Literal::Null),
            _ => false,
        })
    });
    matching_case.or_else(|| {
        sections.iter().position(|section| section.labels.contains(&BoundSwitchLabel::Default))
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
    check_body_assignment(body, parameters, out_parameters, model, functions, None, None, Default::default())
}

#[derive(Debug)]
pub(crate) struct StructConstructor {
    pub(crate) name_span: Span,
    pub(crate) receivers: BTreeMap<u32, (Span, Option<Box<str>>)>,
}

/// What a constructor's initializer does before the body runs (ECMA-334 2nd ed 17.10.1, Constructor
/// initializers).
#[derive(Debug)]
pub(crate) enum InitializerCall {
    /// The call of the other constructor, and where the source writes it.
    Bound(BoundExpr, Span),
    /// An error in the initializer has been reported, so the `out` parameters, which the call could have
    /// assigned, are not judged.
    InError,
}

struct ConstructorFlow {
    source: Box<StructConstructor>,
    locations: BTreeMap<*const BoundExpr, Span>,
    unassigned_reads: BTreeMap<Box<str>, Span>,
}

impl ConstructorFlow {
    fn record_unassigned_read(&mut self, path: &str, span: Span) {
        // A jump can revisit a use. Keep the first failing location for
        // each variable after all paths to it have been checked.
        let first = self.unassigned_reads.entry(path.into()).or_insert(span);
        *first = (*first).min(span);
    }
}

fn backing_property_name(field: &str) -> Option<&str> {
    field.strip_prefix('<')?.strip_suffix(">k__BackingField")
}

/// Seed the instance paths that have an initializer before the body runs.
/// An initializer rejected by the version check leaves no valid entry
/// state for the instance. Keep checking the body's other variables.
fn constructor_entry(model: &Model, ty: &TypeSymbol, assigned: &mut Assigned) -> bool {
    if !model.struct_field_initializers.is_empty()
        && let Some(info) = model.get_by_symbol(ty)
        && let Some(fields) = model.struct_field_initializers.get(
            &crate::declaration::qualified_type_name(&info.namespace, &info.name),
        )
    {
        if model.language_version < LanguageVersion::CSharp10 {
            return false;
        }
        for field in fields {
            assigned.insert(alloc::format!("{THIS}{MEMBER}{field}").into());
        }
    }
    true
}

pub(crate) fn check_body_assignment(
    body: &BoundStmt,
    parameters: &[Box<str>],
    out_parameters: &[(Box<str>, TypeSymbol)],
    model: &Model,
    functions: &[crate::local_function::BoundLocalFunction],
    constructor: Option<(TypeSymbol, Box<StructConstructor>)>,
    initializer: Option<&InitializerCall>,
    sites: crate::bound::reference_assignment::RefSites,
) -> Vec<Diagnostic> {
    let summaries = local_function_summaries(functions, model);
    let mut analyzer = Analyzer::new(model, &summaries, out_parameters);
    analyzer.reassignments = reference_assignment::RefSiteCursor::for_body(&sites);
    let mut assigned: Assigned = parameters.iter().cloned().collect();
    for (out, _) in out_parameters {
        assigned.remove(out);
    }
    if let Some((ty, source)) = constructor
        && constructor_entry(model, &ty, &mut assigned)
    {
        // Track `this` as an output so its assignments travel with returns
        // through finally blocks (ECMA-334 2nd ed 18.3.8, Constructors,
        // and 12.3.3.12, Return statements).
        analyzer.out_parameters.insert(THIS.into(), ty);
        analyzer.constructor = Some(Box::new(ConstructorFlow {
            source,
            locations: BTreeMap::new(),
            unassigned_reads: BTreeMap::new(),
        }));
    }
    match initializer {
        Some(InitializerCall::Bound(call, span)) => {
            let before = analyzer.diagnostics.len();
            analyzer.revisiting_initializer = true;
            analyzer.expression(call, &mut assigned, *span);
            analyzer.revisiting_initializer = false;
            // The binder checked the initializer's arguments where it bound them, and reported each unassigned read of a
            // local declared in them, in a lambda among them, at the read. The constructor's own `out` parameters are this
            // analysis's alone: `this(v + 1)` or `this(ref v)` over an `out int v` reads it before the body can assign it.
            let added = analyzer.diagnostics.split_off(before);
            analyzer.diagnostics.extend(added.into_iter().filter(|diagnostic| match &diagnostic.kind {
                DiagnosticKind::UseOfUnassignedLocal { name } => out_parameters.iter().any(|(out, _)| out == name),
                _ => true,
            }));
        }
        Some(InitializerCall::InError) => assigned.extend(out_parameters.iter().map(|(out, _)| out.clone())),
        None => {}
    }
    analyzer.function_body(body, assigned);
    if let Some(constructor) = analyzer.constructor {
        for (path, span) in constructor.unassigned_reads {
            let kind = match path.rsplit_once(MEMBER) {
                Some((_, field)) if let Some(name) = backing_property_name(field) => {
                    DiagnosticKind::UnassignedThisProperty { name: name.into() }
                }
                Some((_, name)) => DiagnosticKind::UnassignedThisField { name: name.into() },
                None => DiagnosticKind::UnassignedThis,
            };
            analyzer.diagnostics.push(Diagnostic::new(kind, span));
        }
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

/// Walk the initializer arguments in source order, separately from the body.
/// Each callback inherits the assignment state at its creation point
/// (ECMA-334 4th ed 12.3.3.27, Anonymous method expressions).
pub(crate) fn check_initializer_arguments(
    arguments: &[BoundExpr],
    span: Span,
    parameters: &[Box<str>],
    outputs: &[Box<str>],
    model: &Model,
    functions: &[crate::local_function::BoundLocalFunction],
) -> Vec<Diagnostic> {
    let summaries = local_function_summaries(functions, model);
    let mut analyzer = Analyzer::new(model, &summaries, &[]);
    let mut assigned = parameters.iter().filter(|p| !outputs.contains(p)).cloned().collect();
    analyzer.arguments(arguments, &mut assigned, span);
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
                // A local iterator returns its object before the body runs. Count that
                // exit with no writes, but still check the body's reads at each call
                // and delegate conversion (ECMA-334 7th ed 9.4.4.33, Rules for variables
                // in local functions, 15.14.5.1, General, and 15.14.6.1, General).
                writes: function.is_iterator.then(Assigned::new),
            });
            analyzer.function_body(&function.body, entry_assigned(function));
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

#[derive(PartialEq, Eq)]
enum TransferTarget {
    Continue,
    Return,
    AnonymousReturn(Span),
    ConstructorReturn(Span),
    Label(BoundLabel),
    SwitchSection(usize),
}

struct Transfer {
    target: TransferTarget,
    assigned: Assigned,
}

/// A sequence with one entry point. A label splits the sequence because a
/// jump can reach it with different assignments from ordinary execution
/// (ECMA-334 2nd ed 12.3.3.1, General rules for statements).
struct JumpSegment<'a> {
    statements: &'a [BoundStmt],
    falls_into_next: bool,
    entry: Option<Assigned>,
    end: Flow,
    diagnostics: Vec<Diagnostic>,
    transfers: Vec<Transfer>,
    breaks: Vec<Assigned>,
}

#[derive(Default)]
struct JumpRegion<'a> {
    segments: Vec<JumpSegment<'a>>,
    labels: BTreeMap<&'a BoundLabel, usize>,
    sections: Vec<usize>,
    pending: BTreeSet<usize>,
}

impl<'a> JumpRegion<'a> {
    fn add_list(&mut self, statements: &'a [BoundStmt], entry: Option<Assigned>) {
        let first = self.segments.len();
        let mut start = 0;
        for (index, stmt) in statements.iter().enumerate().skip(1) {
            if matches!(stmt.kind, BoundStmtKind::Labeled { .. }) {
                self.add_segment(&statements[start..index], true);
                start = index;
            }
        }
        self.add_segment(&statements[start..], false);
        if let Some(entry) = entry {
            self.join(first, entry);
        }
    }

    fn add_segment(&mut self, statements: &'a [BoundStmt], falls_into_next: bool) {
        let mut first = statements.first();
        while let Some(BoundStmt { kind: BoundStmtKind::Labeled { label, body }, .. }) = first {
            self.labels.insert(label, self.segments.len());
            first = Some(body);
        }
        self.segments.push(JumpSegment {
            statements,
            falls_into_next,
            entry: None,
            end: Flow::Exits,
            diagnostics: Vec::new(),
            transfers: Vec::new(),
            breaks: Vec::new(),
        });
    }

    fn join(&mut self, index: usize, incoming: Assigned) {
        let entry = &mut self.segments[index].entry;
        let merged = match entry {
            None => incoming,
            Some(previous) => {
                let common = meet(previous, &incoming);
                if *previous == common {
                    return;
                }
                common
            }
        };
        *entry = Some(merged);
        self.pending.insert(index);
    }

    fn destination(&self, target: &TransferTarget) -> Option<usize> {
        match target {
            TransferTarget::Label(label) => self.labels.get(label).copied(),
            TransferTarget::SwitchSection(index) => self.sections.get(*index).copied(),
            _ => None,
        }
    }
}

struct Analyzer<'a> {
    diagnostics: Vec<Diagnostic>,
    model: &'a Model,
    /// The local functions' summaries, consulted at each call and conversion.
    functions: &'a BTreeMap<crate::local_function::LocalFunctionId, FunctionSummary>,
    /// Set while summarizing a local function's body; see [`SummaryState`].
    summary: Option<SummaryState>,
    /// A return inside a lambda block exits the nearest lambda (C# 3.0 spec, 7.14.2,
    /// Anonymous function bodies). Only the enclosing function's own exits contribute to
    /// its output parameter checks and its summary of assignments.
    in_lambda_block: bool,
    /// A stack of break-target frames, one per enclosing `switch`/loop. A `break`
    /// records the definitely-assigned set at that point into the top frame; a `switch`
    /// then intersects its breaks (and fall-throughs) to know what is assigned after it.
    break_frames: Vec<Vec<Assigned>>,
    /// A transfer carries its assignments through each finally block it leaves
    /// (ECMA-334 2nd ed 12.3.3.14, Try-finally statements). The loop or function
    /// collects the transfers that reach it.
    transfers: Vec<Transfer>,
    /// The method's `out` parameters, with their types, each of which must be assigned before
    /// every normal exit (CS0177; ECMA-334 2nd ed 12.1.6, Output parameters).
    out_parameters: BTreeMap<Box<str>, TypeSymbol>,
    /// The `out` parameters found unassigned at some exit (a `return` or the reachable endpoint),
    /// accumulated across the walk and reported once each at the end.
    unassigned_out: BTreeSet<Box<str>>,
    constructor: Option<Box<ConstructorFlow>>,
    /// Preserve each return site while checking an anonymous method's outputs.
    anonymous_outputs: bool,
    /// The binder already checked anonymous methods in the original argument order.
    revisiting_initializer: bool,
    reassignments: Option<Box<reference_assignment::RefSiteCursor<'a>>>,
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
            in_lambda_block: false,
            break_frames: Vec::new(),
            transfers: Vec::new(),
            out_parameters: out_parameters.iter().cloned().collect(),
            unassigned_out: BTreeSet::new(),
            constructor: None,
            anonymous_outputs: false,
            revisiting_initializer: false,
            reassignments: None,
        }
    }

    /// An anonymous method's output parameters start unassigned
    /// (ECMA-334 4th ed 12.3.3.27, Anonymous method expressions).
    /// Use the current function's parameter list for both ordinary
    /// reads and the read in a compound assignment.
    fn unassigned_variable(&self, name: &str) -> DiagnosticKind {
        if self.anonymous_outputs && self.out_parameters.contains_key(name) {
            DiagnosticKind::UseOfUnassignedOutput { name: name.into() }
        } else {
            DiagnosticKind::UseOfUnassignedLocal { name: name.into() }
        }
    }

    /// Check a read of the variable at `path`. While summarizing a local
    /// function, record reads of captures for the caller to check.
    fn read(&mut self, path: &str, ty: &TypeSymbol, assigned: &Assigned, span: Span) {
        if self.is_assigned(path, ty, assigned) {
            return;
        }
        if root(path) == THIS && let Some(constructor) = &mut self.constructor {
            constructor.record_unassigned_read(path, span);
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
            None => self.unassigned_variable(path),
        };
        self.diagnostics.push(Diagnostic::new(kind, span));
    }

    /// An exit from the body being summarized, with `assigned` definitely assigned there.
    fn record_summary_exit(&mut self, assigned: &Assigned) {
        if let Some(state) = &mut self.summary {
            let here = meet(assigned, &state.captures);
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

    /// Ignore a fixed-size buffer even when its containing struct is itself
    /// a field (C# 3.0 spec, 18.7.3, Definite assignment checking).
    fn tracks_assignment(&self, field: &crate::symbols::FieldSymbol) -> bool {
        !field.is_static && field.constant.is_none() && self.model.fixed_buffer(&field.ty).is_none()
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
    fn instance_variables(&self, path: &str, ty: &TypeSymbol) -> Option<Vec<(Box<str>, TypeSymbol)>> {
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
        // An extern or abstract event has no delegate field (ECMA-334
        // 2nd ed 17.7.1, Field-like events). Check the declaring struct
        // at each level of a constructor's field path.
        let events = &self.model.struct_events_without_fields;
        let excluded = if !events.is_empty() && root(path) == THIS {
            events.get(&crate::declaration::qualified_type_name(&info.namespace, &info.name))
        } else {
            None
        };
        Some(
            info.fields
                .iter()
                .filter(|field| self.tracks_assignment(field))
                .filter(|field| !excluded.is_some_and(|names| names.contains(&field.name)))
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
            .filter(|field| self.tracks_assignment(field))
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
        let Some(fields) = self.instance_variables(path, ty) else {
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
            BoundExprKind::This if self.constructor.is_some() => Some(String::from(THIS)),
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
                if self.check_switch_address(operand, assigned, span) { continue; }
                self.constructor_place(operand, span);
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
            .filter(|(parameter, ty)| parameter.as_ref() != THIS && !self.is_assigned(parameter, ty, assigned))
            .map(|(parameter, _)| parameter.clone())
            .collect();
        self.unassigned_out.extend(unassigned);
    }

    /// A nested body inherits the assignment state of its outer variables (C# 3.0 spec,
    /// 5.3.3.29, Anonymous functions). On an impossible path, name the assigned captures so
    /// the body still checks its own locals. A call to a captured local function also reads
    /// the variables in its summary (ECMA-334 7th ed 9.4.4.33, Rules for variables in local
    /// functions).
    fn nested_function_entry(
        &self,
        assigned: &Assigned,
        captures: &[crate::bound::Capture],
        captured_functions: &[crate::local_function::LocalFunctionId],
    ) -> Assigned {
        if !assigned.contains(ALL_VARIABLES) {
            return assigned.clone();
        }
        let mut entry: Assigned = captures.iter().map(|capture| capture.name.clone()).collect();
        for summary in captured_functions.iter().filter_map(|id| self.functions.get(id)) {
            entry.extend(summary.reads.keys().cloned());
        }
        entry
    }

    /// Each normal exit must supply every instance field (ECMA-334 2nd ed
    /// 18.3.8, Constructors). The name marks an exit through the closing brace.
    fn record_unassigned_fields(&mut self, assigned: &Assigned, site: Option<Span>) {
        let Some(constructor) = &self.constructor else { return };
        let ty = &self.out_parameters[THIS];
        let span = site.unwrap_or(constructor.source.name_span);
        if covered(THIS, assigned) {
            return;
        }
        for (name, field_ty) in self.instance_variables(THIS, ty).unwrap_or_default() {
            let path = alloc::format!("{THIS}{MEMBER}{name}");
            if !self.is_assigned(&path, &field_ty, assigned) {
                let kind = if let Some(property) = backing_property_name(&name) {
                    DiagnosticKind::ConstructorPropertyNotAssigned {
                        property: alloc::format!("{ty}.{property}").into(),
                    }
                } else {
                    DiagnosticKind::ConstructorFieldNotAssigned {
                        field: alloc::format!("{ty}.{name}").into(),
                    }
                };
                self.diagnostics.push(Diagnostic::new(kind, span));
            }
        }
    }

    /// Attach the source location to a direct return before an enclosing
    /// finally can add assignments to it or cancel it. A label or a statement
    /// with a single embedded body can lead directly to the return.
    fn statement_with_site(&mut self, mut stmt: &BoundStmt, assigned: Assigned) -> Flow {
        let first = self.transfers.len();
        let result = self.statement(stmt, assigned);
        if self.constructor.is_some()
            && let Some(transfer) = self.transfers.get_mut(first)
            && transfer.target == TransferTarget::Return
        {
            loop {
                stmt = match &stmt.kind {
                    BoundStmtKind::Return(_) => {
                        transfer.target = TransferTarget::ConstructorReturn(stmt.span);
                        break;
                    }
                    BoundStmtKind::Lock { body, .. }
                    | BoundStmtKind::Fixed { body, .. }
                    | BoundStmtKind::Using { body, .. }
                    // A lowered lock or using statement guards the embedded
                    // statement with a generated finally block.
                    | BoundStmtKind::Try { body, .. }
                    | BoundStmtKind::Labeled { body, .. }
                    | BoundStmtKind::Checked(body)
                    | BoundStmtKind::Unchecked(body) => body,
                    _ => break,
                };
            }
        }
        result
    }

    /// Checks outputs and captured variables on every normal exit from the function.
    /// A return can acquire assignments in an enclosing finally block
    /// (ECMA-334 2nd ed 12.3.3.12, Return statements).
    fn function_body(&mut self, body: &BoundStmt, assigned: Assigned) {
        let fallthrough = match self.statement_with_site(body, assigned) {
            Flow::Reaches(end) => Some((end, None)),
            Flow::Exits => None,
        };
        let returns = core::mem::take(&mut self.transfers).into_iter()
            .filter_map(|transfer| match transfer.target {
                TransferTarget::Return => Some((transfer.assigned, None)),
                TransferTarget::ConstructorReturn(span) => Some((transfer.assigned, Some(span))),
                _ => None,
            });
        for (state, site) in returns.chain(fallthrough) {
            self.record_unassigned_fields(&state, site);
            self.record_unassigned_out(&state);
            self.record_summary_exit(&state);
        }
        self.finish_switch_references();
    }

    /// An output parameter is itself an error in an iterator block
    /// (ECMA-334 4th ed 26.1, Iterator blocks). Check its assignment at
    /// each suspension before any cleanup runs. A yield break leaves
    /// through the enclosing finally blocks, just like a return
    /// (ECMA-334 4th ed 15.14, The yield statement).
    fn yield_statement(
        &mut self,
        value: Option<&BoundExpr>,
        operand: Span,
        span: Span,
        mut assigned: Assigned,
    ) -> Flow {
        let Some(value) = value else {
            if !self.out_parameters.is_empty() {
                self.transfers.push(Transfer { target: TransferTarget::Return, assigned });
            }
            return Flow::Exits;
        };
        self.expression(value, &mut assigned, operand);
        for (parameter, ty) in &self.out_parameters {
            if !self.is_assigned(parameter, ty, &assigned) {
                self.diagnostics.push(Diagnostic::new(
                    DiagnosticKind::OutParameterNotAssigned { parameter: parameter.clone() },
                    span,
                ));
            }
        }
        Flow::Reaches(assigned)
    }

    fn statement(&mut self, stmt: &BoundStmt, assigned: Assigned) -> Flow {
        let stmt = statement_for_flow(stmt);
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
                    let mut start = self.nested_function_entry(
                        &assigned, &function.captures, &function.captured_functions,
                    );
                    start.extend(function.captures.iter().map(|capture| capture.name.clone()));
                    start.extend(entry_assigned(function));
                    inner.analyze_local_outputs(self, &function.body, start);
                    let unassigned: Vec<Box<str>> = inner.unassigned_out.iter().cloned().collect();
                    for parameter in unassigned {
                        inner.diagnostics.push(Diagnostic::new(
                            DiagnosticKind::OutParameterNotAssigned { parameter },
                            function.name_span,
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
            BoundStmtKind::Yield(value, operand) => {
                self.yield_statement(value.as_ref(), *operand, span, assigned)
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
                let value = constant_condition(condition, Some(self.model));
                let on_true = state.when_true.unwrap_or_else(|| entry.clone());
                let then_flow = self.branch(then_branch, on_true, value != Some(false));
                let on_false = state.when_false.unwrap_or(entry);
                let else_flow = match else_branch {
                    Some(branch) => self.branch(branch, on_false, value != Some(true)),
                    None => Flow::Reaches(on_false),
                };
                // A jump in the only reachable branch leaves no path to the end of the
                // if statement (ECMA-334 2nd ed 15.7.1, The if statement). At a reachable
                // endpoint the assignment states still come from the condition.
                match value {
                    Some(true) if matches!(then_flow, Flow::Exits) || is_const_true(condition) => then_flow,
                    Some(false) if matches!(else_flow, Flow::Exits) || is_const_false(condition) => else_flow,
                    _ => merge(then_flow, else_flow),
                }
            }
            BoundStmtKind::While { condition, body } => {
                let entry = assigned.clone();
                let state = self.condition(condition, assigned, span);
                let on_false = state.when_false.clone().unwrap_or_else(|| entry.clone());
                let value = constant_condition(condition, Some(self.model));
                let (_, breaks) =
                    self.statement_in_loop(body, state.on_true(&entry), value != Some(false));
                if value == Some(true) {
                    Self::after_endless_loop(breaks)
                } else {
                    Self::after_loop(on_false, breaks)
                }
            }
            BoundStmtKind::DoWhile { body, condition } => {
                let (flow, breaks) = self.statement_in_loop(body, assigned, true);
                match flow {
                    Flow::Exits => Self::after_endless_loop(breaks),
                    Flow::Reaches(assigned) => {
                        let entry = assigned.clone();
                        let state = self.condition(condition, assigned, span);
                        if constant_condition(condition, Some(self.model)) == Some(true) {
                            Self::after_endless_loop(breaks)
                        } else {
                            // The body has run once before the condition, and a break inside it
                            // also lands after the loop.
                            Self::after_loop(state.on_false(&entry), breaks)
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
                Self::enter_local_scope(&mut assigned, initializer.iter());
                for init in initializer {
                    match self.statement(init, assigned) {
                        Flow::Reaches(set) => assigned = set,
                        Flow::Exits => return Flow::Exits,
                    }
                }
                let entry = assigned.clone();
                let (value, state) = match condition {
                    Some(condition) => (
                        constant_condition(condition, Some(self.model)),
                        self.condition(condition, assigned, span),
                    ),
                    None => (Some(true), BoolState::same(assigned)),
                };
                let on_false = state.when_false.clone().unwrap_or_else(|| entry.clone());
                let reachable = value != Some(false);
                let (next, breaks) = self.statement_in_loop(body, state.on_true(&entry), reachable);
                let mut iterator_set = match next {
                    Flow::Reaches(set) if reachable => set,
                    _ => Assigned::from([ALL_VARIABLES.into()]),
                };
                for iterator in iterators {
                    match self.statement(iterator, iterator_set) {
                        Flow::Reaches(set) => iterator_set = set,
                        Flow::Exits => break,
                    }
                }
                if value == Some(true) {
                    Self::after_endless_loop(breaks)
                } else {
                    Self::after_loop(on_false, breaks)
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
                let (_, _breaks) = self.statement_in_loop(body, body_set, true);
                Flow::Reaches(assigned)
            }
            BoundStmtKind::Return(value) => {
                let mut assigned = assigned;
                if let Some(value) = value {
                    self.expression(value, &mut assigned, span);
                }
                if !self.in_lambda_block && (!self.out_parameters.is_empty() || self.summary.is_some()) {
                    let target = if self.anonymous_outputs {
                        TransferTarget::AnonymousReturn(span)
                    } else {
                        TransferTarget::Return
                    };
                    self.transfers.push(Transfer { target, assigned });
                }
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
            BoundStmtKind::Continue => {
                self.transfers.push(Transfer { target: TransferTarget::Continue, assigned });
                Flow::Exits
            }
            BoundStmtKind::Goto(label) => {
                self.transfers.push(Transfer {
                    target: TransferTarget::Label(label.clone()),
                    assigned,
                });
                Flow::Exits
            }
            BoundStmtKind::GotoSwitch(section) => {
                self.transfers.push(Transfer {
                    target: TransferTarget::SwitchSection(*section),
                    assigned,
                });
                Flow::Exits
            }
            BoundStmtKind::Switch {
                expression,
                sections,
                subject: Some(subject),
            } => self.pattern_switch_statement(expression, subject, sections, assigned, span),
            BoundStmtKind::Switch {
                expression,
                sections,
                subject: None,
            } => {
                let mut assigned = assigned;
                self.expression(expression, &mut assigned, span);
                Self::enter_local_scope(&mut assigned, sections.iter().flat_map(|s| &s.statements));
                let has_default = sections
                    .iter()
                    .any(|section| section.labels.contains(&BoundSwitchLabel::Default));
                let selected = constant_value(expression, self.model)
                    .map(|value| selected_switch_section(&value, sections));
                let entries = (0..sections.len()).map(|index| {
                    selected.is_none_or(|section| section == Some(index)).then(|| assigned.clone())
                }).collect();
                let can_skip = selected.map_or(!has_default, |section| section.is_none());
                self.switch_sections(sections, entries, can_skip.then_some(assigned))
            }
            BoundStmtKind::Try {
                body,
                catches,
                finally,
            } => {
                let first_transfer = self.transfers.len();
                let first_break = self.break_frames.last().map_or(0, Vec::len);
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
                if let Some(finally) = finally {
                    // A transfer out of the try carries the assignments made by its finally
                    // block (ECMA-334 2nd ed 12.3.3.14, Try-finally statements).
                    let Flow::Reaches(after_finally) = self.statement(finally, assigned) else {
                        self.transfers.truncate(first_transfer);
                        if let Some(breaks) = self.break_frames.last_mut() {
                            breaks.truncate(first_break);
                        }
                        return Flow::Exits;
                    };
                    for transfer in &mut self.transfers[first_transfer..] {
                        transfer.assigned.extend(after_finally.iter().cloned());
                    }
                    if let Some(breaks) = self.break_frames.last_mut() {
                        for set in &mut breaks[first_break..] {
                            set.extend(after_finally.iter().cloned());
                        }
                    }
                    if let Flow::Reaches(set) = &mut end {
                        set.extend(after_finally);
                    }
                }
                end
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

    /// Returns the assignments at the end of the loop body and at each break out of the loop.
    /// Both ordinary completion and a continue reach the end of the body
    /// (ECMA-334 2nd ed 15.9.2, The continue statement).
    fn statement_in_loop(
        &mut self,
        body: &BoundStmt,
        assigned: Assigned,
        reachable: bool,
    ) -> (Flow, Vec<Assigned>) {
        self.break_frames.push(Vec::new());
        let first_transfer = self.transfers.len();
        let mut next = self.branch(body, assigned, reachable);
        let continues = self.transfers.extract_if(first_transfer.., |t| t.target == TransferTarget::Continue);
        for transfer in continues {
            next = merge(next, Flow::Reaches(transfer.assigned));
        }
        (next, self.break_frames.pop().unwrap_or_default())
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

    /// Where control lands after a loop that its condition can end. The end point is reached
    /// from the condition's false outcome and from every break, so a variable is assigned there
    /// only when all of them assign it (ECMA-334 2nd ed 12.3.3.1, General rules for statements).
    /// A break can leave unassigned a variable that the false outcome assigns, as in
    /// `while (c || (v = 1) == 1) { break; }`. From C# 5, the false outcome of a constant true
    /// condition never happens and counts every variable as assigned, so the breaks decide.
    fn after_loop(on_false: Assigned, breaks: Vec<Assigned>) -> Flow {
        let mut after = Flow::Reaches(on_false);
        for set in breaks {
            after = merge(after, Flow::Reaches(set));
        }
        after
    }

    fn block(&mut self, statements: &[BoundStmt], mut assigned: Assigned) -> Flow {
        Self::enter_local_scope(&mut assigned, statements.iter());
        if statements.iter().any(|s| matches!(s.kind, BoundStmtKind::Labeled { .. })) {
            let mut region = JumpRegion::default();
            region.add_list(statements, Some(assigned));
            self.jump_region(region)
        } else {
            self.sequence(statements, assigned)
        }
    }

    fn switch_sections(
        &mut self,
        sections: &[BoundSwitchSection],
        entries: Vec<Option<Assigned>>,
        skipped: Option<Assigned>,
    ) -> Flow {
        self.break_frames.push(Vec::new());
        let has_targets = sections.iter().any(|section| {
            section.has_incoming_jump || section.statements.iter().any(|stmt| {
                matches!(stmt.kind, BoundStmtKind::Labeled { .. })
            })
        });
        let mut after = if has_targets {
            let mut region = JumpRegion::default();
            for (section, entry) in sections.iter().zip(entries) {
                region.sections.push(region.segments.len());
                region.add_list(&section.statements, entry);
            }
            self.jump_region(region)
        } else {
            let mut end = Flow::Exits;
            for (section, entry) in sections.iter().zip(entries) {
                if let Some(assigned) = entry {
                    end = merge(end, self.sequence(&section.statements, assigned));
                } else {
                    self.unreachable_section(&section.statements);
                }
            }
            end
        };
        for set in self.break_frames.pop().unwrap_or_default().into_iter().chain(skipped) {
            after = merge(after, Flow::Reaches(set));
        }
        after
    }

    /// Every variable counts as assigned in an unreachable statement
    /// (ECMA-334 2nd ed 12.3.3.1, General rules for statements). Check
    /// nested functions from their own entry and discard outward jumps.
    fn unreachable_section(&mut self, statements: &[BoundStmt]) {
        for statement in statements {
            self.branch(statement, Assigned::from([ALL_VARIABLES.into()]), false);
        }
    }

    /// A backward jump can weaken the assignments at a label already visited.
    /// Check that sequence again and keep the diagnostics and outward transfers
    /// for its final entry state (ECMA-334 2nd ed 12.3.3.1, General rules for statements).
    fn jump_region(&mut self, mut region: JumpRegion<'_>) -> Flow {
        while let Some(index) = region.pending.pop_first() {
            let segment = &region.segments[index];
            let entry = segment.entry.clone().expect("a queued sequence has an incoming path");
            let first_diagnostic = self.diagnostics.len();
            let first_transfer = self.transfers.len();
            let first_break = self.break_frames.last().map_or(0, Vec::len);
            let end = self.sequence(segment.statements, entry);
            let segment = &mut region.segments[index];
            segment.diagnostics = self.diagnostics.split_off(first_diagnostic);
            if let Some(breaks) = self.break_frames.last_mut() {
                segment.breaks = breaks.split_off(first_break);
            }
            segment.transfers.clear();
            if segment.falls_into_next {
                if let Flow::Reaches(set) = end {
                    region.join(index + 1, set);
                }
            } else {
                segment.end = end;
            }
            for transfer in self.transfers.drain(first_transfer..) {
                if let Some(target) = region.destination(&transfer.target) {
                    region.join(target, transfer.assigned);
                } else {
                    region.segments[index].transfers.push(transfer);
                }
            }
        }
        let mut end = Flow::Exits;
        for segment in region.segments {
            // Wait until all jumps have supplied their entry states.
            if !region.sections.is_empty() && segment.entry.is_none() {
                self.unreachable_section(segment.statements);
            }
            self.diagnostics.extend(segment.diagnostics);
            self.transfers.extend(segment.transfers);
            if let Some(breaks) = self.break_frames.last_mut() {
                breaks.extend(segment.breaks);
            }
            end = merge(end, segment.end);
        }
        end
    }

    /// A new local can have the same name as a variable in a sibling scope
    /// (ECMA-334 2nd ed 10.7, Scopes). Clear assignments to that name on entry
    /// to the scope. A jump within the scope still refers to the same variable.
    fn enter_local_scope<'s>(assigned: &mut Assigned, statements: impl Iterator<Item = &'s BoundStmt>) {
        if assigned.is_empty() {
            return;
        }
        let mut locals = BTreeSet::<&str>::new();
        for mut stmt in statements {
            while let BoundStmtKind::Labeled { body, .. } = &stmt.kind {
                stmt = body;
            }
            if let BoundStmtKind::Local { declarators, .. } = &stmt.kind {
                locals.extend(declarators.iter().map(|d| d.name.as_ref()));
            }
        }
        if !locals.is_empty() {
            assigned.retain(|path| !locals.contains(root(path)));
        }
    }

    /// Check the branch for diagnostics. Only a reachable branch can send a
    /// jump to another statement (ECMA-334 2nd ed 15.1, End points and reachability).
    fn branch(&mut self, stmt: &BoundStmt, assigned: Assigned, reachable: bool) -> Flow {
        if reachable {
            return self.statement_with_site(stmt, assigned);
        }
        let mut assigned = assigned;
        if self.constructor.is_some() {
            // The instance is definitely assigned in an unreachable statement
            // (ECMA-334 2nd ed 12.3.3.1, General rules for statements).
            assigned.insert(THIS.into());
        }
        let first_transfer = self.transfers.len();
        let first_break = self.break_frames.last().map_or(0, Vec::len);
        let end = self.statement(stmt, assigned);
        self.transfers.truncate(first_transfer);
        if let Some(breaks) = self.break_frames.last_mut() {
            breaks.truncate(first_break);
        }
        end
    }

    fn sequence(&mut self, statements: &[BoundStmt], assigned: Assigned) -> Flow {
        let mut assigned = assigned;
        for statement in statements {
            match self.statement_with_site(statement, assigned) {
                Flow::Reaches(set) => assigned = set,
                Flow::Exits => return Flow::Exits,
            }
        }
        Flow::Reaches(assigned)
    }

    fn pattern_condition(
        &mut self,
        test: &crate::bound::PatternTest,
        assigned: Assigned,
        span: Span,
    ) -> BoolState {
        let (assigned, input) = self.pattern_input_state(test, assigned, span);
        // A `var` pattern always matches, but through C# 7.3 its variable is definitely
        // assigned only on the true path (ECMA-334 7th ed 11.2.4, Var pattern, and
        // 9.4.4.34, is-pattern expressions). Keep assignments from evaluating the input
        // on both paths. From C# 8, rule out the false path for a certain match as
        // .NET's compilers do (C# 8.0 proposal, Recursive Pattern Matching, Var
        // Pattern).
        if self.model.language_version < LanguageVersion::CSharp8 && test.known_result == Some(true) {
            return BoolState {
                when_true: self.condition(&test.predicate, assigned.clone(), span).when_true,
                when_false: Some(assigned),
            };
        }
        // A Boolean input carries separate assignments for true and
        // false. Matching false exchanges the two outcomes (ECMA-334
        // 7th ed 9.4.4.34, is-pattern expressions, and 11.2.3, Constant
        // pattern). For other inputs the comparison itself grants no
        // assignments in C# 7 through 7.3.
        let mut state = match &test.predicate.kind {
            BoundExprKind::Binary {
                operator: BinaryOperator::Equal, left, right, ..
            } if left.ty == TypeSymbol::Special(crate::special::SpecialType::Boolean)
                && let Some(Literal::Boolean(value)) = constant_value(right, self.model) =>
            {
                let mut state = self.condition(left, assigned, span);
                if !value {
                    core::mem::swap(&mut state.when_true, &mut state.when_false);
                }
                state
            }
            _ if self.model.language_version < LanguageVersion::CSharp8
                && constant_condition(&test.predicate, Some(self.model)).is_some() =>
            {
                BoolState::same(assigned)
            }
            _ if !test.effects.is_empty() => {
                self.saved_pattern_condition(&test.predicate, assigned, span)
            }
            _ => self.condition(&test.predicate, assigned, span),
        };
        if let Some(input) = input {
            // Each path has the assignments from evaluating the input
            // as well as those from matching the pattern.
            let include = |path: Option<Assigned>, saved: Option<Assigned>| {
                path.zip(saved).map(|(mut path, saved)| {
                    path.extend(saved);
                    path
                })
            };
            state.when_true = include(state.when_true, input.when_true);
            state.when_false = include(state.when_false, input.when_false);
        }
        // A read on the impossible side is safe. The empty path covers
        // every variable, so that side cannot weaken a later intersection.
        if let Some(value) = test.known_result {
            let opposite = if value { &mut state.when_false } else { &mut state.when_true };
            *opposite = Some(Assigned::from([ALL_VARIABLES.into()]));
        }
        state
    }

    /// An assignment in the input survives either outcome. A variable declared in an
    /// `and` pattern requires the whole pattern to match (C# 9.0 proposal,
    /// Pattern-matching changes for C# 9.0, Variable definitions and definite
    /// assignment). For leading negations after `is`, allow a declaration as .NET's
    /// compilers do and reverse the assignment paths for each `not`.
    fn saved_pattern_condition(
        &mut self,
        mut predicate: &BoundExpr,
        assigned: Assigned,
        span: Span,
    ) -> BoolState {
        let mut negated = false;
        while let BoundExprKind::Unary {
            operator: UnaryOperator::Not,
            operand,
            ..
        } = &predicate.kind
        {
            negated = !negated;
            predicate = operand;
        }
        let mut state = if matches!(
            predicate.kind,
            BoundExprKind::Binary {
                operator: BinaryOperator::LogicalAnd,
                ..
            }
        ) {
            BoolState {
                when_true: self.condition(predicate, assigned.clone(), span).when_true,
                when_false: Some(assigned),
            }
        } else {
            self.condition(predicate, assigned, span)
        };
        if negated {
            core::mem::swap(&mut state.when_true, &mut state.when_false);
        }
        state
    }

    /// A guard starts on a successful test. Only its true outcome enters
    /// the body. A different label starts again after the governing input
    /// (ECMA-334 7th ed 9.4.4.7, Switch statements, and C# 8.0 proposal,
    /// Recursive Pattern Matching, Switch Expression).
    fn guarded_pattern_entry(
        &mut self,
        test: Option<&BoundExpr>,
        guard: Option<&BoundExpr>,
        mut entry: Option<Assigned>,
        span: Span,
    ) -> Option<Assigned> {
        for condition in [test, guard].into_iter().flatten() {
            if let Some(state) = entry {
                entry = self.condition(condition, state, span).when_true;
            } else {
                // An unreachable guard can still contain a lambda with
                // its own locals (ECMA-334 7th ed 9.4.4.7, Switch statements,
                // and 9.4.4.31, Anonymous functions).
                self.condition(condition, Assigned::from([ALL_VARIABLES.into()]), span);
            }
        }
        entry
    }

    /// Checks reads in a condition and returns the assignment state for each outcome.
    /// In `a && b`, the right operand starts with the assignments that hold when `a` is true.
    /// In `a || b`, it starts with those that hold when `a` is false
    /// (ECMA-334 2nd ed 12.3.3.23, && expressions, and 12.3.3.24, || expressions).
    fn condition(&mut self, expr: &BoundExpr, assigned: Assigned, span: Span) -> BoolState {
        match &expr.kind {
            BoundExprKind::PatternTest(test) => self.pattern_condition(test, assigned, span),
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
            // Negation exchanges the two outcomes (ECMA-334 2nd ed 12.3.3.25, ! expressions).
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
            // Each operand starts with the assignment state for its outcome of the condition
            // (ECMA-334 2nd ed 12.3.3.26, ?: expressions).
            BoundExprKind::Conditional {
                condition,
                when_true,
                when_false,
            } => {
                let outer = self.condition(condition, assigned, span);
                let entry = outer.when_true.clone().or(outer.when_false.clone());
                let entry = entry.unwrap_or_default();
                let on_true = outer.when_true.unwrap_or_else(|| entry.clone());
                let on_false = outer.when_false.unwrap_or(entry);
                let if_true = self.operand(when_true, on_true, span);
                let if_false = self.operand(when_false, on_false, span);
                let value = constant_value(condition, self.model);
                let true_exits = value != Some(Literal::Boolean(false)) && !never_completes(when_true);
                let false_exits = value != Some(Literal::Boolean(true)) && !never_completes(when_false);
                let state = match (true_exits, false_exits) {
                    (true, false) => if_true,
                    (false, true) => if_false,
                    (true, true) => BoolState {
                        when_true: both(if_true.when_true, if_false.when_true),
                        when_false: both(if_true.when_false, if_false.when_false),
                    },
                    (false, false) => BoolState { when_true: None, when_false: None },
                };
                // Through C# 7.3, when the condition is not a constant, a variable is either
                // definitely assigned after the `?:` or not, whatever its result: the rule gives no
                // separate state for a true or a false result (ECMA-334 2nd ed 12.3.3.26, ?:
                // expressions). From C# 8 the two states pass through the `?:`.
                let settled = value.is_none() && self.model.language_version < LanguageVersion::CSharp8;
                match state {
                    BoolState { when_true: None, when_false: None } => state,
                    state if settled => BoolState::same(state.meet()),
                    state => state,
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
                // A Boolean constant preserves the entry state for its value. Every variable
                // counts as assigned for the opposite value (ECMA-334 5th ed 10.4.4.21,
                // General rules for constant expressions).
                if self.model.language_version >= LanguageVersion::CSharp5
                    && let Some(Literal::Boolean(value)) = constant_value(expr, self.model)
                {
                    let entry = Some(assigned);
                    let opposite = Some(Assigned::from([ALL_VARIABLES.into()]));
                    return if value {
                        BoolState { when_true: entry, when_false: opposite }
                    } else {
                        BoolState { when_true: opposite, when_false: entry }
                    };
                }
                let mut assigned = assigned;
                self.expression(expr, &mut assigned, span);
                BoolState::same(assigned)
            }
        }
    }

    /// The state after an operand of a boolean `?:` that stands in a condition. Up to C# 7.3 that
    /// is the operand's state as a condition. From C# 8, a constant operand counts every variable
    /// as assigned on its opposite result only when it is a literal or a named constant. A constant
    /// that an operator computes, such as `1 > 2`, leaves both results with the state before it.
    /// An operand that is itself a `&&`, `||`, `!`, `?:` or declaration pattern is a condition,
    /// and its own operands follow the general rule.
    fn operand(&mut self, expr: &BoundExpr, assigned: Assigned, span: Span) -> BoolState {
        let span = self.choice_site(expr, span);
        let composite = matches!(
            &expr.kind,
            BoundExprKind::Binary {
                operator: BinaryOperator::LogicalAnd | BinaryOperator::LogicalOr,
                ..
            } | BoundExprKind::Unary { operator: UnaryOperator::Not, .. }
                | BoundExprKind::Conditional { .. }
                | BoundExprKind::TypeTest { declares: Some(_), .. }
                | BoundExprKind::PatternTest(_)
        );
        let named = matches!(
            &expr.kind,
            BoundExprKind::Literal(_) | BoundExprKind::FieldAccess { field: Some(_), .. }
        );
        if composite || named || self.model.language_version < LanguageVersion::CSharp8 {
            return self.condition(expr, assigned, span);
        }
        let mut assigned = assigned;
        self.expression(expr, &mut assigned, span);
        BoolState::same(assigned)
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

    /// Match the bound receiver to the next occurrence of its member or
    /// an explicit `this` in this statement. A write also occupies a source
    /// location. The bound tree stays in place during analysis, so a jump
    /// that revisits an expression can use its address to recover that site.
    fn constructor_receiver_span(
        &mut self,
        receiver: &BoundExpr,
        member: Option<&str>,
        span: Span,
    ) -> Span {
        let Some(constructor) = &mut self.constructor else { return span };
        let key = core::ptr::from_ref(receiver);
        if let Some(site) = constructor.locations.get(&key) {
            return *site;
        }
        let sites = &mut constructor.source.receivers;
        let Some((start, site)) = sites.range(span.start..span.end)
            .find(|(_, (site, name))| {
                site.end <= span.end && (name.is_none() || name.as_deref() == member)
            })
            .map(|(&start, (site, _))| (start, *site))
        else {
            return span;
        };
        sites.remove(&start);
        constructor.locations.insert(key, site);
        site
    }

    /// A path through nested struct fields uses the receiver written at
    /// the start of the path (ECMA-334 2nd ed 12.3, Definite assignment).
    fn constructor_place(&mut self, mut expr: &BoundExpr, span: Span) -> Span {
        if self.constructor.is_none() {
            return span;
        }
        let mut member = None;
        while let BoundExprKind::FieldAccess { receiver, name, .. } = &expr.kind {
            expr = receiver;
            // A write to a getter-only property binds as a field store.
            // Match it to the property name written at the store.
            member = Some(backing_property_name(name).unwrap_or(name));
        }
        if matches!(expr.kind, BoundExprKind::This) {
            return self.constructor_receiver_span(expr, member, span);
        }
        span
    }

    /// An instance call evaluates the receiver before the arguments
    /// (ECMA-334 2nd ed 14.4.3, Function member invocation). A bound
    /// static member can have a `This` placeholder that reads no value.
    /// Return true if the receiver needs CS0188. Once the call completes,
    /// treat that receiver as assigned to avoid secondary errors on this
    /// path. Its arguments still need to be checked before then.
    fn member_receiver(
        &mut self,
        receiver: &BoundExpr,
        name: Option<&str>,
        is_static: bool,
        assigned: &mut Assigned,
        span: Span,
    ) -> bool {
        if self.constructor.is_some() && matches!(receiver.kind, BoundExprKind::This) {
            let site = self.constructor_receiver_span(receiver, name, span);
            if !is_static && !self.is_assigned(THIS, &receiver.ty, assigned)
                && let Some(constructor) = &mut self.constructor
            {
                constructor.record_unassigned_read(THIS, site);
                return true;
            }
        } else {
            self.expression(receiver, assigned, span);
        }
        false
    }

    fn call_target(
        &mut self,
        callee: &BoundExpr,
        method: Option<&crate::bound::MethodReference>,
        assigned: &mut Assigned,
        span: Span,
    ) -> bool {
        if self.constructor.is_some()
            && let BoundExprKind::MethodGroup { receiver, name, .. } = &callee.kind
        {
            let is_static = method.is_some_and(|m| m.is_static);
            return self.member_receiver(receiver, Some(name), is_static, assigned, span);
        }
        self.expression(callee, assigned, span);
        false
    }

    fn property_receiver(
        &mut self,
        receiver: &BoundExpr,
        name: &str,
        declaring_type: &TypeSymbol,
        assigned: &mut Assigned,
        span: Span,
    ) -> bool {
        let is_static = self.constructor.is_some() && self.model.get_by_symbol(declaring_type)
            .is_some_and(|info| info.find_property(name).is_some_and(|p| p.is_static));
        self.member_receiver(receiver, Some(name), is_static, assigned, span)
    }

    /// Only an automatic property of the instance under construction
    /// can stand for one of its fields (ECMA-334 6th ed 9.4.4.25,
    /// Simple assignment expressions).
    fn constructor_property_path(&self, expr: &BoundExpr) -> Option<String> {
        self.constructor.as_ref()?;
        let BoundExprKind::PropertyAccess { receiver, name, declaring_type, .. } = &expr.kind else {
            return None;
        };
        if !matches!(receiver.kind, BoundExprKind::This) {
            return None;
        }
        let field = lamella_syntax::ast::auto_property_backing_field_name(None, name);
        let info = self.model.get_by_symbol(declaring_type)?;
        if info.find_field(&field)?.is_static {
            return None;
        }
        Some(alloc::format!("{THIS}{MEMBER}{field}"))
    }

    fn read_property(&mut self, expr: &BoundExpr, assigned: &mut Assigned, span: Span) {
        let BoundExprKind::PropertyAccess { receiver, name, declaring_type, .. } = &expr.kind else {
            return;
        };
        // The getter takes the struct by reference (C# 3.0 spec, 7.5.7,
        // This access). From C# 8 an automatic getter needs only its own
        // field. Report a missing field at the property read in either case.
        if let Some(path) = self.constructor_property_path(expr)
            && (self.model.language_version >= LanguageVersion::CSharp8
                || !self.is_assigned(&path, &expr.ty, assigned))
        {
            let site = self.constructor_receiver_span(receiver, Some(name), span);
            self.read(&path, &expr.ty, assigned, site);
        } else if self.property_receiver(receiver, name, declaring_type, assigned, span) {
            assigned.insert(THIS.into());
        }
    }

    /// Assignment analysis distinguishes discarded slots, but their diagnostics
    /// have the same name and location. Report that message only once.
    fn report_unassigned_lambda_outputs(
        &mut self,
        outputs: impl IntoIterator<Item = Box<str>>,
        span: Span,
    ) {
        let mut reported_underscore = false;
        for output in outputs {
            let name = crate::bound::lambda_parameter_name(&output);
            if name == "_" {
                if reported_underscore {
                    continue;
                }
                reported_underscore = true;
            }
            self.diagnostics.push(Diagnostic::new(
                DiagnosticKind::OutParameterNotAssigned { parameter: name.into() },
                span,
            ));
        }
    }

    /// The statement identifies the failing path. The binder supplies the
    /// first reference within it, excluding simple writes.
    fn position_callback_reads(&mut self, start: usize, captures: &[crate::bound::Capture]) {
        if self.diagnostics.len() == start || !captures.iter().any(|c| c.callback_reads.is_some()) {
            return;
        }
        for diagnostic in &mut self.diagnostics[start..] {
            if let DiagnosticKind::UseOfUnassignedLocal { name } = &diagnostic.kind
                && let Some(capture) = captures.iter().find(|c| c.name == *name)
                && let Some(reads) = &capture.callback_reads
                && let Some(&at) = reads.iter().find(|at| {
                    diagnostic.span.start <= at.start && at.end <= diagnostic.span.end
                })
            {
                diagnostic.span = at;
            }
        }
    }

    fn expression(&mut self, expr: &BoundExpr, assigned: &mut Assigned, span: Span) {
        match &expr.kind {
            BoundExprKind::PatternTest(test) => {
                *assigned = self.pattern_condition(test, assigned.clone(), span).meet();
            }
            BoundExprKind::OmittedCall(OmittedCall::Direct(Some(call))) => {
                self.expression(call, assigned, span);
            }
            BoundExprKind::OmittedCall(_) => {}
            BoundExprKind::Local(_) | BoundExprKind::FieldAccess { .. } if self.read_switch_reference(expr, assigned, span) => {}
            BoundExprKind::Local(name) => self.read(name, &expr.ty, assigned, span),
            BoundExprKind::Lambda {
                captures,
                captured_functions,
                parameters,
                parameter_modes,
                anonymous_output_site,
                body,
                ..
            } => {
                // Creating the delegate leaves the outer assignment state
                // unchanged (ECMA-334 4th ed 12.3.3.27, Anonymous method
                // expressions). Only the call's own effects remain to check.
                if self.revisiting_initializer && anonymous_output_site.is_some() {
                    return;
                }
                let first_diagnostic = self.diagnostics.len();
                // Creating a delegate does not read its captures. Check the
                // body with a copy of the assignment state so its writes
                // affect only later reads in that body (ECMA-334 4th ed
                // 12.3.3.27, Anonymous method expressions, and C# 3.0 spec,
                // 5.3.3.29, Anonymous functions).
                let mut inner = self.nested_function_entry(assigned, captures, captured_functions);
                // An `out` parameter starts unassigned, and the body must assign it before control
                // leaves it normally (CS0177; the C# 3.0 specification's 5.1.6, Output
                // parameters, and 5.3.3.29, Anonymous functions).
                let outputs: Vec<(Box<str>, TypeSymbol)> = parameters
                    .iter()
                    .zip(parameter_modes)
                    .filter(|(_, mode)| **mode == crate::symbols::ParameterMode::Out)
                    .map(|((name, ty), _)| (name.clone(), ty.clone()))
                    .collect();
                for (name, _) in parameters {
                    if outputs.iter().any(|(output, _)| output == name) {
                        inner.remove(name);
                    } else {
                        inner.insert(name.clone());
                    }
                }
                let enclosing_anonymous = core::mem::replace(
                    &mut self.anonymous_outputs, anonymous_output_site.is_some() && !outputs.is_empty(),
                );
                match &**body {
                    crate::statement::BoundLambdaBody::Expression(expression) => {
                        self.flow_lambda_expression(expression, &outputs, &mut inner, span);
                        let unassigned: Vec<_> = outputs
                            .into_iter()
                            .filter(|(output, ty)| !self.is_assigned(output, ty, &inner))
                            .map(|(output, _)| output)
                            .collect();
                        self.report_unassigned_lambda_outputs(unassigned, span);
                    }
                    crate::statement::BoundLambdaBody::Block(block) if outputs.is_empty() => {
                        let enclosing_lambda = core::mem::replace(&mut self.in_lambda_block, true);
                        self.statement(block, inner);
                        self.in_lambda_block = enclosing_lambda;
                    }
                    crate::statement::BoundLambdaBody::Block(block) => {
                        let enclosing_outputs =
                            core::mem::replace(&mut self.out_parameters, outputs.iter().cloned().collect());
                        let enclosing_unassigned = core::mem::take(&mut self.unassigned_out);
                        let enclosing_transfers = core::mem::take(&mut self.transfers);
                        let enclosing_lambda = core::mem::replace(&mut self.in_lambda_block, false);
                        let fallthrough = match self.statement(block, inner) {
                            Flow::Reaches(end) => Some(end),
                            Flow::Exits => None,
                        };
                        // Check each normal exit of an anonymous method after
                        // any enclosing finally has run (ECMA-334 4th ed
                        // 12.3.3.27, Anonymous method expressions, and ECMA-334
                        // 2nd ed 12.3.3.14, Try-finally statements).
                        for transfer in core::mem::take(&mut self.transfers) {
                            match transfer.target {
                                TransferTarget::AnonymousReturn(site) => {
                                    self.record_unassigned_out(&transfer.assigned);
                                    let missing = core::mem::take(&mut self.unassigned_out);
                                    self.report_unassigned_lambda_outputs(missing, site);
                                }
                                TransferTarget::Return => self.record_unassigned_out(&transfer.assigned),
                                _ => {}
                            }
                        }
                        if let Some(end) = fallthrough {
                            self.record_unassigned_out(&end);
                        }
                        let unassigned = core::mem::replace(&mut self.unassigned_out, enclosing_unassigned);
                        let site = anonymous_output_site.unwrap_or(block.span);
                        self.report_unassigned_lambda_outputs(unassigned, site);
                        self.out_parameters = enclosing_outputs;
                        self.transfers = enclosing_transfers;
                        self.in_lambda_block = enclosing_lambda;
                    }
                }
                self.anonymous_outputs = enclosing_anonymous;
                self.position_callback_reads(first_diagnostic, captures);
            }
            // A cached delegate has a separate method for the body.
            BoundExprKind::CachedDelegate { .. } => {}
            BoundExprKind::This if self.constructor.is_some() => {
                let site = self.constructor_receiver_span(expr, None, span);
                self.read(THIS, &expr.ty, assigned, site);
            }
            BoundExprKind::Literal(_)
            | BoundExprKind::This
            | BoundExprKind::Base
            | BoundExprKind::BaseOf(_)
            | BoundExprKind::Initialize { .. }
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
            BoundExprKind::FieldAccess { receiver, name, field } => match self.variable_path(expr) {
                Some(path) => {
                    let site = self.constructor_place(expr, span);
                    self.read(&path, &expr.ty, assigned, site);
                }
                None => {
                    let is_static = field.as_ref().is_some_and(|f| f.is_static);
                    self.member_receiver(receiver, Some(name), is_static, assigned, span);
                }
            },
            BoundExprKind::PropertyAccess { .. } => self.read_property(expr, assigned, span),
            BoundExprKind::MethodGroup { receiver, name, .. } => {
                self.member_receiver(receiver, Some(name), false, assigned, span);
            }
            BoundExprKind::Dereference { operand } => {
                self.expression(operand, assigned, span);
            }
            BoundExprKind::AddressOf { operand } => match self.variable_path(operand) {
                Some(path) => {
                    self.constructor_place(operand, span);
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
                let recover = self.call_target(callee, method.as_ref(), assigned, span);
                let outputs = self.arguments(arguments, assigned, span);
                if recover {
                    assigned.insert(THIS.into());
                }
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
                    self.member_receiver(receiver, Some(&target.name), target.is_static, assigned, span);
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
                    if let Some(path) = self.variable_path(operand)
                        .or_else(|| self.constructor_property_path(operand))
                    {
                        assigned.insert(path.into());
                    }
                }
            }
            BoundExprKind::Await { operand, .. } => self.expression(operand, assigned, span),
            BoundExprKind::Ref { out, operand } => {
                if *out {
                    if let Some(path) = self.variable_path(operand) {
                        if self.check_switch_address(operand, assigned, span) { return; }
                        self.constructor_place(operand, span);
                        assigned.insert(path.into());
                    } else {
                        // Locating the output variable evaluates its receiver and indices
                        // (ECMA-334 2nd ed 12.3.3.21, Invocation expressions and object creation expressions).
                        self.expression(operand, assigned, span);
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
                if let Some(path) = self.variable_path(operand)
                    .or_else(|| self.constructor_property_path(operand))
                {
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
                let choices = pattern_reachability::arm_selection(governing, subject, arms, self.model);
                for (arm, selected) in choices {
                    let input = selected.then(|| assigned.clone());
                    let Some(mut entry) = self.arm_entry(arm, input, span) else {
                        let mut unreachable = Assigned::from([ALL_VARIABLES.into()]);
                        self.expression(&arm.value, &mut unreachable, span);
                        continue;
                    };
                    self.expression(&arm.value, &mut entry, span);
                    pattern_reachability::leave_arm(arm, &mut entry);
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
            BoundExprKind::Conditional { .. } => {
                *assigned = self.condition(expr, assigned.clone(), span).meet();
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
                        self.constructor_place(operand, span);
                        outputs.push(Box::<str>::from(path));
                        continue;
                    }
                    self.expression(operand, assigned, span);
                }
                self.expression(value, assigned, span);
                assigned.extend(outputs);
            }
            BoundExprKind::Throw(operand) => {
                self.expression(operand, assigned, span);
                assigned.insert(ALL_VARIABLES.into());
            }
            BoundExprKind::Assignment {
                operator,
                target,
                value,
                ..
            } => self.assignment(*operator, target, value, assigned, span),
        }
    }

    /// Check the indices before recovering from an unassigned receiver.
    /// Keep recovery separate from any assignments made in the indices.
    fn assignment_target(&mut self, target: &BoundExpr, assigned: &mut Assigned, span: Span) -> bool {
        if self.constructor.is_some()
            && let BoundExprKind::IndexerAccess { receiver, indices, .. } = &target.kind
            && matches!(receiver.kind, BoundExprKind::This)
        {
            let recover = self.member_receiver(receiver, None, false, assigned, span);
            for index in indices {
                self.expression(index, assigned, span);
            }
            return recover;
        }
        self.expression(target, assigned, span);
        false
    }

    fn assignment(
        &mut self,
        operator: AssignmentOperator,
        target: &BoundExpr,
        value: &BoundExpr,
        assigned: &mut Assigned,
        span: Span,
    ) {
        if operator == AssignmentOperator::Assign && self.flow_reassignment(target, value, assigned, span) { return; }
        if self.switch_store(operator, target, value, assigned, span) { return; }
        if matches!(operator, AssignmentOperator::Assign) {
            if self.constructor.is_some()
                && let BoundExprKind::PropertyAccess { receiver, name, declaring_type, .. } = &target.kind
                && matches!(receiver.kind, BoundExprKind::This)
            {
                // The assignment counts only after its right operand
                // (ECMA-334 6th ed 9.4.4.25, Simple assignment expressions).
                if self.model.language_version >= LanguageVersion::CSharp6
                    && let Some(path) = self.constructor_property_path(target)
                {
                    self.constructor_receiver_span(receiver, Some(name), span);
                    self.expression(value, assigned, span);
                    assigned.insert(path.into());
                    return;
                }
                let recover = self.property_receiver(receiver, name, declaring_type, assigned, span);
                self.expression(value, assigned, span);
                if recover {
                    assigned.insert(THIS.into());
                }
                return;
            }
            let path = self.variable_path(target);
            if path.is_some() {
                self.constructor_place(target, span);
            } else {
                let recover = if matches!(
                    self.model.language_version,
                    LanguageVersion::CSharp1 | LanguageVersion::CSharp3 | LanguageVersion::CSharp4
                ) {
                    // The right operand starts from the assignment's entry state (ECMA-334 2nd ed
                    // 12.3.3.22, Simple assignment expressions). The C# 3.0 spec, 5.3.3.23,
                    // Simple assignment expressions, returns to that rule.
                    self.assignment_target(target, &mut assigned.clone(), span)
                } else {
                    // The right operand starts after the left operand in ECMA-334 4th ed
                    // 12.3.3.22, Simple assignment expressions, and again from ECMA-334 5th ed
                    // 10.4.4.25, Simple assignment expressions.
                    self.assignment_target(target, assigned, span)
                };
                if recover {
                    assigned.insert(THIS.into());
                }
            }
            self.expression(value, assigned, span);
            if let Some(path) = path {
                assigned.insert(path.into());
            }
        } else {
            match (&target.kind, self.variable_path(target)) {
                (BoundExprKind::Local(name), _) => {
                    if !self.is_assigned(name, &target.ty, assigned) {
                        self.diagnostics.push(Diagnostic::new(self.unassigned_variable(name), span));
                    }
                    self.expression(value, assigned, span);
                    assigned.insert(name.clone());
                }
                // A field of a struct local is read as the variable it is (CS0170 while it is
                // unassigned), then written.
                (_, Some(path)) => {
                    let site = self.constructor_place(target, span);
                    self.read(&path, &target.ty, assigned, site);
                    self.expression(value, assigned, span);
                    assigned.insert(path.into());
                }
                (_, None) => {
                    self.expression(target, assigned, span);
                    self.expression(value, assigned, span);
                    if let Some(path) = self.constructor_property_path(target) {
                        assigned.insert(path.into());
                    }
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
