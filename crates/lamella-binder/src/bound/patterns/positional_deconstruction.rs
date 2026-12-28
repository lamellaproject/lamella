//! A positional pattern selects an accessible Deconstruct by the rules
//! for deconstruction (C# 8 proposal, Recursive Pattern Matching).

use super::{
    BinaryOperator, Binder, BoundExpr, BoundExprKind, Box, DiagnosticKind, Expr, ExprKind,
    Feature, Literal, Pattern, PatternForm, PatternSlot, Span, SpecialType, TypeSymbol, Vec,
    lower_pattern_test, pattern_assignment,
};
use crate::bound::MemberResolution;
use crate::statement::{BoundSwitchLabel, BoundSwitchSection};
use alloc::string::ToString;
use lamella_syntax::ast::{PatternClause, PatternDesignation, PatternElement};

impl Binder {
    fn can_change_pattern_input(&self, call: &BoundExpr) -> bool {
        let BoundExprKind::Call { method: Some(method), .. } = &call.kind else { return false };
        if method.is_static {
            self.deconstructs_by_reference(call)
        } else {
            self.is_value_type(&method.declaring_type) && !method.has_readonly_receiver(self.model())
        }
    }

    /// Keep the input's storage when the call takes its address. After a
    /// conversion, the property tests and designation need the converted
    /// value as the method left it (C# 8 proposal, Recursive Pattern Matching).
    pub(super) fn positional_effects(
        &self,
        holder: Box<str>,
        receiver: BoundExpr,
        mut call: BoundExpr,
        clause: &PatternClause<PatternElement>,
        converted: &mut Option<(Expr, TypeSymbol)>,
    ) -> (Vec<PatternSlot>, Vec<BoundExpr>) {
        let omitted = self.conditional_call_omitted(&call);
        if !omitted && self.can_change_pattern_input(&call) {
            if clause.elements.iter().all(|element| discarded(&element.pattern)) {
                return (Vec::new(), Vec::new());
            }
            if matches!(receiver.kind, BoundExprKind::Local(_))
                && let Some(place) = pattern_receiver(&mut call)
            {
                *place = receiver;
                return (Vec::new(), alloc::vec![call]);
            }
            let name = ExprKind::Name { name: holder.clone(), verbatim: false };
            *converted = Some((Expr::new(name, clause.span), receiver.ty.clone()));
        }
        let (slot, store) = pattern_assignment(holder, receiver);
        let mut effects = alloc::vec![store];
        if !omitted {
            effects.push(call);
        }
        (alloc::vec![slot], effects)
    }

    /// The right side of `and` needs the converted value that the method
    /// changed on the left (C# 9 proposal, Pattern-matching changes for C# 9.0).
    pub(super) fn positional_conjunction_input(&self, mut test: &BoundExpr, input: BoundExpr) -> BoundExpr {
        while let BoundExprKind::Binary { operator: BinaryOperator::LogicalAnd, left, right, .. } = &test.kind {
            if let BoundExprKind::PatternTest(outputs) = &right.kind
                && let [store, call] = &outputs.effects[..]
                && let BoundExprKind::Assignment { target, value, .. } = &store.kind
                && **value == input
                && self.can_change_pattern_input(call)
            {
                return *target.clone();
            }
            test = left;
        }
        input
    }

    pub(super) fn use_pattern_local(
        &mut self, saved: &str, input: &BoundExpr, mut test: BoundExpr, at: Span,
    ) -> BoundExpr {
        let shared = self.positional_calls(saved, Some(input), core::iter::once(Some(&mut test)), at);
        match shared {
            Some((slots, effects)) => lower_pattern_test(slots, effects, test, None),
            None => test,
        }
    }

    pub(in crate::bound) fn positional_switch_input(
        &mut self,
        input: BoundExpr,
        subject: &str,
        tests: &mut [Option<BoundExpr>],
        guards: &[Option<BoundExpr>],
        at: Span,
    ) -> BoundExpr {
        let guarded = guards.iter().flatten().any(|guard| self.constant_value(guard).is_none());
        let variable = (!guarded).then_some(&input);
        let shared = self.positional_calls(subject, variable, tests.iter_mut().map(Option::as_mut), at);
        switch_input(input, subject, shared)
    }

