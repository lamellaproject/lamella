//! Check pointer operands of `??` and bind `??=` as a read and a conditional store
//! (ECMA-334 4th ed 14.12, The null coalescing operator, and C# 8.0 proposal,
//! Null coalescing assignment, Detailed design).

use super::{
    Binder, BoundExpr, BoundExprKind, LanguageVersion, argument_display, error_expr,
    implicit_array_new_arm, is_default_literal, throw_marker, typeless_kind, without_parentheses,
};
use crate::conversion::nullable_underlying;
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::special::SpecialType;
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;
use lamella_syntax::ast::{AssignmentOperator, Expr, ExprKind};
use lamella_syntax::span::Span;

/// Keep the original pointer type for CS0019. An implicit conversion to the
/// other operand's type can otherwise hide it inside a call to a user operator.
#[derive(Debug)]
pub(super) struct CoalescingOperands {
    left: Span,
    right: Span,
    pointer: Option<TypeSymbol>,
}

/// Both accesses use the saved receiver and indices. A getter and its store can name
/// different members, for example when a constructor writes an auto-property's field.
struct CoalescingPlace {
    read: BoundExpr,
    write: BoundExpr,
    spilled: Vec<BoundExpr>,
}

impl Binder {
    pub(super) fn bind_checked_expression(&mut self, expr: &Expr) -> BoundExpr {
        if let Some(result) = self.bind_iteration_use(expr) { return result; }
        let mut bound = if let ExprKind::NullCoalescing { left, right } = &expr.kind {
            self.bind_checked_coalescing(expr, left, right)
        } else if matches!(expr.kind, ExprKind::DefaultValue(None))
            && self.coalescing_operands.as_ref().is_some_and(|operands| {
                operands.pointer.is_some() && operands.right == expr.span
            })
        {
            // Keep the literal's own name for the operator diagnostic.
            self.bind_arm(expr)
        } else {
            self.bind_expression_or_invalid_call(expr)
        };
        if matches!(bound.ty, TypeSymbol::Pointer(_))
            && let Some(operands) = &mut self.coalescing_operands
            && operands.left == expr.span
        {
            // Bind the fallback without converting either operand. Restore the
            // pointer type on the operand when the operator takes the error.
            operands.pointer = Some(core::mem::replace(&mut bound.ty, TypeSymbol::Error));
        }
        self.check_mixed_reference(expr);
        self.finish_pattern_expression(expr, bound)
    }

    /// A pointer is neither a reference type nor a nullable value type, so it
    /// cannot be the left operand of `??` (ECMA-334 4th ed 27.2, Pointer types,
    /// and 14.12, The null coalescing operator).
    fn bind_checked_coalescing(&mut self, expr: &Expr, left: &Expr, right: &Expr) -> BoundExpr {
        let outer = self.coalescing_operands.replace(CoalescingOperands {
            left: left.span,
            right: without_parentheses(right).span,
            pointer: None,
        });
        let mut bound = self.bind_group_coalescing(expr, right);
        let current = core::mem::replace(&mut self.coalescing_operands, outer);
        if let Some(CoalescingOperands { pointer: Some(pointer), .. }) = current
            && let BoundExprKind::NullCoalescing { left, right: fallback } = &mut bound.kind
        {
            left.ty = pointer;
            let name = if matches!(right.kind, ExprKind::Throw(_)) {
                argument_display(&throw_marker())
            } else if self.language_version >= LanguageVersion::CSharp9 && implicit_array_new_arm(right) {
                // A `new()` fallback takes the left operand's type, and an error type leaves it unbound and unreported.
                "new()".into()
            } else if fallback.ty.is_error() {
                return bound;
            } else {
                argument_display(&fallback.ty)
            };
            self.report(Diagnostic::new(
                DiagnosticKind::OperatorNotApplicable {
                    operator: "??".into(),
                    left: self.short_type_display(&left.ty),
                    right: name,
                },
                expr.span,
            ));
        }
        bound
    }

