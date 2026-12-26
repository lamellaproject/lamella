//! Imported signatures use the native integer types selected for the current
//! compilation (C# 11.0 proposal, Numeric IntPtr, Summary).

use crate::special::SpecialType;
use crate::symbols::{MethodSymbol, TypeInfo};
use crate::types::TypeSymbol;

/// Binding and emission use the same entry for each pair of numeric types
/// (C# 9.0 proposal, Native-sized integers, Conversions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeConversion {
    /// The binder may insert this conversion without a cast.
    pub implicit: bool,
    /// The emitter uses this step unless it needs an overflow check.
    pub step: NativeConversionStep,
}

/// The unchecked instruction depends on which end of a conversion is wider.
/// A checked explicit conversion instead tests the destination range (C# 9.0
/// proposal, Native-sized integers, Conversions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeConversionStep {
    /// Leave the existing bits on the stack when only the sign changes.
    KeepBits,
    /// Use the conversion instruction for the given type.
    Convert(SpecialType),
    /// Read the unsigned value before rounding to the given floating-point type.
    UnsignedReal(SpecialType),
    /// Bind a decimal operator call with this intermediate integer type.
    DecimalOperator(SpecialType),
}

/// Look up a conversion that has a native integer at either end.
/// Identity conversions and pairs outside the table return `None`.
#[must_use]
pub fn native_conversion(from: SpecialType, to: SpecialType) -> Option<NativeConversion> {
    use NativeConversionStep::{Convert, DecimalOperator, KeepBits, UnsignedReal};
    use SpecialType::{
        Byte, Char, Decimal, Double, Int16, Int32, Int64, NInt, NUInt, SByte, Single, UInt16,
        UInt32, UInt64,
    };
    let (implicit, step) = match (from, to) {
        (SByte | Int16 | Int32, NInt | NUInt) => (to == NInt, Convert(NInt)),
        (Byte | UInt16 | Char, NInt | NUInt) => (true, Convert(NUInt)),
        (UInt32, NInt | NUInt) => (to == NUInt, Convert(NUInt)),
        (Int64 | UInt64 | Single | Double, NInt | NUInt) => (false, Convert(to)),
        (NInt, NUInt) | (NUInt, NInt) => (false, KeepBits),
        (NInt | NUInt, SByte | Byte | Int16 | UInt16 | Char | Int32 | UInt32) => (false, Convert(to)),
        (NInt, Int64 | UInt64) => (to == Int64, Convert(Int64)),
        (NUInt, Int64 | UInt64) => (to == UInt64, Convert(UInt64)),
        (NInt, Single | Double) => (true, Convert(to)),
        (NUInt, Single | Double) => (true, UnsignedReal(to)),
        (NInt, Decimal) | (Decimal, NInt) => (to == Decimal, DecimalOperator(Int64)),
        (NUInt, Decimal) | (Decimal, NUInt) => (to == Decimal, DecimalOperator(UInt64)),
        _ => return None,
    };
    Some(NativeConversion { implicit, step })
}

pub(crate) fn is_native_pair(left: SpecialType, right: SpecialType) -> bool {
    use SpecialType::{NInt, NUInt};
    matches!(left, NInt | NUInt) || matches!(right, NInt | NUInt)
}

/// Finds the common integral type when at least one operand is native.
/// A signed native integer needs a long to accommodate a uint. No integral
/// type accepts both a signed native integer and an unsigned native integer
/// (C# 9.0 proposal, Native-sized integers, Binary numeric promotions).
pub(crate) fn native_promotion(left: SpecialType, right: SpecialType) -> Option<SpecialType> {
    use SpecialType::{Int16, Int32, Int64, NInt, NUInt, SByte, UInt32, UInt64};
    let (native, other) = if matches!(left, NInt | NUInt) { (left, right) } else { (right, left) };
    match (native, other) {
        (NInt, NUInt | UInt64) | (NUInt, SByte | Int16 | Int32 | NInt | Int64) => None,
        (NInt, UInt32 | Int64) => Some(Int64),
        (NUInt, UInt64) => Some(UInt64),
        _ => Some(native),
    }
}

fn typed_native_conversion(from: &TypeSymbol, to: &TypeSymbol) -> Option<NativeConversion> {
    let (TypeSymbol::Special(source), TypeSymbol::Special(target)) = (from, to) else {
        return None;
    };
    native_conversion(*source, *target)
}

