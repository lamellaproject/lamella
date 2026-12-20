//! Convert a relational bound once and compare the input at the selected type.

use super::{PatternInput, PatternSlot, Relation, lower_pattern_test};
use crate::bound::{
    AssignmentOperator, BinaryOperator, Binder, BoundExpr, BoundExprKind, Diagnostic,
    DiagnosticKind, Expr, ExprKind, LanguageVersion, Literal, Span, SpecialType, TypeSymbol,
    cast_constant, error_expr, is_reference_base_class, is_system_object, type_symbol_in,
    widen_integer_constant, without_parentheses,
};
use crate::conversion::{can_cast, nullable_underlying};
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::vec::Vec;
use lamella_syntax::diagnostic::Severity;

impl Binder {
    pub(super) fn bind_relational_pattern(
        &mut self,
        operand: &Expr,
        operator: BinaryOperator,
        at: Span,
        value: &Expr,
        is_expression: bool,
    ) -> (BoundExpr, Option<Relation>) {
        let Some(input) = self.bind_pattern_operand(operand, value.span, Some(value)) else {
            return (error_expr(), None);
        };
        let site = is_expression.then_some(operand.span);
        let Some((bound, range)) = self.relational_constant(&input.ty, operator, at, value) else {
            return (error_expr(), None);
        };
        let known = site.and_then(|span| self.relation_result(&input, &range, span));
        if bound.ty.is_error() {
            return (bound, Some(range));
        }
        let span = at.cover(value.span);
        let test = self.bind_typed_relation(input, operator, bound, span, known);
        (test, Some(range))
    }

    /// A boxed input must have the bound's type. A nullable numeric
    /// input instead supplies its underlying type for the conversion
    /// (C# 9.0 proposal, Pattern-matching changes for C# 9.0,
    /// Semantics (e.g. type) for relational operators).
    pub(super) fn relational_target(&self, input: &TypeSymbol, bound: &TypeSymbol) -> TypeSymbol {
        if let Some(inner) = nullable_underlying(input) {
            return inner.clone();
        }
        if self.is_bare_type_parameter(input)
            || !self.is_value_type(input) && self.builtin_implicit_conversion(bound, input)
        {
            return bound.clone();
        }
        input.clone()
    }

    /// A relational bound must be constant (C# 9.0 proposal, Pattern-matching changes
    /// for C# 9.0, Relational Patterns). Look through a cast to the exact input type
    /// as .NET's compilers do. A cast to another reference type can change whether
    /// the bound qualifies.
    pub(super) fn unwrapped_relational_constant(
        &mut self,
        input: &TypeSymbol,
        syntax: &Expr,
        bound: BoundExpr,
    ) -> BoundExpr {
        if bound.ty == *input
            && let ExprKind::Cast { operand, .. } = &syntax.kind
        {
            let source = without_parentheses(operand);
            if nullable_underlying(input).is_some() {
                // Binding creates the same wrapper for a conversion and
                // for a constructor. Peel only the conversion written here.
                match &source.kind {
                    ExprKind::Literal(Literal::Null) => {
                        return BoundExpr {
                            kind: BoundExprKind::Literal(Literal::Null),
                            ty: TypeSymbol::Special(SpecialType::Null),
                        };
                    }
                    ExprKind::ObjectCreation { .. } => return bound,
                    ExprKind::Cast { target, .. }
                        if self.quietly(|b| b.resolve_type_ref(target)) == *input =>
                    {
                        return bound;
                    }
                    _ => {}
                }
            }
            match &bound.kind {
                BoundExprKind::Cast { operand, .. }
                    if !self.is_value_type(input) && self.is_value_type(&operand.ty) =>
                {
                    return *operand.clone();
                }
                BoundExprKind::ObjectCreation { arguments, .. }
                    if arguments.len() == 1
                        && nullable_underlying(input) == Some(&arguments[0].ty) =>
                {
                    return arguments[0].clone();
                }
                _ => {}
            }
        }
        bound
    }