    pub(crate) fn positional_switch_statement(
        &mut self,
        input: BoundExpr,
        subject: &str,
        sections: &mut [BoundSwitchSection],
        at: Span,
    ) -> BoundExpr {
        let tests = sections.iter_mut().flat_map(|s| &mut s.labels).map(|label| match label {
            BoundSwitchLabel::Pattern { test, .. } => test.as_mut(),
            _ => None,
        });
        let shared = self.positional_calls(subject, None, tests, at);
        switch_input(input, subject, shared)
    }

    /// Share the outputs only when the first test always makes the call.
    /// Moving a conditional call ahead of its type test could unbox the wrong
    /// value (C# 8 proposal, Recursive Pattern Matching).
    fn positional_calls<'a>(
        &mut self,
        subject: &str,
        input: Option<&BoundExpr>,
        tests: impl Iterator<Item = Option<&'a mut BoundExpr>>,
        at: Span,
    ) -> Option<Effects> {
        let mut calls = Vec::new();
        for (index, test) in tests.enumerate() {
            if let Some(test) = test {
                self.collect_positional_calls(test, index == 0, &mut calls);
            }
        }
        if calls.is_empty() {
            return None;
        }
        let variable = input.filter(|value| {
            let BoundExprKind::Local(name) = &value.kind else { return false };
            !self.is_by_reference_parameter(name)
                && self.local_declaration(name)
                    .is_some_and(|(_, local)| !local.input && local.reference.is_none())
        });
        if let [one] = &mut calls[..] {
            pass_local(one.effects, subject, variable);
            return None;
        }
        let Some((slots, mut effects)) = shared_outputs(&mut calls, subject) else {
            // Nested patterns and overloads with different outputs have
            // separate calls. Only the subject itself can use the local.
            let extensions = calls.iter().filter(|site| {
                site.effects.last().is_some_and(|call| self.deconstructs_by_reference(call))
            }).count();
            if extensions > 1 {
                self.gate_feature(Feature::RefExtensionDeconstruct, at);
            }
            for site in calls {
                pass_local(site.effects, subject, variable);
            }
            return None;
        };
        pass_local(&mut effects, subject, variable);
        Some((slots, effects))
    }

    fn collect_positional_calls<'a>(
        &self, expr: &'a mut BoundExpr, always: bool, calls: &mut Vec<OutputSite<'a>>,
    ) {
        match &mut expr.kind {
            BoundExprKind::PatternTest(test) => {
                if let Some(call) = test.effects.last()
                    && let BoundExprKind::Call { method: Some(method), .. } = &call.kind
                    && method.name.as_ref() == "Deconstruct"
                    && self.can_change_pattern_input(call)
                {
                    calls.push(OutputSite { effects: &mut test.effects, slots: &test.slots, always });
                }
                self.collect_positional_calls(&mut test.predicate, always, calls);
            }
            BoundExprKind::Binary {
                operator: op @ (BinaryOperator::LogicalAnd | BinaryOperator::LogicalOr), left, right, ..
            } => {
                let reaches_right = matches!(left.kind, BoundExprKind::Literal(Literal::Boolean(b))
                    if b == (*op == BinaryOperator::LogicalAnd));
                self.collect_positional_calls(left, always, calls);
                self.collect_positional_calls(right, always && reaches_right, calls);
            }
            BoundExprKind::Unary { operand, .. } => self.collect_positional_calls(operand, always, calls),
            _ => {}
        }
    }

    /// When a generated call has no applicable instance method, a private
    /// method outside its declaring type cannot hide the reason the extension
    /// search failed (ECMA-334 7th ed 12.7, Deconstruction, and 12.8.9.3,
    /// Extension method invocations).
    pub(in crate::bound) fn method_for_extension_error(
        &self,
        receiver: &BoundExpr,
        name: &str,
        arity: usize,
    ) -> Result<MemberResolution, DiagnosticKind> {
        self.lookup_member_with_fallback(&receiver.ty, name, Some(arity), Some, |_, member| {
            if name == "Deconstruct" && matches!(member, MemberResolution::MethodGroup)
                && let BoundExprKind::Local(holder) = &receiver.kind
                && (holder.starts_with("<positional>") || holder.starts_with("<deconstruct>"))
            {
                MemberResolution::NoSuchMember(receiver.ty.to_string())
            } else {
                member
            }
        })
    }
}

