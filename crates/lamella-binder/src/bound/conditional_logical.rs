use super::{
    ArgumentConstant, Binder, BoundExpr, BoundExprKind, Judged, MethodReference, OverloadResult,
    abstract_member_signature, error_expr, input_element, input_operator_argument, operator_symbol,
    resolve_overload,
};
use crate::conversion::nullable_underlying;
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::symbols::MethodSymbol;
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::ToString;
use alloc::vec::Vec;
use lamella_syntax::ast::BinaryOperator;
use lamella_syntax::span::Span;
use lamella_syntax::version::LanguageVersion;

impl Binder {
    /// Includes the lifted binary operator when both operands convert to its nullable
    /// parameters (ECMA-334 4th ed 14.2.7, Lifted operators).
    pub(super) fn lifted_binary_candidate<'a>(
        &self,
        method: &'a MethodSymbol,
        left: &BoundExpr,
        right: &BoundExpr,
    ) -> Option<Judged<'a>> {
        let [first, second] = method.parameters.as_slice() else { return None };
        let (first, second) = (input_element(first), input_element(second));
        if self.language_version < LanguageVersion::CSharp2
            || ![first, second, &method.return_type]
                .iter()
                .all(|ty| self.satisfies_value_type_constraint(ty))
        {
            return None;
        }
        let first = self.nullable_of(first);
        let second = self.nullable_of(second);
        (self.assignable(left, &first) && self.assignable(right, &second)).then(|| Judged {
            method,
            types: alloc::vec![first, second],
            normal: true,
            parameter_order: alloc::vec![0, 1],
            used: 2,
            defaulted: false,
        })
    }

    fn conditional_truth_operator(
        &self,
        declaring: &TypeSymbol,
        name: &str,
        operand: &TypeSymbol,
    ) -> Option<MethodSymbol> {
        let mut candidates = self.unary_operators_in_chain(declaring, name);
        // The type declaring the bitwise operator must declare the truth pair
        // (ECMA-334 2nd ed 14.11.2, User-defined conditional logical operators).
        if self.language_version < LanguageVersion::CSharp8 {
            candidates.retain(|method| self.operator_declaring_type(declaring, method) == *declaring);
        }
        match resolve_overload(
            self, &candidates, core::slice::from_ref(operand),
            &[ArgumentConstant::default()], &[], self.language_version,
        ) {
            OverloadResult::Resolved(method) => Some(method),
            _ => None,
        }
    }

    /// Saves the converted left operand before its truth test. The branch that calls
    /// the selected bitwise operator evaluates the right operand (ECMA-334 2nd ed
    /// 14.11.2, User-defined conditional logical operators).
    pub(super) fn bind_conditional_logical_call(
        &mut self,
        bitwise: BinaryOperator,
        method: MethodReference,
        lifted: bool,
        left: &BoundExpr,
        right: &BoundExpr,
        span: Span,
    ) -> BoundExpr {
        let declaring = &method.declaring_type;
        let signature = || {
            abstract_member_signature(
                &declaring.to_string(),
                &format!("operator {}", operator_symbol(bitwise)),
                &method.parameters,
            )
        };
        let result = if lifted { self.nullable_of(&method.return_type) } else { method.return_type.clone() };
        let nullable_result = self.language_version >= LanguageVersion::CSharp8
            && nullable_underlying(&result) == Some(declaring);
        let valid_result = result == *declaring || nullable_result;
        if !valid_result || method.parameters.iter().any(|ty| input_element(ty) != &method.return_type) {
            self.report(Diagnostic::new(
                DiagnosticKind::ConditionalLogicalSignature { method: signature() }, span,
            ));
            return error_expr();
        }
        let (test, other) = if bitwise == BinaryOperator::BitwiseAnd {
            ("op_False", "op_True")
        } else {
            ("op_True", "op_False")
        };
        let (Some(truth), Some(_)) = (
            self.conditional_truth_operator(declaring, test, &result),
            self.conditional_truth_operator(declaring, other, &result),
        ) else {
            self.report(Diagnostic::new(
                DiagnosticKind::ConditionalLogicalTruthPair {
                    method: signature(),
                    declaring: declaring.to_string().into(),
                },
                span,
            ));
            return error_expr();
        };
        let mut spilled = Vec::new();
        let converted = self.apply_conversion(left.clone(), &result, span);
        let saved = Self::spill_named_operand(converted, &mut spilled);
        let condition = self.unary_operator_call(declaring, truth, saved.clone());
        let right = self.apply_conversion(right.clone(), &result, span);
        let combined = if lifted {
            self.bind_lifted_binary(bitwise, saved.clone(), right, span).unwrap_or_else(error_expr)
        } else {
            self.warn_operator_input(&right, &method.parameters[1], span);
            BoundExpr {
                ty: result.clone(),
                kind: BoundExprKind::Call {
                    callee: Box::new(error_expr()),
                    arguments: alloc::vec![
                        input_operator_argument(saved.clone(), &method.parameters[0]),
                        input_operator_argument(right, &method.parameters[1]),
                    ],
                    method: Some(method),
                },
            }
        };
        let conditional = BoundExpr {
            ty: result,
            kind: BoundExprKind::Conditional {
                condition: Box::new(condition),
                when_true: Box::new(saved),
                when_false: Box::new(combined),
            },
        };
        Self::spilling(conditional, spilled)
    }
}
