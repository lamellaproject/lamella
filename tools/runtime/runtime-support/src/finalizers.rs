//! Register finalizable objects before construction and run pending calls on a private stack.

use core::mem::{size_of, MaybeUninit};
use core::ptr;
use lamella_gc::finalization::{Finalizers, Record};

use super::*;

extern "C" {
    fn f0() -> u32;
    static __lamella_finalizers: u32;

    // When the linker selects the service, it gives the original allocator
    // this name. Calling its public name here would enter the retry again.
    #[link_name = "__ordinary_lamella_gc_alloc_impl"]
    fn allocate_once(bytes: u32, descriptor: *const u32) -> *mut u8;
}

scheduler!(MAX_THREADS + 1, "__finalizing_");
emit_anchor!("__finalizing_", "lamella_gc_force");
emit_anchor!("__finalizing_", "lamella_gc_wait");
emit_anchor!("__finalizing_", "lamella_gc_reregister");

// Registration has only one entry point. Keep its public name and
// record its caller's stack in the scheduler with the private place.
macro_rules! anchor_seam_shim {
    ($name:literal) => {
        emit_anchor!("", $name);
    };
}

anchor_seam_shim!("lamella_gc_new");

const RECORD_BYTES: u32 = size_of::<Record>() as u32;
// Startup initializes the pool before installing its hook or entering
// managed code. The boot stub needs only to clear this storage.
static mut REGISTRY: MaybeUninit<Finalizers<'static>> = MaybeUninit::zeroed();
static mut STACK_TOP: u32 = 0;

#[cfg(target_arch = "arm")]
fn with_interrupts_masked<R>(body: impl FnOnce() -> R) -> R {
    let primask: u32;
    // Save the caller's mask because the allocator also masks interrupts.
    unsafe {
        core::arch::asm!("mrs {}, PRIMASK", "cpsid i", out(reg) primask, options(nostack, preserves_flags));
    }
    let result = body();
    if primask & 1 == 0 {
        unsafe { core::arch::asm!("cpsie i", options(nostack, preserves_flags)) };
    }
    result
}

/// The collector runs with exclusive access to the heap. Its hook can
/// update the registry because no allocation holds a borrow across a call
/// that can collect.
#[cfg(target_arch = "arm")]
fn collect(
    heap: &mut lamella_gc::DeviceHeap,
    #[cfg(feature = "second-segment")] second: Option<&mut lamella_gc::DeviceHeap>,
) -> bool {
    let collected = collector::collect(
        heap,
        #[cfg(feature = "second-segment")]
        second,
        Some(unsafe { (&mut *ptr::addr_of_mut!(REGISTRY)).assume_init_mut() }),
        |visit| lamella_gc_walk_roots_impl(visit),
    );
    signal(collected)
}

#[cfg(target_arch = "riscv32")]
fn collect(heap: &mut lamella_gc::DeviceHeap) -> bool {
    let collected = collector::collect(
        heap,
        Some(unsafe { (&mut *ptr::addr_of_mut!(REGISTRY)).assume_init_mut() }),
        |visit| lamella_gc_walk_roots_impl(visit),
    );
    signal(collected)
}

/// Reserve the service stack and the records above the collector's
/// scratch space. The stack grows down from the first record. The pool
/// uses at most one sixteenth of the remaining band, up to 4096 records.
/// The ordinary heap still has to fit its bitmap, index and first object.
///
/// # Safety
/// The boot code must supply the heap bounds before the first allocation.
/// Interrupts must remain masked until the collector has its registry.
unsafe fn install() -> bool {
    if unsafe { collector::heap_adopted() } {
        return false;
    }
    #[cfg(target_arch = "arm")]
    let (base, end) = (super::HEAP_PTR, super::HEAP_END);
    #[cfg(target_arch = "riscv32")]
    let (base, end) = (
        ptr::addr_of!(super::HEAP_SEED_BASE),
        ptr::addr_of_mut!(super::HEAP_SEED_END),
    );
    let base = unsafe { ptr::read_volatile(base) };
    let top = unsafe { ptr::read_volatile(end) } & !15;
    let available = top.saturating_sub(base).saturating_sub(super::worker_stacks().bytes);
    let count = (available / (16 * RECORD_BYTES)).min(4096) & !1;
    if base == 0 || count == 0 {
        return false;
    }
    let records = top - count * RECORD_BYTES;
    unsafe {
        ptr::write_volatile(end, records - super::worker_stacks().bytes);
        if !collector::ensure_device_heap() {
            return false;
        }
        // The primary heap ends below these disjoint, aligned bands. Write
        // valid records before borrowing the storage as a slice.
        let pool = records as *mut Record;
        for i in 0..count as usize {
            pool.add(i).write(Record::EMPTY);
        }
        REGISTRY = MaybeUninit::new(Finalizers::new(core::slice::from_raw_parts_mut(
            pool,
            count as usize,
        )));
        STACK_TOP = records;
        publish_callback_limit(0);

        // Main is the only runnable thread. The service owns the last
        // place even while idle. The intervening places are free for
        // Thread.Start, and none has a managed stack to trace.
        sched_ensure_init();
        let s = &mut *state();
        s.contexts[MAX_THREADS] = start_service(records);
        s.entries[MAX_THREADS] = 0;
        s.entry_args[MAX_THREADS] = 0;
        s.count = PLACES as u32;
        s.done = (1 << MAX_THREADS) - 2;
    }
    lamella_gc::set_device_collect_hook(worker_collect);
    true
}

