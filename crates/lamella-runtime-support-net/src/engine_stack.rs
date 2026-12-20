//! The stack that the TLS engine runs on.
//!
//! A thread of a compiled program has a small stack, 16 KB on an RP2350, and checking a certificate can take more. So a
//! thread steps onto this stack for each call of the engine and steps back when the call returns.
//!
//! **One stack is enough for every thread**, because no call of the engine waits. The engine turns bytes into bytes. The
//! class library's `SslStream` reads and writes the socket between two calls, on the thread's own stack, and only there can
//! another thread run. So a thread that waits for the network is never on this stack, and no thread finds it in use. A call
//! that comes in the middle of another one all the same is refused ([`EngineStack::run`]).
//!
//! **The stack has a limit.** On a Cortex-M33 the core refuses a push below the stack's lowest address. A call that needs
//! more room than the stack has then stops the program with the fault that a full stack of a thread gives, and writes
//! nothing into the memory beside the stack.

use core::cell::Cell;
use core::ffi::c_void;

/// How many bytes the engine's stack has. The post-quantum key exchange needs most of them
/// ([`EXCHANGE_STACK_BYTES`](lamella_tls_rustls::EXCHANGE_STACK_BYTES)), and checking a certificate less than half.
pub(crate) const ENGINE_STACK_BYTES: usize = if cfg!(feature = "engine-stack-2k") { 2 * 1024 } else { 64 * 1024 };

/// The stack, and whether a call is on it.
pub(crate) struct EngineStack {
    /// The lowest address that a call may reach.
    limit: *mut u8,
    /// One past the highest byte, where each call starts.
    top: *mut u8,
    in_use: Cell<bool>,
}

impl EngineStack {
    /// The stack in the `length` bytes at `memory`.
    ///
    /// # Safety
    /// The bytes must be writable and used by nothing else for as long as a call can run, and `memory` and `length` must be
    /// multiples of 16.
    pub(crate) unsafe fn new(memory: *mut u8, length: usize) -> Self {
        EngineStack { limit: memory, top: memory.wrapping_add(length), in_use: Cell::new(false) }
    }

    /// Runs `call` on this stack and answers what it answered, or `None`, with `call` not run, when another call is on the
    /// stack.
    pub(crate) fn run<R>(&self, call: impl FnOnce() -> R) -> Option<R> {
        if self.in_use.replace(true) {
            return None;
        }
        let mut pending = Pending { call: Some(call), answer: None };
        unsafe { step_onto(core::ptr::from_mut(&mut pending).cast(), self.limit, self.top, entry_of(&pending)) };
        self.in_use.set(false);
        pending.answer
    }
}

/// A call on its way to the other stack, and its answer on the way back.
struct Pending<F, R> {
    call: Option<F>,
    answer: Option<R>,
}

/// What runs first on the engine's stack.
type Entry = extern "C" fn(*mut c_void);

/// The entry that runs `pending`'s call. It takes the value for its type alone, which no caller can write down.
fn entry_of<F: FnOnce() -> R, R>(_pending: &Pending<F, R>) -> Entry {
    extern "C" fn run_pending<F: FnOnce() -> R, R>(pending: *mut c_void) {
        let pending = unsafe { &mut *pending.cast::<Pending<F, R>>() };
        if let Some(call) = pending.call.take() {
            pending.answer = Some(call());
        }
    }
    run_pending::<F, R>
}

/// Calls `entry(pending)` with the stack pointer at `top` and its limit at `limit`, then steps back onto the caller's stack and
/// its limit.
#[cfg(all(target_arch = "arm", target_os = "none"))]
#[unsafe(naked)]
unsafe extern "C" fn step_onto(pending: *mut c_void, limit: *mut u8, top: *mut u8, entry: Entry) {
    core::arch::naked_asm!(
        "push  {{r4, r5, r6, lr}}",
        "mov   r4, sp",
        "mrs   r5, MSPLIM",
        "movs  r6, #0",
        "msr   MSPLIM, r6",
        "mov   sp, r2",
        "msr   MSPLIM, r1",
        "blx   r3",
        "msr   MSPLIM, r6",
        "mov   sp, r4",
        "msr   MSPLIM, r5",
        "pop   {{r4, r5, r6, pc}}",
    )
}

/// The test build's step: there the tests' own stacks have the room, and no core has a limit to set.
#[cfg(not(all(target_arch = "arm", target_os = "none")))]
unsafe fn step_onto(pending: *mut c_void, _limit: *mut u8, _top: *mut u8, entry: Entry) {
    entry(pending);
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    fn stack() -> EngineStack {
        let memory = std::vec![0u128; ENGINE_STACK_BYTES / 16].leak();
        unsafe { EngineStack::new(memory.as_mut_ptr().cast(), ENGINE_STACK_BYTES) }
    }

    #[test]
    fn a_call_answers_through_the_stack() {
        let stack = stack();
        let text = std::string::String::from("moved in");
        assert_eq!(stack.run(move || text.len()), Some(8));
        assert_eq!(stack.run(|| 7), Some(7), "the stack is free again after a call");
    }

    /// A second call on the same stack would write over the first one's frames.
    #[test]
    fn a_call_in_the_middle_of_another_is_refused_and_does_not_run() {
        let stack = stack();
        let mut ran = false;
        let inner = stack.run(|| stack.run(|| ran = true));
        assert_eq!(inner, Some(None));
        assert!(!ran);
        assert_eq!(stack.run(|| 1), Some(1), "the refusal leaves the stack as it was");
    }
}
