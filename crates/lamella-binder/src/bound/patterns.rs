//! Bind a pattern with its input at the site of the test.

use super::{
    AssignmentOperator, BinaryOperator, Binder, BoundExpr, BoundExprKind, Box, Diagnostic,
    DiagnosticKind, Expr, ExprKind, Feature, LanguageVersion, Literal, Pattern, Span, SpecialType,
    TypeSymbol, TypeTestOperation, Vec, error_expr, without_parentheses,
};
use super::pattern_space::{Coverage, Relation};
use super::ScopeId;
use alloc::collections::{BTreeMap, BTreeSet};
use lamella_syntax::ast::{CompositePattern, PatternForm};

mod constant;
mod logical;
mod relational;
mod sections;
mod span;
mod types;
pub(super) mod declaration_spaces;
mod positional_deconstruction;

/// A local that must exist before the first effect of a pattern runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternSlot {
    /// The name used by bound reads and writes.
    pub name: Box<str>,
    /// The type stored in the local.
    pub ty: TypeSymbol,
}

/// A pattern keeps its internal tests together even when the predicate
/// contains several short-circuit expressions. Effects that depend on an
/// earlier test belong inside its successful branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternTest {
    /// Locals introduced here. A declaration in a child stays with that child.
    pub slots: Vec<PatternSlot>,
    /// Evaluate these expressions in order and discard their results.
    pub effects: Vec<BoundExpr>,
    /// The final expression leaves one Boolean on the stack.
    pub predicate: BoundExpr,
    /// A result proved for definite assignment. The predicate still runs
    /// because it can evaluate the input and store a pattern variable.
    pub known_result: Option<bool>,
    /// The declarations shared by the test, guard and result of one switch arm.
    pub arm_scope: Option<Box<ArmScope>>,
}

impl PatternTest {
    /// Visit the expressions in evaluation order.
    pub fn children(&self) -> impl Iterator<Item = &BoundExpr> {
        self.effects.iter().chain(core::iter::once(&self.predicate))
    }

    /// Rewrite the children in the same order, preserving the local declarations.
    pub fn try_map_children<E>(
        &self,
        mut map: impl FnMut(&BoundExpr) -> Result<BoundExpr, E>,
    ) -> Result<Self, E> {
        Ok(Self {
            slots: self.slots.clone(),
            effects: self.effects.iter().map(&mut map).collect::<Result<_, _>>()?,
            predicate: map(&self.predicate)?,
            known_result: self.known_result,
            arm_scope: self.arm_scope.clone(),
        })
    }

    /// Apply a rewrite that always produces a replacement expression.
    pub fn map_children(&self, mut map: impl FnMut(&BoundExpr) -> BoundExpr) -> Self {
        let Ok(mapped) = self.try_map_children(|child| Ok::<_, core::convert::Infallible>(map(child)));
        mapped
    }
}

impl BoundExpr {
    /// Return the outcome proved for this pattern. Even a test that
    /// always succeeds can store a variable needed by its arm.
    pub fn known_pattern_result(&self) -> Option<bool> {
        match &self.kind {
            BoundExprKind::PatternTest(pattern) => pattern.known_result,
            _ => None,
        }
    }
}

/// The narrowed value is available only when the type test succeeds.
pub(super) struct PatternInput {
    pub(super) test: BoundExpr,
    pub(super) value: BoundExpr,
}

fn lower_pattern_test(
    slots: Vec<PatternSlot>,
    effects: Vec<BoundExpr>,
    predicate: BoundExpr,
    known_result: Option<bool>,
) -> BoundExpr {
    BoundExpr {
        ty: predicate.ty.clone(),
        kind: BoundExprKind::PatternTest(Box::new(PatternTest {
            slots, effects, predicate, known_result, arm_scope: None,
        })),
    }
}

/// The source scope distinguishes captured variables. The names also
/// distinguish local slots even when a guard fails and another arm runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmScope {
    pub id: ScopeId,
    pub names: BTreeSet<Box<str>>,
}

