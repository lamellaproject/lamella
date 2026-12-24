//! Bind indexes and ranges to ordinary conversions, constructors and calls.

use super::{
    Binder, BoundExpr, BoundExprKind, MemberResolution, MethodInstantiation, MethodReference, ReceiverUse,
    argument_names, compound_binary_operator, definition_of, error_expr, hiding, indexer_display,
    integer_literal, is_applicable_at, member_declaring_type, without_parentheses,
};
use crate::conversion::nullable_underlying;
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::special::SpecialType;
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::ControlFlow::{self, Break, Continue};
use lamella_syntax::ast::{
    Argument, AssignmentOperator, BinaryOperator, Expr, ExprKind, Literal, PostfixOperator, UnaryOperator,
};
use lamella_syntax::span::Span;
use lamella_syntax::version::{Feature, LanguageVersion};

pub(super) enum Step {
    Prefix(UnaryOperator),
    Postfix(PostfixOperator),
}

fn range_type_symbol(name: &str) -> TypeSymbol {
    TypeSymbol::Named([Box::from("System"), Box::from(name)].into())
}

// Keep the converted distance for a direct caret. An explicit Index
// constructor can throw on a negative distance, so keep the call unless
// the distance is a nonnegative constant and the direction is known
// (C# 8.0 proposal, Ranges, Runtime behavior and Implicit Index support).
enum RangeOperand {
    FromStart(BoundExpr),
    FromEnd(BoundExpr),
    Stored(BoundExpr),
}

impl RangeOperand {
    fn from_index(binder: &Binder, index: BoundExpr, syntax: Option<&Expr>) -> Self {
        match &index.kind {
            BoundExprKind::ObjectCreation {
                constructor: Some(ctor), arguments, initializer: None,
            } if let [distance, direction] = &arguments[..]
                && ctor.parameters == [
                    TypeSymbol::Special(SpecialType::Int32),
                    TypeSymbol::Special(SpecialType::Boolean),
                ]
                && let Some(Literal::Boolean(end)) = binder.constant_value(direction)
                && (syntax.is_some_and(|expr| matches!(without_parentheses(expr).kind, ExprKind::IndexFromEnd { .. }))
                    || binder.constant_int_value(distance).is_some_and(|n| n >= 0)) =>
            {
                if end { Self::FromEnd(distance.clone()) } else { Self::FromStart(distance.clone()) }
            }
            BoundExprKind::Call { arguments, method: Some(method), .. }
                if &*method.name == "op_Implicit" && method.declaring_type == index.ty
                    && method.parameters == [TypeSymbol::Special(SpecialType::Int32)]
                    && let [distance] = &arguments[..] =>
            {
                Self::FromStart(distance.clone())
            }
            _ => Self::Stored(index),
        }
    }

    fn spill(self, spills: &mut Vec<BoundExpr>) -> Self {
        match self {
            Self::FromStart(value) => Self::FromStart(Binder::spill_named_operand(value, spills)),
            Self::FromEnd(value) => Self::FromEnd(Binder::spill_named_operand(value, spills)),
            Self::Stored(value) => Self::Stored(Binder::spill_named_operand(value, spills)),
        }
    }
}

impl Binder {
    // For a qualified name, diagnose the missing member of a known namespace
    // (ECMA-334 2nd ed 10.8, Namespace and type names). A local type or
    // namespace named System can supply its own Index and Range.
    pub(super) fn missing_range_type_name(&mut self, ty: &TypeSymbol, span: Span) -> bool {
        let TypeSymbol::Named(parts) = ty else { return false };
        let [first, .., name] = &parts[..] else { return false };
        if !matches!(&**name, "Index" | "Range") || self.model.get("System", name).is_some() {
            return false;
        }
        let system = if lamella_syntax::ast::alias_qualifier(first).is_some() {
            self.language_version.supports(Feature::NamespaceAlias)
                && self.without_alias_qualifier(ty).as_ref() == Some(&range_type_symbol(name))
        } else if parts.len() != 2 {
            false
        } else if let Some(target) = self.visible_alias_target(first) {
            self.aliased_namespace(&target).as_deref() == Some("System")
        } else {
            &**first == "System"
                && self.named_type_in_scope(first).is_none()
                && self.resolve_partial_namespace(first).as_deref() == Some("System")
        };
        if !system || self.type_named_in("System", name) {
            return false;
        }
        self.report(Diagnostic::new(
            DiagnosticKind::NamespaceMemberNotFound {
                namespace: "System".into(),
                name: name.clone(),
            },
            super::member_name_span(span, name),
        ));
        true
    }

    fn range_type(&mut self, name: &str, span: Span) -> TypeSymbol {
        let ty = range_type_symbol(name);
        if self.type_info_of(&ty).is_some() {
            return ty;
        }
        self.report(Diagnostic::new(
            DiagnosticKind::PredefinedTypeMissing { full_name: ty.to_string().into() },
            span,
        ));
        TypeSymbol::Error
    }

    fn missing_lifted_range_type(&mut self, name: &str, span: Span) {
        self.report(Diagnostic::new(
            DiagnosticKind::TypeArgumentMustBeValueType {
                argument: name.into(),
                parameter: "T".into(),
                declaration: "Nullable<T>".into(),
            },
            span,
        ));
    }

    fn missing_range_member(&mut self, member: &str, span: Span) -> BoundExpr {
        self.report(Diagnostic::new(DiagnosticKind::MissingRangeMember(member.into()), span));
        error_expr()
    }

    fn range_constructor(
        &mut self,
        ty: TypeSymbol,
        arguments: Vec<BoundExpr>,
        span: Span,
    ) -> BoundExpr {
        let parameters: Vec<_> = arguments.iter().map(|a| a.ty.clone()).collect();
        let constructor = self.constructor_taking(&ty, &parameters);
        // Keep the converted arguments when only the constructor is missing.
        // A write can still target a read-only string indexer.
        let ty = if constructor.is_some() {
            ty
        } else {
            self.missing_range_member(&format!("{ty}..ctor"), span);
            TypeSymbol::Error
        };
        BoundExpr {
            kind: BoundExprKind::ObjectCreation {
                constructor,
                arguments,
                initializer: None,
            },
            ty,
        }
    }

    fn make_index(&mut self, value: BoundExpr, from_end: bool, span: Span) -> BoundExpr {
        let direction = BoundExpr {
            kind: BoundExprKind::Literal(Literal::Boolean(from_end)),
            ty: TypeSymbol::Special(SpecialType::Boolean),
        };
        self.range_constructor(range_type_symbol("Index"), vec![value, direction], span)
    }

    pub(super) fn bind_from_end(&mut self, operand: &Expr, span: Span) -> BoundExpr {
        self.bind_index_value(operand, span).0
    }

    // Keep the lifting decision even when Index is missing. The enclosing
    // range can then report its own missing nullable type at its own span.
    fn bind_index_value(&mut self, operand: &Expr, span: Span) -> (BoundExpr, bool) {
        let ty = self.range_type("Index", span);
        let distance = TypeSymbol::Special(SpecialType::Int32);
        let value = self.bind_range_operand(operand, &distance, span);
        let lifted = nullable_underlying(&value.ty).is_some();
        let value = self.range_operand(value, distance, span);
        if ty.is_error() && (lifted || value.ty.is_error()) {
            if lifted {
                self.missing_lifted_range_type("Index", span);
            }
            return (self.missing_range_member("System.Index..ctor", span), lifted);
        }
        let index = self.lift_range_operands([value], span, |binder, [distance]| {
            binder.make_index(distance, true, span)
        });
        (index, lifted)
    }

