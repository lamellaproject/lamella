//! Choose how to save a receiver before evaluating the arguments of a call.

use super::*;

pub(super) struct ReceiverOrder<'a> {
    reordered: bool,
    suspends: bool,
    syntax: Option<&'a Expr>,
    span: Span,
    may_replace_receiver: bool,
}

// Loading a local or a constant cannot change the object that a second
// reference designates. Be conservative about calls and conversions.
fn may_replace_receiver(argument: &BoundExpr) -> bool {
    use BoundExprKind::*;
    !matches!(argument.kind, Literal(_) | Local(_) | This | Temp(_) | TypeOf(_) | SizeOf(_) | DefaultValue(_))
}

impl Binder {
    pub(super) fn receiver_order<'a>(
        &self, reordered: bool, arguments: &[BoundExpr], callee: &'a Expr,
    ) -> ReceiverOrder<'a> {
        ReceiverOrder {
            reordered,
            suspends: self.in_async_function() && arguments.iter().any(operand_suspends),
            syntax: member_access_receiver(callee),
            span: callee.span,
            may_replace_receiver: arguments.iter().any(may_replace_receiver),
        }
    }

    // The call uses the field's location even if an argument replaces its
    // containing struct (ECMA-334 7th ed 12.6.6.1, General). When evaluation
    // stays in one invocation of MoveNext, a local can hold that address.
    pub(super) fn spill_ordered_receiver(
        &mut self, receiver: &mut BoundExpr, usage: ReceiverUse, order: ReceiverOrder<'_>, spilled: &mut Vec<BoundExpr>,
    ) {
        // A constrained call takes an address. If a type parameter denotes
        // a class, take the address of the object reference saved before
        // the arguments can replace it (ECMA-334 4th ed 14.4.3, Function
        // member invocation).
        if order.may_replace_receiver && self.is_bare_type_parameter(&receiver.ty)
            && self.known_to_be_reference_type(&receiver.ty)
        {
            self.spill_receiver(receiver, ReceiverUse::Copy, order.reordered, spilled);
        } else if !order.suspends {
            self.spill_receiver(receiver, usage, order.reordered, spilled);
        } else if self.check_receiver_crossing(receiver, order.syntax, order.span) {
            self.spill_receiver(receiver, ReceiverUse::Copy, true, spilled);
        } else if order.reordered && matches!(usage, ReceiverUse::Original)
            && matches!(receiver.kind, BoundExprKind::FieldAccess { .. } | BoundExprKind::ElementAccess { .. }
                | BoundExprKind::Local(_) | BoundExprKind::This)
            && self.is_value_type(&receiver.ty) && self.names_writable_storage(receiver)
        {
            self.spill_field_location(receiver, spilled);
        } else {
            self.spill_call_receiver(receiver, usage, order.reordered, spilled);
        }
    }

    // An await can return control to the caller (ECMA-334 7th ed 12.9.8.4,
    // Run-time evaluation of await expressions). We can save an object or
    // array and find its field again. Calling a ref getter twice could select
    // a different variable. In that case save a readonly struct by value and
    // diagnose a mutable receiver at the call that supplies its address.
    fn check_receiver_crossing(
        &mut self, receiver: &BoundExpr, syntax: Option<&Expr>, span: Span,
    ) -> bool {
        let Some((place, site)) = self.returned_receiver(receiver, syntax, span) else { return false };
        if !self.type_info_of(&receiver.ty).is_some_and(|info| info.readonly.is_struct) {
            self.report_receiver_crossing(place, site);
        }
        true
    }

    fn returned_receiver<'a>(
        &self, receiver: &'a BoundExpr, mut syntax: Option<&Expr>, span: Span,
    ) -> Option<(&'a BoundExpr, Span)> {
        let mut place = receiver;
        while self.is_value_type(&place.ty) {
            match &place.kind {
                BoundExprKind::Checked(inner) | BoundExprKind::Unchecked(inner) => place = inner,
                BoundExprKind::FieldAccess { receiver: parent, field: Some(field), .. } if !field.is_static => {
                    place = parent;
                    syntax = syntax.map(address_place_syntax).and_then(member_access_receiver);
                }
                BoundExprKind::Dereference { operand } if Self::ref_call_parts(place).is_some()
                    || matches!(operand.kind, BoundExprKind::PropertyAccess { .. }) => {
                    return Some((place, syntax.map_or(span, |expr| address_place_syntax(expr).span)));
                }
                _ => break,
            }
        }
        None
    }

    fn report_receiver_crossing(&mut self, place: &BoundExpr, site: Span) {
        let name = if let Some((method, ..)) = Self::ref_call_parts(place) {
            let indexer = self.is_indexer_read(method);
            let (name, _) = self.ref_call_display(method, 0, indexer);
            if indexer { format!("{name}.get").into() } else { name }
        } else if let BoundExprKind::Dereference { operand } = &place.kind
            && let BoundExprKind::PropertyAccess { declaring_type, name, .. } = &operand.kind
        {
            format!("{declaring_type}.{name}.get").into()
        } else {
            return;
        };
        self.report(Diagnostic::new(DiagnosticKind::ReferenceAcrossAwait(name), site));
    }

    pub(super) fn stage_property_receiver(&self, receiver: &mut BoundExpr, usage: ReceiverUse, store: bool) {
        if !store || !self.in_async_function() {
            self.spill_property_receiver(receiver, usage);
        }
    }

    pub(super) fn finish_property_store(
        &mut self, mut bound: BoundExpr, operator: AssignmentOperator, syntax: &Expr,
    ) -> BoundExpr {
        if operator == AssignmentOperator::Assign && self.in_async_function()
            && let BoundExprKind::Assignment { target, value, .. } = &mut bound.kind
            && !target.ty.is_error()
            && let BoundExprKind::PropertyAccess { receiver, setter_declaring_type, name, .. } = &mut target.kind
            && self.readonly_setter(setter_declaring_type, name)
        {
            let usage = self.receiver_use(receiver, || true);
            self.save_accessor_receiver(receiver, usage, value, syntax);
        }
        bound
    }

    pub(super) fn finish_event_receiver(
        &mut self, (mut receiver, usage): (BoundExpr, Option<ReceiverUse>), handler: &BoundExpr, target: &Expr,
    ) -> BoundExpr {
        if let Some(usage) = usage {
            self.save_accessor_receiver(&mut receiver, usage, handler, target);
        }
        receiver
    }

    // Evaluate the receiver before the assigned value or handler (ECMA-334
    // 7th ed 12.21.2, Simple assignment, and 12.21.5, Event assignment).
    // If that operand awaits, leave a recoverable field on the access so
    // the state machine can take its address after resumption.
    fn save_accessor_receiver(
        &mut self, receiver: &mut BoundExpr, usage: ReceiverUse, value: &BoundExpr, target: &Expr,
    ) {
        if self.in_async_function() && operand_suspends(value) {
            if self.check_receiver_crossing(receiver, member_access_receiver(target), target.span) {
                self.spill_property_receiver(receiver, ReceiverUse::Copy);
            }
        } else {
            self.spill_property_receiver(receiver, usage);
        }
    }

    // A setter has one more operand after the indices (ECMA-334 7th ed
    // 12.21.2, Simple assignment). Keep the original receiver in the
    // first slot until we know whether that operand can suspend.
    pub(super) fn stage_index_receiver(
        &mut self, receiver: &mut BoundExpr, usage: ReceiverUse, span: Span, setter: bool,
        indices: &[BoundExpr], reordered: bool, prefix: &mut Vec<BoundExpr>,
    ) {
        if self.compound_indexer.as_ref().is_some_and(|(target, _)| *target == span) {
            self.spill_call_receiver(receiver, usage, reordered, prefix);
            return;
        }
        let order = ReceiverOrder {
            reordered,
            suspends: !setter && self.in_async_function() && indices.iter().any(operand_suspends),
            syntax: None,
            span,
            may_replace_receiver: indices.iter().any(may_replace_receiver),
        };
        self.spill_ordered_receiver(receiver, usage, order, prefix);
    }

    pub(super) fn finish_index_store(
        &mut self, mut receiver: BoundExpr, setter: MethodReference, mut indices: Vec<BoundExpr>,
        mut spilled: Vec<BoundExpr>, value: BoundExpr, target: &Expr,
    ) -> BoundExpr {
        if self.in_async_function() && self.is_value_type(&receiver.ty) && !value.ty.is_error() {
            let address = matches!(receiver.kind, BoundExprKind::Dereference { .. })
                && Self::saved_indexer_receiver(&receiver, &spilled).is_some();
            let arguments = &spilled[usize::from(address)..];
            if operand_suspends(&value) || arguments.iter().chain(&indices).any(operand_suspends) {
                let syntax = match &without_parentheses(target).kind {
                    ExprKind::ElementAccess { receiver, .. } => Some(&**receiver),
                    _ => None,
                };
                if address {
                    let BoundExprKind::Ref { operand, .. } = spilled.remove(0).kind else { unreachable!() };
                    receiver = *operand;
                    let mut saved = Vec::new();
                    if self.check_receiver_crossing(&receiver, syntax, target.span) {
                        receiver = Self::spill_named_operand(receiver, &mut saved);
                    } else {
                        self.spill_field_location(&mut receiver, &mut saved);
                    }
                    if !spilled.is_empty() && saved.len() != 1 {
                        for index in &mut indices {
                            rebase_index_slots(index, saved.len() as u32);
                        }
                    }
                    saved.append(&mut spilled);
                    spilled = saved;
                } else {
                    self.check_receiver_crossing(&receiver, syntax, target.span);
                }
            }
        }
        Self::spilling(self.indexer_assignment(receiver, setter, indices, value), spilled)
    }

    // The getter and setter share one evaluation of the target (ECMA-334
    // 7th ed 12.21.4, Compound assignment). A returned reference cannot be
    // recovered by repeating the call. For a field, save the parts of its
    // location before the indices and take its address at each accessor.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_compound_suspension(
        &mut self, receiver: &BoundExpr, indices: &[BoundExpr], named: &[BoundExpr], operand: &BoundExpr,
        target: &Expr, getter: &MethodReference, operator: BinaryOperator, span: Span,
    ) -> Option<BoundExpr> {
        if !self.in_async_function() || !self.is_value_type(&receiver.ty) || operand.ty.is_error() {
            return None;
        }
        let saved = Self::saved_indexer_receiver(receiver, named);
        let arguments = &named[usize::from(saved.is_some())..];
        if !operand_suspends(operand) && !arguments.iter().chain(indices).any(operand_suspends) {
            return None;
        }
        let (_, original) = self.compound_indexer.as_ref()?;
        let place = original.as_deref().or(saved).unwrap_or(receiver);
        let check_write = original.is_some();
        if check_write && self.language_version < LanguageVersion::CSharp8 {
            return None;
        }
        let syntax = match &without_parentheses(target).kind {
            ExprKind::ElementAccess { receiver, .. } => Some(&**receiver),
            _ => None,
        };
        let crossing = self.returned_receiver(place, syntax, target.span)
            .map(|(call, site)| (call.clone(), site));
        let mut place = place.clone();
        let mut outer = Vec::new();
        let mut slots = Vec::new();
        let mut indices = indices.to_vec();
        if crossing.is_none() {
            if !check_write && saved.is_none() {
                return None;
            }
            if !matches!(place.kind, BoundExprKind::FieldAccess { .. } | BoundExprKind::ElementAccess { .. }
                | BoundExprKind::Local(_) | BoundExprKind::This)
            {
                return None;
            }
            if saved.is_some() {
                self.spill_field_location(&mut place, &mut outer);
                for index in &mut indices {
                    rebase_index_slots(index, outer.len() as u32);
                }
                outer.extend_from_slice(arguments);
            }
            self.spill_field_location(&mut place, &mut slots);
        }
        let before = self.diagnostic_count();
        let indices: Vec<_> = indices.into_iter().map(|i| self.capture_indexer_argument(i, &mut slots)).collect();
        let current = Self::indexer_get(place.clone(), getter.clone(), indices.clone());
        let combined = self.bind_compound_operator_value(operator, current, operand.clone(), span);
        let store = if combined.ty.is_error() {
            combined
        } else {
            let Some(setter) = self.paired_indexer_setter(&place, getter, target.span) else {
                return Some(error_expr());
            };
            // Only a valid update needs to preserve a reference. Diagnose
            // the operator, setter and write permission before its lifetime.
            if let Some((call, site)) = crossing {
                let readonly = self.readonly_indexer_setter(&setter.declaring_type, &setter.name, &setter.parameters);
                if !self.errors_since(before)
                    && (!check_write || self.check_indexer_write_receiver(&place, target, readonly))
                {
                    self.report_receiver_crossing(&call, site);
                }
                return Some(error_expr());
            }
            let value = self.apply_conversion(combined, setter.parameters.last()?, target.span);
            self.indexer_assignment(place, setter, indices, value)
        };
        Some(Self::spilling(Self::spilling(store, slots), outer))
    }
}

