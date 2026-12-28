//! Reserve and emit the runtime methods of an anonymous delegate
//! (C# 10 proposal, Lambda improvements, Delegate types).

use super::*;
use crate::EmitError;
use lamella_binder::symbols::NaturalDelegate;

pub(super) fn reserve(
    shape: &NaturalDelegate,
    tokens: &mut Tokens,
    next_type: &mut u32,
    next_method: &mut u32,
) {
    let info = shape.type_info();
    let owner = named_symbol("", &info.name);
    *next_type += 1;
    tokens.insert_type(&owner, Token::new(TYPE_DEF, *next_type));
    let constructor = reserve_method_row(tokens, next_method, &owner, ".ctor");
    tokens.insert_method(&owner, ".ctor", &[], constructor);
    let invoke = reserve_method_row(tokens, next_method, &owner, "Invoke");
    tokens.insert_method(&owner, "Invoke", &info.methods[0].parameters, invoke);
}

pub(super) fn emit(
    shape: &NaturalDelegate,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
) -> Result<(), EmitError> {
    let info = shape.type_info();
    let owner = named_symbol("", &info.name);
    let base = system_base(image, tokens, "MulticastDelegate");
    let ty = image.add_type("", &info.name, base, TYPE_SEALED);
    if tokens.type_token(&owner) != Some(ty) {
        return Err(EmitError::Unsupported("an anonymous delegate has an unexpected type row"));
    }
    if tokens.constant_model.get("System.Runtime.CompilerServices", "CompilerGeneratedAttribute").is_some() {
        emit_compiler_generated_marker(image, tokens, ty);
    }
    emit_slots(image, tokens, ty, &info, shape);
    let ctor = method_signature(true, &[TypeSig::Object, TypeSig::NativeInt], &TypeSig::Void);
    image.add_runtime_method(
        ".ctor",
        &ctor,
        DELEGATE_CTOR_FLAGS,
        &[DELEGATE_CTOR_TARGET.into(), DELEGATE_CTOR_METHOD.into()],
    );

    let invoke = &info.methods[0];
    let mut types = Vec::new();
    let mut rows = Vec::new();
    for (parameter, definition) in invoke.parameters.iter().zip(&invoke.parameter_info) {
        mint_named_type_token(parameter, image, tokens);
        let mut sig = type_sig(tokens, parameter)?;
        if definition.mode == ParameterMode::In {
            sig = readonly_ref_sig(image, tokens, sig);
        }
        types.push(sig);
        rows.push(ParamRow {
            name: definition.name.clone(),
            flags: if definition.mode == ParameterMode::Out { PARAM_OUT } else { 0 },
        });
    }
    mint_named_type_token(&invoke.return_type, image, tokens);
    let signature = method_signature(true, &types, &type_sig(tokens, &invoke.return_type)?);
    let method = image.add_runtime_method("Invoke", &signature, DELEGATE_INVOKE_FLAGS, &rows);
    for (index, row) in image.method_parameters(method).into_iter().enumerate() {
        let parameter = &invoke.parameter_info[index];
        if parameter.mode == ParameterMode::In {
            mark_input_parameter(image, tokens, row);
        }
        if let Some(literal) = &parameter.default {
            let ty = TypeSymbol::Special(shape.default_storage(index).unwrap_or(SpecialType::Object));
            let mut flags = image.param_flags(row) | PARAM_OPTIONAL;
            // The binder records the underlying type of an enum when it
            // opens the signature. Only primitive constants remain here.
            if let Some((element, data)) = constant_row(&Model::default(), &ty, literal) {
                flags |= PARAM_HAS_DEFAULT;
                image.add_constant(row, element, &data);
            } else if is_decimal_or_nullable(&ty) {
                emit_decimal_parameter_attribute(image, tokens, literal, row);
            }
            image.set_param_flags(row, flags);
        }
        if invoke.is_params && index + 1 == invoke.parameters.len()
            && let Some(ctor) = synthesized_attribute_ctor(image, tokens, "System", "ParamArrayAttribute", &[])
        {
            image.add_custom_attribute(row, ctor, &[1, 0, 0, 0]);
        }
    }
    Ok(())
}

fn emit_slots(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    ty: Token,
    info: &lamella_binder::TypeInfo,
    shape: &NaturalDelegate,
) {
    const ALLOW_BY_REF_LIKE: u16 = 0x0020;
    let model = &tokens.constant_model;
    let supports = !shape.has_pointer() && model.get("System.Runtime.CompilerServices", "RuntimeFeature")
        .is_some_and(|features| {
            model.get("System", "Object").is_some_and(|object| object.assembly == features.assembly)
                && features.fields.iter().any(|f| &*f.name == "ByRefLikeGenerics")
        });
    // A parameter array stores its elements on the heap. Its element
    // slot must stay restricted even when the other slots can take a span.
    let invoke = &info.methods[0];
    let element_slot = match invoke.parameters.last() {
        Some(TypeSymbol::Array { element, .. }) if invoke.is_params => match &**element {
            TypeSymbol::Parameter(slot) => Some(slot.position),
            _ => None,
        },
        _ => None,
    };
    for slot in &info.type_parameters {
        let flags = if supports && Some(slot.position) != element_slot { ALLOW_BY_REF_LIKE } else { 0 };
        let parameter = image.add_generic_param(ty, slot.position as u16, flags, &slot.name);
        tokens.generic_parameters.entry(ty).or_default().push(parameter);
    }
}
