//! The first callback of a task runs on the stack of the code that completed
//! it. The interpreter tells Task.Dispatch where that stack ends. Another
//! thread runs the other callbacks of the task, as in .NET, because one of
//! them can need a lock that the first thread holds, or wait for what it does
//! next. And when a thread blocks, another one gets all that it has still to
//! run, because it may be waiting for one of them.

use super::{
    FRAME_HEADROOM, Frame, Handlers, MAX_CALL_DEPTH, MethodId, Module, ObjectRef, Opcode,
    ThreadOp, ThreadSlot, ThreadState, Threads, Trap, Value, Vm, add_callback_thread, branch_target, covers, method_code,
    read_location_value, write_location_value,
};
use alloc::vec::Vec;

impl Vm {
    /// Limit nested callbacks, and the threads that serve them, as on a board.
    #[cfg(not(target_os = "none"))]
    pub fn use_board_task_limit(&mut self) {
        self.board_task_limit = true;
    }

    fn running_thread_holds_a_lock(&self) -> bool {
        self.locks.0.iter().any(|(_, lock)| lock.owner == Some(self.current_thread_id))
    }

    fn board_task_limit(&self) -> bool {
        #[cfg(target_os = "none")]
        { true }
        #[cfg(not(target_os = "none"))]
        { self.board_task_limit }
    }
}

// The levels that fit the space reserved for a suspended call
// (runtime_async::callback_frames), so that a full heap does not matter.
const RESERVED_LEVELS: usize = 4;
// The memory that the calls of nested callbacks may add to a board's stack.
// The allocator does not join the blocks that a growing stack leaves behind,
// so with a higher limit a second chain of tasks in the same program finds no
// room for its objects.
const BOARD_STACK_BYTES: usize = 17 * 1024;
// As many threads as a compiled program can start beside Main. Further
// callbacks stay with the thread that has them until one of these is free.
const BOARD_WORKERS: usize = 3;
// The calls that such a thread has room for from the start, beside the first
// ones: a callback that completes a task itself, and the room that a stack
// keeps past its top. A stack that grows later leaves its smaller blocks behind
// in the heap of a board.
const CALLBACK_HEADROOM: usize = 20;
// How long they stay, in milliseconds, before a further thread is started.
// All the others may be waiting for one of them. The thread pool of .NET adds
// a thread in the same way when its queue stands still.
const KEPT_MILLIS: u64 = 500;
// Task.Dispatch puts the task off when it gets this limit, Task.RunPutOff
// leaves the list to another thread, and Task.TakenOver answers yes.
const PUT_OFF: i32 = 1;

// The three methods of Task that ask the interpreter something pass Nested as
// their last argument, and get the answer in its place.
#[inline]
pub(super) fn answer_task(
    frames: &mut Vec<Frame>,
    module: &Module,
    vm: &mut Vm,
    method: MethodId,
    mut args: Vec<Value>,
) -> Vec<Value> {
    match args.as_mut_slice() {
        [Value::Object(_), Value::Int32(limit)]
            if *limit == i32::MAX && module.task_dispatch() == Some(method) && !has_room(frames, module, vm, method) =>
        {
            *limit = PUT_OFF;
        }
        [Value::Object(others), Value::Int32(limit)]
            if *limit == i32::MAX && module.task_taken_over() == Some(method) && take_over(frames, module, vm, *others) =>
        {
            *limit = PUT_OFF;
        }
        [Value::Null, Value::Int32(limit)]
            if *limit == i32::MAX && module.task_taken_over() == Some(method) && vm.can_wait =>
        {
            *limit = PUT_OFF;
        }
        [Value::Int32(limit)]
            if *limit == i32::MAX && module.task_run_put_off() == Some(method) && vm.running_thread_holds_a_lock() =>
        {
            *limit = PUT_OFF;
        }
        _ => {}
    }
    args
}

// Starts another thread on the callbacks of `others`, a task whose first
// callback is not among them, and answers whether there is one for them. If
// the running thread holds a lock it cannot run them itself, so they get one
// thread more than a board has for callbacks.
fn take_over(frames: &[Frame], module: &Module, vm: &mut Vm, others: ObjectRef) -> bool {
    let Some(dispatch) = module.task_dispatch() else { return false };
    let mut one_more = vm.running_thread_holds_a_lock();
    // A method that the runtime itself calls ends before another thread runs.
    if !vm.can_wait || (serves_a_list(frames, module, dispatch) && !one_more) {
        return false;
    }
    let mut slots = core::mem::take(&mut vm.resting);
    // The call at hand keeps the frame that was prepared for it.
    let prepared = vm.frame_pool.shells.pop();
    let producer = slots.iter().position(|slot| slot.id == vm.current_thread_id);
    let worker = producer.and_then(|at| start_batch(&mut slots, at, &mut one_more, dispatch, others, module, vm));
    if let Some(worker) = worker {
        // They are no part of the code that completed the task.
        slots[worker].background = true;
        slots[worker].pooled = true;
    }
    vm.frame_pool.shells.extend(prepared);
    vm.resting = slots;
    let Some(worker) = worker else { return false };
    vm.thread_op = Some(ThreadOp::CallbacksTakenOver { worker });
    true
}

