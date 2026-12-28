//! Lookup and dispatch distinguish the parameter kinds of inherited methods
//! (ECMA-334 2nd ed 10.6, Signatures and overloading, and 10.7.1.2, Hiding through inheritance).

mod unmanaged;

use super::{
    ArgumentConstant, BoundExpr, BoundExprKind, Judged, MethodSymbol, ParameterMode, Span, TypeSymbol,
    map_arguments,
};

/// Input parameters also have a distinct kind for hiding and overriding
/// (ECMA-334 7th ed 7.6, Signatures and overloading).
pub(super) fn same_passing_modes(left: &MethodSymbol, right: &MethodSymbol) -> bool {
    left.signature_parameter_modes().eq(right.signature_parameter_modes())
}

/// A method in a derived class can exclude a base method only if the written
/// modifiers match its parameters (ECMA-334 2nd ed 14.4.2.1, Applicable function member).
/// The ordinary conversion check handles arguments without modifiers, including
/// values passed to input parameters (ECMA-334 7th ed 12.6.4.2, Applicable function member).
pub(super) fn written_modes(
    method: &MethodSymbol,
    names: &[Option<(&str, Span)>],
    facts: &[ArgumentConstant],
) -> bool {
    // Extension selection adds the receiver to the arguments after member lookup.
    if names.len() != facts.len() || facts.iter().all(|arg| arg.mode == ParameterMode::Value) {
        return true;
    }
    let matches = |arg: &ArgumentConstant, mode| arg.mode == ParameterMode::Value || arg.mode == mode;
    let modes = method.signature_parameter_modes();
    if names.iter().all(Option::is_none) {
        return facts.iter().zip(modes).all(|(arg, mode)| matches(arg, mode));
    }
    map_arguments(method, names).is_some_and(|slots| {
        slots.iter().zip(modes).all(|(slot, mode)| slot.is_none_or(|i| matches(&facts[i], mode)))
    })
}

fn explicit_input(argument: &BoundExpr) -> bool {
    matches!(argument.kind, BoundExprKind::Ref { out: false, .. })
        && matches!(argument.ty, TypeSymbol::ByRef(_))
}

/// In a static call to an extension method, a written `in` requires an identity
/// conversion (ECMA-334 7th ed 15.6.10, Extension methods, and 12.6.4.2,
/// Applicable function member). Keep the reference type for that comparison.
pub(super) fn input_call_map<'a>(mut call: Judged<'a>, arguments: &[BoundExpr]) -> Judged<'a> {
    if let Some(index) = call.input_receiver_argument()
        && arguments.get(index).is_some_and(explicit_input)
    {
        call.types[index] = call.method.parameters[0].clone();
    }
    call
}

/// A written input already carries its address. Only an implicit input
/// needs the receiver conversion and an address after overload resolution
/// (ECMA-334 7th ed 12.6.2.3, Run-time evaluation of argument lists).
pub(super) fn implicit_receiver_index(call: &Judged<'_>, arguments: &[BoundExpr]) -> Option<usize> {
    call.input_receiver_argument().filter(|&i| !explicit_input(&arguments[i]))
}