/// Set up finalization even when the first object comes from a static
/// initializer. A profile without room for the service cannot run it.
#[no_mangle]
pub extern "C" fn lamella_start_finalizers() -> u32 {
    if !with_interrupts_masked(|| unsafe { install() }) {
        super::lamella_heap_exhausted(super::worker_stacks().bytes + 2 * RECORD_BYTES, 0);
    }
    unsafe { f0() }
}

/// The linker writes a count followed by pairs of descriptor and method
/// addresses. The descriptor identifies the exact type even for a clone.
fn method(descriptor: *const u32) -> Option<u32> {
    let table = ptr::addr_of!(__lamella_finalizers);
    unsafe {
        for i in 0..table.read() as usize {
            let pair = table.wrapping_add(1 + 2 * i);
            if pair.read() == descriptor as u32 {
                return Some(pair.wrapping_add(1).read());
            }
        }
    }
    None
}

/// The caller holds the interrupt mask. A collection can release records
/// whose calls have been suppressed. Check again before allocating so
/// that an object can never escape without a registration.
unsafe fn reserve() -> bool {
    if unsafe { STACK_TOP } == 0 {
        return false;
    }
    let room = || unsafe { (&*ptr::addr_of!(REGISTRY)).assume_init_ref().has_room() };
    room() || (lamella_gc::lamella_gc_device_collect_now() && room())
}

/// Pending calls hold records and keep objects alive. On failure, give the
/// service a turn before trying once more. Stop yielding if it blocks, since
/// the caller may hold a lock that the finalizer needs.
fn retry_after_finalizers<T>(attempt: impl Fn() -> Option<T>) -> Option<T> {
    let first = with_interrupts_masked(&attempt);
    if first.is_some() {
        return first;
    }
    unsafe {
        if (*state()).current as usize == MAX_THREADS
            || !with_interrupts_masked(|| STACK_TOP != 0 && registry(|r| r.has_pending()))
        {
            return None;
        }
        // The mask and every borrow of the registry end before the switch.
        // A finalizer may yield several times before it releases a record.
        // It releases none while it waits for a type initializer that
        // needs this allocation.
        while (*state()).runnable & (1 << MAX_THREADS) != 0
            && !initializer_needs(AWAITED[MAX_THREADS], (*state()).current as usize)
        {
            sched_yield();
        }
    }
    with_interrupts_masked(attempt)
}

#[export_name = "__finalizing_lamella_gc_alloc_impl"]
extern "C" fn alloc(bytes: u32, descriptor: *const u32) -> *mut u8 {
    allocate(bytes, descriptor, false)
}

#[no_mangle]
extern "C" fn lamella_gc_new_impl(bytes: u32, descriptor: *const u32) -> *mut u8 {
    allocate(bytes, descriptor, method(descriptor).is_some())
}

fn allocate(bytes: u32, descriptor: *const u32, register: bool) -> *mut u8 {
    retry_after_finalizers(|| unsafe {
        if register && !reserve() {
            super::record_heap_failure(RECORD_BYTES, 0);
            return None;
        }
        let object = allocate_once(bytes, descriptor);
        if object.is_null() {
            return None;
        }
        if register {
            // No other thread can take the slot between the capacity
            // check and this write. Collection can only free more slots.
            assert!(registry(|r| r.register(lamella_gc::Ref(object as u32))));
        }
        // Return directly so the caller can root the object before a switch.
        Some(object)
    })
    .unwrap_or(ptr::null_mut())
}

// A pending call stays on the queue until the managed method returns.
// While the service is busy it may sleep or wait for a lock. Only the
// timer or the lock owner can wake it in that case.
static mut BUSY: bool = false;
static mut WAITERS: u32 = 0;

const CANARY: u32 = 0xF12A_3B45;
#[cfg(target_arch = "arm")]
const CHECK_CANARY: bool = !cfg!(guarded_stacks);
#[cfg(target_arch = "riscv32")]
const CHECK_CANARY: bool = true;

fn state() -> *mut Scheduler {
    #[cfg(target_arch = "arm")]
    {
        sched()
    }
    #[cfg(target_arch = "riscv32")]
    {
        SCHED
    }
}

unsafe fn start_service(top: u32) -> ThreadContext {
    if CHECK_CANARY {
        unsafe { ptr::write_volatile((top - super::worker_stacks().bytes) as *mut u32, CANARY) };
    }
    let entry = service as *const () as u32;
    #[cfg(target_arch = "arm")]
    {
        ThreadContext::starting(top, entry | 1, top - super::worker_stacks().bytes)
    }
    #[cfg(target_arch = "riscv32")]
    {
        ThreadContext {
            saved: [0; 12],
            sp: top,
            ra: entry,
        }
    }
}

