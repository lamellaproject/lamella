//! The binder saves both operands of a tuple comparison before it tests the
//! first pair of elements (ECMA-334 7th ed 12.12.11, Tuple equality operators).

use super::{
    Binder, BoundExpr, BoundExprKind, Diagnostic, DiagnosticKind, LanguageVersion, Span,
    SpecialType, TypeSymbol, argument_display, as_special, error_expr, input_element, is_default_literal,
    is_default_literal_marker, is_tuple_expression, names_a_tuple, operator_symbol, own_type,
    tuple_elements, type_display, without_parentheses,
};
use crate::conversion::nullable_underlying;
use alloc::boxed::Box;
use alloc::vec::Vec;
use lamella_syntax::ast::{BinaryOperator as Op, Expr, ExprKind, TupleElementExpr, UnaryOperator};

const BOOL: TypeSymbol = TypeSymbol::Special(SpecialType::Boolean);
const NULL: TypeSymbol = TypeSymbol::Special(SpecialType::Null);

/// Only a written tuple can supply the position of an explicit element name.
struct Operand<'a> {
    value: BoundExpr,
    written: &'a [TupleElementExpr],
}

impl<'a> Operand<'a> {
    fn new(value: BoundExpr, syntax: Option<&'a Expr>) -> Self {
        let written = match syntax.map(|expr| &without_parentheses(expr).kind) {
            Some(ExprKind::Tuple { elements }) => elements.as_slice(),
            _ => &[],
        };
        Self { value, written }
    }

    fn element_name(&self, index: usize) -> Option<&str> {
        let ty = &self.value.ty;
        nullable_underlying(ty).unwrap_or(ty).tuple_element_names()?.get(index)?.as_deref()
    }
}

fn negate(value: BoundExpr) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Unary {
            operator: UnaryOperator::Not,
            operand: Box::new(value),
            checked: false,
        },
        ty: BOOL,
    }
}

impl Binder {
    /// A tuple expression need not have a type of its own. Keep its elements
    /// available for operator resolution (ECMA-334 7th ed 12.8.6, Tuple
    /// expressions, and 12.12.11, Tuple equality operators).
    pub(super) fn bind_tuple_syntax(
        &mut self,
        op: Op,
        left: &Expr,
        right: &Expr,
        span: Span,
    ) -> Option<BoundExpr> {
        if !matches!(op, Op::Equal | Op::NotEqual) || !(names_a_tuple(left) || names_a_tuple(right)) {
            return None;
        }
        let mut bind = |expr: &Expr| {
            if names_a_tuple(expr) || is_default_literal(expr) {
                self.bind_argument_expression(expr)
            } else {
                self.bind_expression(expr)
            }
        };
        let x = bind(left);
        let y = bind(right);
        if self.is_tuple_pair(&x, &y) {
            return Some(self.tuple_comparison(
                op, Operand::new(x, Some(left)), Operand::new(y, Some(right)), span,
            ));
        }
        let x = self.require_type(x, left);
        let y = self.require_type(y, right);
        Some(self.bind_binary_operands(op, x, y, span))
    }

    pub(super) fn try_tuple_equality(
        &mut self,
        op: Op,
        left: &BoundExpr,
        right: &BoundExpr,
        span: Span,
    ) -> Option<BoundExpr> {
        if !matches!(op, Op::Equal | Op::NotEqual) || !self.is_tuple_pair(left, right) {
            return None;
        }
        Some(self.tuple_comparison(
            op, Operand::new(left.clone(), None), Operand::new(right.clone(), None), span,
        ))
    }

    fn tuple_shape(&self, value: &BoundExpr) -> Option<usize> {
        if is_tuple_expression(&value.ty)
            && let BoundExprKind::ObjectCreation { arguments, .. } = &value.kind
        {
            return Some(arguments.len());
        }
        let ty = nullable_underlying(&value.ty).unwrap_or(&value.ty);
        let count = tuple_elements(ty, self.language_version)?.len();
        (count >= 2).then_some(count)
    }

    fn is_tuple_pair(&self, left: &BoundExpr, right: &BoundExpr) -> bool {
        if is_default_literal_marker(&left.ty) {
            return self.tuple_shape(right).is_some();
        }
        self.tuple_shape(left).is_some()
            && (is_default_literal_marker(&right.ty) || self.tuple_shape(right).is_some())
    }