    fn relation_kind(&self, target: &TypeSymbol) -> Option<SpecialType> {
        match target {
            TypeSymbol::Special(ty) if ty.is_numeric() => Some(*ty),
            _ => self.integral_constant_type(target),
        }
    }

    pub(super) fn relation_expected(&self, input: &TypeSymbol) -> DiagnosticKind {
        if is_system_object(input)
            || is_reference_base_class(input)
            || self.is_bare_type_parameter(input)
        {
            DiagnosticKind::ConstantExpected
        } else {
            let ty = nullable_underlying(input).unwrap_or(input);
            DiagnosticKind::ConstantOfTypeExpected {
                ty: self.short_type_display(ty),
            }
        }
    }

    fn check_relational_method(
        &mut self,
        bound: &BoundExpr,
        name: &str,
        ty: &TypeSymbol,
        at: Span,
        span: Span,
    ) {
        if self.language_version >= LanguageVersion::CSharp10
            && (is_system_object(ty) || *ty == type_symbol_in("System", "Delegate"))
        {
            if is_system_object(ty) {
                self.report(Diagnostic::new(
                    DiagnosticKind::MethodGroupToObject(name.into()),
                    span,
                ));
            }
            self.report(Diagnostic::new(self.relation_expected(ty), span));
            return;
        }
        let mark = self.diagnostics().len();
        self.check_assignable(bound, ty, span);
        if self.diagnostics().len() == mark {
            self.report(Diagnostic::new(self.relation_expected(ty), span));
        } else if self
            .relation_kind(nullable_underlying(ty).unwrap_or(ty))
            .is_none()
        {
            self.report(Diagnostic::new(
                DiagnosticKind::RelationalPatternType(ty.to_string().into()),
                at,
            ));
        }
    }