// Whether the callbacks at hand are those that this thread took over. It has
// nothing else to do and runs them one after the other.
fn serves_a_list(frames: &[Frame], module: &Module, dispatch: MethodId) -> bool {
    let invoke = module.task_invoke();
    frames.first().is_some_and(|frame| frame.method == dispatch)
        && frames.iter().filter(|frame| Some(frame.method) == invoke).count() == 1
}

// Whether the callbacks of a task run inside the callback that completes it.
// Each level has one call of Task.Dispatch on the stack.
fn has_room(frames: &mut Vec<Frame>, module: &Module, vm: &Vm, dispatch: MethodId) -> bool {
    let calls = frames.iter().rev().filter(|frame| frame.method == dispatch);
    if calls.take(RESERVED_LEVELS).count() < RESERVED_LEVELS {
        return true;
    }
    // Keep half the call depth for calls made by the innermost callback.
    let extra = 2 * FRAME_HEADROOM;
    !only_returns_are_left(frames, module, dispatch)
        && !(vm.board_task_limit() && nested_bytes(frames, module) > BOARD_STACK_BYTES)
        && !vm.heap().at_budget()
        && vm.heap_headroom().is_none_or(|bytes| bytes >= extra * size_of::<Frame>())
        && frames.len() + extra.max(frames.len()) <= MAX_CALL_DEPTH
        && frames.try_reserve(extra).is_ok()
}

// The memory of the calls above the outermost callback loop of this stack.
fn nested_bytes(frames: &[Frame], module: &Module) -> usize {
    let invoke = module.task_invoke();
    let outermost = frames.iter().position(|frame| Some(frame.method) == invoke);
    outermost.map_or(0, |at| (frames.len() - 1 - at) * size_of::<Frame>())
}

// Whether the calls between a completion and the loop that runs the callbacks
// have nothing left to do but return. Nobody can tell then whether the
// callbacks of the task run before these calls return or after. So a long
// chain, such as one of async methods, needs no deeper stack.
fn only_returns_are_left(frames: &[Frame], module: &Module, dispatch: MethodId) -> bool {
    let invoke = module.task_invoke();
    for frame in frames.iter().rev() {
        if frame.method == dispatch || Some(frame.method) == invoke {
            return true;
        }
        if !returns_next(frame, module) {
            return false;
        }
    }
    false
}

fn returns_next(frame: &Frame, module: &Module) -> bool {
    // Further methods of a combined delegate are still to be called, or a
    // handler here would catch what the callback throws.
    let mut handlers = Handlers { module, method: frame.method }.iter();
    if frame.multicast.is_some() || handlers.any(|clause| covers(clause.try_range, frame.fault_ip)) {
        return false;
    }
    let Ok(code) = method_code(module, frame.method) else { return false };
    let mut ip = frame.ip;
    // A completion can be followed by a branch or two and the value to return.
    for _ in 0..8 {
        #[cfg(not(feature = "code-in-place"))]
        let (Some(instruction), next) = (code.get(ip), ip + 1) else { return false };
        #[cfg(feature = "code-in-place")]
        let Ok((instruction, next)) = lamella_cil::decode_at(code, ip) else { return false };
        #[cfg(feature = "code-in-place")]
        let instruction = &instruction;
        ip = match instruction.opcode {
            Opcode::Ret => return true,
            Opcode::Br | Opcode::BrS | Opcode::Leave | Opcode::LeaveS => match branch_target(instruction, code.len()) {
                Ok(target) => target,
                Err(_) => return false,
            },
            Opcode::Nop | Opcode::Pop | Opcode::LdcI40 | Opcode::LdcI41
            | Opcode::Ldloc | Opcode::LdlocS | Opcode::Ldloc0 | Opcode::Ldloc1 | Opcode::Ldloc2 | Opcode::Ldloc3
            | Opcode::Stloc | Opcode::StlocS | Opcode::Stloc0 | Opcode::Stloc1 | Opcode::Stloc2 | Opcode::Stloc3 => next,
            _ => return false,
        };
    }
    false
}