fn pattern_receiver(call: &mut BoundExpr) -> Option<&mut BoundExpr> {
    let BoundExprKind::Call { callee, method: Some(method), arguments } = &mut call.kind else { return None };
    if !method.is_static {
        let BoundExprKind::MethodGroup { receiver, .. } = &mut callee.kind else { return None };
        return Some(receiver);
    }
    let BoundExprKind::Ref { out: false, operand } = &mut arguments.first_mut()?.kind else { return None };
    Some(operand)
}

type Effects = (Vec<PatternSlot>, Vec<BoundExpr>);

struct OutputSite<'a> {
    effects: &'a mut Vec<BoundExpr>,
    slots: &'a [PatternSlot],
    always: bool,
}

fn discarded(mut pattern: &Pattern) -> bool {
    while let Pattern::Composite(p) = pattern {
        match &p.form {
            PatternForm::Parenthesized(child) => pattern = child,
            PatternForm::Var(_, PatternDesignation::Discard(_)) => return true,
            _ => return false,
        }
    }
    matches!(pattern, Pattern::Discard(_))
}

/// An instance method on a structure or an extension with a ref receiver
/// can change a local or value parameter. Refresh the saved value before
/// testing the rest of the pattern (C# 8 proposal, Recursive Pattern Matching).
fn pass_local(effects: &mut Vec<BoundExpr>, saved: &str, variable: Option<&BoundExpr>) {
    if let Some(input) = variable
        && let [call] = &mut effects[..]
        && let Some(receiver) = pattern_receiver(call)
        && matches!(&receiver.kind, BoundExprKind::Local(name) if name.as_ref() == saved)
    {
        *receiver = input.clone();
        effects.push(pattern_assignment(saved.into(), input.clone()).1);
    }
}

fn switch_input(input: BoundExpr, subject: &str, shared: Option<Effects>) -> BoundExpr {
    let Some((mut slots, mut effects)) = shared else { return input };
    let value = BoundExpr { kind: BoundExprKind::Local(subject.into()), ty: input.ty.clone() };
    let (slot, store) = pattern_assignment(subject.into(), input);
    effects.insert(0, store);
    slots.push(slot);
    let success = BoundExpr {
        kind: BoundExprKind::Literal(Literal::Boolean(true)),
        ty: TypeSymbol::Special(SpecialType::Boolean),
    };
    let shared = lower_pattern_test(slots, effects, success, Some(true));
    BoundExpr {
        ty: value.ty.clone(),
        kind: BoundExprKind::Sequence { spilled: alloc::vec![shared], value: Box::new(value) },
    }
}

/// Every arm has its own scope. Copy the shared outputs into each arm's
/// locals so its tests and guard can still use the names bound there.
fn shared_outputs(calls: &mut [OutputSite<'_>], subject: &str) -> Option<Effects> {
    let first = calls.first()?;
    if !first.always {
        return None;
    }
    let mut call = first.effects.first()?.clone();
    let BoundExprKind::Call { arguments, method: Some(method), .. } = &mut call.kind else { return None };
    let mut slots = Vec::new();
    let outputs = arguments.iter_mut().skip(usize::from(method.is_static));
    for (i, arg) in outputs.enumerate() {
        let BoundExprKind::Ref { out: true, operand } = &mut arg.kind else { return None };
        let name: Box<str> = alloc::format!("{subject}${i}").into();
        operand.kind = BoundExprKind::Local(name.clone());
        slots.push(PatternSlot { name, ty: operand.ty.clone() });
    }
    for site in &mut *calls {
        let [candidate] = &mut site.effects[..] else { return None };
        if !matches!(&candidate.kind, BoundExprKind::Call { method: Some(other), .. } if method == other)
            || !matches!(&pattern_receiver(candidate)?.kind, BoundExprKind::Local(name) if name.as_ref() == subject)
            || site.slots.len() != slots.len()
        {
            return None;
        }
    }
    for site in calls {
        *site.effects = site.slots.iter().zip(&slots).map(|(target, source)| {
            let value = BoundExpr { kind: BoundExprKind::Local(source.name.clone()), ty: source.ty.clone() };
            pattern_assignment(target.name.clone(), value).1
        }).collect();
    }
    Some((slots, alloc::vec![call]))
}