    fn range_endpoint(&mut self, expr: &Expr, lifted: &mut bool) -> BoundExpr {
        let index = range_type_symbol("Index");
        let inner = without_parentheses(expr);
        if let ExprKind::IndexFromEnd { operand, .. } = &inner.kind
            && self.type_info_of(&index).is_none()
        {
            let (value, nullable) = self.bind_index_value(operand, inner.span);
            *lifted |= nullable;
            return value;
        }
        let ty = self.range_type("Index", expr.span);
        let value = self.bind_range_operand(expr, &index, expr.span);
        let nullable = nullable_underlying(&value.ty).is_some();
        *lifted |= nullable;
        if ty.is_error() {
            if nullable {
                self.missing_lifted_range_type("Index", expr.span);
            }
            return error_expr();
        }
        self.range_operand(value, index, expr.span)
    }

    pub(super) fn bind_range(
        &mut self,
        start: Option<&Expr>,
        end: Option<&Expr>,
        span: Span,
    ) -> BoundExpr {
        let ty = self.range_type("Range", span);
        let mut lifted = false;
        let start = start.map(|expr| self.range_endpoint(expr, &mut lifted));
        let end = end.map(|expr| self.range_endpoint(expr, &mut lifted));
        if ty.is_error() {
            if lifted {
                self.missing_lifted_range_type("Range", span);
            }
            return error_expr();
        }
        match (start, end) {
            (Some(a), Some(b)) => self.lift_range_operands([a, b], span, |binder, [a, b]| {
                binder.range_constructor(ty, vec![a, b], span)
            }),
            (Some(a), None) => self.lift_range_operands([a], span, |binder, [a]| {
                binder.make_range(ty, Some(a), None, span)
            }),
            (None, Some(b)) => self.lift_range_operands([b], span, |binder, [b]| {
                binder.make_range(ty, None, Some(b), span)
            }),
            (None, None) => self.make_range(ty, None, None, span),
        }
    }

    // The factories are optional. The two-Index constructor also covers
    // omitted endpoints (C# 8.0 proposal, Ranges, Well-known types and members).
    fn range_factory(&self, ty: &TypeSymbol, name: &str, parameters: &[TypeSymbol]) -> bool {
        let Some(info) = self.type_info_of(ty) else { return false };
        if name == "get_All" {
            return info.find_property("All").is_some_and(|property| {
                property.is_static && property.has_getter && property.ty == *ty
                    && self.is_accessible(ty, property.getter_accessibility.unwrap_or(property.accessibility))
            });
        }
        info.methods_named(name).any(|method| {
            method.is_static && method.type_parameters.is_empty() && !method.is_vararg
                && method.parameters == parameters && method.return_type == *ty
                && self.is_accessible(ty, method.accessibility)
        })
    }

    fn make_range(
        &mut self,
        ty: TypeSymbol,
        start: Option<BoundExpr>,
        end: Option<BoundExpr>,
        span: Span,
    ) -> BoundExpr {
        let index = range_type_symbol("Index");
        let (name, parameters) = if start.is_some() {
            ("StartAt", vec![index.clone()])
        } else if end.is_some() {
            ("EndAt", vec![index.clone()])
        } else {
            ("get_All", Vec::new())
        };
        if self.range_factory(&ty, name, &parameters) {
            let arguments = start.into_iter().chain(end).collect();
            return self.bcl_call(&ty, name, parameters, arguments, &ty);
        }
        if self.constructor_taking(&ty, &[index.clone(), index]).is_none() {
            return self.missing_range_member("System.Range..ctor", span);
        }
        let zero = BoundExpr {
            kind: BoundExprKind::Literal(integer_literal(0)),
            ty: TypeSymbol::Special(SpecialType::Int32),
        };
        let start = start.unwrap_or_else(|| self.make_index(zero.clone(), false, span));
        if start.ty.is_error() {
            return error_expr();
        }
        let end = end.unwrap_or_else(|| self.make_index(zero, true, span));
        if end.ty.is_error() {
            return error_expr();
        }
        self.range_constructor(ty, vec![start, end], span)
    }

    fn bind_range_operand(&mut self, expr: &Expr, target: &TypeSymbol, span: Span) -> BoundExpr {
        let kind = match without_parentheses(expr).kind {
            ExprKind::Lambda { .. } => DiagnosticKind::LambdaNeedsDelegateTarget {
                type_name: self.short_type_display(target),
            },
            ExprKind::AnonymousMethod { .. } => {
                DiagnosticKind::AnonymousMethodRangeOperand(self.short_type_display(target))
            }
            _ => {
                let value = self.bind_arm(expr);
                return self.require_non_type(expr, value);
            }
        };
        self.report(Diagnostic::new(kind, span));
        error_expr()
    }

    // A distance converts to int and a range endpoint converts to Index
    // (C# 8.0 proposal, Ranges, System.Index and System.Range). Apply a
    // user conversion before saving the operand so its effects occur once.
    fn range_operand(&mut self, value: BoundExpr, target: TypeSymbol, span: Span) -> BoundExpr {
        if matches!(value.kind, BoundExprKind::MethodGroup { .. }) {
            self.check_assignable(&value, &target, span);
            return error_expr();
        }
        if value.ty.is_error() || target.is_error() {
            return error_expr();
        }
        if let Some(source) = nullable_underlying(&value.ty) {
            if *source == target {
                return value;
            }
            let lifted = self.nullable_of(&target);
            if self.user_conversion(&value.ty, &lifted, "op_Implicit").is_some() {
                return self.apply_conversion(value, &lifted, span);
            }
            let parameter = if self.converts(source, &target) {
                target
            } else if self.converts(source, &lifted) {
                lifted
            } else {
                return self.range_conversion_error(&value.ty, &lifted, span);
            };
            return self.lift_range_operands([value], span, |binder, [inner]| {
                binder.apply_conversion(inner, &parameter, span)
            });
        }
        if !self.assignable(&value, &target) {
            return self.range_conversion_error(&value.ty, &target, span);
        }
        self.apply_conversion(value, &target, span)
    }

    fn range_conversion_error(
        &mut self,
        from: &TypeSymbol,
        to: &TypeSymbol,
        span: Span,
    ) -> BoundExpr {
        let kind = if *from == TypeSymbol::Special(SpecialType::Null) {
            DiagnosticKind::CannotConvertNullToValueType { to: self.short_type_display(to) }
        } else {
            DiagnosticKind::NoImplicitConversion {
                from: from.to_string().into(),
                to: to.to_string().into(),
            }
        };
        self.report(Diagnostic::new(kind, span));
        error_expr()
    }

