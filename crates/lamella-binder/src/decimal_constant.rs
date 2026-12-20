//! Decimal constant arithmetic, comparison, and numeric conversion
//! (ECMA-334 2nd ed 13.2.1, 14.7, 14.9.3; 4th ed 13.2.1, 14.7, 14.9.3).

use crate::special::SpecialType;
use lamella_decimal::{Dec, Fault};
use lamella_syntax::ast::{BinaryOperator, Literal};
use lamella_syntax::token::RealSuffix;

/// Rounds the exact binary value to the nearest representable decimal and keeps
/// the scale at which it was rounded. A tie selects the even coefficient
/// (ECMA-334 2nd ed 11.1.6 and 13.2.1, 4th ed 11.1.7 and 13.2.1,
/// C# 3.0 spec, 6.2.1, C# 4.0 spec, 6.2.1, ECMA-334 5th ed 11.3.2,
/// 6th ed 10.3.2, and 7th ed 10.3.2).
pub(crate) fn from_real(value: f64) -> Option<Literal> {
    lamella_decimal::from_double(value).ok().map(literal)
}

/// Rounds a decimal directly to the destination floating-point precision
/// (ECMA-334 2nd ed 13.2.1; 4th ed 13.2.1).
pub(crate) fn to_real(value: &Literal, target: SpecialType) -> Option<Literal> {
    let Literal::Decimal {
        lo,
        mid,
        hi,
        scale,
        negative,
    } = value
    else {
        return None;
    };
    let coefficient = u128::from(*lo) | (u128::from(*mid) << 32) | (u128::from(*hi) << 64);
    // Parsing the exact decimal spelling at the target precision avoids rounding
    // the coefficient or a double intermediate before a float result is chosen.
    let text = alloc::format!(
        "{}{}e-{}",
        if *negative { "-" } else { "" },
        coefficient,
        scale
    );
    let (value, suffix) = match target {
        SpecialType::Single => (f64::from(text.parse::<f32>().ok()?), RealSuffix::Float),
        SpecialType::Double => (text.parse::<f64>().ok()?, RealSuffix::Double),
        _ => return None,
    };
    Some(crate::declaration::real_constant(value, suffix))
}

fn operand(literal: &Literal) -> Option<Dec> {
    let Literal::Decimal {
        lo,
        mid,
        hi,
        scale,
        negative,
    } = literal
    else {
        return None;
    };
    let flags = (u32::from(*scale) << 16) | (u32::from(*negative) << 31);
    Some(lamella_decimal::decode([*lo, *mid, *hi, flags]))
}

fn literal(words: [u32; 4]) -> Literal {
    let [lo, mid, hi, flags] = words;
    let scale = (flags >> 16) as u8;
    Literal::Decimal {
        lo,
        mid,
        hi,
        scale,
        negative: flags & 0x8000_0000 != 0 && (lo | mid | hi != 0 || scale != 0),
    }
}

/// Applies the zero and quotient scale rules of ECMA-334 2nd ed 11.1.6 and 14.7.2.
pub(crate) fn normalize_csharp1(value: &mut Literal, operator: BinaryOperator) {
    let Literal::Decimal {
        lo,
        mid,
        hi,
        scale,
        negative,
    } = value
    else {
        return;
    };
    let mut coefficient = u128::from(*lo) | (u128::from(*mid) << 32) | (u128::from(*hi) << 64);
    if coefficient == 0 {
        *scale = 0;
        *negative = false;
    } else if operator == BinaryOperator::Divide {
        while *scale != 0 && coefficient % 10 == 0 {
            coefficient /= 10;
            *scale -= 1;
        }
        *lo = coefficient as u32;
        *mid = (coefficient >> 32) as u32;
        *hi = (coefficient >> 64) as u32;
    }
}

/// Evaluates a predefined operator on two decimal constants, preserving a fault
/// separately from an operand or operator that is not a decimal constant.
pub(crate) fn binary(
    operator: BinaryOperator,
    left: &Literal,
    right: &Literal,
) -> Option<Result<Literal, Fault>> {
    use BinaryOperator as Op;
    let (left, right) = (operand(left)?, operand(right)?);
    let value = match operator {
        Op::Add => lamella_decimal::add(left, right),
        Op::Subtract => lamella_decimal::subtract(left, right),
        Op::Multiply => lamella_decimal::multiply(left, right),
        Op::Divide => lamella_decimal::divide(left, right),
        Op::Modulo => lamella_decimal::remainder(left, right),
        Op::Equal
        | Op::NotEqual
        | Op::LessThan
        | Op::LessThanOrEqual
        | Op::GreaterThan
        | Op::GreaterThanOrEqual => {
            return Some(lamella_decimal::compare(left, right).map(|order| {
                Literal::Boolean(match operator {
                    Op::Equal => order == 0,
                    Op::NotEqual => order != 0,
                    Op::LessThan => order < 0,
                    Op::LessThanOrEqual => order <= 0,
                    Op::GreaterThan => order > 0,
                    Op::GreaterThanOrEqual => order >= 0,
                    _ => unreachable!(),
                })
            }));
        }
        _ => return None,
    };
    Some(value.map(literal))
}