#[derive(Debug, Default)]
pub(super) struct SwitchScopes {
    arms: BTreeMap<ScopeId, BTreeMap<Box<str>, Span>>,
    nested: BTreeMap<ScopeId, BTreeMap<Box<str>, Vec<Span>>>,
    declarations: BTreeMap<ScopeId, BTreeMap<Box<str>, Span>>,
    ref_names: BTreeMap<ScopeId, BTreeSet<Box<str>>>,
    sections: BTreeMap<ScopeId, sections::SectionBody>,
}

impl SwitchScopes {
    pub(super) fn record_declaration(&mut self, scope: ScopeId, name: &str, span: Span) {
        if let Some(locals) = self.arms.get_mut(&scope) {
            locals.entry(name.into()).or_insert(span);
        }
    }
}

impl super::BoundSwitchArm {
    /// An arm owns its expression variables through the end of its result
    /// (C# 8.0 proposal, Recursive Pattern Matching, Switch Expression).
    pub fn arm_scope(&self) -> Option<&ArmScope> {
        match &self.test.as_ref()?.kind {
            BoundExprKind::PatternTest(test) => test.arm_scope.as_deref(),
            _ => None,
        }
    }
}

impl Binder {
    pub(super) fn begin_arm(&mut self, span: Span) {
        let in_body = self.innermost_scope_id().is_some_and(|id| self.is_method_body_scope(id))
            && !self.in_loop();
        self.enter_scope_at(span);
        let scope = self.innermost_scope_id().expect("open arm");
        self.switch_scopes.arms.insert(scope, BTreeMap::new());
        if in_body {
            // The method can own these captured fields. Keep the lexical
            // scope in each field name so sibling arms never share storage.
            self.merge_scope_into_parent(scope);
        }
    }

    pub(super) fn finish_arm_test(&mut self, test: Option<BoundExpr>) -> Option<BoundExpr> {
        let scope = self.innermost_scope_id().expect("open arm");
        self.exit_scope();
        let locals = self.switch_scopes.arms.get(&scope).expect("registered arm");
        if locals.is_empty() {
            return test;
        }
        let mut expression = match test {
            Some(expr) if matches!(expr.kind, BoundExprKind::PatternTest(_)) => expr,
            other => {
                let always = other.is_none().then_some(true);
                let predicate = other.unwrap_or_else(|| BoundExpr {
                    ty: TypeSymbol::Special(SpecialType::Boolean),
                    kind: BoundExprKind::Literal(Literal::Boolean(true)),
                });
                lower_pattern_test(Vec::new(), Vec::new(), predicate, always)
            }
        };
        if let BoundExprKind::PatternTest(pattern) = &mut expression.kind {
            pattern.arm_scope = Some(Box::new(ArmScope {
                id: scope,
                names: locals.keys().cloned().collect(),
            }));
        }
        Some(expression)
    }

    /// Find the field of a captured arm variable in the method's display class.
    pub fn arm_storage(&self, mut scope: ScopeId, name: &str) -> Option<Box<str>> {
        while self.scope_is_merged(scope) {
            if self.switch_scopes.arms.get(&scope).is_some_and(|names| names.contains_key(name)) {
                return Some(alloc::format!("<arm{}>{name}", scope.0).into());
            }
            scope = self.scope_parent(scope)?;
        }
        None
    }

    // A later declaration in the enclosing block can still conflict with a variable
    // in a switch arm (ECMA-334 7th ed 7.3, Declarations, and C# 8.0 proposal,
    // Recursive Pattern Matching, Switch Expression). Retain only the declaration
    // sites for that check.
    pub(super) fn forget_switch_scope(&mut self, scope: ScopeId) {
        // A later section can introduce a nested declaration after the
        // reference has gone out of lookup. Check those sites as well.
        if let Some(names) = self.switch_scopes.ref_names.remove(&scope) {
            for name in names {
                self.check_nested_declarations(&name);
            }
        }
        let mut nested = self.switch_scopes.nested.remove(&scope).unwrap_or_default();
        if let Some(locals) = self.switch_scopes.arms.get(&scope) {
            for (name, at) in locals {
                nested.entry(name.clone()).or_default().push(*at);
            }
        }
        let declared = self.switch_scopes.declarations.remove(&scope);
        let in_section = !self.switch_scopes.sections.is_empty();
        if !in_section { self.close_declaration_space(scope, declared.as_ref()); }
        if in_section && let Some(declared) = declared {
            for (name, at) in declared {
                nested.entry(name).or_default().push(at);
            }
        }
        if nested.is_empty()
            || self.scope_is_function(scope)
                && (!in_section || self.language_version >= LanguageVersion::CSharp8)
        {
            return;
        }
        if let Some(parent) = self.scope_parent(scope) {
            let outer = self.switch_scopes.nested.entry(parent).or_default();
            for (name, sites) in nested {
                outer.entry(name).or_default().extend(sites);
            }
        }
    }