    // Evaluate both endpoints of a range (C# 8.0 proposal, Ranges, System.Range)
    // from left to right (ECMA-334 2nd ed 14.2, Operators). Save both before
    // testing HasValue so a null first operand cannot skip the second.
    fn lift_range_operands<const N: usize>(
        &mut self,
        operands: [BoundExpr; N],
        span: Span,
        build: impl FnOnce(&mut Self, [BoundExpr; N]) -> BoundExpr,
    ) -> BoundExpr {
        if operands.iter().any(|v| v.ty.is_error()) {
            return error_expr();
        }
        if operands.iter().all(|v| nullable_underlying(&v.ty).is_none()) {
            return build(self, operands);
        }
        let mut present = None;
        let mut spills = Vec::with_capacity(N);
        let values = operands.map(|operand| {
            let temp = BoundExpr {
                kind: BoundExprKind::Temp(spills.len() as u32),
                ty: operand.ty.clone(),
            };
            spills.push(operand);
            if nullable_underlying(&temp.ty).is_none() {
                return temp;
            }
            let flag = self.member_access_of(temp.clone(), "HasValue", span);
            present = Some(match present.take() {
                None => flag,
                Some(left) => self.binary_node(
                    BinaryOperator::BitwiseAnd, left, flag, TypeSymbol::Special(SpecialType::Boolean),
                ),
            });
            self.nullable_value(temp, span).unwrap_or_else(error_expr)
        });
        if values.iter().any(|v| v.ty.is_error()) {
            return error_expr();
        }
        let result = build(self, values);
        if result.ty.is_error() {
            return result;
        }
        let ty = if nullable_underlying(&result.ty).is_some() {
            result.ty.clone()
        } else {
            self.nullable_of(&result.ty)
        };
        let value = BoundExpr {
            kind: BoundExprKind::Conditional {
                condition: Box::new(present.expect("a nullable operand supplies the condition")),
                when_true: Box::new(self.convert(result, &ty)),
                when_false: Box::new(BoundExpr {
                    kind: BoundExprKind::DefaultValue(ty.clone()),
                    ty: ty.clone(),
                }),
            },
            ty,
        };
        Self::spilling(value, spills)
    }

    fn range_member(
        &self,
        ty: &TypeSymbol,
        name: &str,
        parameters: &[TypeSymbol],
        result: &TypeSymbol,
    ) -> Option<MethodReference> {
        let info = self.type_info_of(ty)?;
        let method = info.methods_named(name).find(|method| {
            !method.is_static && !method.is_vararg && method.type_parameters.is_empty()
                && method.parameters == parameters && method.return_type == *result
                && self.is_accessible(ty, method.accessibility)
        })?;
        Some(MethodReference {
            declaring_type: ty.clone(),
            name: method.name.clone(),
            parameters: method.parameters.clone(),
            return_type: method.return_type.clone(),
            is_static: false,
            is_vararg: false,
            instantiation: None,
            declaring_instantiation: self.declaring_instantiation_of(ty, name, parameters),
        })
    }

    fn range_call(receiver: BoundExpr, method: MethodReference, arguments: Vec<BoundExpr>) -> BoundExpr {
        let callee = BoundExpr {
            kind: BoundExprKind::MethodGroup {
                receiver_is_explicit: false,
                receiver: Box::new(receiver),
                name: method.name.clone(),
            },
            ty: TypeSymbol::Error,
        };
        BoundExpr {
            ty: method.return_type.clone(),
            kind: BoundExprKind::Call {
                callee: Box::new(callee),
                arguments,
                method: Some(method),
            },
        }
    }

    fn range_difference(left: BoundExpr, right: BoundExpr) -> BoundExpr {
        BoundExpr {
            kind: BoundExprKind::Binary {
                operator: BinaryOperator::Subtract,
                left: Box::new(left),
                right: Box::new(right),
                checked: false,
            },
            ty: TypeSymbol::Special(SpecialType::Int32),
        }
    }

    fn index_offset(operand: RangeOperand, length: BoundExpr, get_offset: MethodReference) -> BoundExpr {
        match operand {
            RangeOperand::FromStart(value) => value,
            RangeOperand::FromEnd(value) => Self::range_difference(length, value),
            RangeOperand::Stored(index) => Self::range_call(index, get_offset, vec![length]),
        }
    }

    /// Saves the receiver of an implicit index or range. The length, the indexer and `Slice` all run on
    /// the one that is saved, before the index is evaluated (C# 8.0 proposal, Ranges, Implicit Index
    /// support). A read-only variable of a struct type keeps its value, so they run on a copy of it
    /// (C# 8.0 proposal, Readonly Instance Members, Design). A `readonly` member needs that copy too, for
    /// the index can change the variable.
    fn save_pattern_receiver(&self, receiver: BoundExpr, spills: &mut Vec<BoundExpr>) -> BoundExpr {
        if matches!(self.receiver_use(&receiver, || false), ReceiverUse::Original) {
            self.spill_named_receiver(receiver, spills)
        } else {
            Self::spill_named_operand(receiver, spills)
        }
    }

    /// Hands a saved receiver to an inner sequence. A struct that was saved by value goes there by its
    /// address: what the length's getter changes in it is seen by the indexer and by `Slice`, because
    /// the receiver is evaluated once (C# 8.0 proposal, Ranges, Implicit Index support and Implicit Range
    /// support).
    pub(super) fn pass_saved_receiver(&self, receiver: BoundExpr, spills: &mut Vec<BoundExpr>) -> BoundExpr {
        let by_value = matches!(receiver.kind, BoundExprKind::Temp(_))
            && (self.is_value_type(&receiver.ty)
                || self.is_bare_type_parameter(&receiver.ty) && !self.known_to_be_reference_type(&receiver.ty));
        if !by_value {
            return self.spill_named_receiver(receiver, spills);
        }
        let stored = Self::spill_named_operand(Self::as_input_reference(receiver), spills);
        let BoundExprKind::Ref { operand, .. } = stored.kind else { unreachable!() };
        *operand
    }

    /// Warns for a member that runs on the copy of a readonly member's instance (CS8656; C# 8.0
    /// proposal, Readonly Instance Members, Summary).
    fn warn_pattern_copy(&mut self, receiver: &BoundExpr, member: &MethodReference, span: Span) {
        let usage = self.receiver_use(receiver, || match member.name.strip_prefix("get_") {
            Some(name) if !self.is_indexer_read(member) => {
                self.readonly_property(&member.declaring_type, name).getter.receiver
            }
            _ => member.has_readonly_receiver(&self.model),
        });
        self.warn_this_copy(receiver, &usage, span, |binder| match member.name.strip_prefix("get_") {
            Some(_) if binder.is_indexer_read(member) => {
                format!("{}.{}.get", member.declaring_type, indexer_display(&member.parameters)).into()
            }
            Some(name) => format!("{}.{name}.get", member.declaring_type).into(),
            None => binder.ref_call_display(member, 0, false).0,
        });
    }

    fn pattern_length(&mut self, receiver: BoundExpr, getter: Option<MethodReference>, span: Span) -> BoundExpr {
        match getter {
            Some(method) => Self::range_call(receiver, method, Vec::new()),
            None => self.member_access_of(receiver, "Length", span),
        }
    }

    fn pattern_offset(
        &mut self,
        receiver: &BoundExpr,
        index: BoundExpr,
        syntax: &Expr,
        getter: Option<MethodReference>,
        spills: &mut Vec<BoundExpr>,
    ) -> BoundExpr {
        let int = TypeSymbol::Special(SpecialType::Int32);
        let Some(get_offset) = self.range_member(&index.ty, "GetOffset", core::slice::from_ref(&int), &int)
        else {
            return self.missing_range_member("System.Index.GetOffset", syntax.span);
        };
        let mut operand = RangeOperand::from_index(self, index, Some(syntax));
        // For a direct caret on an array the length is the left operand
        // of the subtraction. A null array then throws before the distance
        // runs. Save the distance first for the implicit indexer
        // (C# 8.0 proposal, Ranges, Implicit Index support).
        if !matches!(receiver.ty, TypeSymbol::Array { .. })
            || !matches!(without_parentheses(syntax).kind, ExprKind::IndexFromEnd { .. })
        {
            operand = operand.spill(spills);
        }
        let length = self.pattern_length(receiver.clone(), getter, syntax.span);
        Self::index_offset(operand, length, get_offset)
    }