    pub(super) fn bind_coalescing_assignment(
        &mut self,
        target: &Expr,
        value: &Expr,
        span: Span,
    ) -> BoundExpr {
        let syntax = without_parentheses(target);
        let read = self.bind_expression(target);
        // Named index arguments are evaluated in source order (C# 4.0 spec, 7.5.1.2,
        // Run-time evaluation of argument lists). Keep their sequence around the whole
        // operation, including the setter.
        let (mut read, mut prefix) = match read.kind {
            BoundExprKind::Sequence { spilled, value }
                if matches!(syntax.kind, ExprKind::ElementAccess { .. }) => (*value, spilled),
            _ => (read, Vec::new()),
        };
        let mut spilled = Vec::new();
        let Some(write) = self.check_coalescing_target(&mut read, syntax, &mut prefix, &mut spilled) else {
            let rhs = self.bind_convertible(value);
            return self.invalid_coalescing_operands(read, rhs, spilled, prefix);
        };
        let storage = &read.ty;
        let underlying = nullable_underlying(storage);
        let rhs = match &without_parentheses(value).kind {
            ExprKind::Conditional { .. } | ExprKind::SwitchExpression { .. } => {
                self.bind_convertible(value)
            }
            _ => self
                .bind_coalescing_value(value, underlying.unwrap_or(storage), span)
                .unwrap_or_else(|| self.bind_convertible(value)),
        };
        let method_group = matches!(rhs.kind, BoundExprKind::MethodGroup { .. });
        if rhs.ty.is_error() && !method_group {
            return self.invalid_coalescing_operands(read, rhs, spilled, prefix);
        }

        // Prefer the underlying type when the fallback converts to it. Otherwise
        // the expression keeps the type of the location, even for a null fallback
        // (C# 8.0 proposal, Null coalescing assignment, Detailed design).
        let result = underlying.filter(|ty| self.assignable(&rhs, ty)).unwrap_or(storage);
        let implicit = self.assignable(&rhs, result);
        // A conversion between nullable types preserves a null fallback (ECMA-334 4th ed
        // 13.7.2, Nullable conversions). Check the underlying conversion before using
        // the cast helper, which also handles narrowing.
        let lifted = if !implicit
            && let Some(from) = nullable_underlying(&rhs.ty)
            && let Some(to) = nullable_underlying(result)
            && self.builtin_implicit_conversion(from, to)
        {
            self.bind_predefined_nullable_cast(&rhs, result, value.span)
        } else {
            None
        };
        // The same left operand restriction applies to `??=` (C# 8.0 proposal,
        // Null coalescing assignment, Detailed design).
        let pointer = matches!(storage, TypeSymbol::Pointer(_));
        if pointer || self.satisfies_value_type_constraint(storage) || (!implicit && lifted.is_none()) {
            self.report(Diagnostic::new(
                DiagnosticKind::OperatorNotApplicable {
                    operator: "??=".into(),
                    left: self.short_type_display(storage),
                    right: if method_group {
                        "method group".into()
                    } else if pointer && is_default_literal(value) {
                        "default".into()
                    } else {
                        argument_display(&rhs.ty)
                    },
                },
                span,
            ));
            return self.invalid_coalescing_operands(read, rhs, spilled, prefix);
        }
        let converted = if let Some(lifted) = lifted {
            lifted
        } else if typeless_kind(&rhs.ty).is_some() {
            self.finish_typeless(rhs, value, result)
        } else {
            self.apply_conversion(rhs, result, value.span)
        };
        let unwrap = result != storage;
        let assigned = self.apply_conversion(converted, storage, value.span);
        let place = CoalescingPlace { read, write, spilled };
        let result = self.coalescing_result(place, assigned, unwrap, span);
        Self::spilling(result, prefix)
    }

    /// Keep both operand reads for flow analysis. A failed store counts as an
    /// erroneous write when the binder checks for unused fields.
    fn invalid_coalescing_operands(
        &mut self,
        read: BoundExpr,
        rhs: BoundExpr,
        spilled: Vec<BoundExpr>,
        prefix: Vec<BoundExpr>,
    ) -> BoundExpr {
        if let BoundExprKind::FieldAccess { field: Some(field), .. } = &read.kind {
            self.record_field_write_error(&field.declaring_type, &field.name);
        }
        let invalid = BoundExpr {
            ty: TypeSymbol::Error,
            kind: BoundExprKind::NullCoalescing {
                left: Box::new(read),
                right: Box::new(rhs),
            },
        };
        Self::spilling(Self::spilling(invalid, spilled), prefix)
    }

    /// Check the selected declaration before saving the reference in a temporary.
    /// An assignment cannot write through a read-only return
    /// (ECMA-334 7th ed 13.10.5, The return statement).
    pub(super) fn readonly_return_write(&self, read: &BoundExpr) -> Option<DiagnosticKind> {
        let BoundExprKind::Dereference { operand } = &read.kind else {
            return None;
        };
        let mut access = operand.as_ref();
        while let BoundExprKind::Sequence { value, .. } = &access.kind {
            access = value;
        }
        if !matches!(access.ty, TypeSymbol::ByRef(_)) {
            return None;
        }
        let (kind, name) = match &access.kind {
            BoundExprKind::Call { method: Some(method), .. } => {
                let owner = super::definition_of(&method.declaring_type);
                let info = self.type_info_of(&owner)?;
                let arity = method.instantiation.as_ref().map_or(0, |m| m.type_parameters.len());
                let parameters = if let Some(open) = &method.declaring_instantiation {
                    &open.parameters
                } else if let Some(open) = &method.instantiation {
                    &open.parameters
                } else {
                    &method.parameters
                };
                if !info.method_returns_readonly_ref(&method.name, arity, parameters) {
                    return None;
                }
                if self.is_indexer_read(method) {
                    ("property", "this".into())
                } else {
                    ("method", method.name.clone())
                }
            }
            BoundExprKind::PropertyAccess { declaring_type, name, .. } => {
                let owner = super::definition_of(declaring_type);
                if !self.type_info_of(&owner)?.property_returns_readonly_ref(name) {
                    return None;
                }
                ("property", name.clone())
            }
            _ => return None,
        };
        Some(DiagnosticKind::ReadonlyReturnWrite { kind, name })
    }

