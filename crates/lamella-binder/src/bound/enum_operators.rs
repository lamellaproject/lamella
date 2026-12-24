use super::{
    Better, Binder, BoundExpr, BoundExprKind, EnumOperator, better_operand_conversion, error_expr,
    operator_symbol,
};
use crate::conversion::nullable_underlying;
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::special::SpecialType;
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::vec::Vec;
use lamella_syntax::ast::{BinaryOperator, UnaryOperator};
use lamella_syntax::span::Span;
use lamella_syntax::version::LanguageVersion;

impl EnumOperator {
    pub(super) fn signatures(
        operator: BinaryOperator,
        e: &TypeSymbol,
        u: &TypeSymbol,
    ) -> Vec<Self> {
        use BinaryOperator as Op;
        let signature = |left: &TypeSymbol, right: &TypeSymbol, result: &TypeSymbol| Self {
            left: left.clone(),
            right: right.clone(),
            result: result.clone(),
        };
        match operator {
            Op::Add => alloc::vec![signature(e, u, e), signature(u, e, e)],
            Op::Subtract => alloc::vec![signature(e, u, e), signature(e, e, u)],
            Op::BitwiseAnd | Op::BitwiseOr | Op::BitwiseXor => alloc::vec![signature(e, e, e)],
            Op::Equal
            | Op::NotEqual
            | Op::LessThan
            | Op::LessThanOrEqual
            | Op::GreaterThan
            | Op::GreaterThanOrEqual => {
                alloc::vec![signature(e, e, &TypeSymbol::Special(SpecialType::Boolean))]
            }
            _ => Vec::new(),
        }
    }
}

struct Candidates<'a, const N: usize> {
    binder: &'a Binder,
    operands: [&'a BoundExpr; N],
    parameters: Vec<[TypeSymbol; N]>,
}

// Every predefined shift takes an int count, regardless of the width of
// its left operand (ECMA-334 2nd ed 14.8, Shift operators).
fn numeric_parameters(operator: BinaryOperator) -> impl Iterator<Item = [TypeSymbol; 2]> {
    use BinaryOperator as Op;
    use SpecialType::{Decimal, Double, Int32, Int64, Single, UInt32, UInt64};
    let shift = matches!(operator, Op::LeftShift | Op::RightShift);
    let integral = shift || matches!(operator, Op::BitwiseAnd | Op::BitwiseOr | Op::BitwiseXor);
    [Int32, UInt32, Int64, UInt64, Single, Double, Decimal]
        .into_iter()
        .filter(move |ty| !integral || ty.is_integral())
        .map(move |ty| [ty, if shift { Int32 } else { ty }].map(TypeSymbol::Special))
}

impl Candidates<'_, 2> {
    /// Pointer addition takes the offset in either position. Subtraction takes an
    /// offset or a pointer to the same element type on the right (ECMA-334 2nd ed
    /// 25.5.6, Pointer arithmetic).
    fn pointer_arithmetic(&mut self, operator: BinaryOperator, pointer: &TypeSymbol) {
        use SpecialType::{Int32, Int64, UInt32, UInt64};
        for offset in [Int32, UInt32, Int64, UInt64].map(TypeSymbol::Special) {
            self.consider([pointer.clone(), offset.clone()]);
            if operator == BinaryOperator::Add {
                self.consider([offset, pointer.clone()]);
            }
        }
        if operator == BinaryOperator::Subtract {
            self.consider([pointer.clone(), pointer.clone()]);
        }
    }
}

impl<const N: usize> Candidates<'_, N> {
    fn consider(&mut self, parameters: [TypeSymbol; N]) {
        if !self.parameters.contains(&parameters)
            && self
                .operands
                .iter()
                .zip(&parameters)
                .all(|(value, ty)| self.binder.assignable(value, ty))
        {
            self.parameters.push(parameters);
        }
    }

    fn value_forms(&mut self, parameters: [TypeSymbol; N], include_unlifted: bool) {
        if self.binder.language_version >= LanguageVersion::CSharp2 {
            self.consider(parameters.each_ref().map(|ty| self.binder.nullable_of(ty)));
        }
        if include_unlifted {
            self.consider(parameters);
        }
    }

    /// Each argument's conversion must be at least as good as its conversion to the
    /// other signature. At least one must be better (ECMA-334 2nd ed 14.4.2.2,
    /// Better function member).
    fn best(mut self) -> Result<[TypeSymbol; N], ()> {
        let index = self.parameters.iter().position(|candidate| {
            self.parameters.iter().all(|other| {
                if candidate == other {
                    return true;
                }
                let mut better = false;
                for (i, operand) in self.operands.iter().enumerate() {
                    if candidate[i] == other[i] {
                        continue;
                    }
                    match better_operand_conversion(
                        self.binder,
                        &operand.ty,
                        &candidate[i],
                        &other[i],
                        self.binder.language_version,
                    ) {
                        Better::First => better = true,
                        Better::Second | Better::NotJudged => return false,
                        Better::Neither => {}
                    }
                }
                better
            })
        });
        index.map(|i| self.parameters.swap_remove(i)).ok_or(())
    }
}

