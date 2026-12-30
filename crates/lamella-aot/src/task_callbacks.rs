//! Task.Dispatch runs a callback inside the callback that completed its
//! task, for as long as the stack of the thread has room. The code below
//! asks for that room at the start of Dispatch and passes two as its second
//! argument where the stack ends: the task then waits until the callback has
//! returned, or until the callback waits itself and calls the helper thread.
//! Zero starts a detached queue and must stay zero. The check comes
//! before the prologue, while the arguments are in registers and SP still
//! names the caller's frame. It pushes nothing and makes no call.

use crate::resolver::MetadataResolver;
use lamella_metadata::SigType;

/// An async continuation can start another before returning. Both C#
/// compilers use the instance method void MoveNext() for such a step.
/// This only selects a frame layout. The same layout is safe for a
/// user method with that signature. Iterators return bool.
#[cfg(feature = "riscv32")]
pub(crate) fn async_steps(resolver: &MetadataResolver<'_>) -> alloc::vec::Vec<usize> {
    let mut steps = alloc::vec::Vec::new();
    for ty in resolver.assembly().type_defs() {
        for method in ty.methods() {
            if method.name() == Some("MoveNext")
                && !method.is_static()
                && method.signature().is_some_and(|sig| {
                    sig.return_type == SigType::Void && sig.parameters.is_empty()
                })
            {
                steps.push(method.rid() as usize);
            }
        }
    }
    steps
}

pub(crate) fn dispatch(resolver: &MetadataResolver<'_>) -> Option<usize> {
    let assembly = resolver.assembly();
    if !assembly.is_core_library() {
        return None;
    }
    let task = assembly.find_type("System.Threading.Tasks", "Task")?;
    let method = task.methods().find(|m| {
        m.is_static()
            && m.name() == Some("Dispatch")
            && m.signature().is_some_and(|sig| {
                sig.return_type == SigType::Void
                    && sig.parameters.as_slice() == [SigType::Class(task.token()), SigType::I4]
            })
    })?;
    Some(method.rid() as usize)
}

// The scheduler knows the active stack, including the separate one for
// finalizers. It updates the absolute limit at every switch. Compare SP
// before opening a frame, preserving the zero that starts a separate queue.
#[cfg(feature = "arm32")]
pub(crate) fn arm(enc: &mut lamella_asm_arm32::Encoder) {
    use lamella_asm_arm32::{Cond, Reg};
    let body = enc.new_label();
    let limit = enc.new_label();
    enc.cmp_imm(Reg::R1, 0).unwrap();
    enc.b_cond(Cond::Eq, body);
    enc.ldr_literal(Reg::R2, limit).unwrap();
    enc.ldr_imm(Reg::R2, Reg::R2, 0).unwrap();
    enc.cmp_high(Reg::SP, Reg::R2);
    enc.b_cond(Cond::CarrySet, body);
    enc.movs_imm(Reg::R1, 2).unwrap();
    enc.b(body);
    enc.align_to_word();
    enc.bind_label(limit);
    enc.emit_word(crate::build::worker_stacks::ARM_CALLBACK_LIMIT);
    enc.bind_label(body);
}

#[cfg(feature = "riscv32")]
pub(crate) fn riscv(enc: &mut lamella_asm_riscv32::Encoder) {
    use lamella_asm_riscv32::{BranchCond, Reg};
    let body = enc.new_label();
    enc.branch(BranchCond::Eq, Reg::A1, Reg::ZERO, body);
    enc.li(Reg::T0, crate::build::worker_stacks::VIRT_CALLBACK_LIMIT as i32);
    enc.lw(Reg::T0, Reg::T0, 0);
    enc.branch(BranchCond::GeU, Reg::SP, Reg::T0, body);
    enc.li(Reg::A1, 2);
    enc.bind_label(body);
}

