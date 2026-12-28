//! A custom task builder receives the machine through IAsyncStateMachine
//! (ECMA-334 7th ed 15.15.2, Task-type builder pattern).

use super::{
    Binder, IL_MANAGED, ImageBuilder, METHOD_FINAL, METHOD_HIDEBYSIG, METHOD_NEWSLOT,
    METHOD_PRIVATE, METHOD_PUBLIC, METHOD_VIRTUAL, ParamPassing, PendingAsync, SpecialType,
    TYPE_BEFORE_FIELD_INIT, TYPE_SEALED, Token, Tokens, TypeSig, TypeSymbol,
    attribute_type_name_parts, emit_bound_body, emit_compiler_generated_marker,
    emit_interface_override, encode_ser_string, generic, method_signature, mint_named_type_token,
    mint_references, named_symbol, synthesized_attribute_ctor, system_base,
};
use crate::EmitError;
use crate::awaitlower::{AsyncLowering, builders::{Selection, forwarder}};

pub(super) fn define(
    image: &mut ImageBuilder, binder: &Binder, tokens: &mut Tokens, pending: &PendingAsync,
) -> Token {
    let base = system_base(image, tokens, "Object");
    let custom = pending.return_symbol.custom_task().is_some();
    let flags = 0x0000_0003 | TYPE_SEALED | if custom { TYPE_BEFORE_FIELD_INIT } else { 0 };
    let name = &pending.lowering.machine_name;
    let machine = image.add_type("", name, base, flags);
    if !custom {
        return machine;
    }

    // A closure is itself a generated nested type. It carries the marker
    // for its contents and has no entry in the source declaration model.
    let services = "System.Runtime.CompilerServices";
    let owner = &pending.enclosing;
    let parent;
    let (declaring, closure) = if let TypeSymbol::Named(parts) = owner
        && let Some((last, rest)) = parts.split_last()
        && last.starts_with("<>")
    {
        parent = TypeSymbol::Named(rest.into());
        (&parent, Some(last))
    } else {
        if tokens.constant_model.get(services, "CompilerGeneratedAttribute").is_some() {
            emit_compiler_generated_marker(image, tokens, machine);
        }
        (owner, None)
    };
    if tokens.constant_model.get(services, "AsyncStateMachineAttribute").is_some()
        && let Some((mut path, _)) = attribute_type_name_parts(binder.model(), declaring)
        && let Some(ctor) = synthesized_attribute_ctor(
            image, tokens, services, "AsyncStateMachineAttribute", &[named_symbol("System", "Type")],
        )
    {
        if let Some(closure) = closure {
            path.push('+');
            path.push_str(closure);
        }
        path.push('+');
        path.push_str(name);
        let mut blob = alloc::vec![1, 0];
        encode_ser_string(&path, &mut blob);
        blob.extend_from_slice(&[0, 0]);
        image.add_custom_attribute(pending.stub_token, ctor, &blob);
    }
    machine
}

pub(super) fn move_next(
    image: &mut ImageBuilder, binder: &Binder, tokens: &mut Tokens, lowering: &AsyncLowering,
    generic: Option<&generic::ClosureParameters>, result: &TypeSymbol,
) -> Result<Token, EmitError> {
    let signature = method_signature(true, &[], &TypeSig::Void);
    if result.custom_task().is_some() {
        let machine = &lowering.machine_symbol;
        let slots = generic.map_or(&[][..], |p| p.slots.as_slice());
        let (interface, body) = forwarder(binder, lowering, slots)?;
        mint_named_type_token(&interface, image, tokens);
        let owner = tokens.type_token(machine)
            .ok_or(EmitError::Unsupported("missing async state machine token"))?;
        let implemented = tokens.type_token(&interface)
            .ok_or(EmitError::Unsupported("missing IAsyncStateMachine token"))?;
        image.add_interface_impl(owner, implemented);
        let flags = METHOD_PRIVATE | METHOD_HIDEBYSIG | METHOD_VIRTUAL | METHOD_FINAL | METHOD_NEWSLOT;
        mint_references(&body, image, tokens);
        let token = emit_bound_body(
            image, tokens, machine, &[], &[], "SetStateMachine", &TypeSymbol::Special(SpecialType::Void),
            &[("stateMachine".into(), interface.clone())], &[ParamPassing::ByValue],
            &body, false, false, flags, None, None,
        )?;
        let advance = image.add_method_deferred_body("MoveNext", &signature, flags, IL_MANAGED, &[]);
        let parameters = core::slice::from_ref(&interface);
        tokens.insert_method(machine, "SetStateMachine", parameters, token);
        for (name, arguments, method) in [
            ("SetStateMachine", parameters, token),
            ("MoveNext", &[][..], advance),
        ] {
            emit_interface_override(
                image, binder, tokens, machine, &interface, name, &[], arguments, &[],
                &TypeSymbol::Special(SpecialType::Void), None, method,
            )?;
        }
        Ok(advance)
    } else {
        let flags = METHOD_PUBLIC | METHOD_HIDEBYSIG;
        Ok(image.add_method_deferred_body("MoveNext", &signature, flags, IL_MANAGED, &[]))
    }
}
