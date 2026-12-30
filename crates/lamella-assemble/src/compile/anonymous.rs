//! Reserve and write classes discovered while binding expressions.

use super::*;
use crate::EmitError;
use lamella_binder::symbols::{AnonymousShape, GeneratedDefinition};

/// Each submission references the classes in earlier deltas and defines only
/// the classes that first occur in this one.
pub(super) fn submission_definitions<'a>(
    model: &'a Model,
    owners: &[Box<str>],
    image: &mut ImageBuilder,
) -> &'a [GeneratedDefinition] {
    let (previous, new) = model.generated_types().split_at(owners.len());
    if !new.is_empty() {
        register_external_type_scopes(model, image);
    }
    for (definition, owner) in previous.iter().zip(owners) {
        match definition {
            GeneratedDefinition::Anonymous(shape) => {
                image.set_type_assembly(&anonymous_name(shape), owner);
            }
            GeneratedDefinition::Delegate(shape) => image.set_type_assembly(&shape.metadata_name(), owner),
            GeneratedDefinition::DelegateCopy => {
                image.set_type_assembly(lamella_metadata::DELEGATE_COPY_TYPE, owner);
            }
        }
    }
    new
}

pub(super) fn reserve_generated_types(
    model: &Model,
    definitions: &[GeneratedDefinition],
    tokens: &mut Tokens,
    next_type: &mut u32,
    next_field: &mut u32,
    next_method: &mut u32,
) {
    for definition in definitions {
        match definition {
            GeneratedDefinition::Anonymous(shape) => {
                reserve_anonymous_type(model, shape, tokens, next_type, next_field, next_method);
            }
            GeneratedDefinition::Delegate(shape) => natural_delegates::reserve(shape, tokens, next_type, next_method),
            GeneratedDefinition::DelegateCopy => delegate_copy::reserve(tokens, next_type, next_method),
        }
    }
}

fn anonymous_name(shape: &AnonymousShape) -> String {
    lamella_binder::metadata_type_name(&shape.name, shape.properties.len())
}

fn backing_field(name: &str) -> String {
    format!("<{name}>i__Field")
}

fn reserve_anonymous_type(
    model: &Model,
    shape: &AnonymousShape,
    tokens: &mut Tokens,
    next_type: &mut u32,
    next_field: &mut u32,
    next_method: &mut u32,
) {
    let name = anonymous_name(shape);
    let owner = named_symbol("", &name);
    *next_type += 1;
    tokens.insert_type(&owner, Token::new(TYPE_DEF, *next_type));
    for property in &shape.properties {
        *next_field += 1;
        tokens.insert_field(&owner, &backing_field(property), Token::new(FIELD, *next_field));
        let getter = format!("get_{property}");
        let row = reserve_method_row(tokens, next_method, &owner, &getter);
        tokens.insert_method(&owner, &getter, &[], row);
    }
    if let Some(info) = model.get("", &name) {
        for method in info.constructors.iter().chain(&info.methods) {
            let row = reserve_method_row(tokens, next_method, &owner, &method.name);
            tokens.insert_method(&owner, &method.name, &method.parameters, row);
        }
    }
}

pub(super) fn emit_generated_types(
    definitions: &[GeneratedDefinition],
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    object: Token,
) -> Result<(), EmitError> {
    for definition in definitions {
        match definition {
            GeneratedDefinition::Anonymous(shape) => emit_anonymous_type(shape, image, tokens, object)?,
            GeneratedDefinition::Delegate(shape) => natural_delegates::emit(shape, image, tokens)?,
            GeneratedDefinition::DelegateCopy => delegate_copy::emit(image, tokens, object)?,
        }
    }
    Ok(())
}