    /// Bind and fold the boundary before looking up a comparison. A
    /// user-defined conversion cannot supply the required constant
    /// (C# 9.0 proposal, Pattern-matching changes for C# 9.0,
    /// Relational Patterns).
    fn relational_constant(
        &mut self,
        ty: &TypeSymbol,
        operator: BinaryOperator,
        at: Span,
        value: &Expr,
    ) -> Option<(BoundExpr, Relation)> {
        let written = value.span;
        let value = without_parentheses(value);
        if matches!(value.kind, ExprKind::DefaultValue(None)) {
            self.report(Diagnostic::new(
                DiagnosticKind::DefaultLiteralPattern,
                value.span,
            ));
            return None;
        }
        let mark = self.diagnostics().len();
        let bound = self.bind_expression(value);
        if self.diagnostics()[mark..]
            .iter()
            .any(|d| d.severity() == Severity::Error)
        {
            return None;
        }
        if let BoundExprKind::MethodGroup { name, .. } = &bound.kind {
            self.check_relational_method(&bound, name, ty, at, written);
            return None;
        }
        if let BoundExprKind::TypeReference(referenced) = &bound.kind {
            self.check_assignable(&bound, ty, value.span);
            if self.relation_kind(referenced).is_none() {
                self.report(Diagnostic::new(
                    DiagnosticKind::RelationalPatternType(referenced.to_string().into()),
                    at,
                ));
            }
            return None;
        }
        let bound = self.unwrapped_relational_constant(ty, value, bound);
        let target = self.relational_target(ty, &bound.ty);
        let constant = self.constant_value(&bound);
        if constant == Some(Literal::Null) {
            let mark = self.diagnostics().len();
            self.check_assignable(&bound, ty, value.span);
            if self.diagnostics().len() == mark || !self.is_value_type(ty) {
                self.report(Diagnostic::new(
                    DiagnosticKind::RelationalPatternType(ty.to_string().into()),
                    at,
                ));
            }
            return None;
        }
        let built_in = self.builtin_implicit_conversion(&bound.ty, &target)
            || self.implicit_constant_conversion(&bound, &target)
            || self.enum_from_zero(&bound, &target);
        let lifted = nullable_underlying(&bound.ty)
            .zip(nullable_underlying(ty))
            .is_some_and(|(from, to)| self.builtin_implicit_conversion(from, to));
        let implicit = built_in || lifted || self.assignable(&bound, ty);
        if !implicit {
            self.report_relational_conversion(&bound, ty, value);
            let source = nullable_underlying(&bound.ty).unwrap_or(&bound.ty);
            if !can_cast(self.model(), source, &target) {
                if self.relation_kind(&target).is_none() {
                    self.report(Diagnostic::new(
                        DiagnosticKind::RelationalPatternType(target.to_string().into()),
                        at,
                    ));
                }
                return None;
            }
        }
        let Some(constant) = constant else {
            self.report(Diagnostic::new(self.relation_expected(ty), written));
            return None;
        };
        if !built_in && implicit {
            self.report(Diagnostic::new(self.relation_expected(ty), written));
            return None;
        }
        let Some(kind) = self.relation_kind(&target) else {
            self.report(Diagnostic::new(
                DiagnosticKind::RelationalPatternType(target.to_string().into()),
                at,
            ));
            return None;
        };
        if matches!(kind, SpecialType::Single | SpecialType::Double)
            && matches!(constant, Literal::Real { bits, .. } if f64::from_bits(bits).is_nan())
        {
            self.report(Diagnostic::new(
                DiagnosticKind::RelationalPatternNaN,
                written,
            ));
            return None;
        }
        if !built_in {
            // Keep the interval for reachability diagnostics even when
            // the bound needs an explicit cast. The error expression
            // prevents the recovered conversion from reaching emission.
            if *ty != target {
                return None;
            }
            let range = self.recovered_relation(&bound, &constant, &target, operator, value.span)?;
            return Some((error_expr(), range));
        }
        let literal = if let Some(integer) = self.constant_integral_value(&bound) {
            crate::integral_constant::literal(integer, kind)
                .or_else(|| widen_integer_constant(integer, kind))
        } else {
            self.constant_value(&self.convert(bound, &target))
        };
        let Some((literal, range)) = literal.and_then(|literal| {
            let range = Relation::interval_for_relation(target.clone(), kind, operator, &literal)?;
            Some((literal, range))
        }) else {
            self.report(Diagnostic::new(self.relation_expected(ty), written));
            return None;
        };
        Some((
            BoundExpr {
                kind: BoundExprKind::Literal(literal),
                ty: target,
            },
            range,
        ))
    }

    pub(super) fn recovered_relation(
        &mut self,
        bound: &BoundExpr,
        constant: &Literal,
        target: &TypeSymbol,
        operator: BinaryOperator,
        span: Span,
    ) -> Option<Relation> {
        let kind = self.relation_kind(target)?;
        if !self.quietly(|binder| binder.check_constant_cast_range(bound, target, span)) {
            // An overflowing bound supplies no useful restriction.
            return Relation::full(target.clone(), kind);
        }
        Relation::interval_for_relation(
            target.clone(),
            kind,
            operator,
            &cast_constant(constant, kind)?,
        )
    }

    pub(super) fn report_relational_conversion(
        &mut self,
        bound: &BoundExpr,
        input: &TypeSymbol,
        value: &Expr,
    ) {
        let source = nullable_underlying(&bound.ty);
        let target = nullable_underlying(input);
        let kind = if (source.is_some() || target.is_some())
            && can_cast(
                self.model(),
                source.unwrap_or(&bound.ty),
                target.unwrap_or(input),
            ) {
            DiagnosticKind::ExplicitConversionExists {
                from: bound.ty.to_string().into(),
                to: input.to_string().into(),
            }
        } else if bound.ty == TypeSymbol::Special(SpecialType::Double)
            && matches!(value.kind, ExprKind::Literal(Literal::Real { .. }))
            && matches!(
                input,
                TypeSymbol::Special(SpecialType::Single | SpecialType::Decimal)
            )
        {
            DiagnosticKind::DoubleLiteralSuffix {
                target: input.to_string().into(),
                suffix: if *input == TypeSymbol::Special(SpecialType::Single) {
                    'F'
                } else {
                    'M'
                },
            }
        } else {
            self.check_assignable(bound, input, value.span);
            return;
        };
        self.report(Diagnostic::new(kind, value.span));
    }