impl Binder {
    /// Finds the enum and delegate types an operand can reach through a declared
    /// conversion. C# 1 considers their predefined operators (ECMA-334 2nd ed 14.2.3,
    /// Unary operator overload resolution, and 14.2.4, Binary operator overload resolution).
    /// C# 2 excludes signatures with an enum parameter unless the enum occurs in the
    /// operands. Lifted signatures have nullable parameters (ECMA-334 4th ed 14.2.3,
    /// Unary operator overload resolution, 14.2.4, Binary operator overload resolution,
    /// and 14.2.7, Lifted operators). C# 3 and 4 include both forms (C# 3.0 spec,
    /// 7.2.3 and 7.2.4, and C# 4.0 spec, 7.3.3 and 7.3.4). From C# 5 the operand
    /// types determine which enums supply candidates (ECMA-334 5th ed 12.4.4,
    /// Unary operator overload resolution, and 12.4.5, Binary operator overload resolution).
    pub(super) fn operator_conversion_targets(&self, operands: &[&TypeSymbol]) -> Vec<TypeSymbol> {
        let mut targets = Vec::new();
        if self.language_version > LanguageVersion::CSharp4 {
            return targets;
        }
        for (i, operand) in operands.iter().enumerate() {
            let owner = nullable_underlying(operand).unwrap_or(operand);
            if operands[..i].contains(operand)
                || !matches!(
                    owner,
                    TypeSymbol::Named(_)
                        | TypeSymbol::Instantiation { .. }
                        | TypeSymbol::Parameter(_)
                )
                || self.is_enum_type(owner)
            {
                continue;
            }
            for conversion in self.conversion_operators(owner, "op_Implicit") {
                let result =
                    nullable_underlying(&conversion.return_type).unwrap_or(&conversion.return_type);
                if (self.is_enum_type(result) || self.is_delegate_type(result))
                    && !targets.contains(result)
                {
                    targets.push(result.clone());
                }
            }
        }
        targets
    }

    /// A numeric signature can apply through an implicit conversion even when neither
    /// operand supplies an enum or pointer type (ECMA-334 2nd ed 14.4.2.1, Applicable
    /// function member). Once the operands have their numeric parameter types, binding
    /// the selected operator must not start the same search again.
    pub(super) fn has_numeric_operator_conversion(&self, source: &TypeSymbol) -> bool {
        let owner = nullable_underlying(source).unwrap_or(source);
        matches!(
            owner,
            TypeSymbol::Named(_) | TypeSymbol::Instantiation { .. } | TypeSymbol::Parameter(_)
        ) && !self.is_enum_type(owner)
            && self.conversion_operators(owner, "op_Implicit").iter().any(|method| {
                let result = nullable_underlying(&method.return_type).unwrap_or(&method.return_type);
                matches!(result, TypeSymbol::Special(ty) if ty.is_numeric())
            })
    }

    /// Negation has signed integer, floating-point and decimal signatures
    /// (ECMA-334 2nd ed 14.6.2, Unary minus operator).
    pub(super) fn bind_converted_negation(
        &mut self,
        operand: &BoundExpr,
        span: Span,
    ) -> Result<Option<BoundExpr>, ()> {
        use SpecialType::{Decimal, Double, Int32, Int64, Single};
        if !self.has_numeric_operator_conversion(&operand.ty) {
            return Ok(None);
        }
        let mut candidates = Candidates {
            binder: self,
            operands: [operand],
            parameters: Vec::new(),
        };
        for numeric in [Int32, Int64, Single, Double, Decimal] {
            candidates.value_forms([TypeSymbol::Special(numeric)], true);
        }
        if candidates.parameters.is_empty() {
            return Ok(None);
        }
        let [ty] = candidates.best()?;
        let value = self.apply_conversion(operand.clone(), &ty, span);
        if nullable_underlying(&ty).is_some() {
            return Ok(self.bind_lifted_unary(UnaryOperator::Minus, value, span));
        }
        if ty == TypeSymbol::Special(Decimal) {
            return self.bind_user_unary_operator("op_UnaryNegation", &value);
        }
        if self.lowers_to_checked_negation(UnaryOperator::Minus, &value, &ty) {
            return Ok(Some(self.checked_negation(value, ty)));
        }
        Ok(Some(BoundExpr {
            kind: BoundExprKind::Unary {
                operator: UnaryOperator::Minus,
                operand: Box::new(value),
                checked: self.checked_context,
            },
            ty,
        }))
    }