fn emit_anonymous_type(
    shape: &AnonymousShape,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    object: Token,
) -> Result<(), EmitError> {
    let name = anonymous_name(shape);
    let owner = named_symbol("", &name);
    let ty = image.add_type("", &name, object, TYPE_SEALED | TYPE_BEFORE_FIELD_INIT);
    if tokens.type_token(&owner) != Some(ty) {
        return Err(EmitError::Unsupported("an anonymous class has an unexpected type row"));
    }
    emit_anonymous_attributes(shape, image, tokens, ty);
    let mut slots = Vec::with_capacity(shape.properties.len());
    for (index, property) in shape.properties.iter().enumerate() {
        let position = u16::try_from(index + 1)
            .map_err(|_| EmitError::Unsupported("too many anonymous object properties"))?;
        image.add_generic_param(ty, position - 1, 0, &format!("<{property}>j__TPar"));
        slots.push(TypeSig::Var(index as u32));
    }
    let self_sig = if slots.is_empty() {
        TypeSig::Class(ty)
    } else {
        TypeSig::GenericInst {
            definition: Box::new(TypeSig::Class(ty)),
            arguments: slots.clone(),
        }
    };
    let parent = if slots.is_empty() { ty } else { image.type_spec(&type_signature(&self_sig)) };
    let mut fields = Vec::with_capacity(slots.len());
    for (property, slot) in shape.properties.iter().zip(&slots) {
        let field = anonymous_field_ref(image, tokens, &owner, parent, property, slot)?;
        fields.push(field);
        let getter = emit_auto_accessor(
            image,
            &format!("get_{property}"),
            &method_signature(true, &[], slot),
            METHOD_PUBLIC | METHOD_HIDEBYSIG | SPECIAL_NAME,
            &[],
            field,
            false,
            false,
        )?;
        let row = image.add_property(property, &property_signature(true, &[], slot), 0);
        if fields.len() == 1 {
            image.add_property_map(ty, row);
        }
        image.add_method_semantics(SEMANTICS_GETTER, getter, row);
    }
    let hidden = anonymous_marker(image, tokens, "DebuggerHiddenAttribute", &[]);
    emit_anonymous_constructor(shape, image, tokens, &slots, &fields, hidden)?;
    let comparers: Vec<_> = slots.iter().map(|slot| anonymous_comparer(image, slot)).collect();
    emit_anonymous_equals(image, parent, self_sig, &fields, &comparers, hidden)?;
    emit_anonymous_hash(image, &fields, &comparers, hidden)?;
    emit_anonymous_text(shape, image, tokens, &slots, &fields, hidden)
}

fn anonymous_field_ref(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    owner: &TypeSymbol,
    parent: Token,
    property: &str,
    slot: &TypeSig,
) -> Result<Token, EmitError> {
    let name = backing_field(property);
    let signature = field_signature(slot);
    let field = image.add_field(&name, &signature, FIELD_PRIVATE | FIELD_INITONLY);
    if tokens.field(owner, &name) != Some(field) {
        return Err(EmitError::Unsupported("an anonymous class has an unexpected field row"));
    }
    let state = named_symbol("System.Diagnostics", "DebuggerBrowsableState");
    if let Some(ctor) = anonymous_marker(image, tokens, "DebuggerBrowsableAttribute", &[state]) {
        image.add_custom_attribute(field, ctor, &[1, 0, 0, 0, 0, 0, 0, 0]);
    }
    // The parent identifies the receiver's instantiation. The field signature
    // keeps the type parameters of the generic definition (ECMA-335 3rd ed
    // II.9.8, Signatures and binding).
    Ok(image.member_ref(parent, &name, &signature))
}

fn anonymous_marker(
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    name: &str,
    parameters: &[TypeSymbol],
) -> Option<Token> {
    let info = tokens.constant_model.get("System.Diagnostics", name)?;
    if !info.constructors.iter().any(|ctor| ctor.parameters == parameters) {
        return None;
    }
    synthesized_attribute_ctor(image, tokens, "System.Diagnostics", name, parameters)
}

fn emit_anonymous_attributes(
    shape: &AnonymousShape,
    image: &mut ImageBuilder,
    tokens: &mut Tokens,
    ty: Token,
) {
    if tokens.constant_model.get("System.Runtime.CompilerServices", "CompilerGeneratedAttribute").is_some() {
        emit_compiler_generated_marker(image, tokens, ty);
    }
    let text = TypeSymbol::Special(SpecialType::String);
    if let Some(ctor) = anonymous_marker(image, tokens, "DebuggerDisplayAttribute", &[text]) {
        let mut blob = alloc::vec![1, 0];
        encode_ser_string(&anonymous_debugger_display(shape), &mut blob);
        blob.extend_from_slice(&[1, 0, 0x54, element::STRING]);
        encode_ser_string("Type", &mut blob);
        encode_ser_string("<Anonymous Type>", &mut blob);
        image.add_custom_attribute(ty, ctor, &blob);
    }
}

fn anonymous_debugger_display(shape: &AnonymousShape) -> String {
    let mut display = String::from("\\{ ");
    for (index, property) in shape.properties.iter().enumerate() {
        if index != 0 {
            display.push_str(", ");
        }
        if index == 10 {
            display.push_str("...");
            break;
        }
        display.push_str(&format!("{property} = {{{property}}}"));
    }
    if !shape.properties.is_empty() {
        display.push(' ');
    }
    display.push('}');
    display
}

fn anon_var(opcode: Opcode, index: u16) -> Instruction {
    Instruction::new(opcode, Operand::Variable(index))
}

fn anon_token(opcode: Opcode, token: Token) -> Instruction {
    Instruction::new(opcode, Operand::Token(token))
}

fn anon_int(value: i32) -> Instruction {
    Instruction::new(Opcode::LdcI4, Operand::Int32(value))
}