    fn range_element(
        &mut self,
        receiver: BoundExpr,
        index: BoundExpr,
        syntax: &Expr,
        element: TypeSymbol,
        span: Span,
    ) -> BoundExpr {
        if self.property_place == Some(span) && receiver.ty == TypeSymbol::Special(SpecialType::String) {
            return Self::non_ref_indexer_place(receiver, element);
        }
        let mut spills = Vec::new();
        let receiver = self.spill_named_receiver(receiver, &mut spills);
        let offset = self.pattern_offset(&receiver, index, syntax, None, &mut spills);
        if offset.ty.is_error() {
            return error_expr();
        }
        let structure = !matches!(element, TypeSymbol::Special(_))
            && (self.is_value_type(&element) || self.satisfies_value_type_constraint(&element));
        let by_ref = matches!(receiver.ty, TypeSymbol::Array { .. })
            && (self.property_place == Some(span) || structure);
        let access = BoundExpr {
            kind: BoundExprKind::ElementAccess {
                receiver: Box::new(receiver),
                indices: vec![offset],
            },
            ty: element,
        };
        if by_ref {
            Self::range_place(access, spills)
        } else {
            Self::spilling(access, spills)
        }
    }

    // A non-ref indexer cannot supply an address (ECMA-334 7th ed
    // 15.9, Indexers). For a rejected target, keep the property
    // classification visible to the reference check. The index is
    // already bound and no getter call is needed.
    fn non_ref_indexer_place(receiver: BoundExpr, ty: TypeSymbol) -> BoundExpr {
        BoundExpr {
            ty,
            kind: BoundExprKind::PropertyAccess {
                declaring_type: receiver.ty.clone(),
                setter_declaring_type: receiver.ty.clone(),
                receiver: Box::new(receiver),
                getter_instantiation: None,
                setter_instantiation: None,
                name: "this[int]".into(),
            },
        }
    }

    fn failed_string_index(target: &BoundExpr) -> bool {
        target.ty.is_error() && matches!(&target.kind,
            BoundExprKind::PropertyAccess { receiver, .. }
                if receiver.ty == TypeSymbol::Special(SpecialType::String))
    }

    fn string_place_error(&mut self, span: Span) -> BoundExpr {
        self.report(Diagnostic::new(
            DiagnosticKind::PropertyCannotBeAssigned { property: "string.this[int]".into() },
            span,
        ));
        error_expr()
    }

    // Keep the captures inside the address so a reference or a field
    // of a structure still denotes the original element. A plain read
    // of a reference element must allow a covariant array (ECMA-334
    // 2nd ed 14.5.6.1, Array access, and 19.5, Array covariance).
    fn range_place(element: BoundExpr, spills: Vec<BoundExpr>) -> BoundExpr {
        let ty = TypeSymbol::ByRef(Box::new(element.ty.clone()));
        let address = BoundExpr {
            kind: BoundExprKind::AddressOf { operand: Box::new(element) },
            ty: ty.clone(),
        };
        Self::deref_ref_return(Self::spilling(address, spills), &ty)
    }

    fn captured_element(target: &BoundExpr) -> Option<(&[BoundExpr], &BoundExpr)> {
        let sequence = match &target.kind {
            BoundExprKind::Dereference { operand } => operand.as_ref(),
            _ => target,
        };
        let BoundExprKind::Sequence { spilled, value } = &sequence.kind else { return None };
        let element = match &value.kind {
            BoundExprKind::AddressOf { operand } => operand.as_ref(),
            _ => value.as_ref(),
        };
        Some((spilled, element))
    }

    /// Whether a saved indexer read holds its receiver alone. The implicit indexer saves the distance
    /// too (C# 8.0 proposal, Ranges, Implicit Index support), so this is the read of a declared indexer
    /// on storage that the getter must not change, and its step is bound as any other indexer's.
    fn saves_only_the_receiver(value: &BoundExpr, spilled: &[BoundExpr]) -> bool {
        let BoundExprKind::Call { callee, .. } = &value.kind else { return false };
        let BoundExprKind::MethodGroup { receiver, .. } = &callee.kind else { return false };
        spilled.len() == 1 && Self::saved_indexer_receiver(receiver, spilled).is_some()
    }

    // The element is a variable inside the sequence that saves its
    // receiver. Keep the step there so that the emitter can load the
    // element, apply the operator and check the store in that order
    // (ECMA-334 2nd ed 14.5.9, Postfix increment and decrement operators,
    // and 14.6.5, Prefix increment and decrement operators).
    pub(super) fn bind_range_step(
        &mut self,
        step: Step,
        operand: &mut BoundExpr,
        syntax: &Expr,
        before: usize,
        span: Span,
    ) -> Option<BoundExpr> {
        if !matches!(without_parentheses(syntax).kind, ExprKind::ElementAccess { .. }) {
            return None;
        }
        let (name, symbol) = match step {
            Step::Prefix(UnaryOperator::PreIncrement) | Step::Postfix(PostfixOperator::Increment) => ("op_Increment", "++"),
            Step::Prefix(UnaryOperator::PreDecrement) | Step::Postfix(PostfixOperator::Decrement) => ("op_Decrement", "--"),
            _ => return None,
        };
        if Self::failed_string_index(operand) {
            return Some(self.string_place_error(without_parentheses(syntax).span));
        }
        let BoundExprKind::Sequence { spilled, value } = &operand.kind else { return None };
        if Self::saves_only_the_receiver(value, spilled) {
            return None;
        }
        let implicit = matches!(&value.kind, BoundExprKind::Call { method: Some(getter), .. }
            if getter.parameters == [TypeSymbol::Special(SpecialType::Int32)] && self.is_indexer_read(getter));
        // The step writes through the receiver as it is written, not through the one that is saved.
        if implicit && !self.check_step_operand(operand, syntax, before) {
            return Some(error_expr());
        }
        let BoundExprKind::Sequence { spilled, value } = &mut operand.kind else { return None };
        let postfix = matches!(step, Step::Postfix(_));
        if implicit {
            let at = without_parentheses(syntax).span;
            let bound = self.bind_indexer_step(value, name, postfix, span, at).unwrap_or_else(|| {
                self.report_unary(symbol, &value.ty, span);
                error_expr()
            });
            return Some(Self::spilling(bound, spilled.clone()));
        }
        let BoundExprKind::ElementAccess { receiver, .. } = &value.kind else { return None };
        if receiver.ty == TypeSymbol::Special(SpecialType::String) {
            return Some(self.string_place_error(without_parentheses(syntax).span));
        }
        if !matches!(receiver.kind, BoundExprKind::Temp(_)) || !matches!(receiver.ty, TypeSymbol::Array { .. }) {
            return None;
        }
        if !self.check_step_operand(value, syntax, before) {
            return Some(error_expr());
        }
        let ty = &value.ty;
        let mut conversion = None;
        if let TypeSymbol::Pointer(element) = ty {
            if self.pointer_arithmetic_result(element, ty, span).is_error() {
                return Some(error_expr());
            }
        } else if !super::as_special(ty).is_some_and(SpecialType::is_numeric)
            && !self.is_enum_type(ty) && !self.has_step_operator(ty, name)
        {
            if postfix {
                match self.find_converting_step(ty, name) {
                    Ok(found) => conversion = found.map(Box::new),
                    Err(kind) => {
                        self.report(Diagnostic::new(kind, syntax.span));
                        return Some(error_expr());
                    }
                }
            }
            if conversion.is_none() {
                if let Some(bound) = self.bind_converted_step(value, name, postfix, span) {
                    return Some(Self::spilling(bound, spilled.clone()));
                }
                self.report_unary(symbol, ty, span);
                return Some(error_expr());
            }
        }
        let checked = self.checked_context;
        let kind = match step {
            Step::Prefix(operator) => BoundExprKind::Unary { operator, operand: value.clone(), checked },
            Step::Postfix(operator) => BoundExprKind::Postfix {
                operator, operand: value.clone(), step: conversion, checked,
            },
        };
        Some(Self::spilling(BoundExpr { kind, ty: ty.clone() }, spilled.clone()))
    }