    pub(super) fn check_nested_declarations(&mut self, name: &str) {
        self.check_closed_declarations(name);
        if let Some(scope) = self.innermost_scope_id()
            && let Some(nested) = self.switch_scopes.nested.get_mut(&scope)
            && let Some(sites) = nested.remove(name)
        {
            for span in sites {
                self.report(Diagnostic::new(
                    DiagnosticKind::LocalShadowsEnclosing { name: name.into() }, span,
                ));
            }
        }
    }
}

/// Keep both reads visible to the unused-variable and field checks
/// even when the right operand fails the constant check.
pub(super) fn invalid_pattern_constant(operand: BoundExpr, value: BoundExpr) -> BoundExpr {
    lower_pattern_test(Vec::new(), alloc::vec![operand, value], error_expr(), None)
}

fn pattern_assignment(name: Box<str>, value: BoundExpr) -> (PatternSlot, BoundExpr) {
    let ty = value.ty.clone();
    let local = BoundExpr { kind: BoundExprKind::Local(name.clone()), ty: ty.clone() };
    let store = BoundExpr {
        kind: BoundExprKind::Assignment {
            operator: AssignmentOperator::Assign,
            target: Box::new(local),
            value: Box::new(value),
            checked: false,
        },
        ty: ty.clone(),
    };
    (PatternSlot { name, ty }, store)
}

/// Store the value of a pattern that needs no further test. The assignment
/// evaluates its input once, even when the variable is never read (ECMA-334 7th
/// ed 11.2.4, Var pattern, and 12.12.12.2, The is-pattern operator).
fn store_pattern_variable(name: Box<str>, value: BoundExpr) -> BoundExpr {
    let (slot, store) = pattern_assignment(name, value);
    let success = BoundExpr {
        kind: BoundExprKind::Literal(Literal::Boolean(true)),
        ty: TypeSymbol::Special(SpecialType::Boolean),
    };
    lower_pattern_test(alloc::vec![slot], alloc::vec![store], success, Some(true))
}

impl Binder {
    pub(super) fn finish_pattern_expression(&mut self, expr: &Expr, bound: BoundExpr) -> BoundExpr {
        if let ExprKind::TypeTest { target, .. } = &expr.kind {
            self.record_tuple_pattern_names(target, &bound);
        }
        self.with_pattern_outcome(bound)
    }

    /// The declared type supplies the tuple names used by a guard
    /// or a later read of the variable (ECMA-334 7th ed 11.2.2,
    /// Declaration pattern, and 8.3.11, Tuple types).
    pub(super) fn record_tuple_pattern_names(&mut self, pattern: &Pattern, test: &BoundExpr) {
        if let Pattern::Declaration { ty, .. } = pattern
            && let BoundExprKind::TypeTest { declares: Some(name), .. } = &test.kind
        {
            self.record_local_tuple_names(name, crate::bind::tuple_element_names(ty));
        }
    }

    pub(super) fn with_pattern_outcome(&self, bound: BoundExpr) -> BoundExpr {
        if matches!(bound.kind, BoundExprKind::TypeTest { declares: Some(_), .. }) {
            self.with_declaration_outcome(bound)
        } else {
            bound
        }
    }