    pub(super) fn relation_result(&mut self, input: &BoundExpr, range: &Relation, span: Span) -> Option<bool> {
        let direct = input.ty == range.target;
        let (result, diagnostic) = if range.is_empty() {
            (
                false,
                DiagnosticKind::ImpossiblePattern(input.ty.to_string().into()),
            )
        } else if direct && range.is_full() {
            (
                true,
                DiagnosticKind::InevitablePattern(input.ty.to_string().into()),
            )
        } else if direct {
            let matched = range.matches(&self.constant_value(input)?)?;
            let kind = if matched {
                DiagnosticKind::ConstantPatternMatch
            } else {
                DiagnosticKind::ConstantPatternMismatch
            };
            (matched, kind)
        } else {
            return None;
        };
        self.report(Diagnostic::new(diagnostic, span));
        Some(result)
    }

    pub(super) fn bind_typed_relation(
        &mut self,
        input: BoundExpr,
        operator: BinaryOperator,
        bound: BoundExpr,
        span: Span,
        known: Option<bool>,
    ) -> BoundExpr {
        let mut slots = Vec::new();
        let mut effects = Vec::new();
        let predicate = if input.ty == bound.ty {
            self.pattern_comparison(operator, input, bound, span)
        } else {
            let narrowed = self.relational_input(input, &bound.ty, span, &mut slots, &mut effects);
            let compare = self.pattern_comparison(operator, narrowed.value, bound, span);
            BoundExpr {
                kind: BoundExprKind::Binary {
                    operator: BinaryOperator::LogicalAnd,
                    left: Box::new(narrowed.test),
                    right: Box::new(compare),
                    checked: false,
                },
                ty: TypeSymbol::Special(SpecialType::Boolean),
            }
        };
        lower_pattern_test(slots, effects, predicate, known)
    }

    fn pattern_comparison(
        &mut self,
        operator: BinaryOperator,
        input: BoundExpr,
        bound: BoundExpr,
        span: Span,
    ) -> BoundExpr {
        if operator == BinaryOperator::Equal {
            self.compare_typed_pattern_value(input, bound, span)
        } else {
            self.bind_binary_operands(operator, input, bound, span)
        }
    }

    /// Save the nullable value before reading either member. A failed conversion
    /// means no match (C# 9.0 proposal, Pattern-matching changes for C# 9.0,
    /// Relational Patterns), so read the payload only after `HasValue` succeeds. A
    /// type parameter needs an object representation for the runtime type test.
    fn relational_input(
        &mut self,
        input: BoundExpr,
        target: &TypeSymbol,
        span: Span,
        slots: &mut Vec<PatternSlot>,
        effects: &mut Vec<BoundExpr>,
    ) -> PatternInput {
        if nullable_underlying(&input.ty).is_some() {
            let name: Box<str> = alloc::format!("<nullable>{}", span.start).into();
            let ty = input.ty.clone();
            self.declare_local(&name, ty.clone());
            let local = BoundExpr {
                kind: BoundExprKind::Local(name.clone()),
                ty: ty.clone(),
            };
            slots.push(PatternSlot {
                name,
                ty: ty.clone(),
            });
            effects.push(BoundExpr {
                kind: BoundExprKind::Assignment {
                    operator: AssignmentOperator::Assign,
                    target: Box::new(local.clone()),
                    value: Box::new(input),
                    checked: false,
                },
                ty,
            });
            return PatternInput {
                test: self.member_access_of(local.clone(), "HasValue", span),
                value: self.nullable_value(local, span).unwrap_or_else(error_expr),
            };
        }
        let input = if self.is_bare_type_parameter(&input.ty) {
            self.convert(input, &TypeSymbol::Special(SpecialType::Object))
        } else {
            input
        };
        self.narrow_pattern_input(input, target, span)
    }
}