    // bind_assignment_place supplies an empty right side (ExprKind::Error)
    // when deconstruction needs the receiver and index separately. Compute
    // the offset in the receiver's sequence so that the length uses the
    // same receiver. An out variable gives the offset a slot that the
    // index can read after the sequence ends.
    fn range_destination(
        mut receiver: BoundExpr,
        offset: BoundExpr,
        mut spills: Vec<BoundExpr>,
        span: Span,
    ) -> (BoundExpr, BoundExpr) {
        let held = match &mut receiver.kind {
            BoundExprKind::Dereference { operand } => operand.as_mut(),
            BoundExprKind::Temp(_) => &mut receiver,
            _ => return (receiver, Self::spilling(offset, spills)),
        };
        let local = BoundExpr {
            kind: BoundExprKind::Local(format!("<offset>{}", span.start).into()),
            ty: offset.ty.clone(),
        };
        let output = BoundExpr {
            kind: BoundExprKind::Ref { out: true, operand: Box::new(local.clone()) },
            ty: local.ty.clone(),
        };
        let BoundExprKind::Ref { operand, .. } = Self::spill_named_operand(output, &mut spills).kind else {
            unreachable!()
        };
        let save = BoundExpr {
            kind: BoundExprKind::Assignment {
                operator: AssignmentOperator::Assign,
                target: operand,
                value: Box::new(offset),
                checked: false,
            },
            ty: local.ty.clone(),
        };
        let mut steps = vec![save];
        let result = Self::spill_named_operand(held.clone(), &mut steps);
        *held = Self::spilling(Self::spilling(result, steps), spills);
        (receiver, local)
    }

    pub(super) fn bind_range_store(
        &mut self,
        target: &BoundExpr,
        syntax: &Expr,
        operator: AssignmentOperator,
        rhs: &Expr,
        span: Span,
        target_in_error: bool,
    ) -> Option<BoundExpr> {
        if !matches!(syntax.kind, ExprKind::ElementAccess { .. })
            || (target_in_error && !Self::failed_string_index(target))
        {
            return None;
        }
        let (spills, element) = match &target.kind {
            BoundExprKind::PropertyAccess { .. } => (&[][..], target),
            _ => Self::captured_element(target)?,
        };
        if let BoundExprKind::PropertyAccess { receiver, .. }
            | BoundExprKind::ElementAccess { receiver, .. } = &element.kind
            && receiver.ty == TypeSymbol::Special(SpecialType::String)
        {
            let error = self.string_place_error(syntax.span);
            if self.bind_target_typed(rhs, &TypeSymbol::Error).is_none() {
                self.bind_expression(rhs);
            }
            return Some(error);
        }
        let BoundExprKind::ElementAccess { receiver, indices } = &element.kind else { return None };
        let [offset] = &indices[..] else { return None };
        if !matches!(receiver.kind, BoundExprKind::Temp(_)) || !matches!(receiver.ty, TypeSymbol::Array { .. }) {
            return None;
        }
        let mut place = element.clone();
        if !self.check_assignment_target(&place, syntax) {
            place.ty = TypeSymbol::Error;
        }
        // For a simple store, leave the bounds and array type checks
        // to the store instruction. A compound store reads the element
        // first and uses the same offset for the write (ECMA-334 2nd ed
        // 14.13.1, Simple assignment, and 14.13.2, Compound assignment).
        let mut captured = Vec::new();
        let mut spills = spills.to_vec();
        let value = if matches!(rhs.kind, ExprKind::Error) && operator == AssignmentOperator::Assign {
            let (receiver, offset) = Self::range_destination(
                (**receiver).clone(), offset.clone(), core::mem::take(&mut spills), syntax.span,
            );
            place.kind = BoundExprKind::ElementAccess { receiver: Box::new(receiver), indices: vec![offset] };
            error_expr()
        } else if let Some(binary) = compound_binary_operator(operator) {
            place.kind = BoundExprKind::ElementAccess {
                receiver: Box::new(Self::spill_named_operand((**receiver).clone(), &mut captured)),
                indices: vec![Self::spill_named_operand(offset.clone(), &mut captured)],
            };
            self.bind_indexed_compound_value(binary, place.clone(), [syntax, rhs], span)
        } else if let Some(value) = self.bind_target_typed(rhs, &place.ty) {
            value
        } else {
            let value = self.bind_expression(rhs);
            self.check_assignable(&value, &place.ty, rhs.span);
            self.apply_conversion(value, &place.ty, rhs.span)
        };
        let store = BoundExpr {
            ty: place.ty.clone(),
            kind: BoundExprKind::Assignment {
                operator: AssignmentOperator::Assign,
                target: Box::new(place),
                value: Box::new(value),
                checked: self.checked_context,
            },
        };
        Some(Self::spilling(Self::spilling(store, captured), spills))
    }

    // An array slice passes a real Range to GetSubArray<T>
    // (C# 8.0 proposal, Ranges, Implicit Range support). Keep the open
    // signature beside the element type for the generic method reference.
    fn range_array_helper(&self, element: TypeSymbol, range: &TypeSymbol) -> Option<MethodReference> {
        let owner = TypeSymbol::Named([
            "System".into(), "Runtime".into(), "CompilerServices".into(), "RuntimeHelpers".into(),
        ].into());
        let info = self.type_info_of(&owner)?;
        // A type reference includes its resolution scope (ECMA-335 1st ed
        // II.7.3, References to User-defined Types (`<typeReference>`)).
        // A local Range cannot satisfy the helper's reference to the
        // library type by matching its qualified name alone.
        if info.is_external && !self.type_is_external(range) {
            return None;
        }
        let method = info.methods_named("GetSubArray").find(|method| {
            let [parameter] = &method.type_parameters[..] else { return false };
            let open = parameter.as_type().into_array(1);
            method.is_static && !method.is_vararg && method.return_type == open
                && method.parameters == [open, range.clone()]
                && self.is_accessible(&owner, method.accessibility)
        })?;
        let array = element.clone().into_array(1);
        Some(MethodReference {
            declaring_type: owner,
            name: method.name.clone(),
            parameters: vec![array.clone(), range.clone()],
            return_type: array,
            is_static: true,
            is_vararg: false,
            instantiation: Some(Box::new(MethodInstantiation {
                arguments: vec![element],
                type_parameters: method.type_parameters.clone(),
                parameters: method.parameters.clone(),
                return_type: method.return_type.clone(),
            })),
            declaring_instantiation: None,
        })
    }

