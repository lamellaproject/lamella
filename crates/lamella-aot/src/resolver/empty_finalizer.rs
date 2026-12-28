//! A finalizer can call an empty hook on one class and a useful override
//! on another. Check each call against the table of the class being allocated.
//! Keep the registration if any part of the body or a call is uncertain.

use super::{
    DeclaredRow, MetadataResolver, VSlot, argument_slot, finalizer_signature, reference_vtable_slots,
    same_row,
};
use lamella_cil::{EhKind, Instruction, MethodBodyImage, Opcode, Operand};
use lamella_metadata::{Assembly, Method, SigType, tables::table};
use lamella_token::Token;

pub(super) fn is_empty<'a>(
    resolver: &MetadataResolver<'a>,
    slots: &[VSlot<'a>],
    definition: DeclaredRow<'a>,
) -> bool {
    check_chain(resolver, slots, definition).is_some()
}

fn body((assembly, rid): DeclaredRow<'_>) -> Option<MethodBodyImage> {
    let method = assembly.method(rid)?;
    if method.is_static() || method.impl_flags() != 0 || assembly.is_runtime_provided(method.token()) {
        return None;
    }
    method.body()
}

// Inspect both the destructor and its cleanup. A branch back into the body
// or a handler with another exit could keep the finalizer from returning.
fn regions(image: &MethodBodyImage) -> Option<(&[Instruction], &[Instruction])> {
    let (ret, code) = image.code.split_last()?;
    if ret.opcode != Opcode::Ret {
        return None;
    }
    match &*image.handlers {
        [] => Some((code, &[])),
        [h] if h.kind == EhKind::Finally
            && h.try_range.end == h.handler_range.start
            && h.handler_range.end as usize == code.len() =>
        {
            let boundary = h.handler_range.start as usize;
            let (leave, main) = code.get(..boundary)?.split_last()?;
            let (end, cleanup) = code.get(boundary..)?.split_last()?;
            if matches!(leave.opcode, Opcode::Leave | Opcode::LeaveS)
                && leave.operand == Operand::Target(h.handler_range.end)
                && end.opcode == Opcode::Endfinally
            {
                Some((main, cleanup))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn check_chain<'a>(
    resolver: &MetadataResolver<'a>,
    slots: &[VSlot<'a>],
    mut definition: DeclaredRow<'a>,
) -> Option<()> {
    // Follow a direct base call with the same receiver. Bound the walk so
    // a cycle of calls cannot make the compiler loop.
    for _ in 0..64 {
        let image = body(definition)?;
        let (main, cleanup) = regions(&image)?;
        let mut base = None;
        for region in [main, cleanup] {
            let mut code = region.iter().filter(|i| i.opcode != Opcode::Nop).peekable();
            while let Some(receiver) = code.next() {
                if argument_slot(receiver) != Some(0) {
                    return None;
                }
                // Even an empty method can have an argument with side effects.
                let mut count = 0;
                while code.next_if(|i| constant(i.opcode)).is_some() {
                    count += 1;
                }
                let call = code.next()?;
                let Operand::Token(token) = call.operand else { return None };
                let (assembly, target) = callee(resolver, slots, definition.0, token, call.opcode)?;
                let signature = target.signature()?;
                if !signature.has_this
                    || signature.explicit_this
                    || signature.is_vararg
                    || signature.generic_param_count != 0
                    || signature.parameters.len() != count
                    || signature.return_type != SigType::Void
                {
                    return None;
                }
                let method = (assembly, target.rid());
                if call.opcode == Opcode::Call
                    && target.name() == Some("Finalize")
                    && finalizer_signature(&signature)
                {
                    if base.replace(method).is_some() {
                        return None;
                    }
                } else {
                    let hook = body(method)?;
                    let mut code = hook.code.iter().filter(|i| i.opcode != Opcode::Nop);
                    if !hook.handlers.is_empty()
                        || code.next()?.opcode != Opcode::Ret
                        || code.next().is_some()
                    {
                        return None;
                    }
                }
            }
        }
        let Some(parent) = base else { return Some(()) };
        definition = parent;
    }
    None
}

fn callee<'a>(
    resolver: &MetadataResolver<'a>,
    slots: &[VSlot<'a>],
    caller: &'a Assembly<'a>,
    token: Token,
    opcode: Opcode,
) -> Option<(&'a Assembly<'a>, Method<'a>)> {
    let (_, assembly, owner) = resolver.method_home(caller, token)?;
    let method = match token.table() {
        table::METHOD_DEF => assembly.method(token.row())?,
        table::MEMBER_REF => {
            let member = caller.member_ref(token.row())?;
            let name = member.name()?;
            let sig = member.method_signature()?;
            // Two assemblies can use the same row number for different types.
            // Compare signatures directly only when no parameter needs a row.
            if !sig.required_modifiers.is_empty()
                || sig.parameters.iter().any(|p| super::row_free_element_name(p).is_none())
            {
                return None;
            }
            owner
                .methods()
                .find(|m| m.name() == Some(name) && m.signature().as_ref() == Some(&sig))?
        }
        _ => return None,
    };
    if !matches!(opcode, Opcode::Call | Opcode::Callvirt)
        || method.is_static()
        || owner.is_interface()
    {
        return None;
    }
    // A direct call can name the base implementation of a virtual method
    // (ECMA-335 1st ed III.3.19, call - call a method).
    if opcode == Opcode::Call || !method.is_virtual() {
        return Some((assembly, method));
    }

    // Take the slot number from the declaring class and its implementation
    // from the allocated class. Looking up the name on the latter could pick
    // a method that hides this one (ECMA-335 1st ed III.4.2, callvirt - call
    // a method associated, at runtime, with an object).
    let declared = if core::ptr::eq(assembly, resolver.assembly) {
        resolver.vtable_methods(owner)
    } else {
        reference_vtable_slots(&resolver.references, &resolver.mono, assembly, owner)
    };
    let index = declared
        .iter()
        .position(|s| s.own.iter().any(|&row| same_row(row, (assembly, method.rid()))))?;
    let slot = slots.get(index)?;
    if slot.name != declared[index].name || slot.key != declared[index].key {
        return None;
    }
    let (implementation, rid) = slot.filled;
    Some((implementation, implementation.method(rid)?))
}

fn constant(opcode: Opcode) -> bool {
    use Opcode::*;
    matches!(
        opcode,
        LdcI4M1 | LdcI40 | LdcI41 | LdcI42 | LdcI43 | LdcI44 | LdcI45 | LdcI46 | LdcI47
            | LdcI48 | LdcI4S | LdcI4 | LdcI8 | LdcR4 | LdcR8 | Ldnull
    )
}