// The named arguments already occupy slots in written order. Replacing
// one address with an object and indices changes only the slot numbers
// in their uses, including a conversion or an expanded parameter array.
fn rebase_index_slots(index: &mut BoundExpr, prefix: u32) {
    use BoundExprKind::*;
    match &mut index.kind {
        Temp(slot) if *slot > 0 => *slot = *slot - 1 + prefix,
        Ref { operand, .. } | Dereference { operand } | Cast { operand, .. }
        | Conversion { operand, .. } => rebase_index_slots(operand, prefix),
        ArrayCreation { elements, .. } => {
            for element in elements {
                rebase_index_slots(element, prefix);
            }
        }
        Sequence { spilled, .. } => {
            for part in spilled {
                rebase_index_slots(part, prefix);
            }
        }
        _ => {}
    }
}

// An await suspends its enclosing async function (ECMA-334 7th ed
// 12.9.8.1, General). A lambda's body belongs to a different function.
fn operand_suspends(expr: &BoundExpr) -> bool {
    use BoundExprKind::*;
    match &expr.kind {
        Await { .. } => true,
        PatternTest(test) => test.children().any(operand_suspends),
        Ref { operand, .. } | Unary { operand, .. } | Postfix { operand, .. }
        | Cast { operand, .. } | Conversion { operand, .. } | TypeTest { operand, .. }
        | MakeRef(operand) | RefType(operand) | RefValue { reference: operand, .. }
        | Checked(operand) | Unchecked(operand) | Throw(operand) | Dereference { operand }
        | AddressOf { operand } | BaseOf(operand) | FieldAccess { receiver: operand, .. }
        | PropertyAccess { receiver: operand, .. } | MethodGroup { receiver: operand, .. } =>
            operand_suspends(operand),
        Call { callee: first, arguments: rest, .. }
        | ElementAccess { receiver: first, indices: rest }
        | IndexerAccess { receiver: first, indices: rest, .. }
        | StackAlloc { count: first, initializer: rest, .. } =>
            operand_suspends(first) || rest.iter().any(operand_suspends),
        ArrayCreation { lengths, elements } => lengths.iter().chain(elements).any(operand_suspends),
        ObjectCreation { arguments, initializer, .. } =>
            arguments.iter().any(operand_suspends) || initializer.as_ref().is_some_and(initializer_suspends),
        Initialize { target, initializer } => operand_suspends(target) || initializer_suspends(initializer),
        DelegateCreation { receiver, .. } => receiver.as_deref().is_some_and(operand_suspends),
        Binary { left, right, .. } | NullCoalescing { left, right }
        | Assignment { target: left, value: right, .. } => operand_suspends(left) || operand_suspends(right),
        Conditional { condition, when_true, when_false } =>
            operand_suspends(condition) || operand_suspends(when_true) || operand_suspends(when_false),
        Sequence { spilled, value } => spilled.iter().any(operand_suspends) || operand_suspends(value),
        SwitchExpression { governing, arms, fallback, .. } => operand_suspends(governing)
            || arms.iter().any(|arm| arm.test.iter().chain(&arm.guard).any(operand_suspends)
                || operand_suspends(&arm.value))
            || fallback.as_deref().is_some_and(operand_suspends),
        ArgListLiteral(elements) => elements.iter().any(operand_suspends),
        Literal(_) | Temp(_) | Lambda { .. } | CachedDelegate { .. } | Local(_) | This | Base
        | TypeReference(_) | NamespaceReference(_) | TypeOf(_) | SizeOf(_) | DefaultValue(_)
        | ArgListValue | OmittedCall(_) | Error => false,
    }
}

fn initializer_suspends(initializer: &BoundInitializer) -> bool {
    match initializer {
        BoundInitializer::Object(members) => members.iter().any(|member| match &member.value {
            BoundMemberInitializerValue::Expression(value) => operand_suspends(value),
            BoundMemberInitializerValue::Nested(inner) => initializer_suspends(inner),
        }),
        BoundInitializer::Collection(elements) =>
            elements.iter().any(|element| element.arguments.iter().any(operand_suspends)),
    }
}