    /// A declaration assigns its variable when the test succeeds (ECMA-334
    /// 7th ed 9.4.4.34, is-pattern expressions). From C# 8, rule out failure
    /// when a non-nullable value already has the requested type or boxes to
    /// it (C# 8.0 proposal, Recursive Pattern Matching, Declaration Pattern).
    fn with_declaration_outcome(&self, bound: BoundExpr) -> BoundExpr {
        if self.language_version >= LanguageVersion::CSharp8
            && let BoundExprKind::TypeTest {
                operation: TypeTestOperation::Is,
                operand,
                target,
                ..
            } = &bound.kind
            && self.satisfies_value_type_constraint(&operand.ty)
            && (operand.ty == *target
                || crate::conversion::is_reference_type(self.model(), target)
                    && self.builtin_implicit_conversion(&operand.ty, target))
        {
            // A bare type parameter carries the value itself. Use the
            // proven conversion to store it without an object test.
            if self.is_bare_type_parameter(&operand.ty)
                && let BoundExprKind::TypeTest {
                    operand, target, declares: Some(name), ..
                } = bound.kind
            {
                return store_pattern_variable(name, self.convert(*operand, &target));
            }
            return lower_pattern_test(Vec::new(), Vec::new(), bound, Some(true));
        }
        bound
    }

    pub(super) fn narrow_pattern_input(
        &mut self,
        operand: BoundExpr,
        target: &TypeSymbol,
        span: Span,
    ) -> PatternInput {
        let name: Box<str> = alloc::format!("<pattern>{}", span.end).into();
        self.declare_expression_variable(&name, target.clone(), span);
        PatternInput {
            test: BoundExpr {
                kind: BoundExprKind::TypeTest {
                    operation: TypeTestOperation::Is,
                    operand: Box::new(operand),
                    target: target.clone(),
                    declares: Some(name.clone()),
                },
                ty: TypeSymbol::Special(SpecialType::Boolean),
            },
            value: BoundExpr {
                kind: BoundExprKind::Local(name),
                ty: target.clone(),
            },
        }
    }

    /// Return None when the operator still needs to bind a type test.
    pub(super) fn bind_is_pattern(&mut self, operand: &Expr, pattern: &Pattern) -> Option<BoundExpr> {
        match pattern {
            Pattern::Type(ty) => self.bind_named_pattern_constant(operand, ty),
            Pattern::Constant(value) => {
                if matches!(value.kind, ExprKind::Parenthesized(_))
                    && let Some(Pattern::Type(ty)) = self.named_type_pattern(value)
                {
                    return Some(self.bind_type_pattern(operand, &ty));
                }
                Some(self.bind_is_constant(operand, value))
            }
            Pattern::Composite(pattern) => Some(self.bind_pattern_tree(operand, pattern, true).0),
            _ => None,
        }
    }

    /// A variable can have the right type and still fail the constant
    /// expression requirement (ECMA-334 7th ed 11.2.3, Constant pattern,
    /// and 12.23, Constant expressions).
    pub(super) fn check_pattern_constant(
        &mut self,
        input: &TypeSymbol,
        value: &BoundExpr,
        span: Span,
    ) -> bool {
        if input.is_error() || value.ty.is_error() {
            return false;
        }
        if self.constant_value(value).is_some() {
            return true;
        }
        self.report(Diagnostic::new(self.relation_expected(input), span));
        false
    }

    fn bind_is_constant(&mut self, operand: &Expr, value: &Expr) -> BoundExpr {
        let before = self.diagnostics().len();
        let test = self.bind_constant_pattern(operand, value);
        if self.errors_since(before) {
            // A recovery value cannot prove that a branch is unreachable.
            return lower_pattern_test(Vec::new(), Vec::new(), test, None);
        }
        self.pattern_constant_facts(test, operand)
    }