    /// Check the read and the write before replacing any part of the target with a temporary.
    /// `prefix` holds what the read of an indexer has saved already, and takes the receiver that
    /// [`Self::save_coalescing_receiver`] saves.
    fn check_coalescing_target(
        &mut self,
        read: &mut BoundExpr,
        syntax: &Expr,
        prefix: &mut Vec<BoundExpr>,
        spilled: &mut Vec<BoundExpr>,
    ) -> Option<BoundExpr> {
        let at = syntax.span;
        if let Some(diagnostic) = self.readonly_return_write(read) {
            self.report(Diagnostic::new(diagnostic, at));
            return None;
        }
        if matches!(syntax.kind, ExprKind::ElementAccess { .. })
            && let BoundExprKind::Call { callee, method: Some(getter), .. } = &read.kind
            && self.is_indexer_read(getter)
            && let BoundExprKind::MethodGroup { receiver, .. } = &callee.kind
        {
            // Whether the setter can be called depends on the receiver that the source names, and on
            // the setter: a `readonly` one accepts a read-only variable (C# 8.0 proposal, Readonly
            // Instance Members, Design).
            let receiver = Self::saved_indexer_receiver(receiver, prefix).unwrap_or(receiver).clone();
            let getter = getter.clone();
            if !self.check_indexer_has_setter(&getter, at)
                || !self.check_indexer_step_receiver(&receiver, &getter, syntax)
            {
                return None;
            }
            return self.capture_coalescing_indexer(read, prefix, spilled, at);
        }
        if !self.check_assignment_target(read, syntax) || read.ty.is_error() {
            return None;
        }
        self.capture_coalescing_place(read, prefix, spilled);
        let mut write = read.clone();
        if let BoundExprKind::PropertyAccess { receiver, setter_declaring_type, name, .. } = &read.kind
            && !self.property_has_setter(setter_declaring_type, name)
        {
            let field = self.auto_property_backing_write(receiver, setter_declaring_type, name)?;
            write.kind = BoundExprKind::FieldAccess {
                receiver: receiver.clone(),
                name: field.name.clone(),
                field: Some(field),
            };
        }
        Some(write)
    }

    /// Saves the receiver of a property or an indexer. A struct that is a value, or the copy of a read-only
    /// variable, is saved in `prefix`, around the whole operation, and both accessors get its address. The
    /// target is evaluated once (C# 8.0 proposal, Null coalescing assignment, Detailed design), so the setter
    /// sees what the getter changes in the struct.
    fn save_coalescing_receiver(
        &self, receiver: BoundExpr, prefix: &mut Vec<BoundExpr>, spilled: &mut Vec<BoundExpr>,
    ) -> BoundExpr {
        let by_value = !matches!(receiver.kind, BoundExprKind::This | BoundExprKind::Base
                | BoundExprKind::BaseOf(_) | BoundExprKind::Temp(_))
            && self.can_be_value_type(&receiver.ty)
            && !self.names_writable_storage(&receiver);
        let receiver = if by_value { Self::spill_named_operand(receiver, prefix) } else { receiver };
        self.pass_saved_receiver(receiver, spilled)
    }

