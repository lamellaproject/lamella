//! C# 1 to 4 copy the entries of a delegate value (ECMA-334 4th ed 14.5.10.3).
//! Emit one routine per assembly that needs a different runtime delegate type.
//! Its argument is a new destination delegate whose Target is the evaluated
//! source. No generic arguments escape the caller, even for a local type T.

use super::*;
use crate::EmitError;
use lamella_metadata::DELEGATE_COPY_TYPE;

pub(super) fn reserve(tokens: &mut Tokens, next_type: &mut u32, next_method: &mut u32) {
    let owner = named_symbol("", DELEGATE_COPY_TYPE);
    *next_type += 1;
    tokens.insert_type(&owner, Token::new(TYPE_DEF, *next_type));
    let method = reserve_method_row(tokens, next_method, &owner, "Copy");
    tokens.insert_method(&owner, "Copy", &[named_symbol("System", "Delegate")], method);
}

/// The portable body uses the CLR's binding operations. Lamella's engines
/// recognize this method and can transfer the binding directly instead.
pub(super) fn emit(image: &mut ImageBuilder, tokens: &mut Tokens, object: Token) -> Result<(), EmitError> {
    let owner = image.add_type("", DELEGATE_COPY_TYPE, object, TYPE_ABSTRACT | TYPE_SEALED | TYPE_BEFORE_FIELD_INIT);
    if tokens.type_token(&named_symbol("", DELEGATE_COPY_TYPE)) != Some(owner) {
        return Err(EmitError::Unsupported("unexpected delegate copy type row"));
    }
    let d = system_type_token(image, tokens, "Delegate");
    let delegate = TypeSig::Class(d);
    let list = TypeSig::SzArray(Box::new(delegate.clone()));
    let ty = TypeSig::Class(system_type_token(image, tokens, "Type"));
    let method = image.type_ref("System.Reflection", "MethodInfo");
    let member = image.type_ref("System.Reflection", "MemberInfo");
    let marshal = image.type_ref("System.Runtime.InteropServices", "Marshal");
    let get_type = image.member_ref(object, "GetType", &method_signature(true, &[], &ty));
    let target = image.member_ref(d, "get_Target", &method_signature(true, &[], &TypeSig::Object));
    let clone = image.member_ref(d, "Clone", &method_signature(true, &[], &TypeSig::Object));
    let entries = image.member_ref(d, "GetInvocationList", &method_signature(true, &[], &list));
    let get_method = image.member_ref(d, "get_Method", &method_signature(true, &[], &TypeSig::Class(method)));
    let declaring_type = image.member_ref(member, "get_DeclaringType", &method_signature(true, &[], &ty));
    let bind = image.member_ref(method, "CreateDelegate",
        &method_signature(true, &[ty.clone(), TypeSig::Object], &delegate));
    let address = image.member_ref(marshal, "GetFunctionPointerForDelegate",
        &method_signature(false, core::slice::from_ref(&delegate), &TypeSig::NativeInt));
    let unmanaged = image.member_ref(marshal, "GetDelegateForFunctionPointer",
        &method_signature(false, &[TypeSig::NativeInt, ty.clone()], &delegate));
    let combine = image.member_ref(d, "Combine",
        &method_signature(false, core::slice::from_ref(&list), &delegate));

    use Opcode::{Add, Blt, BneUn, Br, Brtrue, Call, Callvirt, Castclass, ConvI4, Ldarg, LdcI4,
                 LdelemRef, Ldlen, Ldloc, Ret, StelemRef, Stloc};
    let op = Instruction::simple;
    let var = |opcode, slot| Instruction::new(opcode, Operand::Variable(slot));
    let token = |opcode, value| Instruction::new(opcode, Operand::Token(value));
    let branch = |opcode| Instruction::new(opcode, Operand::Target(0));
    let mut code = alloc::vec![
        var(Ldarg, 0), token(Callvirt, target), token(Castclass, d), var(Stloc, 0),
        var(Ldarg, 0), token(Callvirt, get_type), var(Stloc, 1),
        var(Ldloc, 0), token(Callvirt, get_type), var(Ldloc, 1),
    ];
    // Variance allows a source variable to hold a different concrete type.
    // If its type already matches, Clone preserves even runtime-created bindings.
    let different = code.len();
    code.extend([branch(BneUn), var(Ldloc, 0), token(Callvirt, clone), token(Castclass, d), op(Ret)]);
    code[different].operand = Operand::Target(code.len() as u32);
    code.extend([var(Ldloc, 0), token(Callvirt, entries), var(Stloc, 2)]);
    // GetInvocationList returns a fresh, nonempty array. Replace each slot in order.
    let head = code.len() as u32;
    code.extend([
        var(Ldloc, 2), var(Ldloc, 3), op(LdelemRef), var(Stloc, 4),
        var(Ldloc, 2), var(Ldloc, 3),
        var(Ldloc, 4), token(Callvirt, target),
    ]);
    let instance = code.len();
    code.extend([
        branch(Brtrue),
        var(Ldloc, 4), token(Callvirt, get_method), token(Callvirt, declaring_type),
        var(Ldloc, 4), token(Callvirt, get_type),
    ]);
    // A delegate from an unmanaged function pointer reports its own Invoke
    // and no target. Rebinding Invoke as a managed method would lose the pointer.
    let managed = code.len();
    code.extend([
        branch(BneUn), var(Ldloc, 4), token(Call, address), var(Ldloc, 1), token(Call, unmanaged),
    ]);
    let store = code.len();
    code.push(branch(Br));
    code[instance].operand = Operand::Target(code.len() as u32);
    code[managed].operand = Operand::Target(code.len() as u32);
    // Virtual dispatch is significant for DynamicMethod.
    code.extend([
        var(Ldloc, 4), token(Callvirt, get_method), var(Ldloc, 1),
        var(Ldloc, 4), token(Callvirt, target), token(Callvirt, bind),
    ]);
    code[store].operand = Operand::Target(code.len() as u32);
    code.extend([
        op(StelemRef), var(Ldloc, 3), Instruction::new(LdcI4, Operand::Int32(1)), op(Add), var(Stloc, 3),
        var(Ldloc, 3), var(Ldloc, 2), op(Ldlen), op(ConvI4), Instruction::new(Blt, Operand::Target(head)),
        var(Ldloc, 2), token(Call, combine), op(Ret),
    ]);
    let locals = [delegate.clone(), ty, list, TypeSig::Int32, delegate.clone()];
    let body = MethodBodyImage {
        max_stack: 5,
        init_locals: true,
        local_var_sig: Some(image.add_standalone_sig(&local_signature(&locals))),
        code: code.into_boxed_slice(),
        handlers: Box::new([]),
    };
    let bytes = write_method_body(&body)
        .map_err(|_| EmitError::Unsupported("could not write delegate copy method"))?;
    image.add_method(
        "Copy",
        &method_signature(false, core::slice::from_ref(&delegate), &delegate),
        &bytes,
        METHOD_ASSEMBLY | METHOD_STATIC | METHOD_HIDEBYSIG,
        IL_MANAGED,
        &[ParamRow::from("prototype")],
    );
    Ok(())
}