    fn range_array_copy(
        &mut self,
        receiver: BoundExpr,
        range: BoundExpr,
        element: TypeSymbol,
        span: Span,
    ) -> BoundExpr {
        let Some(method) = self.range_array_helper(element, &range.ty) else {
            return self.missing_range_member("System.Runtime.CompilerServices.RuntimeHelpers.GetSubArray", span);
        };
        BoundExpr {
            ty: receiver.ty.clone(),
            kind: BoundExprKind::Call {
                callee: Box::new(error_expr()),
                arguments: vec![receiver, range],
                method: Some(method),
            },
        }
    }

    fn range_array_index(&mut self, value: &BoundExpr, span: Span) -> Option<BoundExpr> {
        let index = range_type_symbol("Index");
        let range = range_type_symbol("Range");
        if self.language_version < LanguageVersion::CSharp8 {
            if value.ty == range && !Self::ARRAY_INDEX_TYPES.iter().any(|&kind| {
                self.assignable(value, &TypeSymbol::Special(kind))
            }) {
                return Some(self.range_conversion_error(&value.ty, &TypeSymbol::Special(SpecialType::Int32), span));
            }
            return None;
        }
        if value.ty == index || value.ty == range {
            return Some(value.clone());
        }
        if Self::ARRAY_INDEX_TYPES.iter().any(|&kind| self.assignable(value, &TypeSymbol::Special(kind))) {
            return None;
        }
        let target = [index, range].into_iter().find(|ty| self.assignable(value, ty))?;
        Some(self.apply_conversion(value.clone(), &target, span))
    }

    fn range_property(&self, owner: &TypeSymbol, name: &str, ty: &TypeSymbol) -> bool {
        self.type_info_of(owner).is_some_and(|info| {
            info.find_property(name).is_some_and(|property| {
                !property.is_static && property.has_getter && property.ty == *ty
                    && self.is_accessible(owner, property.getter_accessibility.unwrap_or(property.accessibility))
            })
        })
    }

    fn range_slice_members(&mut self, range: &TypeSymbol, span: Span) -> Option<MethodReference> {
        let index = range_type_symbol("Index");
        let int = TypeSymbol::Special(SpecialType::Int32);
        let mut complete = true;
        for name in ["Start", "End"] {
            if !self.range_property(range, name, &index) {
                self.missing_range_member(&format!("System.Range.get_{name}"), span);
                complete = false;
            }
        }
        let get_offset = self.range_member(&index, "GetOffset", core::slice::from_ref(&int), &int);
        if get_offset.is_none() {
            self.missing_range_member("System.Index.GetOffset", span);
        }
        get_offset.filter(|_| complete)
    }