    fn tuple_comparison(
        &mut self,
        op: Op,
        mut left: Operand<'_>,
        mut right: Operand<'_>,
        span: Span,
    ) -> BoundExpr {
        if self.language_version < LanguageVersion::CSharp7_3 {
            self.report(Diagnostic::new(
                DiagnosticKind::FeatureRequiresLaterVersion {
                    feature: "tuple equality".into(),
                    required: "7.3".into(),
                    current: self.language_version,
                },
                span,
            ));
        }
        let mut spilled = Vec::new();
        self.capture_tuple(&mut left.value, &mut spilled);
        self.capture_tuple(&mut right.value, &mut spilled);
        let first = self.diagnostics.len();
        let value = self.compare_components(op, left, right, span);
        // Several pairs can report the same error at the enclosing comparison.
        // Keep one copy of each message, including its operand types.
        let mut next = first;
        while next < self.diagnostics.len() {
            if self.diagnostics[first..next].contains(&self.diagnostics[next]) {
                self.diagnostics.remove(next);
            } else {
                next += 1;
            }
        }
        // Even a comparison of literal elements cannot supply a constant
        // expression (ECMA-334 7th ed 12.23, Constant expressions).
        BoundExpr {
            ty: value.ty.clone(),
            kind: BoundExprKind::Sequence { spilled, value: Box::new(value) },
        }
    }

    /// A read of a variable must precede a write in the other operand. Preserve
    /// constants for overload resolution. Conversions chosen by each operator
    /// belong to its comparison, which an earlier result can skip.
    fn capture_tuple(&self, value: &mut BoundExpr, spilled: &mut Vec<BoundExpr>) {
        if is_tuple_expression(&value.ty)
            && let BoundExprKind::ObjectCreation { arguments, .. } = &mut value.kind
        {
            for element in arguments {
                self.capture_tuple(element, spilled);
            }
        } else if let BoundExprKind::MethodGroup { receiver, receiver_is_explicit, .. } = &mut value.kind {
            if *receiver_is_explicit && !matches!(receiver.kind,
                BoundExprKind::TypeReference(_) | BoundExprKind::Base | BoundExprKind::BaseOf(_))
            {
                self.capture_tuple(receiver, spilled);
            }
        } else if !value.ty.is_error() && value.ty != NULL && !is_default_literal_marker(&value.ty)
            && self.constant_value(value).is_none()
        {
            let source = core::mem::replace(value, error_expr());
            *value = Self::spill_named_operand(source, spilled);
        }
    }

    fn compare_components(
        &mut self,
        op: Op,
        mut left: Operand<'_>,
        mut right: Operand<'_>,
        span: Span,
    ) -> BoundExpr {
        if is_default_literal_marker(&left.value.ty) || is_default_literal_marker(&right.value.ty) {
            let (literal, other) = if is_default_literal_marker(&left.value.ty) {
                (&mut left.value, &right.value)
            } else {
                (&mut right.value, &left.value)
            };
            let Some(ty) = own_type(&other.ty).filter(|ty| !ty.is_error()) else {
                let operator = operator_symbol(op).into();
                let kind = if is_default_literal_marker(&other.ty) {
                    DiagnosticKind::DefaultLiteralAmbiguousOperator { operator }
                } else {
                    let display = |ty: &TypeSymbol| if *ty == NULL { "<null>".into() } else { argument_display(ty) };
                    DiagnosticKind::AmbiguousBinaryOperator {
                        operator,
                        left: display(&left.value.ty),
                        right: display(&right.value.ty),
                    }
                };
                self.report(Diagnostic::new(kind, span));
                return error_expr();
            };
            *literal = self.default_literal(&ty, span);
        }
        let (Some(x), Some(y)) = (self.tuple_shape(&left.value), self.tuple_shape(&right.value)) else {
            return self.compare_leaf(op, left.value, right.value, span);
        };
        if x != y {
            self.report(Diagnostic::new(DiagnosticKind::TupleComparisonArity { left: x, right: y }, span));
            return error_expr();
        }
        self.check_comparison_names(&left, &right, x);
        let (xs, has_x) = self.comparison_elements(left, x, span);
        let (ys, has_y) = self.comparison_elements(right, y, span);
        let join = if op == Op::Equal { Op::LogicalAnd } else { Op::LogicalOr };
        let mut result = None;
        for (a, b) in xs.into_iter().zip(ys) {
            let pair = self.compare_components(op, a, b, span);
            result = Some(match result {
                None => pair,
                Some(prior) => self.binary_node(join, prior, pair, BOOL),
            });
        }
        self.compare_lifted_tuples(op, has_x, has_y, result.unwrap_or_else(error_expr))
    }