fn current_stack_top(place: usize) -> u32 {
    if place == MAX_THREADS {
        unsafe { STACK_TOP }
    } else {
        super::worker_stack_top(place)
    }
}

fn check_stack() {
    if CHECK_CANARY {
        let top = unsafe { STACK_TOP };
        let limit = top - super::worker_stacks().bytes;
        if unsafe { ptr::read_volatile(limit as *const u32) } != CANARY {
            // No managed frame will resume. Use the top of the service's
            // own stack to print the failure without another push here.
            unsafe { stop(top, report::<true>, super::worker_stacks().bytes, 0) }
        }
    }
}

// The caller masks interrupts and releases the registry before any
// collection, managed call or context switch.
unsafe fn registry<R>(body: impl FnOnce(&mut Finalizers<'_>) -> R) -> R {
    body(unsafe { (&mut *ptr::addr_of_mut!(REGISTRY)).assume_init_mut() })
}

fn signal(collected: bool) -> bool {
    unsafe {
        if collected && !BUSY && registry(|r| r.has_pending()) {
            BUSY = true;
            sched_wake(MAX_THREADS);
        }
    }
    collected
}

/// The word before a managed payload holds the descriptor address.
unsafe fn finalizer(object: u32) -> Option<u32> {
    let header = (object as *const u32).wrapping_sub(1);
    method(unsafe { header.read() } as *const u32)
}

extern "C" fn service() -> ! {
    loop {
        check_stack();
        let next = with_interrupts_masked(|| unsafe { registry(|r| r.take_ready()) });
        if let Some(object) = next {
            unsafe {
                // The active record roots the receiver. Its address may
                // change during the call, so completion uses only the slot.
                let entry = finalizer(object.0).expect("Missing finalizer");
                #[cfg(target_arch = "arm")]
                let entry = entry | 1;
                let call: extern "C" fn(u32) = core::mem::transmute(entry);
                call(object.0);
                // Read the traced owner after the callback, which may have
                // moved it. Restore its settings before another finalizer
                // runs or a waiter can inspect the saved Thread.
                let reset = (*state()).entries[MAX_THREADS];
                if reset != 0 && ptr::read_volatile(in_flight_pair()) == 0 {
                    #[cfg(target_arch = "arm")]
                    let reset = reset | 1;
                    let restore: extern "C" fn(u32) = core::mem::transmute(reset);
                    restore((*state()).entry_args[MAX_THREADS]);
                }
                check_stack();
                let tag = ptr::read_volatile(in_flight_pair());
                if tag != 0 {
                    #[cfg(target_arch = "arm")]
                    unhandled_thread_exception(tag);
                    #[cfg(target_arch = "riscv32")]
                    unhandled_thread_exception();
                }
                // No managed frame remains on the stack while we park.
                (*state()).anchor_pc[MAX_THREADS] = 0;
                (*state()).anchor_sp[MAX_THREADS] = 0;
                with_interrupts_masked(|| registry(|r| r.complete()));
            }
        } else {
            // A handoff has no external wake source. The idle service
            // must not keep a deadlocked program alive.
            unsafe {
                for i in 0..MAX_THREADS {
                    if WAITERS & (1 << i) != 0 {
                        sched_wake(i);
                    }
                }
                WAITERS = 0;
                BUSY = false;
                sched_block_for_handoff();
            }
        }
    }
}

#[export_name = "__finalizing_lamella_gc_wait_impl"]
extern "C" fn wait() {
    unsafe {
        let current = (*state()).current as usize;
        if current != MAX_THREADS && with_interrupts_masked(|| registry(|r| r.has_pending())) {
            WAITERS |= 1 << current;
            sched_block_for_handoff();
        }
    }
}

#[export_name = "__finalizing_lamella_gc_force_impl"]
extern "C" fn force() -> u32 {
    let success = with_interrupts_masked(lamella_gc::lamella_gc_device_collect_now);
    // This call has a managed stack anchor and no outstanding allocation.
    unsafe {
        if success
            && (*state()).current != MAX_THREADS as u32
            && (*state()).runnable & (1 << MAX_THREADS) != 0
        {
            sched_yield();
        }
    }
    u32::from(success)
}

#[export_name = "__finalizing_lamella_gc_suppress"]
extern "C" fn suppress(object: u32) {
    with_interrupts_masked(|| unsafe { registry(|r| r.suppress(lamella_gc::Ref(object))) });
}

#[export_name = "__finalizing_lamella_gc_reregister_impl"]
extern "C" fn reregister(object: u32) -> u32 {
    // The managed caller pins the argument across a retry. Try first
    // because restoring a suppressed request needs no free record.
    let registered = retry_after_finalizers(|| unsafe {
        if finalizer(object).is_none() {
            return Some(());
        }
        let request = || registry(|r| r.reregister(lamella_gc::Ref(object)));
        if request() || (reserve() && request()) {
            return Some(());
        }
        super::record_heap_failure(RECORD_BYTES, 0);
        None
    });
    u32::from(registered.is_some())
}

macro_rules! worker_prefix {
    () => { "__finalizing_" };
}
use lamella_gc::DeviceHeap;
include!("workers.rs");
