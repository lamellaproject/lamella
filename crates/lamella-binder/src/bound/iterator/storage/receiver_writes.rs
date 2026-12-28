//! Identify reads that need a ref struct from before a yield, even when a
//! member can change part of the value (ECMA-334 7th ed 16.2.3, Ref modifier).

use super::{
    Action, Binder, BoundExpr, BoundExprKind, Expr, ExprKind, Graph, Span, TypeKind, TypeSymbol,
    UnaryOperator,
};
use crate::bound::address_place_syntax;

/// A call that returns a variable precedes the right operand of an
/// assignment. A setter follows it (ECMA-334 7th ed 12.21.2, Simple
/// assignment). Both carry the span of the receiver.
#[derive(Debug)]
pub(super) enum ReceiverWrite {
    Call(Span),
    Setter(Span),
}

impl Binder {
    /// The syntax identifies the receiver's field path. The selected
    /// declaration tells us whether the member can change its instance
    /// (C# 8.0 proposal, Readonly Instance Members, Summary).
    pub(super) fn record_receiver_write(&mut self, expr: &Expr, bound: &BoundExpr) {
        use ExprKind as E;
        let (site, store) = match &expr.kind {
            E::Invocation { .. } | E::MemberAccess { .. } | E::ElementAccess { .. } => (expr, false),
            E::Assignment { target, .. } => (address_place_syntax(target), true),
            E::PostfixUnary { operand, .. }
            | E::Unary { operator: UnaryOperator::PreIncrement | UnaryOperator::PreDecrement, operand } => {
                (address_place_syntax(operand), true)
            }
            _ => return,
        };
        let mut member = site;
        if let E::Invocation { receiver, .. } = &site.kind {
            member = address_place_syntax(receiver);
            if let E::ConstructedType { name, .. } = &member.kind {
                member = address_place_syntax(name);
            }
        }
        let (E::MemberAccess { receiver, .. } | E::ElementAccess { receiver, .. }) = &member.kind
        else { return };
        let receiver = address_place_syntax(receiver).span;
        if !self.iterator.as_ref().is_some_and(|it| it.bindings.places.contains_key(&receiver)) {
            return;
        }
        let write = self.receiver_member(bound, store, receiver);
        let Some(iterator) = &mut self.iterator else { return };
        let writes_by_site = &mut iterator.bindings.receiver_writes;
        if let Some(write) = write {
            writes_by_site.insert(site.span, write);
        } else {
            writes_by_site.remove(&site.span);
        }
    }

    /// A readonly struct protects its instance fields even when the
    /// member has no modifier (ECMA-334 7th ed 16.2.2, Struct modifiers).
    fn is_mutable_receiver(&self, ty: &TypeSymbol) -> bool {
        // Keep the reads of a primitive field separate even when the core
        // library omits the readonly marker on its type.
        self.type_info_of(ty).is_some_and(|info| {
            info.kind == TypeKind::Struct && !info.readonly.is_struct
                && crate::reference::special_for_named(&info.namespace, &info.name).is_none()
        })
    }

    fn receiver_member(&self, mut bound: &BoundExpr, mut store: bool, receiver: Span) -> Option<ReceiverWrite> {
        use BoundExprKind::*;
        loop {
            bound = match &bound.kind {
                // A postfix indexer step saves the old value, performs the
                // store, and yields the saved value. Inspect the store.
                Sequence { spilled, value } if store && matches!(value.kind, Temp(_)) => spilled.last()?,
                Sequence { value, .. } => value,
                Dereference { operand } => {
                    store = false;
                    operand
                }
                Assignment { target, .. } if store => target,
                Unary { operand, .. } | Postfix { operand, .. } if store => operand,
                Call { method: Some(method), .. } => {
                    return (!method.is_static && self.is_mutable_receiver(&method.declaring_type)
                        && !method.has_readonly_receiver(&self.model))
                        .then_some(ReceiverWrite::Call(receiver));
                }
                PropertyAccess { declaring_type, setter_declaring_type, name, .. } => {
                    return if store {
                        (self.is_mutable_receiver(setter_declaring_type)
                            && !self.readonly_setter(setter_declaring_type, name))
                            .then_some(ReceiverWrite::Setter(receiver))
                    } else {
                        (self.is_mutable_receiver(declaring_type)
                            && !self.readonly_property(declaring_type, name).getter.receiver)
                            .then_some(ReceiverWrite::Call(receiver))
                    };
                }
                IndexerAccess { setter, .. } => {
                    return (self.is_mutable_receiver(&setter.declaring_type)
                        && !self.readonly_indexer_setter(&setter.declaring_type, &setter.name, &setter.parameters))
                        .then_some(ReceiverWrite::Setter(receiver));
                }
                _ => return None,
            }
        }
    }
}

impl Graph<'_> {
    /// Build the graph backward. The receiver and arguments are read
    /// before the call (ECMA-334 7th ed 12.6.6.1, General). A write here
    /// ends repeated reports for the same path, even if the call uses
    /// a defensive copy. It leaves the sibling fields alone.
    pub(super) fn receiver_expression(&mut self, expr: &Expr, next: usize) -> usize {
        let bindings = &self.context.bindings;
        if let Some(ReceiverWrite::Call(span)) = bindings.receiver_writes.get(&expr.span)
            && let Some(place) = bindings.places.get(span)
        {
            self.step(Action::Write(place.clone()), next)
        } else {
            next
        }
    }

    /// A simple assignment evaluates the indices and the new value before
    /// calling the setter (ECMA-334 7th ed 12.21.2, Simple assignment).
    /// A compound assignment evaluates the left operand once (ECMA-334
    /// 7th ed 12.21.4, Compound assignment). Record the first read when
    /// we capture the receiver, before walking the indices and value.
    pub(super) fn receiver_assignment(
        &mut self, target: &Expr, value: Option<&Expr>, read: bool, next: usize,
    ) -> Option<usize> {
        let target = address_place_syntax(target);
        let bindings = &self.context.bindings;
        let ReceiverWrite::Setter(span) = bindings.receiver_writes.get(&target.span)? else { return None };
        let place = bindings.places.get(span)?.clone();
        let mut start = if read { next } else { self.step(Action::Write(place.clone()), next) };
        if let Some(value) = value {
            start = self.expression(value, start);
        }
        if let ExprKind::ElementAccess { arguments, .. } = &target.kind {
            start = self.arguments(arguments, start);
        }
        if read {
            start = self.step(Action::Write(place.clone()), start);
        }
        Some(self.step(Action::Read(place), start))
    }
}
