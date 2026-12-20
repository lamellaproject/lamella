//! Evaluate pattern comparisons and find the paths into switch guards, sections and arms.

use super::{
    Analyzer, Assigned, BoolState, BoundExpr, BoundExprKind as Expr, BoundStmt, BoundStmtKind as Stmt,
    BoundSwitchLabel, BoundSwitchSection, Flow, Jumps, Model, Span, TypeSymbol, Unreachable, both,
    constant_condition, constant_value, exits, if_paths, matches_every_value, pattern_label_parts,
};
use crate::bound::{BoundSwitchArm, ConversionKind, PatternTest};
use crate::special::SpecialType;
use alloc::boxed::Box;
use alloc::vec::Vec;
use lamella_syntax::ast::{
    AssignmentOperator, BinaryOperator as Op, Literal, TypeTestOperation, UnaryOperator,
};
use lamella_syntax::version::LanguageVersion;

/// The comparison in an ordinary `is` contains the input itself. The
/// corresponding switch test reads a local that holds the input.
pub(crate) fn constant_pattern_result(test: &BoundExpr, model: &Model) -> Option<bool> {
    let input = PatternInput {
        model,
        subject: None,
        value: None,
    };
    match &test.kind {
        Expr::Literal(Literal::Boolean(value)) => Some(*value),
        Expr::Binary { operator: Op::Equal, left, .. }
            if left.ty != TypeSymbol::Special(SpecialType::Null) => input.predicate(test),
        Expr::Call { .. } => input.predicate(test),
        // A null object fails the type test before the unboxed comparison (ECMA-334 2nd
        // ed 14.9.9, The is operator).
        Expr::Binary { operator: Op::LogicalAnd, left, .. }
            if let Expr::TypeTest { operand, .. } = &left.kind
                && constant_value(operand, model) == Some(Literal::Null) => Some(false),
        _ => None,
    }
}

/// Find the Boolean input that supplies the assignments for a match.
/// A conjunction can take the first operand that identifies a value.
/// Alternatives must agree, and negation exchanges the outcomes
/// (C# 9.0 proposal, Pattern-matching changes for C# 9.0, Pattern
/// Combinators and Variable definitions and definite assignment).
fn matching_input(expr: &BoundExpr, subject: &str, model: &Model) -> Option<bool> {
    match &expr.kind {
        Expr::PatternTest(test) if test.effects.is_empty() => {
            matching_input(&test.predicate, subject, model)
        }
        Expr::Unary {
            operator: UnaryOperator::Not,
            operand,
            ..
        } => Some(!matching_input(operand, subject, model)?),
        Expr::Binary {
            operator,
            left,
            right,
            ..
        } => match operator {
            Op::Equal if matches!(&left.kind, Expr::Local(name) if name.as_ref() == subject) => {
                match constant_value(right, model)? {
                    Literal::Boolean(value) => Some(value),
                    _ => None,
                }
            }
            Op::LogicalAnd => matching_input(left, subject, model)
                .or_else(|| matching_input(right, subject, model)),
            Op::LogicalOr => {
                let first = matching_input(left, subject, model)?;
                matching_input(right, subject, model).filter(|&value| value == first)
            }
            _ => None,
        },
        _ => None,
    }
}

struct PatternInput<'a> {
    model: &'a Model,
    subject: Option<&'a str>,
    value: Option<Literal>,
}

impl<'a> PatternInput<'a> {
    fn from_expression(expression: &BoundExpr, subject: &'a str, model: &'a Model) -> Self {
        Self {
            model,
            subject: Some(subject),
            value: constant_value(expression, model),
        }
    }

    // Substitute the constant only for the local that holds this switch input.
    // Preserve numeric promotions so the ordinary constant evaluator compares
    // the operands at their bound types, including unsigned values and enums.
    fn operand(&self, expr: &BoundExpr) -> Option<BoundExpr> {
        let kind = match &expr.kind {
            Expr::Local(name) if Some(name.as_ref()) == self.subject => {
                Expr::Literal(self.value.clone()?)
            }
            Expr::Conversion {
                operand,
                conversion,
            } => Expr::Conversion {
                operand: Box::new(self.operand(operand)?),
                conversion: *conversion,
            },
            _ => Expr::Literal(constant_value(expr, self.model)?),
        };
        Some(BoundExpr {
            kind,
            ty: expr.ty.clone(),
        })
    }

