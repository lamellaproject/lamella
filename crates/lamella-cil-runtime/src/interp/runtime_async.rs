//! A suspension retains the marked call and its helper. The caller of the
//! marked method runs on with the task (runtime async draft I.8.4.5).

use super::{
    CALLBACK_FRAMES, FRAME_HEADROOM, Frame, MAX_CALL_DEPTH, MethodContext, Module, ObjectRef,
    Opcode, Status, ThreadState, Trap, Value, Vm, call_bound_methods,
};
use crate::intrinsic_registry::intrinsic_id;
use alloc::vec::Vec;

pub(super) const SUSPEND: u32 = intrinsic_id("async_suspend");
pub(super) const RESUME: u32 = intrinsic_id("async_resume");

pub(super) struct Wait {
    pub(super) owner: ObjectRef,
    pub(super) frames: Vec<Frame>,
}

impl core::fmt::Debug for Wait {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Wait")
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

// The interpreter can switch threads only between instructions. Registration
// runs before this instruction and can itself signal. Dereferencing the
// flag and publishing the frames are part of the same instruction.
pub(super) fn transfer(
    frames: &mut Vec<Frame>,
    module: &Module,
    vm: &mut Vm,
    id: u32,
    args: &[Value],
) -> Result<Status, Trap> {
    // Both entry points belong to the class library, in assembly slot zero.
    // Only a helper and its notification can transfer control (I.8.4.5).
    if frames.last().is_none_or(|frame| frame.context.asm != 0) {
        return Err(Trap::TypeMismatch(Opcode::Call));
    }
    match (id, args) {
        (SUSPEND, [Value::Object(owner), Value::Int32(0)]) => suspend(frames, module, vm, *owner),
        (SUSPEND, [Value::Object(_), Value::Int32(_)]) => Ok(Status::Running),
        (RESUME, [Value::Object(owner)]) => {
            if let Some(slot) = vm.waiting.iter().position(|wait| wait.owner == *owner) {
                if frames.len() + 2 > MAX_CALL_DEPTH {
                    return Err(Trap::CallStackOverflow);
                }
                // Take ownership before the first resumed instruction. A second
                // signal for this registration can never take another wait.
                frames.try_reserve(2).map_err(|_| Trap::OutOfMemory)?;
                frames.append(&mut vm.waiting.swap_remove(slot).frames);
            } else {
                // Early, repeated or canceled by a registration that threw.
                frames
                    .last_mut()
                    .ok_or(Trap::StackUnderflow)?
                    .stack
                    .push(Value::Null);
            }
            Ok(Status::Running)
        }
        _ => Err(Trap::TypeMismatch(Opcode::Call)),
    }
}

fn suspend(
    frames: &mut Vec<Frame>,
    module: &Module,
    vm: &mut Vm,
    owner: ObjectRef,
) -> Result<Status, Trap> {
    let start = frames.len().checked_sub(2).ok_or(Trap::StackUnderflow)?;
    // The loader gives the task the last local. The helper has consumed
    // its argument and the marked call retains all earlier operands.
    let Some(&Value::Object(task)) = frames[start].locals.last() else {
        return Err(Trap::TypeMismatch(Opcode::Call));
    };
    let mut saved = Vec::new();
    vm.waiting.try_reserve(1).map_err(|_| Trap::OutOfMemory)?;
    saved.try_reserve_exact(2).map_err(|_| Trap::OutOfMemory)?;
    prepare_delivery(vm, frames)?;
    let body = &mut frames[start];
    // A suspension cannot occur inside a handler. No previous catch can
    // be rethrown here (ECMA-335 III.4.24).
    body.caught_exceptions.clear();
    let chain = body.multicast.take();
    saved.extend(frames.drain(start..));
    vm.waiting.push(Wait {
        owner,
        frames: saved,
    });
    if let Some(chain) = chain {
        return call_bound_methods(frames, module, vm, chain);
    }
    if let Some(caller) = frames.last_mut() {
        caller.stack.push(Value::Object(task));
        Ok(Status::Running)
    } else {
        Ok(Status::Done(Some(Value::Object(task))))
    }
}

fn room<T>(values: &mut Vec<T>, capacity: usize) -> Result<(), Trap> {
    values
        .try_reserve_exact(capacity.saturating_sub(values.len()))
        .map_err(|_| Trap::OutOfMemory)
}

// The space for the levels that never have to ask for more
// (task_callbacks::limit_nesting). The outermost level calls the task setter,
// Dispatch, RunAll, Invoke and Signal, a nested one the same without RunAll
// and Invoke. Each then restores the marked call and its helper. The producer,
// lock and result checks share the remaining space. All waits reuse the same
// pool, including a long chain (runtime async draft I.8.4.5).
fn callback_frames(waits: usize) -> (usize, usize) {
    const INLINE: usize = 4;
    let levels = waits.min(INLINE);
    let calls = 5 + levels * 5;
    let restored = levels * 2;
    (calls, restored)
}

pub(super) fn stack_headroom(waits: usize) -> usize {
    let (calls, restored) = callback_frames(waits);
    calls + restored + FRAME_HEADROOM
}

fn prepare_delivery(vm: &mut Vm, frames: &mut Vec<Frame>) -> Result<(), Trap> {
    let waits = vm.waiting.len() + 1;
    let extra = stack_headroom(waits);
    // The thread that completes the task runs the callback. Give each
    // possible producer room while memory is available. The active
    // thread leaves an empty session in its slot for the duration of its turn.
    room(frames, frames.len() + extra)?;
    for slot in &mut vm.resting {
        let stack = &mut slot.session.frames;
        if !stack.is_empty() {
            room(stack, stack.len() + extra)?;
        } else if slot.state == ThreadState::Done && vm.callback_thread == Some(slot.id) {
            room(stack, CALLBACK_FRAMES + extra)?;
        }
    }
    for stack in &mut vm.parked.activations {
        room(stack, stack.len() + extra)?;
    }
    let (calls, restored) = callback_frames(waits);
    let pool = &mut vm.frame_pool;
    // Neither returning the saved calls nor retiring their caller should
    // require a larger pool while the heap is still full.
    room(&mut pool.shells, calls + restored + 1)?;
    while pool.shells.len() < calls {
        pool.shells
            .push(Frame::new(0, MethodContext::NONE, Vec::new()));
    }
    // A retired helper becomes another callback's frame. Provision both
    // of the saved frames too, before moving either of them.
    for frame in pool
        .shells
        .iter_mut()
        .rev()
        .take(calls)
        .chain(frames.iter_mut().rev().take(2))
    {
        room(&mut frame.args, 4)?;
        room(&mut frame.stack, 4)?;
        room(&mut frame.locals, 6)?;
        room(&mut frame.caught_exceptions, 3)?;
        room(&mut frame.pending, 3)?;
    }
    room(&mut pool.values, 2)?;
    while pool.values.len() < 2 {
        pool.values.push(Vec::new());
    }
    for buffer in &mut pool.values {
        room(buffer, 4)?;
    }
    Ok(())
}
