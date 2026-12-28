//! Emit the setter reference for an index initializer on a constructed type.

use super::*;
use lamella_binder::MethodReference;

// An init setter carries a required modifier on its return type
// (C# 9 proposal, Init Only Setters, Metadata encoding). For a source
// indexer the token table records this on the definition. Use the
// open parameter types to distinguish overloads on the same type.
pub(super) fn mint_init_indexer(
    method: &MethodReference,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> bool {
    if method.is_static || method.parameters.len() < 2 || !method.name.starts_with("set_") {
        return false;
    }
    let TypeSymbol::Instantiation {
        definition,
        arguments,
    } = &method.declaring_type
    else {
        return false;
    };
    let Some(open) = method.declaring_instantiation.as_deref() else {
        return false;
    };
    let owner = definition_symbol(definition, arguments.len());
    if !open.return_required_modifiers.is_empty()
        || !is_init_setter(tokens, &owner, &method.name, &open.parameters)
    {
        return false;
    }
    let mut reference = method.clone();
    if let Some(signature) = &mut reference.declaring_instantiation {
        signature.return_required_modifiers.push(named_symbol(
            "System.Runtime.CompilerServices",
            "IsExternalInit",
        ));
    }
    mint_reference(&reference, image, tokens);
    true
}