    fn compare(&self, operator: Op, left: &BoundExpr, right: &BoundExpr) -> Option<bool> {
        let (left, right) = (self.operand(left)?, self.operand(right)?);
        if operator == Op::Equal
            && (matches!(left.kind, Expr::Literal(Literal::Null))
                || matches!(right.kind, Expr::Literal(Literal::Null)))
        {
            return Some(constant_value(&left, self.model)? == constant_value(&right, self.model)?);
        }
        let comparison = BoundExpr {
            kind: Expr::Binary {
                operator,
                left: Box::new(left),
                right: Box::new(right),
                checked: false,
            },
            ty: TypeSymbol::Special(SpecialType::Boolean),
        };
        constant_condition(&comparison, Some(self.model))
    }

    // The object equality test compares the original boxed values
    // (ECMA-334 7th ed 11.2.3, Constant pattern). Do not apply numeric
    // promotion to operands with different runtime types.
    fn boxed_equal(&self, left: &BoundExpr, right: &BoundExpr) -> Option<bool> {
        fn unboxed(expr: &BoundExpr) -> &BoundExpr {
            match &expr.kind {
                Expr::Conversion {
                    operand,
                    conversion: ConversionKind::Boxing | ConversionKind::ImplicitReference,
                } => operand,
                _ => expr,
            }
        }

        let (left, right) = (unboxed(left), unboxed(right));
        let a = constant_value(&self.operand(left)?, self.model)?;
        let b = constant_value(right, self.model)?;
        if a == Literal::Null || b == Literal::Null {
            return Some(a == b);
        }
        if left.ty != right.ty {
            return Some(false);
        }
        if let (Literal::Real { bits: x, .. }, Literal::Real { bits: y, .. }) = (&a, &b)
            && f64::from_bits(*x).is_nan()
            && f64::from_bits(*y).is_nan()
        {
            return Some(true);
        }
        self.compare(Op::Equal, left, right)
    }

    fn predicate(&self, expr: &BoundExpr) -> Option<bool> {
        match &expr.kind {
            Expr::PatternTest(test) => test
                .known_result
                .or_else(|| self.predicate(&test.predicate)),
            Expr::Unary {
                operator: UnaryOperator::Not,
                operand,
                ..
            } => Some(!self.predicate(operand)?),
            Expr::Binary {
                operator,
                left,
                right,
                ..
            } => match operator {
                Op::LogicalAnd | Op::LogicalOr => {
                    let stop = *operator == Op::LogicalOr;
                    match self.predicate(left) {
                        Some(value) if value == stop => Some(stop),
                        Some(_) => self.predicate(right),
                        None => self.predicate(right).filter(|&value| value == stop),
                    }
                }
                _ => self.compare(*operator, left, right),
            },
            Expr::TypeTest {
                operation: TypeTestOperation::Is,
                operand,
                target,
                ..
            } if matches!(&operand.kind, Expr::Local(name) if Some(name.as_ref()) == self.subject) => {
                // A declaration never matches null (ECMA-334 7th ed 11.2.2, Declaration
                // pattern). A reference conversion preserves the object, and boxing copies the
                // value into a box of its own type (ECMA-334 2nd ed 13.1.4, Implicit reference
                // conversions, and 11.3.1, Boxing conversions).
                if self.value.as_ref()? == &Literal::Null {
                    Some(false)
                } else if operand.ty == *target
                    || crate::conversion::is_reference_type(self.model, target)
                        && crate::conversion::converts(self.model, &operand.ty, target)
                {
                    Some(true)
                } else {
                    None
                }
            }
            // A comparison that the binder lowers to a call has no source callee.
            // Keep calls to user-defined operators out of constant evaluation.
            Expr::Call {
                callee,
                method: Some(method),
                arguments,
            } if matches!(callee.kind, Expr::Error)
                && method.is_static
                && let [left, right] = arguments.as_slice() =>
            {
                let TypeSymbol::Special(owner) = method.declaring_type.clone().fold_builtin()
                else {
                    return None;
                };
                let operator = match (owner, method.name.as_ref()) {
                    (SpecialType::Object, "Equals") => return self.boxed_equal(left, right),
                    (SpecialType::String | SpecialType::Decimal, "op_Equality") => Op::Equal,
                    (SpecialType::Decimal, "op_LessThan") => Op::LessThan,
                    (SpecialType::Decimal, "op_LessThanOrEqual") => Op::LessThanOrEqual,
                    (SpecialType::Decimal, "op_GreaterThan") => Op::GreaterThan,
                    (SpecialType::Decimal, "op_GreaterThanOrEqual") => Op::GreaterThanOrEqual,
                    _ => return None,
                };
                self.compare(operator, left, right)
            }
            _ => constant_condition(expr, Some(self.model)),
        }
    }

