//! Locate an earlier conditional reference that a later await would
//! have to preserve (ECMA-334 7th ed 12.9.8.4, Run-time evaluation of
//! await expressions, and 12.18, Conditional operator).

use super::*;
use lamella_syntax::ast::{InterpolationPart, MemberInitializerValue};

impl Binder {
    pub(in crate::bound) fn check_choice_assignment(&mut self, bound: &BoundExpr, place: &Expr, value: &Expr) {
        if !self.in_async_function() { return; }
        let place = address_place_syntax(place);
        let mut waits = false;
        let span = match (&bound.kind, &place.kind) {
            (BoundExprKind::Assignment { target, .. }, ExprKind::MemberAccess { receiver, .. })
                if matches!(target.kind, BoundExprKind::PropertyAccess { .. }) =>
                    self.suspended_receiver(receiver),
            (BoundExprKind::Assignment { target, .. }, ExprKind::ElementAccess { receiver, arguments })
                if matches!(target.kind, BoundExprKind::IndexerAccess { .. }) => {
                    waits = arguments.iter().any(|arg| suspends(&arg.value));
                    self.suspended_receiver(receiver)
                }
            _ => choice_span(place),
        };
        if let Some(span) = span && (waits || suspends(value)) {
            self.report(Diagnostic::new(DiagnosticKind::SuspendedConditionalReference, span));
        }
    }

    // A field of a struct depends on the selected address. A field of
    // a class needs only the selected object (ECMA-334 7th ed 12.18,
    // Conditional operator).
    fn suspended_receiver(&self, receiver: &Expr) -> Option<Span> {
        let span = choice_span(receiver)?;
        self.reassignment_sites.operations.get(&span)?.struct_choice.then_some(span)
    }

    fn argument_choice(&self, operand: &Expr) -> Option<Span> {
        if let ExprKind::MemberAccess { receiver, .. } = &address_place_syntax(operand).kind {
            return self.suspended_receiver(receiver);
        }
        choice_span(operand)
    }

    pub(in crate::bound) fn check_choice_indexer(&mut self, object: &BoundExpr, args: &[Argument], span: Span) {
        if self.in_async_function() && Self::choice_variables(object).is_some()
            && self.is_value_type(&object.ty) && args.iter().any(|arg| suspends(&arg.value))
            && let Some((&at, _)) = self.reassignment_sites.operations
                .range(Span::empty_at(span.start)..Span::empty_at(span.end))
                .find(|(at, site)| at.end <= span.end && site.struct_choice)
        {
            self.report(Diagnostic::new(DiagnosticKind::SuspendedConditionalReference, at));
        }
    }

    // The source order controls evaluation even when names change the
    // parameter order (ECMA-334 7th ed 12.6.2.3, Run-time evaluation of
    // argument lists). An implicit input can keep a copy of its value.
    pub(in crate::bound) fn check_choice_suspension(
        &mut self, receiver: Option<(&BoundExpr, &Expr)>, arguments: &[Argument],
    ) {
        if !self.in_async_function() || arguments.is_empty() { return; }
        let waits = |args: &[Argument]| args.iter().any(|arg| suspends(&arg.value));
        if let Some((object, callee)) = receiver
            && Self::choice_variables(object).is_some()
            && self.is_value_type(&object.ty)
            && let Some(span) = member_access_receiver(callee).and_then(choice_span)
            && waits(arguments)
        {
            self.report(Diagnostic::new(DiagnosticKind::SuspendedConditionalReference, span));
        }
        for (i, arg) in arguments.iter().enumerate() {
            if let ExprKind::RefArgument { operand, .. } = &arg.value.kind
                && let Some(span) = self.argument_choice(operand)
                && waits(&arguments[i + 1..])
            {
                self.report(Diagnostic::new(DiagnosticKind::SuspendedConditionalReference, span));
            }
        }
    }
}

fn choice_span(expr: &Expr) -> Option<Span> {
    let place = address_place_syntax(expr);
    let ExprKind::Conditional { when_true, when_false, .. } = &place.kind else { return None };
    (marked(when_true).is_some() && marked(when_false).is_some()).then_some(place.span)
}

// A nested function can suspend only when it is called. Its body does
// not contribute an await to the enclosing argument.
fn suspends(expr: &Expr) -> bool {
    use ExprKind::*;
    let args = |list: &[Argument]| list.iter().any(|arg| suspends(&arg.value));
    match &expr.kind {
        Await(_) => true,
        Lambda { .. } | AnonymousMethod { .. } => false,
        Parenthesized(e) | Checked(e) | Unchecked(e) | Throw(e) | Dereference(e) | AddressOf(e)
        | MakeRef(e) | RefType(e) | RefValue { reference: e, .. } | MemberAccess { receiver: e, .. }
        | Unary { operand: e, .. } | RefArgument { operand: e, .. } | PostfixUnary { operand: e, .. }
        | TypeTest { operand: e, .. } | Cast { operand: e, .. } | IndexFromEnd { operand: e, .. }
        | Deconstruction { value: e, .. } => suspends(e),
        Binary { left, right, .. } | NullCoalescing { left, right }
        | ConditionalAccess { receiver: left, access: right }
        | Assignment { target: left, value: right, .. } => suspends(left) || suspends(right),
        Invocation { receiver, arguments, .. } | ElementAccess { receiver, arguments } =>
            suspends(receiver) || args(arguments),
        ArgListCall(arguments) => args(arguments),
        Conditional { condition, when_true, when_false } =>
            suspends(condition) || suspends(when_true) || suspends(when_false),
        ObjectCreation { arguments, initializer, .. } =>
            args(arguments) || initializer.as_ref().is_some_and(initializer_suspends),
        ArrayCreation { lengths, initializer, .. } =>
            lengths.iter().any(suspends) || initializer.as_deref().is_some_and(suspends),
        ArrayInitializer(elements) => elements.iter().any(suspends),
        StackAlloc { count, initializer, .. } =>
            count.as_deref().is_some_and(suspends) || initializer.iter().flatten().any(suspends),
        Tuple { elements } => elements.iter().any(|e| suspends(&e.value)),
        AnonymousObject(members) => members.iter().any(|m| suspends(&m.value)),
        With { receiver, initializers, .. } =>
            suspends(receiver) || initializers.iter().any(|m| suspends(&m.value)),
        InterpolatedString(parts) => parts.iter().any(|part| {
            matches!(part, InterpolationPart::Hole { expression, .. } if suspends(expression))
        }),
        Range { start, end, .. } => start.as_deref().is_some_and(suspends) || end.as_deref().is_some_and(suspends),
        SwitchExpression { governing, arms, .. } => suspends(governing)
            || arms.iter().any(|arm| arm.guard.as_ref().is_some_and(suspends) || suspends(&arm.value)),
        _ => false,
    }
}

fn initializer_suspends(initializer: &Initializer) -> bool {
    match initializer {
        Initializer::Object(members) => members.iter().any(|member| match &member.value {
            MemberInitializerValue::Expression(expr) => suspends(expr),
            MemberInitializerValue::Nested(inner) => initializer_suspends(inner),
        }),
        Initializer::Collection(elements) => elements.iter().any(|e| e.arguments.iter().any(suspends)),
    }
}
