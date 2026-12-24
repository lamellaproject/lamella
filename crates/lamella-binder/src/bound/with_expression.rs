use super::{
    Binder, BoundExpr, BoundExprKind, MemberResolution, MethodReference, Receiver, WritePosition,
    error_expr, qualified_member,
};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::special::SpecialType;
use crate::symbols::{Accessibility, TypeKind};
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use lamella_syntax::ast::{AssignmentOperator, Expr, ExprKind, WithInitializer};
use lamella_syntax::span::Span;
use lamella_syntax::version::Feature;

impl Binder {
    pub(super) fn bind_with_expression(
        &mut self,
        receiver: &Expr,
        keyword: Span,
        members: &[WithInitializer],
    ) -> BoundExpr {
        let before = self.diagnostic_count();
        let value = self.bind_expression(receiver);
        // An anonymous object is copied through its constructor, under a feature
        // of its own. An error in the object itself is the only one to report.
        if self.anonymous_shape(&value.ty).is_some()
            || (value.ty.is_error()
                && matches!(super::without_parentheses(receiver).kind, ExprKind::AnonymousObject(_)))
        {
            return self.bind_anonymous_with(value, receiver, keyword, members).unwrap_or_else(error_expr);
        }
        self.gate_feature(Feature::WithExpression, keyword);
        let copy = self.with_receiver(value, receiver);
        let mut outer = Vec::with_capacity(1);
        let temp = Self::spill_named_operand(copy, &mut outer);
        let mut stores = self.bind_with_members(&temp, members);
        // Each sequence evaluates its operands before opening its own temporary
        // scope. The inner operands can therefore use the outer copy for every
        // store and read it once more after the last store.
        let result = if stores.is_empty() {
            temp
        } else {
            let last = Self::spill_named_operand(temp, &mut stores);
            Self::spilling(last, stores)
        };
        let mut bound = Self::spilling(result, outer);
        if self.with_binding_failed(before) {
            bound.ty = TypeSymbol::Error;
        }
        bound
    }

    // Emission binds the body again without the obsolete regions used
    // for diagnostics. An obsolete member still has a valid assignment
    // target, and the copy keeps its type for the next initializer.
    fn with_binding_failed(&self, before: usize) -> bool {
        self.diagnostics()[before..].iter().any(|diagnostic| {
            diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
                && !matches!(diagnostic.kind,
                    DiagnosticKind::FeatureRequiresLaterVersion { .. } | DiagnosticKind::ObsoleteError { .. })
        })
    }

    fn with_receiver(&mut self, receiver: BoundExpr, syntax: &Expr) -> BoundExpr {
        if matches!(receiver.kind, BoundExprKind::MethodGroup { .. })
            || matches!(receiver.ty, TypeSymbol::Special(SpecialType::Null | SpecialType::Void))
        {
            self.report(Diagnostic::new(DiagnosticKind::WithReceiverNeedsType, syntax.span));
            return error_expr();
        }
        if receiver.ty.is_error() {
            return error_expr();
        }
        let ty = receiver.ty.clone();
        let receiver = self.require_non_type(syntax, receiver);
        if self.is_value_type(&ty)
            || self.constraints_of_type_parameter(&ty).is_some_and(|constraints| constraints.value_type)
        {
            self.gate_feature(Feature::WithOnStructs, syntax.span);
            return error_expr();
        }
        let Some(method) = self.record_clone_slot(&self.lookup_type_of(&ty)) else {
            self.report(Diagnostic::new(
                DiagnosticKind::InvalidWithReceiver(self.short_type_display(&ty)),
                syntax.span,
            ));
            // Keep a known type for independent errors in the member list.
            return receiver;
        };
        if receiver.ty.is_error() {
            return error_expr();
        }
        Self::with_record_copy(receiver, method)
    }

    /// Find the record's own public, parameterless clone, including on a
    /// constructed type from a referenced assembly (C# 9.0 proposal, Records,
    /// Copy and Clone members). The inherited slot can return a base record.
    fn record_clone_slot(&self, declaring: &TypeSymbol) -> Option<MethodReference> {
        let mut chain = self.model.base_class_chain(declaring);
        let info = chain.next()?.info?;
        if info.kind != TypeKind::Class {
            return None;
        }
        let mut slots = info.methods_named("<Clone>$").filter(|method| {
            method.accessibility == Accessibility::Public
                && !method.is_static
                && !method.is_vararg
                && method.type_parameters.is_empty()
                && method.parameters.is_empty()
        });
        let slot = slots.next()?;
        if slots.next().is_some()
            || !(info.is_sealed || slot.is_virtual || slot.is_override || slot.is_abstract)
            || (&slot.return_type != declaring && !chain.any(|base| base.ty == slot.return_type))
        {
            return None;
        }
        Some(MethodReference {
            declaring_type: declaring.clone(),
            name: slot.name.clone(),
            parameters: Vec::new(),
            return_type: slot.return_type.clone(),
            is_static: false,
            is_vararg: false,
            instantiation: None,
            declaring_instantiation: self.declaring_instantiation_with_result(
                declaring,
                &slot.name,
                &[],
                Some(&slot.return_type),
            ),
        })
    }