    pub(super) fn bind_converted_enum_complement(
        &mut self,
        operand: &BoundExpr,
        span: Span,
    ) -> Result<Option<BoundExpr>, ()> {
        let targets = self.operator_conversion_targets(&[&operand.ty]);
        let mut candidates = Candidates {
            binder: self,
            operands: [operand],
            parameters: Vec::new(),
        };
        for target in targets {
            if self.is_enum_type(&target) {
                candidates.value_forms([target], self.language_version != LanguageVersion::CSharp2);
            }
        }
        if candidates.parameters.is_empty() && !self.has_numeric_operator_conversion(&operand.ty) {
            return Ok(None);
        }
        for integer in [
            SpecialType::Int32,
            SpecialType::UInt32,
            SpecialType::Int64,
            SpecialType::UInt64,
        ] {
            candidates.value_forms([TypeSymbol::Special(integer)], true);
        }
        if candidates.parameters.is_empty() {
            return Ok(None);
        }
        let [ty] = candidates.best()?;
        let value = self.apply_conversion(operand.clone(), &ty, span);
        if nullable_underlying(&ty).is_some() {
            return Ok(self.bind_lifted_unary(UnaryOperator::Complement, value, span));
        }
        Ok(Some(BoundExpr {
            kind: BoundExprKind::Unary {
                operator: UnaryOperator::Complement,
                operand: Box::new(value),
                checked: self.checked_context,
            },
            ty,
        }))
    }

    /// Selects a predefined increment or decrement from the operand's implicit conversions
    /// (ECMA-334 2nd ed 14.2.3, Unary operator overload resolution, and 14.5.9, Postfix
    /// increment and decrement operators). Both notations use the same operators.
    pub(super) fn predefined_step_parameter(
        &mut self,
        operand: &BoundExpr,
        step_name: &str,
        span: Span,
    ) -> Option<TypeSymbol> {
        use SpecialType::{
            Byte, Char, Decimal, Double, Int16, Int32, Int64, SByte, Single, UInt16, UInt32, UInt64,
        };
        let mut candidates = Candidates {
            binder: self,
            operands: [operand],
            parameters: Vec::new(),
        };
        for numeric in [
            SByte, Byte, Int16, UInt16, Int32, UInt32, Int64, UInt64, Char, Single, Double, Decimal,
        ] {
            candidates.value_forms([TypeSymbol::Special(numeric)], true);
        }
        for ty in self.operator_conversion_targets(&[&operand.ty]) {
            if self.is_enum_type(&ty) {
                candidates.value_forms([ty], self.language_version != LanguageVersion::CSharp2);
            }
        }
        if candidates.parameters.is_empty() {
            return None;
        }
        // An applicable declared operator takes precedence even if its result cannot
        // be stored (ECMA-334 2nd ed 14.2.3, Unary operator overload resolution).
        let owner = nullable_underlying(&operand.ty).unwrap_or(&operand.ty);
        if self
            .unary_operators_in_chain(owner, step_name)
            .iter()
            .any(|method| self.converts(&operand.ty, &method.parameters[0]))
        {
            return None;
        }
        let Ok([parameter]) = candidates.best() else {
            self.report(Diagnostic::new(
                DiagnosticKind::AmbiguousUnaryOperator {
                    operator: if step_name == "op_Increment" {
                        "++"
                    } else {
                        "--"
                    }
                    .into(),
                    operand: operand.ty.to_string().into(),
                },
                span,
            ));
            return Some(TypeSymbol::Error);
        };
        if self.converts(&parameter, &operand.ty) {
            return Some(parameter);
        }
        if matches!(
            self.find_user_conversion(&parameter, &operand.ty, "op_Explicit", true, None),
            Ok(Some(_))
        ) {
            self.report(Diagnostic::new(
                DiagnosticKind::ExplicitConversionExists {
                    from: parameter.to_string().into(),
                    to: operand.ty.to_string().into(),
                },
                span,
            ));
        } else {
            self.report_no_implicit_conversion(&parameter, &operand.ty, span);
        }
        Some(TypeSymbol::Error)
    }

