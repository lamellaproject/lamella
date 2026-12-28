//! Emit the delegate's declared reference kind on Invoke
//! (ECMA-334 7th ed 20.3, Delegate members).

use super::*;
use crate::lambdalower::LoweredLambda;

pub(super) fn reserve_invoke_result(tokens: &mut Tokens, invoke: Token, result: &TypeRef) {
    // A caller may need a constructed signature before the emitter writes the delegate.
    if is_readonly_ref(result) {
        tokens.readonly_ref_returns.insert(invoke);
    }
}

pub(super) fn emit_invoke_return<'a>(
    image: &mut ImageBuilder,
    binder: &mut Binder,
    tokens: &mut Tokens,
    delegate: &TypeSymbol,
    invoke: Token,
    attributes: impl IntoIterator<Item = &'a AttributeSection>,
) {
    let parameter = emit_attributes(image, binder, tokens, delegate, invoke, attributes);
    if tokens.readonly_ref_returns.contains(&invoke) {
        // A user attribute can already own the return parameter at sequence zero.
        attach_is_readonly(tokens, parameter.unwrap_or_else(|| image.add_return_param()));
    }
}

// The target and Invoke must agree on the return modifiers (ECMA-335
// 1st ed II.13.6, Delegates). The lowered return type alone is ByRef
// for both kinds. The local function or delegate declaration keeps the distinction.
fn readonly_closure_result(tokens: &Tokens, site: &LoweredLambda) -> Option<TypeSymbol> {
    if !matches!(site.return_type, TypeSymbol::ByRef(_)) {
        return None;
    }
    if let Some(local) = &site.local {
        return local.returns_readonly_ref.then(|| named_symbol("System.Runtime.InteropServices", "InAttribute"));
    }
    let delegate = match &site.delegate_type {
        TypeSymbol::Instantiation { definition, arguments } => definition_symbol(definition, arguments.len()),
        ty => ty.clone(),
    };
    let info = tokens.constant_model.get_by_symbol(&delegate)?;
    let invoke = info.methods_named("Invoke").next()?;
    let marker = named_symbol("System.Runtime.InteropServices", "InAttribute");
    invoke.return_required_modifiers.contains(&marker).then_some(marker)
}

pub(super) fn mint_reference_result(image: &mut ImageBuilder, tokens: &mut Tokens, site: &LoweredLambda) {
    if let Some(marker) = readonly_closure_result(tokens, site) {
        mint_named_type_token(&marker, image, tokens);
    }
}

pub(super) fn closure_result_signature(tokens: &Tokens, site: &LoweredLambda) -> Result<TypeSig, crate::EmitError> {
    let result = type_sig(tokens, &site.return_type)?;
    match readonly_closure_result(tokens, site).and_then(|marker| tokens.type_token(&marker)) {
        Some(modifier) => Ok(TypeSig::Modified { modifier, inner: Box::new(result) }),
        None => Ok(result),
    }
}

pub(super) fn mark_closure_result(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    method: Token,
    site: &LoweredLambda,
) {
    if readonly_closure_result(tokens, site).is_some() {
        tokens.readonly_ref_returns.insert(method);
        mark_readonly_return(image, tokens, method);
    }
}

// A constructed closure names its method by the open signature (ECMA-335
// 3rd ed II.9.8, Signatures and binding). A generated type has no declaration
// in the binder's model. Its method token supplies the return permission.
pub(super) fn mint_closure_reference(
    method: &lamella_binder::MethodReference,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> bool {
    let Some(open) = method.declaring_instantiation.as_deref() else { return false };
    if !matches!(open.return_type, TypeSymbol::ByRef(_)) || !open.return_required_modifiers.is_empty() {
        return false;
    }
    let TypeSymbol::Instantiation { definition, arguments } = &method.declaring_type else { return false };
    let owner = definition_symbol(definition, arguments.len());
    if tokens.constant_model.get_by_symbol(&owner).is_some()
        || !tokens.method(&owner, &method.name, &open.parameters)
            .is_some_and(|token| tokens.readonly_ref_returns.contains(&token))
    {
        return false;
    }
    let mut signature = open.clone();
    signature.return_required_modifiers.push(named_symbol("System.Runtime.InteropServices", "InAttribute"));
    mint_instantiated_member_ref(method, &signature, &method.parameters, image, tokens);
    true
}
