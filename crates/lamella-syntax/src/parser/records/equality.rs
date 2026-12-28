//! Build the reference checks and equality operators of a record class.

use super::{RecordMemberChoices, RecordRole};
use crate::parser::{
    BinaryOperator, Box, Expr, ExprKind, Literal, Member, Modifier, OverloadableOperator, PredefinedType,
    Span, TypeRef, UnaryOperator, Vec, synth_binary, synth_call, synth_member, synth_parameter,
    synth_predefined, synth_return_body, synth_type,
};

fn as_object(value: Expr, span: Span) -> Expr {
    Expr::new(
        ExprKind::Cast {
            target: synth_predefined(PredefinedType::Object, span),
            operand: Box::new(value),
        },
        span,
    )
}

impl RecordMemberChoices<'_> {
    // Call the direct base's typed Equals without virtual dispatch. The
    // cast prevents another overload on the base from intercepting the
    // call (C# 9 proposal, Records, Equality members).
    pub(in crate::parser) fn base_comparison(&self, other: Expr, span: Span) -> Expr {
        if let Some(derived) = &self.derived {
            let base = Expr::new(ExprKind::Base, span);
            let argument = Expr::new(
                ExprKind::Cast {
                    target: derived.base.clone(),
                    operand: Box::new(other),
                },
                span,
            );
            return synth_call(synth_member(base, "Equals", span), alloc::vec![argument], span);
        }
        let present = synth_binary(
            as_object(other.clone(), span),
            BinaryOperator::NotEqual,
            Expr::new(ExprKind::Literal(Literal::Null), span),
            span,
        );
        let this = Expr::new(ExprKind::This, span);
        let contract = synth_binary(
            synth_member(this, "EqualityContract", span),
            BinaryOperator::Equal,
            synth_member(other, "EqualityContract", span),
            span,
        );
        synth_binary(present, BinaryOperator::LogicalAnd, contract, span)
    }

    // The root hashes the contract. Each child starts with its base's
    // hash and folds in only its own fields (C# 9 proposal, Records,
    // Equality members).
    pub(in crate::parser) fn hash_seed(
        &self,
        span: Span,
        hash_of: impl FnOnce(Expr, TypeRef) -> Expr,
    ) -> Expr {
        if self.derived.is_some() {
            let base = Expr::new(ExprKind::Base, span);
            return synth_call(synth_member(base, "GetHashCode", span), Vec::new(), span);
        }
        hash_of(
            synth_member(Expr::new(ExprKind::This, span), "EqualityContract", span),
            synth_type(&["System", "Type"], span),
        )
    }
}

// Convert both operands so an overload on (object, R) or (R, object)
// cannot intercept the reference comparison (C# 9 proposal, Records,
// Equality members).
fn same_instance(left: Expr, right: Expr, span: Span) -> Expr {
    synth_binary(
        as_object(left, span),
        BinaryOperator::Equal,
        as_object(right, span),
        span,
    )
}

pub(in crate::parser) fn record_equals(test: Expr, span: Span) -> Expr {
    let this = Expr::new(ExprKind::This, span);
    let other = Expr::name(Box::from("other"), span);
    synth_binary(
        same_instance(this, other, span),
        BinaryOperator::LogicalOr,
        test,
        span,
    )
}

// Equality tests identity before calling the typed Equals. Inequality
// negates the result of equality (C# 9 proposal, Records, Equality members).
pub(in crate::parser) fn record_operator_syntax(
    choices: &RecordMemberChoices<'_>,
    record_ty: &TypeRef,
    span: Span,
    generated: &mut Vec<Member>,
) {
    let left = || Expr::name(Box::from("left"), span);
    let right = || Expr::name(Box::from("right"), span);
    let mut emit = |operator, test| {
        generated.push(Member::Operator {
            modifiers: alloc::vec![Modifier::Public, Modifier::Static],
            return_type: synth_predefined(PredefinedType::Bool, span),
            operator,
            operator_span: span,
            parameters: alloc::vec![
                synth_parameter(record_ty.clone(), "left", span),
                synth_parameter(record_ty.clone(), "right", span),
            ],
            body: Some(synth_return_body(test, span)),
            attributes: Vec::new(),
            span,
        });
    };
    if choices.generate(RecordRole::Equality) {
        let present = synth_binary(
            as_object(left(), span),
            BinaryOperator::NotEqual,
            Expr::new(ExprKind::Literal(Literal::Null), span),
            span,
        );
        let call = synth_call(synth_member(left(), "Equals", span), alloc::vec![right()], span);
        let test = synth_binary(
            same_instance(left(), right(), span),
            BinaryOperator::LogicalOr,
            synth_binary(present, BinaryOperator::LogicalAnd, call, span),
            span,
        );
        emit(OverloadableOperator::Equality, test);
    }
    if choices.generate(RecordRole::Inequality) {
        let equal = synth_binary(left(), BinaryOperator::Equal, right(), span);
        let negate = ExprKind::Unary {
            operator: UnaryOperator::Not,
            operand: Box::new(Expr::new(ExprKind::Parenthesized(Box::new(equal)), span)),
        };
        emit(OverloadableOperator::Inequality, Expr::new(negate, span));
    }
}
