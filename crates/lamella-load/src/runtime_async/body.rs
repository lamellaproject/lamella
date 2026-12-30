//! Surround a marked body with the task boundary of the runtime async draft,
//! I.8.4.5. Ordinary exception clauses cover both entry and resumption.

use alloc::{string::String, vec::Vec};
use lamella_cil::{
    EhClause, EhKind, Instruction, InstructionRange, MethodBodyImage, Opcode, Operand,
    instruction_offsets, write_method_body,
};
use lamella_cil_runtime::{MethodId, Module};
use lamella_metadata::runtime_async::AsyncMethod;
use lamella_token::Token;

use super::super::monomorphize::owned_cil;

pub(super) struct Boundary {
    pub new_task: Token,
    pub success: Token,
    pub failure: Token,
    pub exception: Token,
}

fn local(op: Opcode, slot: u16) -> Instruction {
    Instruction::new(op, Operand::Variable(slot))
}

fn call(operation: Token) -> Instruction {
    Instruction::new(Opcode::Call, Operand::Token(operation))
}

// New instructions can make any short branch too long (ECMA-335 III.3).
fn wide(op: Opcode) -> Opcode {
    use Opcode::*;
    match op {
        BrS => Br,
        BrfalseS => Brfalse,
        BrtrueS => Brtrue,
        BeqS => Beq,
        BgeS => Bge,
        BgtS => Bgt,
        BleS => Ble,
        BltS => Blt,
        BneUnS => BneUn,
        BgeUnS => BgeUn,
        BgtUnS => BgtUn,
        BleUnS => BleUn,
        BltUnS => BltUn,
        LeaveS => Leave,
        other => other,
    }
}

pub(super) fn surround(
    module: &mut Module,
    id: MethodId,
    marked: &AsyncMethod,
    mut original: MethodBodyImage,
    task: Boundary,
) -> Result<(), String> {
    let args = module.method_arg_count(id).ok_or("missing marked method")?;
    let temp = u16::try_from(marked.locals.len()).map_err(|_| "too many locals")?;
    let outer = temp.checked_add(1).ok_or("no slot for the outer task")?;
    let offsets = instruction_offsets(&original.code).ok_or("invalid marked IL")?;
    // A generic copy has the original instructions with its own token bindings.
    let instructions = module
        .method_instructions(id)
        .ok_or("missing marked body")?;
    if instructions.len() != original.code.len() {
        return Err("could not specialize the marked method".into());
    }
    let mut code = alloc::vec![
        Instruction::new(Opcode::Newobj, Operand::Token(task.new_task)),
        local(Opcode::Stloc, outer),
    ];
    let mut positions = Vec::with_capacity(offsets.len());
    let mut sites = marked.sites.iter().peekable();
    for (index, op) in instructions.iter().enumerate() {
        positions.push(code.len() as u32);
        if let Some(site) = sites.next_if(|site| site.offset == offsets[index]) {
            // The call operand is already on the stack. Clear slots with no
            // further use, including a pin or address left by a prior expression.
            // Liveness includes uses on exceptional edges (I.12.4.2.5).
            for slot in 0..args {
                if !site.live_arguments.contains(&usize::from(slot)) {
                    code.push(Instruction::simple(Opcode::Ldnull));
                    code.push(local(Opcode::Starg, slot));
                }
            }
            for slot in 0..temp {
                if !site.live_locals.contains(&usize::from(slot)) {
                    code.push(Instruction::simple(Opcode::Ldnull));
                    code.push(local(Opcode::Stloc, slot));
                }
            }
        }
        if op.opcode == Opcode::Ret {
            if marked.result.is_some() {
                code.push(local(Opcode::Stloc, temp));
            }
            code.push(Instruction::new(Opcode::Leave, Operand::Target(u32::MAX)));
        } else {
            code.push(Instruction::new(wide(op.opcode), op.operand.clone()));
        }
    }
    let handler = code.len() as u32;
    positions.push(handler);
    // The last clause is outside every original handler. Cleanup therefore
    // runs before an escaping exception becomes the task's outcome.
    code.extend([
        local(Opcode::Stloc, temp),
        local(Opcode::Ldloc, outer),
        local(Opcode::Ldloc, temp),
        call(task.failure),
    ]);
    let exit = code.len();
    code.push(Instruction::new(Opcode::Leave, Operand::Target(0)));
    let success = code.len() as u32;
    code.push(local(Opcode::Ldloc, outer));
    if marked.result.is_some() {
        code.push(local(Opcode::Ldloc, temp));
    }
    code.push(call(task.success));
    code[exit].operand = Operand::Target(code.len() as u32);
    code.extend([
        local(Opcode::Ldloc, outer),
        Instruction::simple(Opcode::Ret),
    ]);

    let relocate = |old: u32| {
        positions
            .get(old as usize)
            .copied()
            .ok_or("invalid branch or handler")
    };
    for op in &mut code[..handler as usize] {
        match &mut op.operand {
            Operand::Target(t) => {
                *t = if *t == u32::MAX {
                    success
                } else {
                    relocate(*t)?
                }
            }
            Operand::Switch(cases) => {
                for t in cases.iter_mut() {
                    *t = relocate(*t)?;
                }
            }
            _ => {}
        }
    }
    let mut handlers = original.handlers.into_vec();
    for (index, clause) in handlers.iter_mut().enumerate() {
        // The generic copy binds its own catch types (ECMA-335 II.25.4.6).
        // Keep the definition's instruction indices for relocation. In-place
        // clauses describe the same regions in bytes.
        if let EhKind::Catch(token) = &mut clause.kind {
            let Some(EhKind::Catch(bound)) = module.method_eh_clause(id, index).map(|c| c.kind)
            else {
                return Err("missing catch clause in the marked method".into());
            };
            *token = bound;
        }
        for range in [&mut clause.try_range, &mut clause.handler_range] {
            range.start = relocate(range.start)?;
            range.end = relocate(range.end)?;
        }
        if let EhKind::Filter { filter_start } = &mut clause.kind {
            *filter_start = relocate(*filter_start)?;
        }
    }
    handlers.push(EhClause {
        try_range: InstructionRange {
            start: 2,
            end: handler,
        },
        handler_range: InstructionRange {
            start: handler,
            end: success,
        },
        kind: EhKind::Catch(task.exception),
    });
    original.handlers = handlers.into_boxed_slice();
    original.code = code.into_boxed_slice();
    original.max_stack = original.max_stack.saturating_add(1).max(2);
    let bytes = write_method_body(&original).map_err(|_| "cannot encode the task boundary")?;
    module.set_managed_body(id, owned_cil(bytes), args);
    Ok(())
}
