//! Check constant conversions before choosing an equality test.

use super::{
    Binder, BoundExpr, BoundExprKind, Diagnostic, DiagnosticKind, Expr, ExprKind, LanguageVersion,
    Literal, Span, SpecialType, TypeSymbol, invalid_pattern_constant, without_parentheses,
};
use crate::conversion::{can_cast, nullable_underlying};

impl Binder {
    /// When the expression's own type governs, each constant label
    /// tests that type as a pattern (ECMA-334 7th ed 13.8.3, The
    /// switch statement). The caller handles the predefined types
    /// and the conversions it has already selected.
    pub(crate) fn uses_constant_patterns(&self, input: &TypeSymbol) -> bool {
        if self.language_version < LanguageVersion::CSharp7
            || input.is_void()
            || *input == TypeSymbol::Special(SpecialType::Null)
            || crate::bound::is_default_literal_marker(input)
            || crate::bound::is_throw_marker(input)
            || crate::bound::typeless_kind(input).is_some()
        {
            return false;
        }
        let source = nullable_underlying(input).unwrap_or(input);
        if self.is_switch_governing_type(source) || *source == TypeSymbol::Special(SpecialType::Boolean) {
            return false;
        }
        // Keep operators competing for a single result type on the
        // governing conversion path.
        let mut conversions = self.conversion_operators(source, "op_Implicit")
            .into_iter()
            .filter_map(|method| self.switch_conversion(input, method));
        match conversions.next() {
            None => true,
            Some(first) => conversions.any(|other| other.target != first.target),
        }
    }

    /// The conversion decides applicability. For a nonintegral input
    /// other than an enum, the comparison still uses the original
    /// constant (ECMA-334 7th ed 11.2.3, Constant pattern).
    pub(in crate::bound) fn bind_converted_constant(
        &mut self,
        input: BoundExpr,
        value: BoundExpr,
        syntax: &Expr,
    ) -> Result<(BoundExpr, BoundExpr), BoundExpr> {
        if input.ty.is_error() || value.ty.is_error() {
            return Err(invalid_pattern_constant(input, value));
        }
        let value = self.constant_pattern_value(&input.ty, without_parentheses(syntax), value);
        if value.ty == TypeSymbol::Special(SpecialType::String) && self.is_char_span(&input.ty) {
            return if self.check_span_constant(&input.ty, &value, syntax.span) {
                Ok((input, value))
            } else {
                Err(invalid_pattern_constant(input, value))
            };
        }
        let target = nullable_underlying(&input.ty).unwrap_or(&input.ty);
        if self.is_bare_type_parameter(target) {
            if !self.check_pattern_constant(&input.ty, &value, syntax.span)
                || !self.check_open_constant(&input.ty, &value, syntax.span)
            {
                return Err(invalid_pattern_constant(input, value));
            }
            return Ok((self.open_constant_operand(input), value));
        }
        if !self.assignable(&value, &input.ty) {
            if self.has_open_type_parameter(&input.ty) {
                self.report(Diagnostic::new(
                    DiagnosticKind::PatternTypeUnreachable {
                        from: self.short_type_display(&input.ty),
                        to: self.short_type_display(&value.ty),
                    },
                    syntax.span,
                ));
            } else {
                self.report_relational_conversion(&value, &input.ty, syntax);
                // After a missing cast, also report a nonconstant operand.
                let source = nullable_underlying(&value.ty).unwrap_or(&value.ty);
                if can_cast(self.model(), source, target) {
                    self.check_pattern_constant(&input.ty, &value, syntax.span);
                }
            }
            return Err(invalid_pattern_constant(input, value));
        }
        if !self.check_pattern_constant(&input.ty, &value, syntax.span) {
            return Err(invalid_pattern_constant(input, value));
        }
        // Check the converted constant separately from applicability
        // (C# 8.0 proposal, Recursive Pattern Matching, Constant Pattern).
        if self.language_version >= LanguageVersion::CSharp8
            && value.ty != TypeSymbol::Special(SpecialType::Null)
            && !self.builtin_implicit_conversion(&value.ty, target)
            && !self.implicit_constant_conversion(&value, target)
            && !self.enum_from_zero(&value, target)
        {
            self.report(Diagnostic::new(self.relation_expected(&input.ty), syntax.span));
            return Err(invalid_pattern_constant(input, value));
        }
        Ok((input, value))
    }