    /// The clone runs before the result is converted to the receiver's
    /// static type (C# 9.0 proposal, Records, `with` expression). A type
    /// parameter constrained to a record keeps its own type here.
    fn with_record_copy(receiver: BoundExpr, method: MethodReference) -> BoundExpr {
        let ty = receiver.ty.clone();
        let callee = BoundExpr {
            kind: BoundExprKind::MethodGroup {
                receiver_is_explicit: true,
                receiver: Box::new(receiver),
                name: method.name.clone(),
            },
            ty: TypeSymbol::Error,
        };
        let call = BoundExpr {
            ty: method.return_type.clone(),
            kind: BoundExprKind::Call {
                callee: Box::new(callee),
                arguments: Vec::new(),
                method: Some(method),
            },
        };
        if call.ty == ty {
            return call;
        }
        BoundExpr {
            kind: BoundExprKind::Cast { operand: Box::new(call), checked: false },
            ty,
        }
    }

    /// Bind the assignments in source order. Only the member name refers
    /// to the copy. The value sees the enclosing scope (C# 9.0 proposal,
    /// Records, `with` expression).
    fn bind_with_members(&mut self, copy: &BoundExpr, members: &[WithInitializer]) -> Vec<BoundExpr> {
        let mut seen = BTreeSet::new();
        let mut stores = Vec::with_capacity(members.len() + 1);
        for member in members {
            let Some(name) = &member.name else {
                self.with_invalid_initializer(copy, &member.value);
                continue;
            };
            let before = self.diagnostic_count();
            let target = self.with_member_target(copy, name, name.span);
            let value = self.with_member_value(&member.value, &target.ty);
            if !self.errors_since(before) && !seen.insert(&name.text) {
                self.report(Diagnostic::new(
                    DiagnosticKind::DuplicateMemberInitializer(name.text.clone()),
                    name.span,
                ));
            }
            stores.push(BoundExpr {
                ty: target.ty.clone(),
                kind: BoundExprKind::Assignment {
                    operator: AssignmentOperator::Assign,
                    target: Box::new(target),
                    value: Box::new(value),
                    checked: self.checked_context,
                },
            });
        }
        stores
    }

    fn with_invalid_initializer(&mut self, copy: &BoundExpr, syntax: &Expr) {
        self.report(Diagnostic::new(DiagnosticKind::InvalidInitializerDeclarator, syntax.span));
        if let ExprKind::Name { name, .. } = &syntax.kind {
            self.with_member_target(copy, name, syntax.span);
        } else {
            self.bind_expression(syntax);
        }
    }

    fn with_member_value(&mut self, syntax: &Expr, ty: &TypeSymbol) -> BoundExpr {
        if let Some(value) = self.bind_target_typed(syntax, ty) {
            return value;
        }
        if ty.is_error() {
            return self.bind_expression(syntax);
        }
        let value = self.bind_convertible(syntax);
        self.convert_at(value, syntax, ty)
    }