pub(crate) fn native_explicit_exists(
    model: &crate::symbols::Model,
    from: &TypeSymbol,
    to: &TypeSymbol,
) -> bool {
    use crate::conversion::nullable_underlying;
    use SpecialType::{NInt, NUInt};
    let source = nullable_underlying(from).unwrap_or(from);
    let target = nullable_underlying(to).unwrap_or(to);
    typed_native_conversion(source, target).is_some()
        || match (source, target) {
            (TypeSymbol::Pointer(_), TypeSymbol::Special(NInt | NUInt)) => true,
            (TypeSymbol::Special(NInt | NUInt), TypeSymbol::Pointer(_)) => {
                source == from || native_pointer_operator(model, source).is_some()
            }
            (TypeSymbol::Special(NInt | NUInt), other)
            | (other, TypeSymbol::Special(NInt | NUInt)) => model.enum_underlying(other).is_some(),
            _ => false,
        }
}

// The lifted conversion needs this exact library method. Looking it up
// directly keeps the declared operators out of overload resolution.
pub(crate) fn native_pointer_operator<'a>(
    model: &'a crate::symbols::Model,
    source: &TypeSymbol,
) -> Option<&'a MethodSymbol> {
    native_pointer_conversion(model, source, false)
}

pub(crate) fn native_from_pointer_operator<'a>(
    model: &'a crate::symbols::Model,
    target: &TypeSymbol,
) -> Option<&'a MethodSymbol> {
    native_pointer_conversion(model, target, true)
}

fn native_pointer_conversion<'a>(
    model: &'a crate::symbols::Model,
    ty: &TypeSymbol,
    from_pointer: bool,
) -> Option<&'a MethodSymbol> {
    let TypeSymbol::Special(native @ (SpecialType::NInt | SpecialType::NUInt)) = ty else {
        return None;
    };
    let (namespace, name) = native.full_name();
    model.get(namespace, name)?.methods.iter().find(|method| {
        let [parameter] = method.parameters.as_slice() else { return false };
        let (pointer, integer) = if from_pointer {
            (parameter, &method.return_type)
        } else {
            (&method.return_type, parameter)
        };
        method.is_operator && method.is_static && !method.is_vararg
            && method.accessibility == crate::symbols::Accessibility::Public
            && &*method.name == "op_Explicit"
            && method.type_parameters.is_empty()
            && integer == ty
            && matches!(pointer, TypeSymbol::Pointer(element) if element.is_void())
    })
}

pub(crate) fn native_decimal_intermediate(from: &TypeSymbol, to: &TypeSymbol) -> Option<TypeSymbol> {
    match typed_native_conversion(from, to)?.step {
        NativeConversionStep::DecimalOperator(ty) => Some(TypeSymbol::Special(ty)),
        _ => None,
    }
}

pub(crate) fn native_special(ty: &TypeSymbol) -> Option<SpecialType> {
    let TypeSymbol::Named(parts) = ty else { return None };
    let [namespace, name] = &**parts else { return None };
    if &**namespace != "System" {
        return None;
    }
    match &**name {
        "IntPtr" => Some(SpecialType::NInt),
        "UIntPtr" => Some(SpecialType::NUInt),
        _ => None,
    }
}

// A reference model can be reused at another language version. Restore the
// framework names if that compilation treats the two types as structures.
pub(crate) fn map_native_slots(ty: &mut TypeSymbol, enabled: bool) {
    match ty {
        TypeSymbol::Named(_) if enabled => {
            if let Some(special) = native_special(ty) {
                *ty = TypeSymbol::Special(special);
            }
        }
        TypeSymbol::Special(special @ (SpecialType::NInt | SpecialType::NUInt)) if !enabled => {
            let (ns, name) = special.full_name();
            *ty = TypeSymbol::Named([ns.into(), name.into()].into());
        }
        TypeSymbol::Array { element, .. }
        | TypeSymbol::Pointer(element)
        | TypeSymbol::ByRef(element) => map_native_slots(element, enabled),
        TypeSymbol::Instantiation { arguments, .. } => {
            for argument in arguments.iter_mut() {
                map_native_slots(argument, enabled);
            }
        }
        _ => {}
    }
}

pub(crate) fn project_native_members(info: &mut TypeInfo, enabled: bool) {
    crate::symbols::map_imported_types(info, |ty| map_native_slots(ty, enabled));
}

/// Whether [`map_native_slots`] finds something to change in `ty`, in either direction.
fn is_native_slot(ty: &TypeSymbol) -> bool {
    match ty {
        TypeSymbol::Named(_) => native_special(ty).is_some(),
        TypeSymbol::Special(special) => matches!(special, SpecialType::NInt | SpecialType::NUInt),
        TypeSymbol::Array { element, .. }
        | TypeSymbol::Pointer(element)
        | TypeSymbol::ByRef(element) => is_native_slot(element),
        TypeSymbol::Instantiation { arguments, .. } => arguments.iter().any(is_native_slot),
        _ => false,
    }
}

/// Whether [`project_native_members`] changes `info`: it asks the same signatures and changes none of them.
pub(crate) fn names_native_integers(info: &mut TypeInfo) -> bool {
    let mut found = false;
    crate::symbols::map_imported_types(info, |ty| found |= is_native_slot(ty));
    found
}