    fn capture_coalescing_place(
        &self, read: &mut BoundExpr, prefix: &mut Vec<BoundExpr>, spilled: &mut Vec<BoundExpr>,
    ) {
        match &mut read.kind {
            BoundExprKind::Local(_) => {}
            // Save the array and its indices separately. When `??=` skips the store, it also
            // skips the array's assignment check (C# 8.0 proposal, Null coalescing
            // assignment, Detailed design, and ECMA-334 2nd ed 19.5, Array covariance).
            // Taking a writable address here would check the element type even on that path
            // (ECMA-335 1st ed III.4.8, ldelema - load address of an element of an array).
            BoundExprKind::ElementAccess { receiver, indices } => {
                **receiver = Self::spill_named_operand(core::mem::replace(receiver, error_expr()), spilled);
                for index in indices {
                    *index = Self::spill_named_operand(core::mem::replace(index, error_expr()), spilled);
                }
            }
            BoundExprKind::FieldAccess { receiver, field: Some(field), .. } => {
                if !field.is_static {
                    **receiver = self.spill_named_receiver(core::mem::replace(receiver, error_expr()), spilled);
                }
            }
            BoundExprKind::PropertyAccess { .. } => {
                self.prepare_property_update(read);
                if let BoundExprKind::PropertyAccess { receiver, .. } = &mut read.kind
                    && !matches!(receiver.kind, BoundExprKind::TypeReference(_))
                {
                    let original = core::mem::replace(&mut **receiver, error_expr());
                    **receiver = self.save_coalescing_receiver(original, prefix, spilled);
                }
            }
            _ => *read = self.capture_compound_target(core::mem::replace(read, error_expr()), spilled),
        }
    }

    /// Use the getter's converted arguments in parameter order. This also shares the
    /// array built for an expanded parameter list between the two accessors.
    fn capture_coalescing_indexer(
        &mut self,
        read: &mut BoundExpr,
        prefix: &mut Vec<BoundExpr>,
        spilled: &mut Vec<BoundExpr>,
        at: Span,
    ) -> Option<BoundExpr> {
        let BoundExprKind::Call { callee, arguments, method: Some(getter) } = &mut read.kind else {
            unreachable!()
        };
        let BoundExprKind::MethodGroup { receiver, .. } = &mut callee.kind else {
            unreachable!()
        };
        **receiver = self.save_coalescing_receiver(core::mem::replace(receiver, error_expr()), prefix, spilled);
        for argument in arguments.iter_mut() {
            *argument = Self::spill_named_operand(core::mem::replace(argument, error_expr()), spilled);
        }
        let accessor = format!("set_{}", getter.name.strip_prefix("get_")?);
        // The setter is chosen by the indices alone, as an indexer store's is: the assigned value
        // has no part in the choice (ECMA-334 2nd ed 14.5.6.2, Indexer access).
        let names = Self::positional_indices(arguments.len());
        let (setter, _, _) =
            self.resolve_indexer_accessor(receiver, &accessor, arguments.clone(), &names, at)?;
        self.check_base_indexer(receiver, &setter, at);
        Some(BoundExpr {
            ty: read.ty.clone(),
            kind: BoundExprKind::IndexerAccess {
                receiver: receiver.clone(),
                indices: arguments.clone(),
                setter,
            },
        })
    }

    fn coalescing_result(
        &mut self,
        place: CoalescingPlace,
        assigned: BoundExpr,
        unwrap: bool,
        span: Span,
    ) -> BoundExpr {
        let CoalescingPlace { read, write, spilled } = place;
        let store = BoundExpr {
            ty: write.ty.clone(),
            kind: BoundExprKind::Assignment {
                operator: AssignmentOperator::Assign,
                target: Box::new(write),
                value: Box::new(assigned),
                checked: self.checked_context,
            },
        };
        if nullable_underlying(&read.ty).is_none() && !self.is_bare_type_parameter(&read.ty) {
            let result = BoundExpr {
                ty: read.ty.clone(),
                kind: BoundExprKind::NullCoalescing {
                    left: Box::new(read),
                    right: Box::new(store),
                },
            };
            return Self::spilling(result, spilled);
        }

        // The inner sequence holds the one read used by both the test and the result.
        // Carry the saved location into that scope at the same temporary indices so
        // the store can still address it after the read.
        let mut inputs = spilled.iter().enumerate().map(|(index, value)| BoundExpr {
            ty: if matches!(value.kind, BoundExprKind::Ref { .. }) {
                TypeSymbol::ByRef(Box::new(value.ty.clone()))
            } else {
                value.ty.clone()
            },
            kind: BoundExprKind::Temp(index as u32),
        }).collect();
        let current = Self::spill_named_operand(read, &mut inputs);
        let test = if self.is_bare_type_parameter(&current.ty) {
            self.convert(current.clone(), &TypeSymbol::Special(SpecialType::Object))
        } else {
            current.clone()
        };
        let condition = self.bind_null_pattern(test, span);
        let choice = BoundExpr {
            ty: current.ty.clone(),
            kind: BoundExprKind::Conditional {
                condition: Box::new(condition),
                when_true: Box::new(store),
                when_false: Box::new(current),
            },
        };
        let result = if unwrap {
            self.nullable_value(choice, span).unwrap_or_else(error_expr)
        } else {
            choice
        };
        Self::spilling(Self::spilling(result, inputs), spilled)
    }
}