impl Threads {
    // Only a real wait or yield hands callbacks over. An ordinary chain of
    // async returns needs neither a second stack nor a scheduler slot.
    pub(super) fn run_deferred<const DEBUG: bool>(
        &mut self,
        producer: usize,
        module: &Module,
        vm: &mut Vm,
    ) -> Result<bool, Trap> {
        let (Some(dispatch), Some(invoke)) = (module.task_dispatch(), module.task_invoke()) else { return Ok(false) };
        let mut first = None;
        for frame in (0..self.slots[producer].session.frames.len()).rev() {
            let frame = &self.slots[producer].session.frames[frame];
            if frame.method != invoke {
                continue;
            }
            // The outermost call on this thread has the list, with the work of
            // every call that is nested in it. A thread that serves a list
            // taken from another one has two: its own, and the one it serves.
            let Some(Value::ByRef(list)) = frame.args.first().cloned() else { continue };
            let frames = &self.slots[producer].session.frames;
            let Some(Value::Object(tasks)) = read_location_value(frames, vm, list.clone()) else {
                continue;
            };
            // Without another thread this one still owns the list and runs it
            // when the callback returns, unless it gets a thread before that.
            let one_more = &mut self.one_more_worker;
            let Some(worker) = start_batch(&mut self.slots, producer, one_more, dispatch, tasks, module, vm) else {
                let now = vm.now_millis().unwrap_or(0);
                self.kept_until.get_or_insert(now.saturating_add(KEPT_MILLIS));
                break;
            };
            // Transfer only after the new call is ready. The producer may wake
            // before the last callback in this list returns.
            write_location_value(&mut self.slots[producer].session.frames, vm, list, Value::Null)?;
            self.runs_batch::<DEBUG>(producer, worker);
            first.get_or_insert(worker);
        }
        if let Some(worker) = first {
            self.cursor = worker;
        }
        Ok(first.is_some())
    }

    // The callbacks of blocked threads for which there was no thread before.
    // One that served a list may be free now, or `one_more` is to be started.
    // Answers whether any of them got a thread.
    pub(super) fn run_kept<const DEBUG: bool>(
        &mut self,
        one_more: bool,
        module: &Module,
        vm: &mut Vm,
    ) -> Result<bool, Trap> {
        self.kept_until = None;
        self.one_more_worker = one_more;
        let mut started = false;
        for producer in 0..self.slots.len() {
            if !matches!(self.slots[producer].state, ThreadState::Ready | ThreadState::Done) {
                started |= self.run_deferred::<DEBUG>(producer, module, vm)?;
            }
        }
        self.one_more_worker = false;
        Ok(started)
    }

    // Without a clock they wait until nothing else can run.
    pub(super) fn kept_is_due(&self, vm: &Vm) -> bool {
        self.kept_until.is_some_and(|until| vm.now_millis().is_some_and(|now| now >= until))
    }

    // The thread `worker` has callbacks to run, from the one that is or was
    // `producer`, and with the breakpoints of its debugger.
    pub(super) fn runs_batch<const DEBUG: bool>(&mut self, producer: usize, worker: usize) {
        if DEBUG {
            self.slots[worker].session.breakpoints = self.slots[producer].session.breakpoints.clone();
        }
        self.live += 1;
    }
}

// Calls the callbacks of `tasks` on a thread that has none to run, or on a new
// one, and answers which it is. None when there is no thread for them, or no
// memory for one.
fn start_batch(
    slots: &mut Vec<ThreadSlot>,
    producer: usize,
    one_more: &mut bool,
    dispatch: MethodId,
    tasks: ObjectRef,
    module: &Module,
    vm: &mut Vm,
) -> Option<usize> {
    let worker = match slots.iter().position(|s| s.task_worker && s.state == ThreadState::Done) {
        Some(index) => index,
        None => {
            let workers = slots.iter().filter(|slot| slot.task_worker).count();
            if workers >= BOARD_WORKERS && vm.board_task_limit() && !*one_more {
                return None;
            }
            let (id, least) = (vm.alloc_thread_id(), vm.task_headroom());
            if !add_callback_thread(slots, id, least.max(CALLBACK_HEADROOM)) && !add_callback_thread(slots, id, least) {
                return None;
            }
            *one_more = false;
            let index = slots.len() - 1;
            slots[index].task_worker = true;
            index
        }
    };
    let mut args = vm.frame_pool.take_values();
    if args.try_reserve(2).is_err() {
        return None;
    }
    args.push(Value::Object(tasks));
    args.push(Value::Int32(0));
    slots[worker].session.call(module, vm, dispatch, args).ok()?;
    // A separate turn changes which thread can acquire a lock, but the
    // list still has the lifetime of its producer. A thread that is used
    // again may have served a background timer on its last turn.
    slots[worker].background = slots[producer].background;
    slots[worker].pooled = slots[producer].pooled;
    slots[worker].state = ThreadState::Ready;
    slots[worker].result = None;
    Some(worker)
}