    /// Keep a folded comparison out of constant expressions. The source contains an
    /// `is` operator (ECMA-334 7th ed 12.23, Constant expressions). From C# 8, use
    /// the known result of a constant pattern (C# 8.0 proposal, Recursive Pattern
    /// Matching, Constant Pattern) to rule out the impossible path for definite
    /// assignment, as .NET's compilers do.
    fn pattern_constant_facts(&mut self, test: BoundExpr, operand: &Expr) -> BoundExpr {
        // A cast of null and a default nullable value both lower to the
        // same receiver of HasValue. Only the cast supplies a null literal.
        let outcome = if matches!(test.kind, BoundExprKind::Unary { .. })
            && let ExprKind::Cast { operand: inner, .. } = &without_parentheses(operand).kind
            && matches!(without_parentheses(inner).kind, ExprKind::Literal(Literal::Null))
        {
            Some(true)
        } else {
            crate::flow::constant_pattern_result(&test, self.model())
        };
        let known = outcome.filter(|_| self.language_version >= LanguageVersion::CSharp8);
        if let Some(matched) = known {
            let diagnostic = if matched {
                DiagnosticKind::ConstantValueMatch
            } else {
                DiagnosticKind::ConstantPatternMismatch
            };
            self.report(Diagnostic::new(diagnostic, operand.span));
        }
        // Preserve the two outcomes of a Boolean input and keep the
        // type test and comparison of a boxed value together. A local
        // has no conditional assignments. Its equality stays visible
        // to the switch coverage check.
        let conditional = match &test.kind {
            BoundExprKind::Binary { operator: BinaryOperator::Equal, left, .. } =>
                left.ty == TypeSymbol::Special(SpecialType::Boolean)
                    && !matches!(left.kind, BoundExprKind::Local(_)),
            BoundExprKind::Binary { operator: BinaryOperator::LogicalAnd, .. } => true,
            _ => false,
        };
        if outcome.is_some() || conditional {
            lower_pattern_test(Vec::new(), Vec::new(), test, known)
        } else {
            test
        }
    }

    fn bind_pattern_operand(
        &mut self,
        operand: &Expr,
        pattern: Span,
        bound: Option<&Expr>,
    ) -> Option<BoundExpr> {
        let input = self.bind_expression(operand);
        if matches!(input.kind, BoundExprKind::MethodGroup { .. }) {
            self.report(Diagnostic::new(
                DiagnosticKind::InvalidTypeTestOperand,
                operand.span.cover(pattern),
            ));
            return None;
        }
        if let BoundExprKind::TypeReference(ty) = &input.kind {
            self.report(Diagnostic::new(
                DiagnosticKind::TypeUsedAsValue {
                    type_name: self.short_type_display(ty),
                },
                operand.span,
            ));
            if let Some(value) = bound {
                let limit = self.bind_expression(value);
                self.check_assignable(&limit, ty, value.span);
            }
            return None;
        }
        if input.ty.is_void() || input.ty == TypeSymbol::Special(SpecialType::Null) {
            let found = if input.ty.is_void() { "void" } else { "<null>" };
            self.report(Diagnostic::new(
                DiagnosticKind::PatternOperandHasNoValue {
                    found: found.into(),
                },
                operand.span,
            ));
            return None;
        }
        (!input.ty.is_error()).then_some(input)
    }

    pub(crate) fn bind_pattern_tree(
        &mut self,
        operand: &Expr,
        pattern: &CompositePattern,
        is_expression: bool,
    ) -> (BoundExpr, Option<Coverage>) {
        match &pattern.form {
            PatternForm::TypedDiscard(ty) => {
                let test = self.bind_type_pattern_at(operand, ty, pattern.span);
                let test = if is_expression { self.with_declaration_outcome(test) } else { test };
                (test, None)
            }
            PatternForm::Relational { operator, at, value } => {
                let (test, range) =
                    self.bind_relational_pattern(operand, *operator, *at, value, is_expression);
                (test, range.map(Coverage::Relation))
            }
            PatternForm::Logical { .. }
            | PatternForm::Not(..)
            | PatternForm::Parenthesized(_)
            | PatternForm::Var(..)
            | PatternForm::Recursive { .. } => {
                self.bind_logical_pattern(operand, pattern, is_expression)
            }
            PatternForm::List(list, _) => {
                // A caller can supply a syntax tree directly. Check the outer list
                // before visiting any of its elements or declaring their variables.
                self.gate_feature(Feature::ListPattern, Span::empty_at(list.span.start));
                (error_expr(), None)
            }
            _ => (error_expr(), None),
        }
    }

    pub(super) fn finish_arm_pattern(pattern: &Pattern, test: &mut Option<BoundExpr>) {
        // A final conjunction can bind variables even when all
        // remaining values match. Keep its stores for the arm.
        if let Pattern::Composite(pattern) = pattern
            && logical::is_conjunction(pattern)
            && let Some(BoundExpr { kind: BoundExprKind::PatternTest(bound), .. }) = test
        {
            bound.known_result = Some(true);
        } else {
            *test = None;
        }
    }
}
