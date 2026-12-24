//! Range validation for explicit constant numeric and enumeration conversions
//! (ECMA-334 2nd ed 13.2.1, 13.2.2, and 14.15; 4th ed 13.2.1, 13.2.2, and 14.16).
//! The implicit int/long constant conversion rule (2nd ed 13.1.6; 4th ed 13.1.7)
//! is checked separately.

use super::{Binder, BoundExpr, is_decimal};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::integral_constant;
use crate::special::SpecialType;
use crate::types::TypeSymbol;
use alloc::string::{String, ToString};
use lamella_syntax::ast::Literal;
use lamella_syntax::span::Span;

/// A cast to a nullable type first converts the value to the underlying
/// type. Identify that step when a native integer is involved (C# 9.0
/// proposal, Native-sized integers, Conversions).
pub(super) fn native_constant_target<'a>(
    from: &TypeSymbol,
    to: &'a TypeSymbol,
) -> Option<&'a TypeSymbol> {
    use SpecialType::{NInt, NUInt};
    let target = crate::conversion::nullable_underlying(to).unwrap_or(to);
    match (from, target) {
        (TypeSymbol::Pointer(_), _) | (_, TypeSymbol::Pointer(_)) => None,
        (TypeSymbol::Special(NInt | NUInt), _) | (_, TypeSymbol::Special(NInt | NUInt)) => {
            Some(target)
        }
        _ => None,
    }
}

impl Binder {
    /// An invalid implicit conversion can also leave a native field without
    /// a constant. Check the range of the converted value even if the source
    /// is constant (C# 9.0 proposal, Native-sized integers, Constants).
    pub(super) fn native_field_constant_failed(
        &self,
        value: &BoundExpr,
        target: &TypeSymbol,
        folded: Option<&Literal>,
        before: usize,
        span: Span,
    ) -> bool {
        if value.ty == TypeSymbol::Special(SpecialType::Null) {
            return crate::native_integer::native_from_pointer_operator(&self.model, target).is_some();
        }
        let TypeSymbol::Special(target) = target else { return false };
        if !self.diagnostics[before..].iter().any(|d| {
            d.span == span && matches!(d.kind, DiagnosticKind::ExplicitConversionExists { .. })
        }) {
            return false;
        }
        match folded {
            None | Some(Literal::Null) => true,
            Some(Literal::Real { bits, .. }) => {
                let real = f64::from_bits(*bits);
                real.is_finite() && requires_wide_native(*target, real as i128, true)
            }
            Some(literal) => self.integral_constant_type(&value.ty)
                .and_then(|source| integral_constant::value(literal, source))
                .is_some_and(|number| requires_wide_native(*target, number, false)),
        }
    }

    /// Reports overflow and returns false when the constant conversion is out of range.
    pub(super) fn check_constant_cast_range(
        &mut self,
        operand: &BoundExpr,
        target: &TypeSymbol,
        span: Span,
    ) -> bool {
        // Nullable and user-defined types are not constant-expression types
        // (ECMA-334 2nd ed 14.15; 4th ed 14.16). Their numeric conversion steps
        // are evaluated at run time, even when the operand is constant.
        let native = native_constant_target(&operand.ty, target);
        let target = native.unwrap_or(target);
        let target_integral = self.integral_constant_type(target);
        if target_integral.is_none()
            && !matches!(
                target,
                TypeSymbol::Special(
                    SpecialType::Single | SpecialType::Double | SpecialType::Decimal
                )
            )
        {
            return true;
        }
        let source_integral = self.integral_constant_type(&operand.ty);
        let source_real = matches!(
            operand.ty,
            TypeSymbol::Special(SpecialType::Single | SpecialType::Double)
        );
        let source_decimal = is_decimal(&operand.ty);
        let decimal_conversion = source_decimal || is_decimal(target);
        if (!decimal_conversion && self.unchecked_context)
            || (source_integral.is_none() && !source_real && !source_decimal)
        {
            return true;
        }
        let Some(value) = self.constant_value(operand) else {
            return true;
        };

        let overflow = if let Some(target) = target_integral {
            let integer = match &value {
                Literal::Integer { .. } | Literal::Character(_) if source_integral.is_some() => {
                    source_integral.and_then(|source| integral_constant::value(&value, source))
                }
                Literal::Real { bits, .. } if source_real => {
                    let real = f64::from_bits(*bits);
                    // Rust truncates toward zero, then saturates at i128's ends.
                    // Both ends are outside every C# integral range, so even a
                    // huge finite source cannot saturate into a valid result.
                    real.is_finite().then_some(real as i128)
                }
                Literal::Decimal { .. } if source_decimal => decimal_integer(&value),
                _ => return true,
            };
            if !source_decimal
                && let Some(integer) = integer
                && requires_wide_native(target, integer, source_real)
            {
                self.report(Diagnostic::new(DiagnosticKind::NativeConstantMayOverflow {
                    value: native_constant_text(&value, source_integral).into(),
                    to: TypeSymbol::Special(target).to_string().into(),
                }, span));
                return true;
            }
            let (width, signed) = integral_constant::layout(target).expect("integral target");
            let (min, max) = if signed {
                let limit = 1i128 << (width - 1);
                (-limit, limit - 1)
            } else {
                (0, (1i128 << width) - 1)
            };
            integer.is_none_or(|integer| integer < min || integer > max)
        } else if is_decimal(target) && source_real {
            let Literal::Real { bits, .. } = &value else {
                return true;
            };
            let real = f64::from_bits(*bits);
            // Decimal.MaxValue = 2^96 - 1. The nearest float/double at that
            // boundary is exactly 2^96; the next lower value fits. Do not round
            // an out-of-range source into range, even inside unchecked
            // (ECMA-334 2nd ed 13.2.1; 4th ed 13.2.1).
            !real.is_finite() || real.abs() >= (1u128 << 96) as f64
        } else {
            // Integral values fit decimal (ECMA-334 2nd ed 13.1.2; 4th ed 13.1.2).
            // A double-to-float conversion may produce infinity without throwing
            // (2nd ed 13.2.1; 4th ed 13.2.1).
            false
        };
        if !overflow {
            return true;
        }

        let value = if native.is_some() {
            native_constant_text(&value, source_integral)
        } else {
            display_value(&value, source_integral)
        }.into();
        let to = target.to_string().into();
        let kind = if decimal_conversion {
            // Decimal conversions can overflow even in an unchecked context
            // (ECMA-334 2nd ed 13.2.1; 4th ed 13.2.1), so unchecked is no remedy.
            DiagnosticKind::ConstantOutOfRange { value, to }
        } else {
            DiagnosticKind::CheckedConstantConversionOverflow { value, to }
        };
        self.report(Diagnostic::new(kind, span));
        false
    }
}