    /// A definite match closes the path past the switch only if its guard
    /// cannot fail (ECMA-334 7th ed 13.8.3, The switch statement).
    fn select(&self, test: Option<&BoundExpr>, guard: Option<&BoundExpr>) -> Option<bool> {
        let enabled = guard.map_or(Some(true), |g| constant_condition(g, Some(self.model)));
        if enabled == Some(false) {
            return Some(false);
        }
        self.value.as_ref()?;
        if test.map_or(Some(true), |t| self.predicate(t))? {
            enabled
        } else {
            Some(false)
        }
    }
}

/// Direct entries follow the labels in source order. A jump brings its
/// own assignment state and bypasses both the pattern and its guard
/// (ECMA-334 7th ed 9.4.4.7, Switch statements).
struct PatternSelection {
    labels: Vec<bool>,
    can_skip: bool,
}

fn pattern_selection(
    expression: &BoundExpr,
    subject: &str,
    sections: &[BoundSwitchSection],
    model: &Model,
) -> PatternSelection {
    let input = PatternInput::from_expression(expression, subject, model);
    let mut labels = Vec::new();
    let mut default = None;
    let mut matched = false;
    let mut exhaustive = false;
    for label in sections.iter().flat_map(|s| &s.labels) {
        if matches!(label, BoundSwitchLabel::Default) {
            default = Some(labels.len());
        } else {
            exhaustive |= matches_every_value(label);
        }
        let selection =
            pattern_label_parts(label).and_then(|(test, guard)| input.select(test, guard));
        // Through C# 7.3, check each case label independently for reachability (ECMA-334
        // 7th ed 13.8.3, The switch statement). From C# 8, stop at the first certain
        // match as .NET's compilers do.
        labels.push(
            selection != Some(false)
                && (!matched || model.language_version < LanguageVersion::CSharp8),
        );
        matched |= selection == Some(true);
    }
    // A default anywhere in the switch receives the inputs left over
    // by all the cases (ECMA-334 7th ed 13.8.3, The switch statement).
    let unmatched = !matched && !exhaustive;
    if let Some(index) = default {
        labels[index] = unmatched;
    }
    PatternSelection {
        labels,
        can_skip: default.is_none() && unmatched,
    }
}

/// Only a possible first match contributes a result (C# 8.0 proposal,
/// Recursive Pattern Matching, Switch Expression).
pub(super) fn arm_selection<'a>(
    governing: &'a BoundExpr,
    subject: &'a str,
    arms: &'a [BoundSwitchArm],
    model: &'a Model,
) -> impl Iterator<Item = (&'a BoundSwitchArm, bool)> {
    let input = PatternInput::from_expression(governing, subject, model);
    let mut matched = false;
    arms.iter().map(move |arm| {
        if matched {
            return (arm, false);
        }
        let selection = input.select(arm.test.as_ref(), arm.guard.as_ref());
        matched = selection == Some(true)
            || arm.guard.is_none()
                && arm.test.as_ref().is_none_or(|test| test.known_pattern_result() == Some(true));
        (arm, selection != Some(false))
    })
}

pub(super) fn leave_arm(arm: &BoundSwitchArm, assigned: &mut Assigned) {
    if let Some(scope) = arm.arm_scope() {
        assigned.retain(|path| !scope.names.contains(super::root(path)));
    }
}

impl Analyzer<'_> {
    pub(super) fn arm_entry(
        &mut self,
        arm: &BoundSwitchArm,
        mut entry: Option<Assigned>,
        span: Span,
    ) -> Option<Assigned> {
        if let Some(state) = &mut entry {
            leave_arm(arm, state);
        }
        self.guarded_pattern_entry(arm.test.as_ref(), arm.guard.as_ref(), entry, span)
    }

    /// Evaluate the input once (ECMA-334 7th ed 12.12.12.2, The is-pattern operator).
    /// The predicate starts with assignments common to both outcomes (ECMA-334 7th ed
    /// 9.4.4.34, is-pattern expressions). Keep the separate states when the pattern
    /// distinguishes the two values of the saved Boolean.
    pub(super) fn pattern_input_state(
        &mut self,
        test: &PatternTest,
        mut assigned: Assigned,
        span: Span,
    ) -> (Assigned, Option<BoolState>) {
        if let [slot] = test.slots.as_slice()
            && slot.ty == TypeSymbol::Special(SpecialType::Boolean)
            && let [store] = test.effects.as_slice()
            && let Expr::Assignment {
                operator: AssignmentOperator::Assign,
                target,
                value,
                ..
            } = &store.kind
            && matches!(&target.kind, Expr::Local(name) if *name == slot.name)
            && let Some(positive) = matching_input(&test.predicate, &slot.name, self.model)
        {
            let mut input = self.condition(value, assigned, span);
            assigned = both(input.when_true.clone(), input.when_false.clone())
                .unwrap_or_else(|| Assigned::from([super::ALL_VARIABLES.into()]));
            assigned.insert(slot.name.clone());
            if !positive {
                core::mem::swap(&mut input.when_true, &mut input.when_false);
            }
            return (assigned, Some(input));
        }
        for effect in &test.effects {
            self.expression(effect, &mut assigned, span);
        }
        (assigned, None)
    }

    pub(super) fn pattern_switch_statement(
        &mut self,
        expression: &BoundExpr,
        subject: &str,
        sections: &[BoundSwitchSection],
        mut assigned: Assigned,
        span: Span,
    ) -> Flow {
        self.expression(expression, &mut assigned, span);
        Self::enter_local_scope(&mut assigned, sections.iter().flat_map(|s| &s.statements));
        assigned.insert(subject.into());
        let selection = pattern_selection(expression, subject, sections, self.model);
        let mut direct = selection.labels.into_iter();
        let mut entries = Vec::with_capacity(sections.len());
        for section in sections {
            let mut entry = None;
            for label in &section.labels {
                let input = (direct.next() == Some(true)).then(|| assigned.clone());
                let incoming = match pattern_label_parts(label) {
                    None => input,
                    Some((test, guard)) => self.guarded_pattern_entry(test, guard, input, span),
                };
                entry = both(entry, incoming);
            }
            entries.push(entry);
        }
        self.switch_sections(sections, entries, selection.can_skip.then_some(assigned))
    }
}

