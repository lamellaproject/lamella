//! Encode the access bits that fields and methods share.

use lamella_syntax::ast::Modifier;

/// Both modifier orders select FamANDAssem (ECMA-335 1st ed II.22.1.5,
/// Flags for Fields [FieldAttributes], and II.22.1.9, Flags for Methods [MethodAttributes]).
pub(crate) fn family_visibility(modifiers: &[Modifier]) -> Option<u16> {
    let pair = modifiers.contains(&Modifier::Private) && modifiers.contains(&Modifier::Protected);
    pair.then_some(0x0002)
}