    // Only the range operator exposes its endpoints. An explicit constructor
    // or factory call produces a value whose getters must run (C# 8.0
    // proposal, Ranges, Implicit Range support).
    fn range_bounds(&self, range: &BoundExpr, syntax: &Expr) -> Option<[RangeOperand; 2]> {
        let ExprKind::Range { start, end, .. } = &without_parentheses(syntax).kind else {
            return None;
        };
        let left = |index: &BoundExpr| RangeOperand::from_index(self, index.clone(), start.as_deref());
        let right = |index: &BoundExpr| RangeOperand::from_index(self, index.clone(), end.as_deref());
        let zero = || BoundExpr {
            kind: BoundExprKind::Literal(integer_literal(0)),
            ty: TypeSymbol::Special(SpecialType::Int32),
        };
        match &range.kind {
            BoundExprKind::ObjectCreation { arguments, .. } => {
                let [a, b] = &arguments[..] else { return None };
                Some([left(a), right(b)])
            }
            BoundExprKind::Call { arguments, method: Some(method), .. } => {
                match (&*method.name, &arguments[..]) {
                    ("StartAt", [a]) => Some([left(a), RangeOperand::FromEnd(zero())]),
                    ("EndAt", [b]) => Some([RangeOperand::FromStart(zero()), right(b)]),
                    ("get_All", []) => Some([RangeOperand::FromStart(zero()), RangeOperand::FromEnd(zero())]),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn range_slice_call(
        &mut self,
        receiver: BoundExpr,
        range: BoundExpr,
        syntax: &Expr,
        length_getter: Option<MethodReference>,
        method: MethodReference,
    ) -> BoundExpr {
        let Some(get_offset) = self.range_slice_members(&range.ty, syntax.span) else {
            return error_expr();
        };
        let mut inputs = Vec::new();
        let receiver = self.save_pattern_receiver(receiver, &mut inputs);
        let direct = self.range_bounds(&range, syntax);
        // Two offsets from the start need no length. All other forms read
        // the length once, after both operands (C# 8.0 proposal, Ranges,
        // Implicit Range support). Each sequence has its own temporary slots.
        let mut offsets = Vec::new();
        let (receiver, start, end) = match direct {
            Some([RangeOperand::FromStart(start), RangeOperand::FromStart(end)]) => {
                (receiver, start, end)
            }
            bounds => {
                let length = self.pattern_length(receiver.clone(), length_getter, syntax.span);
                let receiver = self.pass_saved_receiver(receiver, &mut offsets);
                let length = Self::spill_named_operand(length, &mut offsets);
                let [start, end] = if let Some(bounds) = bounds {
                    bounds.map(|value| value.spill(&mut inputs).spill(&mut offsets))
                } else {
                    let value = Self::spill_named_operand(range, &mut inputs);
                    let value = Self::spill_named_operand(value, &mut offsets);
                    ["Start", "End"].map(|name| {
                        RangeOperand::Stored(self.member_access_of(value.clone(), name, syntax.span))
                    })
                };
                let start = Self::index_offset(start, length.clone(), get_offset.clone());
                let end = Self::index_offset(end, length, get_offset);
                (receiver, start, end)
            }
        };
        let mut arguments = Vec::new();
        let receiver = self.spill_named_receiver(receiver, &mut arguments);
        let start = Self::spill_named_operand(start, &mut arguments);
        let end = Self::spill_named_operand(end, &mut arguments);
        let count = Self::range_difference(end, start.clone());
        let result = method.return_type.clone();
        let call = Self::range_call(receiver, method, vec![start, count]);
        let call = Self::spilling(Self::spilling(Self::spilling(call, arguments), offsets), inputs);
        Self::deref_ref_return(call, &result)
    }

    // Look for Length before Count. Check the declared type of the getter
    // so that substituting int for a type parameter cannot create the
    // pattern (C# 8.0 proposal, Ranges, Implicit Index support).
    fn countable_length(&self, ty: &TypeSymbol) -> Option<MethodReference> {
        let int = TypeSymbol::Special(SpecialType::Int32);
        for name in ["Length", "Count"] {
            let member = self.receiver_member_walk(ty).find_map(|(owner, info)| {
                let (member, accessible) = self.member_declared_in(&owner, &info, name)?;
                accessible.then_some(member)
            });
            let Some(MemberResolution::Property { declaring_type, .. }) = member else { continue };
            if !self.range_property(&definition_of(&declaring_type), name, &int) {
                continue;
            }
            let (declaring_instantiation, _) =
                self.property_accessor_instantiations(&declaring_type, &declaring_type, name, &int);
            return Some(MethodReference {
                declaring_type,
                name: format!("get_{name}").into(),
                parameters: Vec::new(),
                return_type: int,
                is_static: false,
                is_vararg: false,
                instantiation: None,
                declaring_instantiation,
            });
        }
        None
    }

    // An applicable indexer uses ordinary overload resolution, including
    // optional arguments and conversions to the declared parameter type
    // (C# 8.0 proposal, Ranges, Implicit Index support and Implicit Range support).
    fn declared_range_indexer(&self, ty: &TypeSymbol, accessor: &str, index: &BoundExpr) -> bool {
        let walk = self.receiver_member_walk(ty);
        let types = core::slice::from_ref(&index.ty);
        let constants = [self.argument_constant(index)];
        self.declaration_tiers(ty, accessor, None, walk, true).iter().any(|(owner, methods)| {
            methods.iter().any(|method| {
                self.is_accessible(owner, method.accessibility)
                    && is_applicable_at(self, method, types, &constants, self.language_version)
            })
        })
    }

    fn pattern_indexer(&self, ty: &TypeSymbol) -> Option<Box<str>> {
        let int = TypeSymbol::Special(SpecialType::Int32);
        for (owner, _) in self.receiver_member_walk(ty) {
            let Some(info) = self.type_info_of(&definition_of(&owner)) else { continue };
            for method in &info.methods {
                if let Some((indices, _)) = hiding::indexer_signature(method)
                    && indices == core::slice::from_ref(&int)
                    && !method.is_static && self.is_accessible(&owner, method.accessibility)
                {
                    let (_, name) = method.name.split_once('_')?;
                    return Some(format!("get_{name}").into());
                }
            }
        }
        None
    }

    fn pattern_method(&self, ty: &TypeSymbol, name: &str, parameters: &[TypeSymbol]) -> Option<MethodReference> {
        for (owner, info) in self.receiver_member_walk(ty) {
            let declaring_type = member_declaring_type(&owner, &info);
            for method in info.methods_named(name) {
                if method.is_static || method.is_vararg || !method.type_parameters.is_empty()
                    || method.explicit_interface.is_some() || method.parameters != parameters
                    || !self.is_accessible(&declaring_type, method.accessibility)
                {
                    continue;
                }
                let declaring_instantiation = if let Some(mut matches) = self.model.matching_open_members(
                    &declaring_type, name, parameters, Some(&method.return_type),
                ) {
                    let Some(open) = matches.find(|open| open.method.parameters == parameters) else { continue };
                    Some(open.into_instantiation())
                } else {
                    None
                };
                return Some(MethodReference {
                    declaring_type,
                    name: method.name.clone(),
                    parameters: method.parameters.clone(),
                    return_type: method.return_type.clone(),
                    is_static: false,
                    is_vararg: false,
                    instantiation: None,
                    declaring_instantiation,
                });
            }
        }
        None
    }

    fn bind_pattern_index(
        &mut self,
        receiver: BoundExpr,
        index: BoundExpr,
        syntax: &Expr,
        length: MethodReference,
        accessor: &str,
        span: Span,
    ) -> BoundExpr {
        let mut spills = Vec::new();
        self.warn_pattern_copy(&receiver, &length, span);
        let original = receiver.clone();
        let mut receiver = self.save_pattern_receiver(receiver, &mut spills);
        let offset = self.pattern_offset(&receiver, index, syntax, Some(length), &mut spills);
        if offset.ty.is_error() {
            return error_expr();
        }
        let (method, arguments) = if self.is_bare_type_parameter(&receiver.ty)
            && let Some(getter) = self.pattern_method(&receiver.ty, accessor, core::slice::from_ref(&offset.ty))
        {
            (getter, vec![offset])
        } else {
            let Some((getter, arguments, _)) =
                self.resolve_indexer_accessor(&mut receiver, accessor, vec![offset], &Self::positional_indices(1), span)
            else { return error_expr() };
            self.check_base_indexer(&receiver, &getter, span);
            (getter, arguments)
        };
        self.warn_pattern_copy(&original, &method, span);
        let result = method.return_type.clone();
        if self.property_place == Some(span) && !matches!(result, TypeSymbol::ByRef(_)) {
            return Self::non_ref_indexer_place(Self::spilling(receiver, spills), result);
        }
        let call = Self::range_call(receiver, method, arguments);
        Self::deref_ref_return(Self::spilling(call, spills), &result)
    }

    // Continue with overload resolution for a declared indexer. A slice
    // or a ref return goes back to the ordinary target check. For the
    // implicit indexer, save the receiver and distance before asking for
    // the length (C# 8.0 proposal, Ranges, Implicit Index support).
    fn pattern_write(
        &mut self,
        receiver: &BoundExpr,
        arguments: &[Argument],
        indices: &[BoundExpr],
        span: Span,
        separate: bool,
        bind: impl FnOnce(&mut Self, BoundExpr, BoundExpr, &str, &str) -> Option<BoundExpr>,
    ) -> ControlFlow<Option<BoundExpr>> {
        let ([argument], [index]) = (arguments, indices) else { return Continue(()) };
        if !matches!(index.ty, TypeSymbol::Named(_)) {
            return Continue(());
        }
        let slice = index.ty == range_type_symbol("Range");
        if !slice && index.ty != range_type_symbol("Index") {
            return Continue(());
        }
        let ty = &receiver.ty;
        if let Some(accessor) = self.indexer_accessor(ty, "get_", 1)
            && self.declared_range_indexer(ty, &accessor, index)
        {
            return Continue(());
        }
        let Some(length) = self.countable_length(ty) else { return Continue(()) };
        if slice {
            let int = TypeSymbol::Special(SpecialType::Int32);
            return if self.pattern_method(ty, "Slice", &[int.clone(), int]).is_some() {
                Break(None)
            } else {
                Continue(())
            };
        }
        let Some(getter) = self.pattern_indexer(ty) else { return Continue(()) };
        if !self.pattern_access_gate(argument, false, span) {
            return Break(Some(error_expr()));
        }
        let setter = format!("set_{}", &getter[4..]);
        self.warn_pattern_copy(receiver, &length, span);
        let mut spills = Vec::new();
        let receiver = self.save_pattern_receiver(receiver.clone(), &mut spills);
        let offset = self.pattern_offset(&receiver, index.clone(), &argument.value, Some(length), &mut spills);
        if offset.ty.is_error() {
            return Break(Some(error_expr()));
        }
        if separate {
            let (receiver, offset) = Self::range_destination(receiver, offset, spills, span);
            return Break(bind(self, receiver, offset, &getter, &setter));
        }
        Break(bind(self, receiver, offset, &getter, &setter).map(|store| Self::spilling(store, spills)))
    }

    pub(super) fn bind_pattern_setter(
        &mut self,
        receiver: &BoundExpr,
        indices: &[BoundExpr],
        target: &Expr,
        rhs: &Expr,
    ) -> ControlFlow<Option<BoundExpr>> {
        let ExprKind::ElementAccess { arguments, .. } = &target.kind else { return Continue(()) };
        let separate = matches!(rhs.kind, ExprKind::Error);
        self.pattern_write(receiver, arguments, indices, target.span, separate, |binder, receiver, offset, _, setter| {
            binder.bind_indexer_assignment(receiver, setter, vec![offset], &Self::positional_indices(1), target, rhs)
        })
    }

    fn bind_indexed_compound_value(
        &mut self,
        operator: BinaryOperator,
        read: BoundExpr,
        syntax: [&Expr; 2],
        span: Span,
    ) -> BoundExpr {
        let rhs = syntax[1];
        if self.needs_anonymous_operator(&read.ty, rhs) {
            return self.bind_anonymous_compound_value(operator, &read, syntax, span);
        }
        let operand = if matches!(operator, BinaryOperator::Add | BinaryOperator::Subtract)
            && self.is_delegate_operator_operand(&read)
        {
            let assignment = if operator == BinaryOperator::Add {
                AssignmentOperator::Add
            } else {
                AssignmentOperator::Subtract
            };
            self.bind_delegate_operand(assignment, rhs, &read.ty, span)
        } else {
            self.bind_expression(rhs)
        };
        self.bind_compound_operator_value(operator, read, operand, span)
    }

    pub(super) fn bind_pattern_compound(
        &mut self,
        receiver: &BoundExpr,
        arguments: &[Argument],
        indices: &[BoundExpr],
        operator: BinaryOperator,
        rhs: &Expr,
        span: Span,
        syntax: &Expr,
    ) -> ControlFlow<Option<BoundExpr>> {
        let target = syntax.span;
        self.pattern_write(receiver, arguments, indices, target, false, |binder, receiver, offset, getter, _| {
            // The getter and setter share the computed offset. Both
            // must see the receiver in the same temporary scope
            // (ECMA-334 2nd ed 14.13.2, Compound assignment).
            let mut captures = Vec::new();
            let receiver = binder.pass_saved_receiver(receiver, &mut captures);
            let offset = Self::spill_named_operand(offset, &mut captures);
            let Some(read) = binder.bind_indexer_call(receiver.clone(), getter, vec![offset], &Self::positional_indices(1), target)
            else { return Some(error_expr()) };
            if matches!(read.kind, BoundExprKind::Dereference { .. }) {
                return None;
            }
            // The write goes through the setter of the indexer that the read chose, with the
            // indices as the read converted them.
            let BoundExprKind::Call { method: Some(chosen), arguments: converted, .. } = &read.kind else {
                return Some(error_expr());
            };
            let (chosen, converted) = (chosen.clone(), converted.clone());
            let value = binder.bind_indexed_compound_value(operator, read, [syntax, rhs], span);
            let Some(setter) = binder.paired_indexer_setter(&receiver, &chosen, target) else {
                return Some(error_expr());
            };
            let element = setter.parameters.last().cloned().unwrap_or_else(|| value.ty.clone());
            let value = binder.apply_conversion(value, &element, target);
            let store = binder.indexer_assignment(receiver, setter, converted, value);
            Some(Self::spilling(store, captures))
        })
    }

    fn bind_pattern_access(
        &mut self,
        receiver: &BoundExpr,
        argument: &Argument,
        index: &BoundExpr,
        span: Span,
    ) -> Option<BoundExpr> {
        let ty = nullable_underlying(&index.ty).unwrap_or(&index.ty);
        let slice = *ty == range_type_symbol("Range");
        if !slice && *ty != range_type_symbol("Index") {
            return None;
        }
        let getter = self.indexer_accessor(&receiver.ty, "get_", 1);
        if getter.as_deref().is_some_and(|name| self.declared_range_indexer(&receiver.ty, name, index)) {
            return None;
        }
        let syntax = &argument.value;
        if ty == &index.ty && let Some(length) = self.countable_length(&receiver.ty) {
            let int = TypeSymbol::Special(SpecialType::Int32);
            if slice && let Some(method) = self.pattern_method(&receiver.ty, "Slice", &[int.clone(), int]) {
                if !self.pattern_access_gate(argument, true, span) {
                    return Some(error_expr());
                }
                self.warn_pattern_copy(receiver, &length, span);
                self.warn_pattern_copy(receiver, &method, span);
                return Some(self.range_slice_call(receiver.clone(), index.clone(), syntax, Some(length), method));
            }
            if !slice && let Some(accessor) = self.pattern_indexer(&receiver.ty) {
                if !self.pattern_access_gate(argument, false, span) {
                    return Some(error_expr());
                }
                return Some(self.bind_pattern_index(receiver.clone(), index.clone(), syntax, length, &accessor, span));
            }
        }
        let getter = getter?;
        let names = argument_names(core::slice::from_ref(argument));
        Some(self.bind_indexer_call(receiver.clone(), &getter, vec![index.clone()], &names, syntax.span)
            .unwrap_or_else(error_expr))
    }

    fn pattern_access_gate(&mut self, argument: &Argument, range: bool, span: Span) -> bool {
        if self.language_version < LanguageVersion::CSharp8 {
            self.gate_feature(Feature::IndexOperator, span);
            return false;
        }
        if let Some(name) = &argument.name {
            let kind = if range {
                DiagnosticKind::NamedImplicitRange
            } else {
                DiagnosticKind::NamedImplicitIndex
            };
            self.report(Diagnostic::new(kind, name.span));
            return false;
        }
        true
    }

    pub(super) fn bind_range_access(
        &mut self,
        receiver: &BoundExpr,
        arguments: &[Argument],
        indices: &[BoundExpr],
        span: Span,
    ) -> Option<BoundExpr> {
        let ([argument], [index]) = (arguments, indices) else { return None };
        let syntax = &argument.value;
        if index.ty.is_error() && matches!(
            without_parentheses(syntax).kind, ExprKind::Range { .. } | ExprKind::IndexFromEnd { .. }
        ) {
            if receiver.ty == TypeSymbol::Special(SpecialType::String)
                && matches!(without_parentheses(syntax).kind, ExprKind::IndexFromEnd { .. })
                && matches!(index.kind, BoundExprKind::ObjectCreation { constructor: None, .. })
            {
                return Some(Self::non_ref_indexer_place(receiver.clone(), TypeSymbol::Error));
            }
            // Falling back to an integer subscript would give a failed
            // slice the element type and misdiagnose its callers.
            return Some(error_expr());
        }
        if !matches!(index.ty, TypeSymbol::Named(_) | TypeSymbol::Instantiation { .. }) {
            return None;
        }
        if let TypeSymbol::Array { rank: 1, element } = &receiver.ty {
            let index = self.range_array_index(index, syntax.span)?;
            if argument.name.is_some() {
                self.report(Diagnostic::new(DiagnosticKind::ArrayIndexNamedArgument, span));
                return Some(error_expr());
            }
            if index.ty.is_error() {
                return Some(error_expr());
            }
            let element = (**element).clone();
            return Some(if index.ty == range_type_symbol("Range") {
                self.range_array_copy(receiver.clone(), index, element, syntax.span)
            } else {
                self.range_element(receiver.clone(), index, syntax, element, span)
            });
        }
        if receiver.ty != TypeSymbol::Special(SpecialType::String) {
            return self.bind_pattern_access(receiver, argument, index, span);
        }
        let range = range_type_symbol("Range");
        let position = range_type_symbol("Index");
        let slice = index.ty == range;
        let int = TypeSymbol::Special(SpecialType::Int32);
        if !slice && index.ty != position {
            if self.assignable(index, &int) || ![position, range].iter().any(|ty| {
                nullable_underlying(&index.ty) == Some(ty)
                    || self.user_conversion(&index.ty, ty, "op_Implicit").is_some()
            }) {
                return None;
            }
            self.report(Diagnostic::new(
                DiagnosticKind::ArgumentConversion {
                    index: 1,
                    from: index.ty.to_string().into(),
                    to: "int".into(),
                },
                syntax.span,
            ));
            return Some(error_expr());
        }
        if !self.pattern_access_gate(argument, slice, span) {
            return Some(error_expr());
        }
        if slice {
            let method = self.range_member(&receiver.ty, "Substring", &[int.clone(), int], &receiver.ty)?;
            return Some(self.range_slice_call(receiver.clone(), index.clone(), syntax, None, method));
        }
        Some(self.range_element(receiver.clone(), index.clone(), syntax, TypeSymbol::Special(SpecialType::Char), span))
    }
}