impl Jumps<'_> {
    /// A named jump can enter partway through a section. A reachable
    /// `goto case` or `goto default` enters at the start instead
    /// (ECMA-334 7th ed 13.8.3, The switch statement).
    pub(super) fn pattern_paths(
        &self,
        expression: &BoundExpr,
        subject: &str,
        sections: &[BoundSwitchSection],
        model: &Model,
    ) -> (Vec<Option<usize>>, bool) {
        let selection = pattern_selection(expression, subject, sections, model);
        let mut labels = selection.labels.as_slice();
        let mut starts = Vec::with_capacity(sections.len());
        for section in sections {
            let (direct, rest) = labels.split_at(section.labels.len());
            labels = rest;
            starts.push(if direct.contains(&true) {
                Some(0)
            } else {
                section.statements.iter().position(|stmt| self.marks(stmt))
            });
        }
        if sections.iter().any(|section| section.has_incoming_jump) {
            let mut pending = Vec::new();
            for (section, start) in sections.iter().zip(&starts) {
                if let Some(start) = start {
                    self.section_jumps(&section.statements[*start..], &mut pending);
                }
            }
            while let Some(index) = pending.pop() {
                if starts[index] != Some(0) {
                    starts[index] = Some(0);
                    self.section_jumps(&sections[index].statements, &mut pending);
                }
            }
        }
        (starts, selection.can_skip)
    }

    fn section_jumps(&self, statements: &[BoundStmt], pending: &mut Vec<usize>) {
        let mut reachable = true;
        for stmt in statements {
            if reachable || self.marks(stmt) {
                self.pattern_jumps(stmt, pending);
                reachable = !exits(stmt, self);
            }
        }
    }

    fn pattern_jumps(&self, stmt: &BoundStmt, pending: &mut Vec<usize>) {
        match &stmt.kind {
            Stmt::GotoSwitch(index) => pending.push(*index),
            Stmt::Switch { .. } | Stmt::LocalFunction(_) => {}
            Stmt::Block(statements) => self.section_jumps(statements, pending),
            Stmt::If {
                condition,
                then_branch,
                else_branch,
            } => {
                for branch in
                    if_paths(condition, then_branch, else_branch.as_deref(), self.model).flatten()
                {
                    self.pattern_jumps(branch, pending);
                }
            }
            Stmt::While { condition, .. }
            | Stmt::For {
                condition: Some(condition),
                ..
            } if self.loop_condition(condition) == Some(false) => {}
            Stmt::Try {
                finally: Some(finally),
                ..
            } if exits(finally, self) => {}
            _ => {
                for child in stmt.children() {
                    self.pattern_jumps(child, pending);
                }
            }
        }
    }
}

impl Unreachable<'_> {
    pub(super) fn pattern_sections(
        &mut self,
        expression: &BoundExpr,
        subject: &str,
        sections: &[BoundSwitchSection],
        model: &Model,
    ) {
        let (starts, _) = self
            .jumps
            .pattern_paths(expression, subject, sections, model);
        for (section, start) in sections.iter().zip(starts) {
            let statements = &section.statements;
            let (dead, live) = statements.split_at(start.unwrap_or(statements.len()));
            let mut warned = false;
            for stmt in dead {
                self.dead_statement(stmt, &mut warned);
            }
            self.block(live);
        }
    }
}