    /// Keep the cast in the constant expression through C# 7.3 (ECMA-334 7th ed
    /// 12.23, Constant expressions). From C# 8, when checking the pattern's constant
    /// value (C# 8.0 proposal, Recursive Pattern Matching, Constant Pattern), look
    /// through a cast to the input type as .NET's compilers do.
    pub(super) fn constant_pattern_value(
        &mut self,
        input: &TypeSymbol,
        syntax: &Expr,
        value: BoundExpr,
    ) -> BoundExpr {
        if self.language_version < LanguageVersion::CSharp8 {
            return value;
        }
        if let ExprKind::Cast { operand, .. } = &syntax.kind {
            if nullable_underlying(&value.ty).is_some()
                && matches!(without_parentheses(operand).kind, ExprKind::Literal(Literal::Null))
                && (self.is_bare_type_parameter(nullable_underlying(input).unwrap_or(input))
                    || self.builtin_implicit_conversion(&value.ty, input))
            {
                return BoundExpr {
                    kind: BoundExprKind::Literal(Literal::Null),
                    ty: TypeSymbol::Special(SpecialType::Null),
                };
            }
            if value.ty == *input
                && let BoundExprKind::Cast { operand, .. } = &value.kind
                && operand.ty == TypeSymbol::Special(SpecialType::String)
                && self.builtin_implicit_conversion(&operand.ty, input)
            {
                return *operand.clone();
            }
        }
        self.unwrapped_relational_constant(input, syntax, value)
    }

    /// Null converts to a reference type or a nullable value type
    /// (ECMA-334 7th ed 10.2.7, Null literal conversions). Other
    /// constants need a runtime test when the input is a type
    /// parameter (C# 8.0 proposal, Recursive Pattern Matching,
    /// Constant Pattern).
    pub(in crate::bound) fn check_open_constant(
        &mut self,
        input: &TypeSymbol,
        value: &BoundExpr,
        span: Span,
    ) -> bool {
        let null = value.ty == TypeSymbol::Special(SpecialType::Null);
        if null && (nullable_underlying(input).is_some() || self.satisfies_reference_type_constraint(input)) {
            return true;
        }
        let underlying = nullable_underlying(input).unwrap_or(input);
        let value_type = self.satisfies_value_type_constraint(underlying);
        let null_value = self.constant_value(value) == Some(Literal::Null);
        if value_type && nullable_underlying(input).is_none() && null_value {
            self.report(Diagnostic::new(
                DiagnosticKind::CannotConvertNullToValueType { to: self.short_type_display(input) },
                span,
            ));
            return false;
        }
        let incompatible = value_type && !null_value && value.ty == TypeSymbol::Special(SpecialType::String);
        if !incompatible && self.language_version >= LanguageVersion::CSharp8 {
            return true;
        }
        let from = self.short_type_display(input);
        let to = if null { "<null>".into() } else { self.short_type_display(&value.ty) };
        let error = if incompatible {
            DiagnosticKind::PatternTypeUnreachable { from, to }
        } else {
            DiagnosticKind::OpenConstantPattern { from, to }
        };
        self.report(Diagnostic::new(error, span));
        false
    }

    /// Reuse the type test and comparison for an object input.
    pub(super) fn open_constant_operand(&self, input: BoundExpr) -> BoundExpr {
        self.convert(input, &TypeSymbol::Special(SpecialType::Object))
    }
}