fn write_anonymous_method(
    image: &mut ImageBuilder,
    name: &str,
    signature: &[u8],
    parameters: &[ParamRow],
    locals: &[TypeSig],
    code: Vec<Instruction>,
    hidden: Option<Token>,
) -> Result<(), EmitError> {
    let flags = if name == ".ctor" {
        ctor_flags(&[Modifier::Public])
    } else {
        METHOD_PUBLIC | METHOD_HIDEBYSIG | METHOD_VIRTUAL
    };
    let body = MethodBodyImage {
        // The deepest stack holds the format arguments, the array copy, an
        // index and a property value. Its depth is independent of the arity.
        max_stack: 6,
        init_locals: !locals.is_empty(),
        local_var_sig: (!locals.is_empty()).then(|| image.add_standalone_sig(&local_signature(locals))),
        code: code.into_boxed_slice(),
        handlers: Box::new([]),
    };
    let bytes = write_method_body(&body)
        .map_err(|_| EmitError::Unsupported("an anonymous class method could not be written"))?;
    let method = image.add_method(name, signature, &bytes, flags, IL_MANAGED, parameters);
    if let Some(ctor) = hidden {
        image.add_custom_attribute(method, ctor, &[1, 0, 0, 0]);
    }
    Ok(())
}

fn emit_anonymous_constructor(
    shape: &AnonymousShape,
    image: &mut ImageBuilder,
    tokens: &Tokens,
    slots: &[TypeSig],
    fields: &[Token],
    hidden: Option<Token>,
) -> Result<(), EmitError> {
    let mut code = alloc::vec![
        anon_var(Opcode::Ldarg, 0),
        anon_token(Opcode::Call, object_base_ctor(image, tokens)),
    ];
    for (index, &field) in fields.iter().enumerate() {
        code.push(anon_var(Opcode::Ldarg, 0));
        code.push(anon_var(Opcode::Ldarg, (index + 1) as u16));
        code.push(anon_token(Opcode::Stfld, field));
    }
    code.push(Instruction::simple(Opcode::Ret));
    let parameters: Vec<_> = shape.properties.iter().cloned().map(ParamRow::named).collect();
    write_anonymous_method(
        image, ".ctor", &method_signature(true, slots, &TypeSig::Void), &parameters, &[], code, hidden,
    )
}

struct Comparer {
    get_default: Token,
    equals: Token,
    hash: Token,
}

fn anonymous_comparer(image: &mut ImageBuilder, slot: &TypeSig) -> Comparer {
    let definition = image.type_ref("System.Collections.Generic", "EqualityComparer`1");
    let comparer = |argument| TypeSig::GenericInst {
        definition: Box::new(TypeSig::Class(definition)),
        arguments: alloc::vec![argument],
    };
    // The parent selects the property type. In the member signature, !0
    // denotes the comparer's first type parameter for every property
    // (ECMA-335 3rd ed II.9, Generics, and II.9.8, Signatures and binding).
    let parent = image.type_spec(&type_signature(&comparer(slot.clone())));
    let default = method_signature(false, &[], &comparer(TypeSig::Var(0)));
    let equals = method_signature(true, &[TypeSig::Var(0), TypeSig::Var(0)], &TypeSig::Boolean);
    let hash = method_signature(true, &[TypeSig::Var(0)], &TypeSig::Int32);
    Comparer {
        get_default: image.member_ref(parent, "get_Default", &default),
        equals: image.member_ref(parent, "Equals", &equals),
        hash: image.member_ref(parent, "GetHashCode", &hash),
    }
}

fn emit_anonymous_equals(
    image: &mut ImageBuilder,
    parent: Token,
    self_sig: TypeSig,
    fields: &[Token],
    comparers: &[Comparer],
    hidden: Option<Token>,
) -> Result<(), EmitError> {
    let mut code = alloc::vec![
        anon_var(Opcode::Ldarg, 1),
        anon_token(Opcode::Isinst, parent),
        anon_var(Opcode::Stloc, 0),
        anon_var(Opcode::Ldarg, 0),
        anon_var(Opcode::Ldloc, 0),
    ];
    let identical = code.len();
    code.push(Instruction::new(Opcode::Beq, Operand::Target(0)));
    code.push(anon_var(Opcode::Ldloc, 0));
    let mut unequal = alloc::vec![code.len()];
    code.push(Instruction::new(Opcode::Brfalse, Operand::Target(0)));
    for (&field, comparer) in fields.iter().zip(comparers) {
        code.push(anon_token(Opcode::Call, comparer.get_default));
        code.push(anon_var(Opcode::Ldarg, 0));
        code.push(anon_token(Opcode::Ldfld, field));
        code.push(anon_var(Opcode::Ldloc, 0));
        code.push(anon_token(Opcode::Ldfld, field));
        code.push(anon_token(Opcode::Callvirt, comparer.equals));
        unequal.push(code.len());
        code.push(Instruction::new(Opcode::Brfalse, Operand::Target(0)));
    }
    code[identical].operand = Operand::Target(code.len() as u32);
    code.push(anon_int(1));
    code.push(Instruction::simple(Opcode::Ret));
    for branch in unequal {
        code[branch].operand = Operand::Target(code.len() as u32);
    }
    code.push(anon_int(0));
    code.push(Instruction::simple(Opcode::Ret));
    write_anonymous_method(
        image,
        "Equals",
        &method_signature(true, &[TypeSig::Object], &TypeSig::Boolean),
        &[ParamRow::from("value")],
        &[self_sig],
        code,
        hidden,
    )
}