    /// Finds the pointer types that can participate in arithmetic through an implicit
    /// operand conversion (ECMA-334 2nd ed 14.2.4, Binary operator overload resolution,
    /// and 25.5.6, Pointer arithmetic).
    fn pointer_arithmetic_types(
        &self,
        operator: BinaryOperator,
        left: &TypeSymbol,
        right: &TypeSymbol,
        span: Span,
    ) -> Vec<TypeSymbol> {
        let mut pointers = Vec::new();
        if !matches!(operator, BinaryOperator::Add | BinaryOperator::Subtract)
            || !self.in_unsafe_context(span)
        {
            return pointers;
        }
        for (source, other) in [(left, right), (right, left)] {
            if !matches!(
                source,
                TypeSymbol::Named(_) | TypeSymbol::Instantiation { .. } | TypeSymbol::Parameter(_)
            ) {
                continue;
            }
            if matches!(other, TypeSymbol::Pointer(_)) {
                return alloc::vec![other.clone()];
            }
            for method in self.conversion_operators(source, "op_Implicit") {
                if matches!(&method.return_type, TypeSymbol::Pointer(element) if !element.is_void())
                    && !pointers.contains(&method.return_type)
                {
                    pointers.push(method.return_type);
                }
            }
        }
        pointers
    }

    /// Resolve the predefined numeric operator on the underlying values,
    /// then lift its parameters and result (ECMA-334 4th ed 14.2.4, Binary
    /// operator overload resolution, and 14.2.7, Lifted operators).
    pub(super) fn bind_lifted_numeric_compound(
        &mut self,
        operator: BinaryOperator,
        left: &BoundExpr,
        right: &BoundExpr,
        span: Span,
    ) -> Option<BoundExpr> {
        let first = self.nullable_value(left.clone(), span)?;
        let second = self.nullable_value(right.clone(), span)?;
        let mut candidates = Candidates {
            binder: self,
            operands: [&first, &second],
            parameters: Vec::new(),
        };
        for parameters in numeric_parameters(operator) {
            if right.ty == TypeSymbol::Special(SpecialType::Null) {
                // The null literal converts to every lifted count or right operand
                // (ECMA-334 4th ed 13.7.1, Null type conversions).
                if self.assignable(&first, &parameters[0]) {
                    candidates.parameters.push(parameters);
                }
            } else {
                candidates.consider(parameters);
            }
        }
        let applicable = !candidates.parameters.is_empty();
        let Ok([first, second]) = candidates.best() else {
            let operator = alloc::format!("{}=", operator_symbol(operator)).into();
            let left = left.ty.to_string().into();
            let right = right.ty.to_string().into();
            let kind = if applicable {
                DiagnosticKind::AmbiguousBinaryOperator { operator, left, right }
            } else {
                DiagnosticKind::OperatorNotApplicable { operator, left, right }
            };
            self.report(Diagnostic::new(kind, span));
            return Some(error_expr());
        };
        let left = self.apply_conversion(left.clone(), &self.nullable_of(&first), span);
        let right = self.apply_conversion(right.clone(), &self.nullable_of(&second), span);
        self.bind_lifted_binary(operator, left, right, span)
    }

