//! Write the variance of each interface and delegate parameter alongside
//! its constraints (ECMA-335 3rd ed II.22.20, GenericParam : 0x2A).

use super::*;
use lamella_binder::symbols::{TypeParameterConstraints, Variance};

pub(super) fn emit_variant_parameters(
    binder: &Binder,
    declaring: &TypeSymbol,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    owner: Token,
    names: &[Box<str>],
    constraints: &[TypeParameterConstraints],
) {
    let variance = binder
        .model()
        .get_by_symbol(declaring)
        .map(|info| (owner, info.type_parameter_variance.clone()));
    let outer = core::mem::replace(&mut tokens.variance, variance);
    emit_generic_parameters(image, tokens, owner, names, constraints);
    tokens.variance = outer;
}

// Number starts at zero for each owner. The low two bits of Flags
// encode the direction (ECMA-335 3rd ed II.23.1.7, Flags for Generic
// Parameters [GenericParamAttributes]).
pub(super) fn variance_bits(tokens: &Tokens, owner: Token, number: usize) -> u16 {
    let slot = tokens
        .variance
        .as_ref()
        .filter(|(token, _)| *token == owner)
        .and_then(|(_, slots)| slots.get(number));
    match slot {
        Some(Variance::Covariant) => 0x0001,
        Some(Variance::Contravariant) => 0x0002,
        _ => 0,
    }
}