    fn with_member_target(&mut self, copy: &BoundExpr, name: &str, span: Span) -> BoundExpr {
        if copy.ty.is_error() {
            return error_expr();
        }
        let member = match self.lookup_member(&copy.ty, name, None) {
            Ok(member) => member,
            Err(kind) => {
                self.report(Diagnostic::new(kind, span));
                return error_expr();
            }
        };
        let (owner, access, is_static) = match &member {
            MemberResolution::Field(field) => (&field.declaring_type, field.accessibility, field.is_static),
            MemberResolution::Event { declaring_type, event } => {
                (declaring_type, event.accessibility, event.is_static)
            }
            MemberResolution::Property { declaring_type, accessibility, is_static, .. } => {
                (declaring_type, *accessibility, *is_static)
            }
            MemberResolution::MethodGroup => {
                self.report(Diagnostic::new(self.with_method_error(&copy.ty, name), span));
                return error_expr();
            }
            MemberResolution::NoSuchMember(_) | MemberResolution::Unknown => {
                self.with_missing_member(&copy.ty, name, span);
                return error_expr();
            }
        };
        let before = self.diagnostic_count();
        self.check_accessible(owner, access, name, span);
        if self.errors_since(before) {
            return error_expr();
        }
        self.check_protected_qualifier(
            owner, access, is_static, Receiver::Instance, &copy.ty, name, None, span,
        );
        self.check_static_instance(Receiver::Instance, is_static, owner, name, span);
        if self.errors_since(before) {
            return error_expr();
        }
        let target = match member {
            MemberResolution::Field(field) => BoundExpr {
                ty: self.field_reference_type(&field),
                kind: BoundExprKind::FieldAccess {
                    receiver: Box::new(copy.clone()),
                    name: name.into(),
                    field: Some(field),
                },
            },
            MemberResolution::Property { declaring_type, ty, .. } => {
                self.with_property_target(copy, &declaring_type, name, span, ty)
            }
            MemberResolution::Event { declaring_type, .. } => {
                return self.bind_event_value(&declaring_type, name, span);
            }
            _ => return error_expr(),
        };
        let syntax = Expr::name(name, span);
        self.check_obsolete_member_use(&target, &syntax);
        if target.ty.is_error()
            || !self.check_variable(&target, &syntax, WritePosition::Assignment)
            || self.with_binding_failed(before)
        {
            return error_expr();
        }
        target
    }

    fn with_missing_member(&mut self, ty: &TypeSymbol, name: &str, span: Span) {
        let kind = if let Some(nested) = self.nested_type_member(&self.lookup_type_of(ty), name, &[]) {
            if !self.check_type_is_accessible(&nested, span) {
                return;
            }
            self.report(Diagnostic::new(
                DiagnosticKind::NestedTypeThroughInstance {
                    name: name.into(), qualified: self.short_type_display(&nested),
                },
                span,
            ));
            DiagnosticKind::InvalidInitializerMember(name.into())
        } else {
            DiagnosticKind::MemberNotFound {
                type_name: self.short_type_display(ty), member: name.into(),
            }
        };
        self.report(Diagnostic::new(kind, span));
    }

    fn with_method_error(&self, ty: &TypeSymbol, name: &str) -> DiagnosticKind {
        let mut inaccessible = None;
        for (owner, info) in self.model.base_class_chain(&self.lookup_type_of(ty)).resolved() {
            for method in info.methods_named(name).filter(|method| !method.is_accessor) {
                if self.is_accessible(&owner, method.accessibility) {
                    return DiagnosticKind::InvalidInitializerMember(name.into());
                }
                inaccessible.get_or_insert_with(|| Self::quote_method_candidate(&owner, method));
            }
        }
        match inaccessible {
            Some(member) => DiagnosticKind::Inaccessible { member },
            None => DiagnosticKind::InvalidInitializerMember(name.into()),
        }
    }

    /// The copy is in its construction phase at this setter. Binding the
    /// value separately keeps that permission local to this target
    /// (C# 9.0 proposal, Init Only Setters, init accessors).
    fn with_property_target(
        &mut self,
        copy: &BoundExpr,
        declaring: &TypeSymbol,
        name: &str,
        span: Span,
        ty: TypeSymbol,
    ) -> BoundExpr {
        let (getter, setter) = self.property_accessor_declarers(&copy.ty, name);
        if matches!(ty, TypeSymbol::ByRef(_)) {
            self.report(Diagnostic::new(
                DiagnosticKind::FeatureNotInThisBuild {
                    feature: "a reference property in a `with` initializer".into(),
                    permitted_by: self.language_version,
                    instead: None,
                },
                span,
            ));
            return error_expr();
        }
        if !self.property_has_setter(&setter, name) {
            self.report(Diagnostic::new(
                DiagnosticKind::PropertyCannotBeAssigned {
                    property: qualified_member(declaring, name),
                },
                span,
            ));
            return error_expr();
        }
        if self.property_is_init(&setter, name) {
            self.gate_feature(Feature::InitOnlySetters, span);
            if matches!(setter, TypeSymbol::Instantiation { .. })
                && self.language_version.supports(Feature::InitOnlySetters)
            {
                self.report(Diagnostic::new(
                    DiagnosticKind::FeatureNotInThisBuild {
                        feature: "an init setter on a constructed type in a `with` initializer".into(),
                        permitted_by: self.language_version,
                        instead: None,
                    },
                    span,
                ));
                return error_expr();
            }
        }
        let (get_args, set_args) = self.property_accessor_instantiations(&getter, &setter, name, &ty);
        Self::property_access(copy.clone(), getter, setter, get_args, set_args, name, ty)
    }
}