/// The widest runtime range for a native cast. A value that fits only
/// this range cannot be folded (C# 9.0 proposal, Native-sized integers,
/// Constants).
fn native_cast_range(target: SpecialType) -> Option<SpecialType> {
    match target {
        SpecialType::NInt => Some(SpecialType::Int64),
        SpecialType::NUInt => Some(SpecialType::UInt64),
        _ => None,
    }
}

fn requires_wide_native(target: SpecialType, integer: i128, source_real: bool) -> bool {
    let Some(wide) = native_cast_range(target) else { return false };
    !integral_constant::fits(integer, target)
        && integral_constant::fits(integer, wide)
        && !(source_real && integer == i128::from(i64::MIN))
}

fn native_constant_text(value: &Literal, integral: Option<SpecialType>) -> String {
    match value {
        Literal::Decimal { .. } => alloc::format!("{}M", display_value(value, integral)),
        Literal::Real { bits, suffix } if f64::from_bits(*bits).is_finite() => {
            let real = f64::from_bits(*bits);
            let single = matches!(suffix, lamella_syntax::token::RealSuffix::Float);
            let text = if single {
                alloc::format!("{:E}", real as f32)
            } else {
                alloc::format!("{real:E}")
            };
            if let Some((digits, exponent)) = text.split_once('E')
                && let Ok(power) = exponent.parse::<i32>()
                && power >= if single { 9 } else { 17 }
            {
                return alloc::format!("{digits}E+{power:02}");
            }
            if single { (real as f32).to_string() } else { real.to_string() }
        }
        _ => display_value(value, integral),
    }
}

/// Truncates a decimal constant toward zero without losing any of its 96 magnitude bits.
pub(super) fn decimal_integer(value: &Literal) -> Option<i128> {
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
    let magnitude = decimal_magnitude(*lo, *mid, *hi) / 10u128.checked_pow(u32::from(*scale))?;
    let integer = magnitude as i128;
    Some(if *negative { -integer } else { integer })
}

fn decimal_magnitude(lo: u32, mid: u32, hi: u32) -> u128 {
    u128::from(lo) | (u128::from(mid) << 32) | (u128::from(hi) << 64)
}

pub(super) fn display_value(value: &Literal, integral: Option<SpecialType>) -> String {
    match value {
        Literal::Integer { .. } | Literal::Character(_) => integral
            .and_then(|ty| integral_constant::value(value, ty))
            .expect("integral constant")
            .to_string(),
        Literal::Real { bits, .. } => {
            let real = f64::from_bits(*bits);
            if real == f64::INFINITY {
                "∞".into()
            } else if real == f64::NEG_INFINITY {
                "-∞".into()
            } else {
                real.to_string()
            }
        }
        Literal::Decimal {
            lo,
            mid,
            hi,
            scale,
            negative,
        } => {
            let mut text = decimal_magnitude(*lo, *mid, *hi).to_string();
            if *scale != 0 {
                let scale = usize::from(*scale);
                while text.len() <= scale {
                    text.insert(0, '0');
                }
                text.insert(text.len() - scale, '.');
            }
            if *negative {
                text.insert(0, '-');
            }
            text
        }
        _ => unreachable!("numeric constant"),
    }
}