    fn comparison_elements<'a>(
        &mut self,
        operand: Operand<'a>,
        count: usize,
        span: Span,
    ) -> (Vec<Operand<'a>>, Option<BoundExpr>) {
        let Operand { value, written } = operand;
        if is_tuple_expression(&value.ty)
            && let BoundExprKind::ObjectCreation { arguments, .. } = value.kind
        {
            let elements = arguments.into_iter().enumerate()
                .map(|(i, arg)| Operand::new(arg, written.get(i).map(|element| &element.value)))
                .collect();
            return (elements, None);
        }
        let present = nullable_underlying(&value.ty)
            .map(|_| self.member_access_of(value.clone(), "HasValue", span));
        let tuple = self.nullable_value(value, span).unwrap_or_else(error_expr);
        let fields = (0..count)
            .map(|i| Operand::new(self.tuple_element(tuple.clone(), i, span), None))
            .collect();
        (fields, present)
    }

    fn check_comparison_names(&mut self, left: &Operand<'_>, right: &Operand<'_>, count: usize) {
        for i in 0..count {
            if left.element_name(i) == right.element_name(i) {
                continue;
            }
            if let Some(name) = [right, left].into_iter()
                .find_map(|side| side.written.get(i)?.name.as_ref())
            {
                self.report(Diagnostic::new(
                    DiagnosticKind::IgnoredTupleComparisonName(name.text.clone()), name.span,
                ));
            }
        }
    }

    /// Two absent operands compare equal. If exactly one is absent they
    /// compare unequal. Only two present values reach the element operators
    /// (ECMA-334 7th ed 12.4.8, Lifted operators).
    fn compare_lifted_tuples(
        &mut self,
        op: Op,
        left: Option<BoundExpr>,
        right: Option<BoundExpr>,
        pairs: BoundExpr,
    ) -> BoundExpr {
        match (left, right) {
            (None, None) => pairs,
            (Some(present), None) | (None, Some(present)) => {
                if op == Op::Equal {
                    self.binary_node(Op::LogicalAnd, present, pairs, BOOL)
                } else {
                    self.binary_node(Op::LogicalOr, negate(present), pairs, BOOL)
                }
            }
            (Some(x), Some(y)) => {
                let test = self.binary_node(op, x.clone(), y, BOOL);
                let (join, guard) = if op == Op::Equal {
                    (Op::LogicalAnd, self.binary_node(Op::LogicalOr, negate(x), pairs, BOOL))
                } else {
                    (Op::LogicalOr, self.binary_node(Op::LogicalAnd, x, pairs, BOOL))
                };
                self.binary_node(join, test, guard, BOOL)
            }
        }
    }

    fn compare_leaf(&mut self, op: Op, left: BoundExpr, right: BoundExpr, span: Span) -> BoundExpr {
        let mut finish = |value: BoundExpr| {
            if is_tuple_expression(&value.ty) {
                self.require_tuple_type(value, span)
            } else {
                value
            }
        };
        let mut left = finish(left);
        let mut right = finish(right);
        if (left.ty == NULL) != (right.ty == NULL) {
            let other = if left.ty == NULL { &right.ty } else { &left.ty };
            // Use the parameter type of the lifted operator for a null literal
            // (ECMA-334 7th ed 12.4.8, Lifted operators). An operator declared
            // with a nullable parameter can observe the null directly.
            if as_special(other).is_some_and(|s| s.is_numeric() || s == SpecialType::Boolean)
                || self.is_enum_type(other)
            {
                let target = self.nullable_of(other);
                let literal = if left.ty == NULL { &mut left } else { &mut right };
                *literal = self.default_literal(&target, span);
            } else if self.is_value_type(other) && nullable_underlying(other).is_none() {
                match self.resolve_binary_operator(op, &left, &right, span, true, false) {
                    Some(Ok((method, true))) => {
                        let first = self.nullable_of(input_element(&method.parameters[0]));
                        let second = self.nullable_of(input_element(&method.parameters[1]));
                        left = self.convert(left, &first);
                        right = self.convert(right, &second);
                    }
                    Some(Err(())) => return error_expr(),
                    _ => {}
                }
            }
        }
        let result = self.bind_binary_operands(op, left, right, span);
        self.comparison_truth(op, result, span)
    }

    /// Equality uses the negation of operator false. Inequality uses operator
    /// true. Either test gives way to an implicit conversion to bool
    /// (ECMA-334 7th ed 12.12.11, Tuple equality operators).
    fn comparison_truth(&mut self, op: Op, value: BoundExpr, span: Span) -> BoundExpr {
        if value.ty == BOOL || value.ty.is_error() {
            return value;
        }
        if self.assignable(&value, &BOOL) {
            return self.apply_conversion(value, &BOOL, span);
        }
        let name = if op == Op::Equal { "op_False" } else { "op_True" };
        if let Ok(Some(test)) = self.bind_user_unary_operator(name, &value) {
            return if op == Op::Equal { negate(test) } else { test };
        }
        self.report(Diagnostic::new(
            DiagnosticKind::NoImplicitConversion { from: type_display(&value.ty), to: "bool".into() },
            span,
        ));
        error_expr()
    }
}