fn emit_anonymous_hash(
    image: &mut ImageBuilder,
    fields: &[Token],
    comparers: &[Comparer],
    hidden: Option<Token>,
) -> Result<(), EmitError> {
    let mut code = alloc::vec![anon_int(0)];
    for (&field, comparer) in fields.iter().zip(comparers) {
        code.push(anon_int(-1_521_134_295));
        code.push(Instruction::simple(Opcode::Mul));
        code.push(anon_token(Opcode::Call, comparer.get_default));
        code.push(anon_var(Opcode::Ldarg, 0));
        code.push(anon_token(Opcode::Ldfld, field));
        code.push(anon_token(Opcode::Callvirt, comparer.hash));
        code.push(Instruction::simple(Opcode::Add));
    }
    code.push(Instruction::simple(Opcode::Ret));
    write_anonymous_method(
        image, "GetHashCode", &method_signature(true, &[], &TypeSig::Int32), &[], &[], code, hidden,
    )
}

fn anonymous_format(shape: &AnonymousShape) -> String {
    if shape.properties.is_empty() {
        return String::from("{ }");
    }
    let mut format = String::from("{{ ");
    for (index, property) in shape.properties.iter().enumerate() {
        if index != 0 {
            format.push_str(", ");
        }
        format.push_str(&format!("{property} = {{{index}}}"));
    }
    format.push_str(" }}");
    format
}

fn emit_anonymous_text(
    shape: &AnonymousShape,
    image: &mut ImageBuilder,
    tokens: &Tokens,
    slots: &[TypeSig],
    fields: &[Token],
    hidden: Option<Token>,
) -> Result<(), EmitError> {
    let text = image.user_string(&anonymous_format(shape).encode_utf16().collect::<Vec<_>>());
    let signature = method_signature(true, &[], &TypeSig::String);
    let mut code = Vec::new();
    if fields.is_empty() {
        code.push(anon_token(Opcode::Ldstr, text));
    } else {
        let object = system_type_token(image, tokens, "Object");
        let string = system_type_token(image, tokens, "String");
        let provider = system_type_token(image, tokens, "IFormatProvider");
        let to_string = image.member_ref(object, "ToString", &signature);
        let parameters = [
            TypeSig::Class(provider),
            TypeSig::String,
            TypeSig::SzArray(Box::new(TypeSig::Object)),
        ];
        let format = image.member_ref(
            string, "Format", &method_signature(false, &parameters, &TypeSig::String),
        );
        code.push(Instruction::simple(Opcode::Ldnull));
        code.push(anon_token(Opcode::Ldstr, text));
        code.push(anon_int(fields.len() as i32));
        code.push(anon_token(Opcode::Newarr, object));
        for (index, (&field, slot)) in fields.iter().zip(slots).enumerate() {
            let ty = image.type_spec(&type_signature(slot));
            code.push(Instruction::simple(Opcode::Dup));
            code.push(anon_int(index as i32));
            code.push(anon_var(Opcode::Ldarg, 0));
            code.push(anon_token(Opcode::Ldfld, field));
            code.push(anon_var(Opcode::Stloc, index as u16));
            code.push(anon_var(Opcode::Ldloc, index as u16));
            code.push(anon_token(Opcode::Box, ty));
            let non_null = code.len();
            code.push(Instruction::new(Opcode::Brtrue, Operand::Target(0)));
            code.push(Instruction::simple(Opcode::Ldnull));
            let store = code.len();
            code.push(Instruction::new(Opcode::Br, Operand::Target(0)));
            code[non_null].operand = Operand::Target(code.len() as u32);
            code.push(anon_var(Opcode::Ldloca, index as u16));
            code.push(anon_token(Opcode::Constrained, ty));
            code.push(anon_token(Opcode::Callvirt, to_string));
            code[store].operand = Operand::Target(code.len() as u32);
            code.push(Instruction::simple(Opcode::StelemRef));
        }
        code.push(anon_token(Opcode::Call, format));
    }
    code.push(Instruction::simple(Opcode::Ret));
    write_anonymous_method(image, "ToString", &signature, &[], slots, code, hidden)
}