    pub(super) fn bind_converted_binary_operator(
        &mut self,
        operator: BinaryOperator,
        left: &BoundExpr,
        right: &BoundExpr,
        span: Span,
    ) -> Option<BoundExpr> {
        use BinaryOperator as Op;
        use SpecialType::{Boolean, Int32, NInt, NUInt, Object, String};
        if left.ty.is_error()
            || right.ty.is_error()
            || !matches!(
                operator,
                Op::Add
                    | Op::Subtract
                    | Op::Multiply
                    | Op::Divide
                    | Op::Modulo
                    | Op::LeftShift
                    | Op::RightShift
                    | Op::BitwiseAnd
                    | Op::BitwiseOr
                    | Op::BitwiseXor
                    | Op::Equal
                    | Op::NotEqual
                    | Op::LessThan
                    | Op::LessThanOrEqual
                    | Op::GreaterThan
                    | Op::GreaterThanOrEqual
            )
        {
            return None;
        }
        let targets = self.operator_conversion_targets(&[&left.ty, &right.ty]);
        let mut candidates = Candidates {
            binder: self,
            operands: [left, right],
            parameters: Vec::new(),
        };
        let pointers = self.pointer_arithmetic_types(operator, &left.ty, &right.ty, span);
        // C# 2 requires an actual pointer operand (ECMA-334 4th ed 27.5, Pointers in
        // expressions). C# 3 again considers each pointer type with an applicable
        // signature (C# 3.0 spec, 7.2.4, Binary operator overload resolution, and
        // 18.5.6, Pointer arithmetic).
        if matches!(left.ty, TypeSymbol::Pointer(_)) || matches!(right.ty, TypeSymbol::Pointer(_))
            || (self.language_version != LanguageVersion::CSharp2
                && self.language_version < LanguageVersion::CSharp8)
        {
            for pointer in &pointers {
                candidates.pointer_arithmetic(operator, pointer);
            }
        }
        for target in &targets {
            if let Some(underlying) = self.enum_underlying_type(target) {
                let unlifted = self.language_version != LanguageVersion::CSharp2
                    || left.ty == *target
                    || right.ty == *target;
                for signature in EnumOperator::signatures(operator, target, &underlying) {
                    candidates.value_forms([signature.left, signature.right], unlifted);
                }
            }
        }
        let numeric = self.has_numeric_operator_conversion(&left.ty)
            || self.has_numeric_operator_conversion(&right.ty);
        if candidates.parameters.is_empty() && pointers.is_empty() && !numeric {
            return None;
        }

        let logical = matches!(operator, Op::BitwiseAnd | Op::BitwiseOr | Op::BitwiseXor);
        let equality = matches!(operator, Op::Equal | Op::NotEqual);
        // An applicable class equality operator takes the class itself in C# 2
        // and from C# 5 (ECMA-334 4th ed 14.9.6 and 5th ed 12.11.7, Reference
        // type equality operators). Its identity conversion wins. In C# 1, 3
        // and 4 the parameters are object, so a numeric signature can win
        // (ECMA-334 2nd ed 14.9.6, C# 3.0 spec, 7.9.6, and C# 4.0 spec,
        // 7.10.6, Reference type equality operators).
        if equality
            && numeric
            && (self.language_version == LanguageVersion::CSharp2
                || self.language_version >= LanguageVersion::CSharp5)
            && (self.null_equality_result(operator, &left.ty, &right.ty).is_some()
                || self.reference_equality_comparable(&left.ty, &right.ty))
        {
            return None;
        }

        // An implicit conversion alone cannot introduce a native operator
        // (C# 9.0 proposal, Native-sized integers, Operators).
        let native_operand = [&left.ty, &right.ty].into_iter().any(|ty| {
            matches!(nullable_underlying(ty).unwrap_or(ty), TypeSymbol::Special(NInt | NUInt))
        });
        for parameters in numeric_parameters(operator) {
            candidates.value_forms(parameters, true);
        }
        if native_operand {
            let shift = matches!(operator, Op::LeftShift | Op::RightShift);
            for special in [NInt, NUInt] {
                candidates.value_forms(
                    [
                        TypeSymbol::Special(special),
                        TypeSymbol::Special(if shift { Int32 } else { special }),
                    ],
                    true,
                );
            }
        }
        if logical || equality {
            candidates.value_forms([Boolean, Boolean].map(TypeSymbol::Special), true);
        }
        if operator == Op::Add || equality {
            candidates.consider([TypeSymbol::Special(String), TypeSymbol::Special(String)]);
        }
        if operator == Op::Add {
            candidates.consider([TypeSymbol::Special(String), TypeSymbol::Special(Object)]);
            candidates.consider([TypeSymbol::Special(Object), TypeSymbol::Special(String)]);
        }
        if self.language_version != LanguageVersion::CSharp2
            && (equality || matches!(operator, Op::Add | Op::Subtract))
        {
            for target in targets {
                if self.is_delegate_type(&target) {
                    candidates.consider([target.clone(), target]);
                }
            }
        }
        if candidates.parameters.is_empty() {
            return None;
        }
        let Ok([first, second]) = candidates.best() else {
            self.report(Diagnostic::new(
                DiagnosticKind::AmbiguousBinaryOperator {
                    operator: operator_symbol(operator).into(),
                    left: left.ty.to_string().into(),
                    right: right.ty.to_string().into(),
                },
                span,
            ));
            return Some(error_expr());
        };
        let left = self.convert_enum_operand(left.clone(), &first, span);
        let right = self.convert_enum_operand(right.clone(), &second, span);
        Some(self.bind_binary_operands(operator, left, right, span))
    }
}
