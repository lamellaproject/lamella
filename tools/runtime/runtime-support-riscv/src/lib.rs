//! Soft-float support for the RISC-V AOT linked image, cross-compiled for riscv32im and linked in on
//! demand (lamella-linker's archive path pulls only the members a program reaches). The FPU-less RV32IM cores
//! lower every `double`/`float` op to a `compiler_builtins` helper; this crate references each one by its C
//! name in [`__lamella_force_softfloat_riscv`] (never called) so the archive carries the unmangled symbol
//! for the linker to pull.
#![no_std]
#![allow(
    clippy::not_unsafe_ptr_arg_deref,
    clippy::while_immutable_condition,
    clippy::empty_loop,
    clippy::neg_cmp_op_on_partial_ord
)]

use core::hint::black_box;
use core::panic::PanicInfo;

/// Ends the program because Rust code in this archive panicked: the collector refusing a heap it
/// cannot walk, or any other refusal the runtime's own code makes by panicking. Prints one line on the
/// console, `PANIC at <file>:<line>:<column>: <message>`, as the ARM twin does, then writes the QEMU
/// `virt` test-finisher FAIL with exit code 9, then halts -- real silicon has no finisher and stops in
/// the loop. The exit codes are listed at [`sched_deadlock_trap`].
///
/// A line break inside the message prints as a space, so the reason stays on one line.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    write_ascii(b"PANIC");
    if let Some(location) = info.location() {
        write_ascii(b" at ");
        write_ascii(location.file().as_bytes());
        write_ascii(b":");
        write_figure(location.line());
        write_ascii(b":");
        write_figure(location.column());
    }
    write_ascii(b": ");
    let _ = core::fmt::write(&mut PanicLine, format_args!("{}", info.message()));
    write_ascii(b"\n");
    const FINISHER: *mut u32 = 0x0010_0000 as *mut u32;
    unsafe { core::ptr::write_volatile(FINISHER, 0x0009_3333) };
    loop {}
}

/// The console as a [`core::fmt::Write`], for the message on the line a panic prints. A line break is
/// written as a space.
struct PanicLine;

impl core::fmt::Write for PanicLine {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        for &byte in text.as_bytes() {
            console_put(match byte {
                b'\n' | b'\r' => b' ',
                other => other,
            });
        }
        Ok(())
    }
}

#[cfg(target_os = "none")]
pub use lamella_alloc::{lamella_local_alloc, lamella_local_release};

mod local_memory {
    use super::console_put;

    /// Ends the program with test-finisher status 8 when local memory is exhausted.
    #[no_mangle]
    pub extern "C" fn lamella_local_overflow() -> ! {
        for byte in *b"Stack overflow.\n" {
            console_put(byte);
        }
        unsafe { core::ptr::write_volatile(0x0010_0000 as *mut u32, 0x0008_3333) };
        loop {}
    }
}

extern "C" {
    fn __adddf3(a: f64, b: f64) -> f64;
    fn __subdf3(a: f64, b: f64) -> f64;
    fn __muldf3(a: f64, b: f64) -> f64;
    fn __divdf3(a: f64, b: f64) -> f64;
    fn __addsf3(a: f32, b: f32) -> f32;
    fn __subsf3(a: f32, b: f32) -> f32;
    fn __mulsf3(a: f32, b: f32) -> f32;
    fn __divsf3(a: f32, b: f32) -> f32;
    fn __eqdf2(a: f64, b: f64) -> i32;
    fn __nedf2(a: f64, b: f64) -> i32;
    fn __ltdf2(a: f64, b: f64) -> i32;
    fn __ledf2(a: f64, b: f64) -> i32;
    fn __gtdf2(a: f64, b: f64) -> i32;
    fn __gedf2(a: f64, b: f64) -> i32;
    fn __eqsf2(a: f32, b: f32) -> i32;
    fn __nesf2(a: f32, b: f32) -> i32;
    fn __ltsf2(a: f32, b: f32) -> i32;
    fn __lesf2(a: f32, b: f32) -> i32;
    fn __gtsf2(a: f32, b: f32) -> i32;
    fn __gesf2(a: f32, b: f32) -> i32;
    fn __floatsidf(i: i32) -> f64;
    fn __floatunsidf(u: u32) -> f64;
    fn __floatdidf(l: i64) -> f64;
    fn __floatundidf(w: u64) -> f64;
    fn __floatsisf(i: i32) -> f32;
    fn __floatdisf(l: i64) -> f32;
    fn __fixdfsi(a: f64) -> i32;
    fn __fixunsdfsi(a: f64) -> u32;
    fn __fixdfdi(a: f64) -> i64;
    fn __fixunsdfdi(a: f64) -> u64;
    fn __fixsfsi(a: f32) -> i32;
    fn __fixunssfsi(a: f32) -> u32;
    fn __fixsfdi(a: f32) -> i64;
    fn __fixunssfdi(a: f32) -> u64;
    fn __extendsfdf2(a: f32) -> f64;
    fn __truncdfsf2(a: f64) -> f32;
}

/// Never called -- it exists only to force each soft-float helper's unmangled C symbol into this archive, so
/// lamella-linker can pull whichever a given program reaches. `black_box` on every argument and on the running
/// sum blocks LTO from folding an op away, so every referenced symbol stays a real archive member.
#[no_mangle]
pub extern "C" fn __lamella_force_softfloat_riscv() -> i64 {
    unsafe {
        let a = black_box(3.0f64);
        let b = black_box(7.0f64);
        let c = black_box(3.0f32);
        let d = black_box(7.0f32);
        let i = black_box(3i32);
        let u = black_box(7u32);
        let l = black_box(3i64);
        let w = black_box(7u64);

        let mut acc = 0i64;
        acc += black_box(__adddf3(a, b)) as i64;
        acc += black_box(__subdf3(a, b)) as i64;
        acc += black_box(__muldf3(a, b)) as i64;
        acc += black_box(__divdf3(a, b)) as i64;
        acc += black_box(__addsf3(c, d)) as i64;
        acc += black_box(__subsf3(c, d)) as i64;
        acc += black_box(__mulsf3(c, d)) as i64;
        acc += black_box(__divsf3(c, d)) as i64;

        acc += black_box(__eqdf2(a, b)) as i64;
        acc += black_box(__nedf2(a, b)) as i64;
        acc += black_box(__ltdf2(a, b)) as i64;
        acc += black_box(__ledf2(a, b)) as i64;
        acc += black_box(__gtdf2(a, b)) as i64;
        acc += black_box(__gedf2(a, b)) as i64;
        acc += black_box(__eqsf2(c, d)) as i64;
        acc += black_box(__nesf2(c, d)) as i64;
        acc += black_box(__ltsf2(c, d)) as i64;
        acc += black_box(__lesf2(c, d)) as i64;
        acc += black_box(__gtsf2(c, d)) as i64;
        acc += black_box(__gesf2(c, d)) as i64;

        acc += black_box(__floatsidf(i)) as i64;
        acc += black_box(__floatunsidf(u)) as i64;
        acc += black_box(__floatdidf(l)) as i64;
        acc += black_box(__floatundidf(w)) as i64;
        acc += black_box(__floatsisf(i)) as i64;
        acc += black_box(__floatdisf(l)) as i64;

        acc += black_box(__fixdfsi(a)) as i64;
        acc += black_box(__fixunsdfsi(a)) as i64;
        acc += black_box(__fixdfdi(a));
        acc += black_box(__fixunsdfdi(a)) as i64;
        acc += black_box(__fixsfsi(c)) as i64;
        acc += black_box(__fixunssfsi(c)) as i64;
        acc += black_box(__fixsfdi(c));
        acc += black_box(__fixunssfdi(c)) as i64;

        acc += black_box(__extendsfdf2(c)) as i64;
        acc += black_box(__truncdfsf2(a)) as i64;
        acc
    }
}


/// A saved RISC-V thread context: s0-s11 (callee-saved), then sp, then ra (the resume address). Laid out
/// to match [`lamella_thread_switch_riscv`]'s stores: `saved[0..12]` = s0..s11 at 0..48, `sp` at 48, `ra`
/// at 52. A fresh thread is built with `sp` = its stack top and `ra` = its entry.
#[repr(C)]
struct ThreadContext {
    saved: [u32; 12],
    sp: u32,
    ra: u32,
}

core::arch::global_asm!(
    ".global lamella_thread_switch_riscv",
    ".type   lamella_thread_switch_riscv, @function",
    "lamella_thread_switch_riscv:",
    "sw   s0,   0(a0)",
    "sw   s1,   4(a0)",
    "sw   s2,   8(a0)",
    "sw   s3,  12(a0)",
    "sw   s4,  16(a0)",
    "sw   s5,  20(a0)",
    "sw   s6,  24(a0)",
    "sw   s7,  28(a0)",
    "sw   s8,  32(a0)",
    "sw   s9,  36(a0)",
    "sw   s10, 40(a0)",
    "sw   s11, 44(a0)",
    "sw   sp,  48(a0)",
    "sw   ra,  52(a0)",
    "lw   s0,   0(a1)",
    "lw   s1,   4(a1)",
    "lw   s2,   8(a1)",
    "lw   s3,  12(a1)",
    "lw   s4,  16(a1)",
    "lw   s5,  20(a1)",
    "lw   s6,  24(a1)",
    "lw   s7,  28(a1)",
    "lw   s8,  32(a1)",
    "lw   s9,  36(a1)",
    "lw   s10, 40(a1)",
    "lw   s11, 44(a1)",
    "lw   sp,  48(a1)",
    "lw   ra,  52(a1)",
    "ret",
    ".size   lamella_thread_switch_riscv, . - lamella_thread_switch_riscv",
);

extern "C" {
    fn lamella_thread_switch_riscv(save: *mut ThreadContext, restore: *const ThreadContext);
}

// The context-switch demonstration has its own stack below the
// scheduler page. Managed workers occupy the band above that page.
const CTX_MAIN: *mut ThreadContext = 0x8040_0000 as *mut ThreadContext;
const CTX_WORKER: *mut ThreadContext = 0x8040_0040 as *mut ThreadContext;
const PING_COUNT: *mut u32 = 0x8040_0080 as *mut u32;
const WORKER_STACK_TOP: u32 = 0x8040_1000;

/// The worker green thread: bump the shared counter, then yield back to main. Never returns.
extern "C" fn worker_entry_riscv() -> ! {
    loop {
        unsafe {
            let n = core::ptr::read_volatile(PING_COUNT);
            core::ptr::write_volatile(PING_COUNT, n.wrapping_add(1));
            lamella_thread_switch_riscv(CTX_WORKER, CTX_MAIN);
        }
    }
}

/// The `double` rounding group, exported under the same names the ARM archive exports them under
/// and backed by the same kernel crate, because the AOT backend's synthesis table is TARGET-
/// INDEPENDENT: it emits a call to `lamella_math_floor` for `Math.Floor(double)` whichever backend
/// is lowering. A symbol present in one archive and absent from the other turns a clean seam
/// refusal on one target into a link failure on the other, which is the same defect wearing a
/// different message.
///
/// `lamella_fabs` and `lamella_rint` are here for the same reason and close a gap that predates the
/// C# group: the Python front end has emitted calls to both since it gained typed floats, and this
/// archive has never defined either.
#[no_mangle]
pub extern "C" fn lamella_fabs(x: f64) -> f64 {
    lamella_softmath::abs(x)
}

/// Round to the nearest integer, ties to even -- Python's `round(<float>)` and C#'s
/// `System.Math.Round(double)`, which specify the same rule.
#[no_mangle]
pub extern "C" fn lamella_rint(x: f64) -> f64 {
    lamella_softmath::round_half_to_even(x)
}

/// `System.Math.Truncate(double)`: the integer part, toward zero.
#[no_mangle]
pub extern "C" fn lamella_math_truncate(value: f64) -> f64 {
    lamella_softmath::truncate(value)
}

/// `System.Math.Floor(double)`: the largest integer not greater than `value`.
#[no_mangle]
pub extern "C" fn lamella_math_floor(value: f64) -> f64 {
    lamella_softmath::floor(value)
}

/// `System.Math.Ceiling(double)`: the smallest integer not less than `value`.
#[no_mangle]
pub extern "C" fn lamella_math_ceiling(value: f64) -> f64 {
    lamella_softmath::ceiling(value)
}

/// `System.Math.Max(double, double)`: the larger, or NaN when either operand is NaN.
#[no_mangle]
pub extern "C" fn lamella_math_max(a: f64, b: f64) -> f64 {
    lamella_softmath::max(a, b)
}

/// `System.Math.Min(double, double)`: the smaller, or NaN when either operand is NaN.
#[no_mangle]
pub extern "C" fn lamella_math_min(a: f64, b: f64) -> f64 {
    lamella_softmath::min(a, b)
}

/// The RISC-V twin of the thumb ping-pong proof: spawn one worker green thread and ping-pong 21 times.
/// `main` keeps a `sum` LIVE across each switch (testing the caller-side {s0-s11} round-trip); the worker
/// bumps a counter on its OWN stack (testing sp/ra). Returns `sum + count` = 21 + 21 = **42** iff every
/// switch round-tripped both register sets and both stacks.
#[no_mangle]
pub extern "C" fn lamella_thread_pingpong_demo_riscv() -> u32 {
    unsafe {
        core::ptr::write_volatile(PING_COUNT, 0);
        core::ptr::write(
            CTX_WORKER,
            ThreadContext {
                saved: [0; 12],
                sp: WORKER_STACK_TOP & !15,
                ra: worker_entry_riscv as *const () as usize as u32,
            },
        );
        let mut sum = 0u32;
        for _ in 0..21 {
            sum = sum.wrapping_add(1);
            lamella_thread_switch_riscv(CTX_MAIN, CTX_WORKER);
        }
        sum.wrapping_add(core::ptr::read_volatile(PING_COUNT))
    }
}


// MAX_THREADS counts Main and the places available to Thread.Start.
// PLACES also counts the finalizer when the linker selects its scheduler.
// Both layouts use the same queue, locks and root walk. Each entry point
// must save its caller's anchor in the layout that the collector walks.
#[path = "../../../../crates/lamella-aot/src/build/worker_stacks.rs"]
mod stack_plan;
use stack_plan::{MAX_LOCKS, MAX_THREADS};
/// Leave room for older class libraries that add one to the scheduler id to get `ManagedThreadId`.
const MAX_THREAD_ID: u32 = i32::MAX as u32 - 1;

const MAIN_FLOOR: u32 = stack_plan::VIRT_MAIN_FLOOR;
const CALLBACK_LIMIT: *mut u32 = stack_plan::VIRT_CALLBACK_LIMIT as *mut u32;

fn worker_stacks() -> stack_plan::WorkerStacks {
    stack_plan::VIRT_WORKERS
}

fn worker_stack_top(place: usize) -> u32 {
    worker_stacks().top(place)
}

/// Why a parked thread is waiting, for the reactor block point below. Mirrors
/// `lamella_cil_runtime::reactor::WaitReason` plus a `NotParked` slot (so the per-thread array needs no
/// `Option`). A `Join`/lock park is woken by hand-off, not the reactor, so it stays `NotParked` here.
/// So does a thread asleep for good, which nothing wakes: it is marked in
/// [`Scheduler::asleep_forever`] instead.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ParkReason {
    /// Runnable or lock/join-blocked -- not on the reactor's timer/socket set.
    NotParked,
    /// `Thread.Sleep` until this monotonic-millisecond deadline.
    Sleep(u64),
    /// A socket op returned WouldBlock; parked until this handle is ready.
    Io(u32),
}

macro_rules! scheduler_state {
    () => {
/// The shims read the current place and write both anchors by offset.
/// Their offsets depend on the number of saved contexts.
#[repr(C)]
struct Scheduler {
    contexts: [ThreadContext; PLACES],
    /// The scheduler scans this many places, including any vacant
    /// worker places before the finalizer.
    count: u32,
    current: u32,
    runnable: u32,
    /// The managed-frame ANCHOR the GC stack walk starts from (design sec 2.3 refinement 1; the
    /// ARM crate documents the full contract): SP at the thread's last managed->runtime seam call,
    /// written by the seam entry shims below. The root walker starts each thread's walk here.
    anchor_sp: [u32; PLACES],
    /// The anchor's PC twin (the seam call's `ra`); 0 = never crossed a seam.
    anchor_pc: [u32; PLACES],
    parks: [ParkReason; PLACES],
    /// A C#-spawned thread's compiled managed entry helper (`Thread.ThreadEntry`'s code address) ...
    entries: [u32; PLACES],
    /// ... and its managed argument, a root for the lifetime of the thread.
    entry_args: [u32; PLACES],
    /// A set bit marks a place with no live thread. A worker can reuse
    /// it when its previous occupant holds no lock.
    done: u32,
    /// Bit `i` set = thread `i` is asleep for good (`Thread.Sleep(Timeout.Infinite)`). It waits on
    /// no timer or socket, so the reactor never sees it and nothing wakes it; while any bit is set, a
    /// scheduler with nothing to run and nothing to wait for is a program still waiting, not a
    /// deadlock ([`sched_idle`]).
    asleep_forever: u32,
    /// Each switched-out thread's in-flight exception pair -- the image's tag word and the message
    /// word after it ([`in_flight_pair`]) -- so an exception propagates only in the thread that threw
    /// it: a `finally` that yields while one is in flight does not lend it to the thread that runs
    /// next ([`swap_in_flight`]). The collection roots these as it roots the image's own pair
    /// ([`lamella_gc_walk_roots_impl`]).
    in_flight: [[u32; 2]; PLACES],
    /// The scheduler's roots beyond the threads' stacks and delegates, which only a program that
    /// schedules threads can hold: [`visit_in_flight_roots`], set by [`sched_ensure_init`]. Empty
    /// until then, so the walk of a program that never schedules a thread pays only the check.
    roots: Option<unsafe fn(&mut Scheduler, RootVisitor, &mut u32)>,
    /// Each public place holds the last id from [`next_thread_id`], or
    /// zero before its first use. Join can tell when a new worker has
    /// taken the place. The finalizer never takes a worker id.
    ids: [u32; MAX_THREADS],
    /// Each caller has one bit for the result of its last timed join.
    join_timeouts: u32,
}
const SCHED_BASE: usize = stack_plan::VIRT_SCHEDULER as usize;
const SCHED: *mut Scheduler = SCHED_BASE as *mut Scheduler;
const _: () = assert!(core::mem::size_of::<Scheduler>() <= 0x800);

extern "C" {
    /// The image's in-flight exception word, nonzero while an exception propagates: a throw writes
    /// it, a catch clears it, and each call site tests it. `lamella-linker` lays it at word 0 of the
    /// entry's statics region, and the in-flight message is the word after it.
    static mut __lamella_eh_tag: u32;
}

/// The image's in-flight exception pair: the tag word, then the message word.
#[inline(always)]
fn in_flight_pair() -> *mut u32 {
    core::ptr::addr_of_mut!(__lamella_eh_tag)
}

/// The payload can point into the heap or the image. Its root kind must match the
/// managed pointer in the program's statics record. The tag is an integer.
const IN_FLIGHT_ROOT_KIND: u32 = 1;

/// Hands the in-flight exception pair over at a switch from thread `from` to thread `to`: `from`'s
/// pair is saved in its slot and `to`'s is put back, so each thread resumes with the exception it had
/// in flight and no other.
#[inline(always)]
unsafe fn swap_in_flight(s: &mut Scheduler, from: usize, to: usize) {
    let pair = in_flight_pair();
    s.in_flight[from] = [core::ptr::read_volatile(pair), core::ptr::read_volatile(pair.add(1))];
    core::ptr::write_volatile(pair, s.in_flight[to][0]);
    core::ptr::write_volatile(pair.add(1), s.in_flight[to][1]);
}
    };
}
const SCHED_COUNTER: *mut u32 = (SCHED_BASE + 0x800) as *mut u32;

macro_rules! emit_anchor {
    ($prefix:literal, $name:literal) => {
        core::arch::global_asm!(
            concat!(".global ", $prefix, $name),
            concat!(".type ", $prefix, $name, ", @function"),
            concat!($prefix, $name, ":"),
            "li   t0, {current}",
            "lw   t1, 0(t0)",
            "slli t1, t1, 2",
            "li   t0, {anchor_sp}",
            "add  t0, t0, t1",
            "sw   sp, 0(t0)",
            "sw   ra, {pc_from_sp}(t0)",
            concat!("tail ", $name, "_impl"),
            concat!(".size ", $prefix, $name, ", . - ", $prefix, $name),
            current = const SCHED_BASE + core::mem::offset_of!(Scheduler, current),
            anchor_sp = const SCHED_BASE + core::mem::offset_of!(Scheduler, anchor_sp),
            pc_from_sp = const core::mem::offset_of!(Scheduler, anchor_pc)
                - core::mem::offset_of!(Scheduler, anchor_sp),
        );
    };
}

macro_rules! scheduler_anchors {
    () => {
anchor_seam_shim!("lamella_thread_yield");
anchor_seam_shim!("lamella_thread_join");
anchor_seam_shim!("lamella_thread_join_timeout");
anchor_seam_shim!("lamella_thread_sleep");
anchor_seam_shim!("lamella_monitor_enter");
anchor_seam_shim!("lamella_monitor_wait");
anchor_seam_shim!("lamella_monitor_wait_timeout");
anchor_seam_shim!("lamella_monitor_try_enter_timeout");
anchor_seam_shim!("lamella_initializer_wait");
anchor_seam_shim!("lamella_gc_walk_roots");
anchor_seam_shim!("lamella_gc_count_roots");
anchor_seam_shim!("lamella_gc_alloc");
anchor_seam_shim!("lamella_string_substring");
anchor_seam_shim!("lamella_string_repeat");
anchor_seam_shim!("lamella_char_to_string");
anchor_seam_shim!("lamella_double_to_string");
anchor_seam_shim!("lamella_single_to_string");
anchor_seam_shim!("lamella_double_to_fixed");
anchor_seam_shim!("lamella_double_to_exponential");
    };
}

macro_rules! scheduler_queue {
    () => {
fn sched_next_runnable(s: &Scheduler, from: usize) -> usize {
    let n = s.count as usize;
    let mut next = from;
    for _ in 0..PLACES {
        next = (next + 1) % n;
        if s.runnable & (1u32 << next) != 0 {
            return next;
        }
    }
    from
}

unsafe fn sched_yield() {
    let s = &mut *SCHED;
    let from = s.current as usize;
    let next = sched_next_runnable(s, from);
    if next == from {
        return;
    }
    s.current = next as u32;
    swap_in_flight(s, from, next);
    lamella_thread_switch_riscv(&mut s.contexts[from], &s.contexts[next]);
}

/// End the current thread; with nothing else runnable the exiting thread drives the reactor block
/// point until a parked thread wakes (switching to a stale saved context instead would re-run dead
/// code). Never returns -- a cleared thread is never scheduled again.
unsafe fn sched_exit() -> ! {
    let s = &mut *SCHED;
    let cur = s.current as usize;
    s.runnable &= !(1u32 << cur);
    s.done |= 1u32 << cur;
    loop {
        if s.runnable != 0 {
            let next = sched_next_runnable(s, cur);
            s.current = next as u32;
            let mut dead = ThreadContext {
                saved: [0; 12],
                sp: 0,
                ra: 0,
            };
            swap_in_flight(s, cur, next);
            lamella_thread_switch_riscv(&mut dead, &s.contexts[next]);
            loop {}
        }
        sched_idle(s);
    }
}

/// The id of the next thread in `place`, whose last one had the id `last`: the place itself for the first,
/// and [`MAX_THREADS`] more for each one after it. So an id gives its place by its remainder, the first
/// three threads of a program are 1 to 3, and no two threads have one id until a place has run through
/// all of its own, after half a billion threads.
fn next_thread_id(last: u32, place: usize) -> u32 {
    let next = last + MAX_THREADS as u32;
    if last == 0 || next > MAX_THREAD_ID {
        place as u32
    } else {
        next
    }
}

/// The place a new thread gets: one that no thread has had, else one whose thread has ended. `None` when
/// each has a living thread, or one that ended inside a lock. That lock stays held, as .NET's does, and the
/// lock table names an owner by its place, so a thread that moved in would own it.
///
/// A thread that has ended runs on its stack until it switches away ([`sched_exit`]), and only a running
/// thread starts another, so nobody is on the stack of a place this answers.
unsafe fn sched_free_place(s: &Scheduler) -> Option<usize> {
    let used = s.count as usize;
    if used < MAX_THREADS {
        return Some(used);
    }
    if PLACES > MAX_THREADS {
        // The service already occupies the last place. Give new workers
        // the unused public places before recycling one that has an id.
        if let Some(unused) = (1..MAX_THREADS).find(|&i| s.ids[i] == 0) {
            return Some(unused);
        }
    }
    (1..MAX_THREADS).find(|&place| s.done & (1u32 << place) != 0 && !place_holds_a_lock(place as u32))
}

/// Whether the thread in `place` holds a lock, living or ended.
unsafe fn place_holds_a_lock(place: u32) -> bool {
    (*LOCKS).entries.iter().any(|e| e.recursion != 0 && e.owner == place)
}

/// Main has id and place zero. The class library reserves i32::MAX for a
/// runtime thread that lives between batches of work. A worker whose
/// place has been reused has already ended (ECMA-335 IV.5.3, Thread.Join).
// Share the check across IsAlive and both Join loops.
#[inline(never)]
unsafe fn thread_finished(id: i32) -> bool {
    if id == i32::MAX {
        return false;
    }
    let s = &*SCHED;
    let place = id as usize % MAX_THREADS;
    id < 0 || s.ids[place] != id as u32 || s.done & (1u32 << place) != 0
}

/// Start a green thread running `entry` in `place`, on that place's stack from its top; add it to the ready
/// set and return its id.
unsafe fn sched_spawn(place: usize, entry: extern "C" fn() -> !) -> u32 {
    let s = &mut *SCHED;
    core::ptr::write(
        &mut s.contexts[place],
        ThreadContext {
            saved: [0; 12],
            sp: worker_stack_top(place) & !15,
            ra: entry as *const () as usize as u32,
        },
    );
    s.anchor_sp[place] = 0;
    s.anchor_pc[place] = 0;
    s.in_flight[place] = [0; 2];
    s.done &= !(1u32 << place);
    s.ids[place] = next_thread_id(s.ids[place], place);
    s.runnable |= 1u32 << place;
    s.count = s.count.max(place as u32 + 1);
    s.ids[place]
}
    };
}

extern "C" fn sched_worker() -> ! {
    unsafe {
        let mut i = 0u32;
        while i < 7 {
            let c = core::ptr::read_volatile(SCHED_COUNTER);
            core::ptr::write_volatile(SCHED_COUNTER, c.wrapping_add(2));
            sched_yield();
            i += 1;
        }
        sched_exit();
    }
}

/// The RV32 twin of the thumb scheduler proof: spawn THREE worker green threads, round-robin until all
/// exit; each bumps the shared counter 7x by 2 on its own stack, so the total is 3*7*2 = **42** iff spawn,
/// the round-robin ready queue, per-thread stacks + {s0-s11,sp,ra} state across yields, and exit all work.
#[no_mangle]
pub extern "C" fn lamella_sched_demo_riscv() -> u32 {
    unsafe {
        let s = &mut *SCHED;
        s.count = 1;
        s.current = 0;
        s.runnable = 1;
        core::ptr::write_volatile(SCHED_COUNTER, 0);
        for place in 1..=3 {
            sched_spawn(place, sched_worker);
        }
        while (*SCHED).runnable != 1 {
            sched_yield();
        }
        core::ptr::read_volatile(SCHED_COUNTER)
    }
}


/// Mock monotonic clock (ms) for the self-contained reactor demo; a net build reads the real clock seam.
const REACTOR_NOW: *mut u64 = (SCHED_BASE + 0xC00) as *mut u64;
/// The one socket handle the mock poll reports ready (0 = none); a net build calls the real network poll.
const REACTOR_NET_READY: *mut u32 = (SCHED_BASE + 0xC08) as *mut u32;

/// The mock reactor environment over [`REACTOR_NOW`]/[`REACTOR_NET_READY`] -- no clock hardware, no
/// net stack. The mock "wait" ADVANCES the clock by the timeout (there is no real time source), so a
/// timed park deterministically wakes. The RV32 twin of the ARM crate's featureless flavor.
mod reactor_env {
    use super::{REACTOR_NET_READY, REACTOR_NOW};
    include!("../../runtime-support/src/worker_entry.rs");
    pub fn now_millis() -> Option<u64> {
        Some(unsafe { core::ptr::read_volatile(REACTOR_NOW) })
    }

    pub fn sleep_millis(millis: u64) {
        unsafe {
            let now = core::ptr::read_volatile(REACTOR_NOW);
            core::ptr::write_volatile(REACTOR_NOW, now + millis);
        }
    }

    pub fn net_poll_into(timeout: Option<u64>, ready: &mut [u32]) -> usize {
        if let Some(millis) = timeout {
            sleep_millis(millis);
        }
        let handle = unsafe { core::ptr::read_volatile(REACTOR_NET_READY) };
        if handle != 0 && !ready.is_empty() {
            ready[0] = handle;
            1
        } else {
            0
        }
    }

    pub fn net_deregister(_handle: u32) {}
}

/// True if any live thread is parked on the reactor's timer/socket set (so the block point has work).
fn sched_any_parked(s: &Scheduler) -> bool {
    s.parks[..s.count as usize].iter().any(|p| *p != ParkReason::NotParked)
}

/// A parked/exiting/joining thread found NOTHING runnable, the block point NOTHING external to wait
/// on, and no thread asleep for good: every live thread is blocked on a join/lock nobody can satisfy.
/// Fail LOUD -- write the QEMU `virt` SiFive test-finisher FAIL with exit code 2 (the finisher exits
/// with the HIGH sixteen bits, so a bare 0x3333 would exit 0, indistinguishable from PASS; real
/// silicon has no finisher and halts in the loop) rather than silently spinning forever. The ARM twin
/// prints `DEADLOCK`; the trap codes here are DEADLOCK = 2, LOCKFULL = 3, MONITOR = 4, NULLLOCK = 5,
/// HEAPFULL = 7, an exhausted local memory pool 8 and a panic 9 (harness wrong-result FAILs use 1,
/// and the harness trap handler uses 6).
#[inline]
fn sched_deadlock_trap() -> ! {
    const FINISHER: *mut u32 = 0x0010_0000 as *mut u32;
    unsafe { core::ptr::write_volatile(FINISHER, 0x0002_3333) };
    loop {}
}

/// The ONE byte-oriented console sink -- the RISC-V implementation of the same symbol the ARM crate
/// exports. The AOT's `Debug.WriteLine` / `Console.WriteLine(int)` intrinsics format front-end-side
/// and call this with `(ptr, len)`, so adding a target (or a new RISC-V ISA profile) means writing
/// this ONE function over that board's channel and changing nothing in the compiler.
///
/// This crate targets QEMU's `virt` board throughout (its RAM addresses and the SiFive test finisher
/// above are all virt's), so the channel here is virt's 16550 UART: a byte stored to the transmit
/// holding register at 0x1000_0000 goes to QEMU's console. No line-status poll -- virt's model
/// accepts a write immediately; a REAL 16550 would spin on LSR bit 5 (THR empty) first, which is
/// exactly the kind of per-board difference this seam exists to absorb.
#[no_mangle]
pub extern "C" fn lamella_console_write_bytes(ptr: *const u8, len: usize) {
    for i in 0..len {
        console_put(unsafe { *ptr.add(i) });
    }
}


/// The ONE place a console byte reaches this target's channel: QEMU `virt`'s 16550 UART transmit
/// holding register. Every writer below funnels through here, so pointing this crate at a different
/// destination is one edit. `#[inline(always)]` for the same reason the ARM twin is: a size-tuned LTO
/// would otherwise leave an internal symbol the archive link never pulls (it pulls the exported
/// member, not each internal callee), leaving the image undefined.
///
/// No line-status poll -- virt's model accepts a write immediately; a REAL 16550 would spin on LSR
/// bit 5 (THR empty) first, which is the kind of per-board difference this seam exists to absorb.
#[inline(always)]
fn console_put(byte: u8) {
    const UART_THR: *mut u8 = 0x1000_0000 as *mut u8;
    unsafe { core::ptr::write_volatile(UART_THR, byte) };
}

/// Emit one UTF-16 code unit UTF-8-encoded (BMP; a lone surrogate is emitted per-unit), as the
/// interpreter writes a string's code units to its console.
#[inline(always)]
fn write_unit(u: u16) {
    if u < 0x80 {
        console_put(u as u8);
    } else if u < 0x800 {
        console_put(0xC0 | (u >> 6) as u8);
        console_put(0x80 | (u & 0x3F) as u8);
    } else {
        console_put(0xE0 | (u >> 12) as u8);
        console_put(0x80 | ((u >> 6) & 0x3F) as u8);
        console_put(0x80 | (u & 0x3F) as u8);
    }
}

/// Powers of ten from 10^19 down to 1 (10^19 < `u64::MAX`), so the decimal writer can subtract rather
/// than divide.
static POW10: [u64; 20] = [
    10_000_000_000_000_000_000,
    1_000_000_000_000_000_000,
    100_000_000_000_000_000,
    10_000_000_000_000_000,
    1_000_000_000_000_000,
    100_000_000_000_000,
    10_000_000_000_000,
    1_000_000_000_000,
    100_000_000_000,
    10_000_000_000,
    1_000_000_000,
    100_000_000,
    10_000_000,
    1_000_000,
    100_000,
    10_000,
    1_000,
    100,
    10,
    1,
];

/// Write an unsigned decimal, most-significant digit first, by repeated SUBTRACTION of powers of ten.
/// Leading zeros are suppressed; `0` prints `0`.
#[inline(always)]
fn write_udec(mut v: u64) {
    let mut started = false;
    for &p in POW10.iter() {
        let mut d = 0u8;
        while v >= p {
            v -= p;
            d += 1;
        }
        if d != 0 {
            started = true;
        }
        if started || p == 1 {
            console_put(b'0' + d);
        }
    }
}

/// Write a signed decimal, a leading `-` for negatives (`unsigned_abs` so `i64::MIN` is exact).
#[inline(always)]
fn write_idec(v: i64) {
    if v < 0 {
        console_put(b'-');
        write_udec(v.unsigned_abs());
    } else {
        write_udec(v as u64);
    }
}

/// `Console.Write(string)`: `s` is the ObjectRef an `ldstr` produces -- a pointer at the AOT string
/// layout `[len: u32][u16 code units ...]`. A null string writes nothing.
///
/// A DIFFERENT ABI from [`lamella_console_write_bytes`] above (utf16 units against raw bytes), which
/// is why the two cannot share a symbol however similar they look.
#[no_mangle]
pub extern "C" fn lamella_console_write(s: *const u32) {
    if s.is_null() {
        return;
    }
    unsafe {
        let len = core::ptr::read_volatile(s);
        let units = (s as *const u8).add(4) as *const u16;
        for i in 0..len {
            write_unit(core::ptr::read_volatile(units.add(i as usize)));
        }
    }
}

#[no_mangle]
pub extern "C" fn lamella_console_write_i32(v: i32) {
    write_idec(i64::from(v));
}

#[no_mangle]
pub extern "C" fn lamella_console_write_u32(v: u32) {
    write_udec(u64::from(v));
}

#[no_mangle]
pub extern "C" fn lamella_console_write_i64(v: i64) {
    write_idec(v);
}

#[no_mangle]
pub extern "C" fn lamella_console_write_u64(v: u64) {
    write_udec(v);
}

#[no_mangle]
pub extern "C" fn lamella_console_write_char(v: u32) {
    write_unit(v as u16);
}

#[no_mangle]
pub extern "C" fn lamella_console_write_bool(v: i32) {
    if v != 0 {
        console_put(b'T');
        console_put(b'r');
        console_put(b'u');
        console_put(b'e');
    } else {
        console_put(b'F');
        console_put(b'a');
        console_put(b'l');
        console_put(b's');
        console_put(b'e');
    }
}

/// `'\n'` -- the interpreter's deterministic line terminator; a `WriteLine` body appends it.
#[no_mangle]
pub extern "C" fn lamella_console_newline() {
    console_put(b'\n');
}

/// Name resolution in this archive, which has no net layer, in a module of its own so that it does
/// not share a codegen unit with symbols every image links.
mod no_resolver {
    /// There is no resolver, so every name fails and `Dns` throws `SocketException`, as it does
    /// wherever nothing answers. Not a mock -- an honest answer. It exists so a program whose `Dns`
    /// call only ever sees IP literals (which never reach the resolver) still links.
    #[no_mangle]
    pub extern "C" fn lamella_net_resolve_host(
        _host: *const u16,
        _host_len: u32,
        _buffer: *mut u8,
        _buffer_len: u32,
        _lengths: *mut i32,
        _lengths_len: u32,
    ) -> i32 {
        -1
    }
}

/// How long the scheduler idles at a time while a thread sleeps forever and nothing can run or be
/// waited on, before it looks again: one slice of the reactor's own sleep. The ARM twin and the C#
/// interpreter idle the same 16 ms in the same state.
const FOREVER_IDLE_SLICE_MS: u64 = 16;

/// Park the current thread on `reason`: clear its runnable bit, record the reason, and run others
/// through the shared re-entry loop. The thread resumes here once woken and rescheduled -- by the
/// block point's wake pass (its `reason` came due) or, single-threaded, by its own wait completing.
unsafe fn sched_park(reason: ParkReason) {
    let s = &mut *SCHED;
    let cur = s.current as usize;
    s.parks[cur] = reason;
    s.runnable &= !(1u32 << cur);
    sched_block_current(s);
}

macro_rules! scheduler_reactor {
    () => {
/// What a thread does when nothing is runnable: wait once at the reactor block point. When that has
/// nothing to wait on either, a thread asleep for good means the program is still waiting -- .NET
/// keeps the process alive for it, and an event-driven `Main` parks exactly so -- so idle one slice
/// and let the caller look again. Without one, the threads left are lock/join-deadlocked: fail loud.
unsafe fn sched_idle(s: &mut Scheduler) {
    if sched_block_point(s) {
        return;
    }
    if s.asleep_forever != 0 {
        reactor_env::sleep_millis(FOREVER_IDLE_SLICE_MS);
        return;
    }
    sched_deadlock_trap();
}

/// Park the current thread for good (`Thread.Sleep(Timeout.Infinite)`): clear its runnable bit and
/// mark it asleep forever. It waits on no timer or socket, so nothing wakes it; the other threads run
/// on, and once none can run the scheduler idles ([`sched_idle`]). Never returns: a wake that reached
/// it anyway would only park it again.
unsafe fn sched_park_forever() -> ! {
    loop {
        let s = &mut *SCHED;
        let cur = s.current as usize;
        s.asleep_forever |= 1u32 << cur;
        s.runnable &= !(1u32 << cur);
        sched_block_current(s);
    }
}

/// The blocked-thread re-entry loop shared by a reactor park ([`sched_park`]), a park for good
/// ([`sched_park_forever`]) and a Monitor block ([`sched_block_for_handoff`]). The caller has
/// already cleared the current thread's runnable bit; run the next runnable thread until a wake
/// sets the bit again (a self-wake with nothing else runnable is a plain return), and with NOTHING
/// runnable drive the reactor block point -- possibly on behalf of threads parked on
/// timers/sockets while the current one awaits a hand-off -- through [`sched_idle`].
unsafe fn sched_block_current(s: &mut Scheduler) {
    let cur = s.current as usize;
    loop {
        if s.runnable != 0 {
            let next = sched_next_runnable(s, cur);
            if next == cur {
                return;
            }
            s.current = next as u32;
            swap_in_flight(s, cur, next);
            lamella_thread_switch_riscv(&mut s.contexts[cur], &s.contexts[next]);
            return;
        }
        sched_idle(s);
    }
}

/// Block the current thread for a Monitor hand-off: clear its runnable bit and run others (or the
/// block point) until the releasing owner wakes it ([`sched_wake`]). `parks[cur]` stays
/// `NotParked` -- a lock park is woken by hand-off, NOT the reactor (design sec 1.1) -- which is
/// exactly what lets a pure lock cycle fall through the block point's nothing-external rule into
/// the deadlock trap.
unsafe fn sched_block_for_handoff() {
    let s = &mut *SCHED;
    let cur = s.current as usize;
    s.runnable &= !(1u32 << cur);
    sched_block_current(s);
}

/// The Monitor hand-off wake (the interp scheduler's `WakeThread` twin): make thread `id` runnable
/// again. A lock-blocked thread is `NotParked`, so only the runnable bit changes.
unsafe fn sched_wake(id: usize) {
    (*SCHED).runnable |= 1u32 << id;
}

/// The poll buffer can hold a ready socket for every place. The reactor
/// keeps any further handles registered for its next poll.
const READY_BATCH: usize = 8;

/// The single block point: with no thread runnable, block ONCE on the nearest timer deadline and/or the
/// socket poll, then mark the due sleepers + ready io-waiters runnable. Returns `false` when nothing is
/// waited on (the remaining threads are lock/join-deadlocked and the caller must stop --
/// [`sched_deadlock_trap`]). A `true` return may wake NOBODY (the poll timed out or drained early);
/// the caller loops. Faithful no-alloc twin of `reactor::block_point_into` (the CANONICAL reference)
/// over the fixed park array + the [`reactor_env`] seams.
unsafe fn sched_block_point(s: &mut Scheduler) -> bool {
    let mut nearest_deadline: Option<u64> = None;
    let mut any_io = false;
    for i in 0..s.count as usize {
        match s.parks[i] {
            ParkReason::Sleep(deadline) => {
                nearest_deadline = Some(nearest_deadline.map_or(deadline, |n| n.min(deadline)));
            }
            ParkReason::Io(_) => any_io = true,
            ParkReason::NotParked => {}
        }
    }
    if nearest_deadline.is_none() && !any_io {
        return false;
    }
    let timeout = match (nearest_deadline, reactor_env::now_millis()) {
        (Some(deadline), Some(now)) => Some(deadline.saturating_sub(now)),
        (Some(_), None) => Some(0),
        (None, _) => None,
    };
    let mut ready_buf = [0u32; READY_BATCH];
    let ready: &[u32] = if any_io {
        let n = reactor_env::net_poll_into(timeout, &mut ready_buf);
        &ready_buf[..n]
    } else {
        if let Some(millis) = timeout {
            reactor_env::sleep_millis(millis);
        }
        &ready_buf[..0]
    };
    let now = reactor_env::now_millis().unwrap_or(u64::MAX);
    for i in 0..s.count as usize {
        let wake = match s.parks[i] {
            ParkReason::Sleep(deadline) => deadline <= now,
            ParkReason::Io(handle) => {
                let hit = ready.contains(&handle);
                if hit {
                    reactor_env::net_deregister(handle);
                }
                hit
            }
            ParkReason::NotParked => false,
        };
        if wake {
            s.parks[i] = ParkReason::NotParked;
            s.runnable |= 1u32 << i;
        }
    }
    true
}
    };
}

/// A reactor worker: bump the shared counter by 14, PARK on `reason`, and -- once the block point wakes it
/// -- bump by 7 more and exit. The after-wake bump happens ONLY if park + block point + wake round-trip.
unsafe fn reactor_worker(reason: ParkReason) -> ! {
    let c = core::ptr::read_volatile(SCHED_COUNTER);
    core::ptr::write_volatile(SCHED_COUNTER, c.wrapping_add(14));
    sched_park(reason);
    let c = core::ptr::read_volatile(SCHED_COUNTER);
    core::ptr::write_volatile(SCHED_COUNTER, c.wrapping_add(7));
    sched_exit();
}

extern "C" fn reactor_worker_io() -> ! {
    unsafe { reactor_worker(ParkReason::Io(7)) }
}
extern "C" fn reactor_worker_sleep() -> ! {
    unsafe { reactor_worker(ParkReason::Sleep(50)) }
}

/// The RV32 twin of the thumb reactor proof: spawn two workers -- one parks on a SOCKET (Io), one on a TIMER
/// (Sleep) -- so `runnable` drops to just `main` with both parked; `main` then reaches the block point, which
/// wakes BOTH in one wait. Each worker bumps the counter 14 before parking and 7 after waking, so the total
/// is 2*(14+7) = **42** iff park, the block point, and the resume-after-wake all work.
#[no_mangle]
pub extern "C" fn lamella_reactor_demo_riscv() -> u32 {
    unsafe {
        (*SCHED).count = 1;
        (*SCHED).current = 0;
        (*SCHED).runnable = 1;
        for i in 0..MAX_THREADS {
            (*SCHED).parks[i] = ParkReason::NotParked;
        }
        core::ptr::write_volatile(SCHED_COUNTER, 0);
        core::ptr::write_volatile(REACTOR_NOW, 0);
        core::ptr::write_volatile(REACTOR_NET_READY, 7);
        sched_spawn(1, reactor_worker_io);
        sched_spawn(2, reactor_worker_sleep);
        loop {
            if (*SCHED).runnable & !1u32 != 0 {
                sched_yield();
            } else if sched_any_parked(&*SCHED) {
                if !sched_block_point(&mut *SCHED) {
                    break;
                }
            } else {
                break;
            }
        }
        core::ptr::read_volatile(SCHED_COUNTER)
    }
}

/// The managed clock and scheduler use the same 10 MHz virt timer.
mod clock {
    pub(super) const TICKS_PER_MS: u64 = 10_000;

    /// Retry if the low word wrapped between reads of the high word.
    pub(super) fn ticks() -> u64 {
        let mtime = 0x0200_bff8 as *const u32;
        unsafe {
            loop {
                let high = core::ptr::read_volatile(mtime.add(1));
                let low = core::ptr::read_volatile(mtime);
                if high == core::ptr::read_volatile(mtime.add(1)) {
                    return (u64::from(high) << 32) | u64::from(low);
                }
            }
        }
    }

    #[no_mangle]
    pub extern "C" fn lamella_clock_now_ms() -> u64 {
        ticks() / TICKS_PER_MS
    }

    /// SetTicks has already updated the managed clock. This archive has
    /// no native clock that needs a copy of the calendar date.
    #[no_mangle]
    pub extern "C" fn lamella_clock_wall_changed(_utc_ticks: i64, _is_set: u32) {}
}

// Thread.Start passes the address of the managed entry point and the object
// it runs on. The trampoline calls that entry point on the worker stack.

macro_rules! scheduler_threads {
    ($prefix:literal) => {
/// The generic native entry of every C#-spawned thread: call the slot's managed entry helper with its
/// argument on this thread's fresh stack, then exit through the scheduler. Runs as `SCHED.current`
/// (the switch that first ran this thread set `current` to its slot).
extern "C" fn thread_entry_trampoline() -> ! {
    unsafe {
        let cur = (*SCHED).current as usize;
        let entry: extern "C" fn(u32) = core::mem::transmute((*SCHED).entries[cur] as usize);
        let arg = (*SCHED).entry_args[cur];
        entry(arg);
        let tag = core::ptr::read_volatile(in_flight_pair());
        if tag != 0 {
            unhandled_thread_exception();
        }
        sched_exit();
    }
}

/// Ends the program because a thread's delegate let an exception escape: .NET ends the process then,
/// whatever its other threads are doing (.NET documentation, "Exceptions in Managed Threads": "In
/// most cases, this means that the unhandled exception causes the application to terminate."), and
/// so does this, through the finisher with exit status 134,
/// the code a program that ends with an exception in flight carries. No thread runs again, so none
/// observes the exception.
fn unhandled_thread_exception() -> ! {
    const FINISHER: *mut u32 = 0x0010_0000 as *mut u32;
    unsafe { core::ptr::write_volatile(FINISHER, (134 << 16) | 0x3333) };
    loop {}
}

/// First-use scheduler init: the CALLER becomes thread 0 on the boot stack. QEMU zeroes RAM, so
/// `count == 0` marks "never used"; a real-silicon boot path zeroes SCHED explicitly before managed
/// code. Idempotent -- a later call with threads live is a no-op. Every seam that can spawn OR park
/// calls this first, so a single-threaded program's very first park finds a coherent scheduler.
// Keep one copy of the scheduler setup even when Main joins before the first Start.
#[inline(never)]
unsafe fn sched_ensure_init() {
    let s = &mut *SCHED;
    if s.count == 0 {
        s.count = 1;
        s.current = 0;
        s.runnable = 1;
        s.done = 0;
        s.asleep_forever = 0;
        for i in 0..PLACES {
            s.parks[i] = ParkReason::NotParked;
        }
        s.roots = Some(visit_in_flight_roots);
    }
}

/// Trace the payload of each suspended thread's pending exception. A catch clears
/// only the tag, so discard any leftover payload when the tag is zero.
unsafe fn visit_in_flight_roots(s: &mut Scheduler, visit: RootVisitor, live: &mut u32) {
    let count = (s.count as usize).clamp(1, PLACES);
    for i in 0..count {
        if i != s.current as usize && s.done & (1u32 << i) == 0 {
            let [tag, payload] = &mut s.in_flight[i];
            if *tag == 0 {
                *payload = 0;
            } else {
                visit_root(payload, IN_FLIGHT_ROOT_KIND, visit, live);
            }
        }
    }
}

/// This helper for `Thread.Start` runs the managed `entry(argument)` on
/// a new worker. It returns a positive id from [`next_thread_id`] or -1 if
/// [`sched_free_place`] finds no free worker. Main and the finalizer
/// each have their own place outside the three worker places.
#[inline(never)]
#[export_name = concat!($prefix, "lamella_thread_start_impl")]
pub extern "C" fn lamella_thread_start(entry: u32, argument: u32, _is_background: i32) -> i32 {
    unsafe {
        sched_ensure_init();
        let s = &mut *SCHED;
        let Some(place) = sched_free_place(s) else {
            return -1;
        };
        s.entries[place] = entry;
        s.entry_args[place] = argument;
        sched_spawn(place, thread_entry_trampoline) as i32
    }
}

/// Thread.CurrentThread (ECMA-335 IV.5.3). Main has a static root. Start
/// supplies a worker's entry argument. The finalizer's argument is empty
/// until the library supplies its Thread, then traced even while it waits.
#[export_name = concat!($prefix, "lamella_thread_current")]
pub extern "C" fn lamella_thread_current(main: u32, created: u32) -> u32 {
    lamella_thread_current_with_reset(main, created, 0)
}

/// The finalizer has no Start delegate. Its entry holds the library's
/// settings reset, with the Thread in the matching traced argument.
#[export_name = concat!($prefix, "lamella_thread_current_with_reset")]
pub extern "C" fn lamella_thread_current_with_reset(main: u32, created: u32, reset: u32) -> u32 {
    unsafe {
        let s = &mut *SCHED;
        if s.current == 0 {
            return main;
        }
        // SAFETY: current starts at zero. A switch selects a runnable
        // place below count, which never exceeds PLACES. This call cannot
        // yield or collect while the slot is borrowed.
        let owner = s.entry_args.get_unchecked_mut(s.current as usize);
        if *owner == 0 {
            *owner = created;
            if s.current as usize == MAX_THREADS && created != 0 {
                *s.entries.get_unchecked_mut(MAX_THREADS) = reset;
                if reset != 0 {
                    // Ask the library to apply the initial settings too.
                    return 0;
                }
            }
        }
        *owner
    }
}

/// `Thread.Yield` gives the next runnable thread a turn. A finalizer
/// can take that turn even before the program starts its first worker.
#[export_name = concat!($prefix, "lamella_thread_yield_impl")]
extern "C" fn lamella_thread_yield_impl() {
    unsafe {
        if (*SCHED).count > 1 {
            sched_yield();
        }
    }
}

/// Keep the caller runnable. Let another thread run, or wait for a
/// timer or a socket when all the other threads are parked.
unsafe fn join_turn() {
    let s = &mut *SCHED;
    let cur = s.current as usize;
    if sched_next_runnable(s, cur) != cur {
        sched_yield();
    } else {
        sched_idle(s);
    }
}

/// Explicit Join waits for its thread even when it runs in the background
/// (ECMA-335 6th ed IV.5.3, System.Threading.Thread.Join). An unknown ID,
/// a finished worker or a different ID in the slot ends the wait.
/// Main and a runtime thread are live even before the first worker starts.
#[inline(never)]
#[export_name = concat!($prefix, "lamella_thread_join_impl")]
extern "C" fn lamella_thread_join_impl(id: i32) {
    unsafe {
        sched_ensure_init();
        while !thread_finished(id) {
            join_turn();
        }
    }
}

/// Runs the other threads until `over(id)` or until the time has passed, and answers whether the time
/// was first. Keep the caller runnable so a worker can hand control straight back on exit.
unsafe fn expires_first(over: unsafe fn(i32) -> bool, id: i32, milliseconds: u32) -> bool {
    // Main can wait before the first Start has created the runnable set.
    sched_ensure_init();
    let interval = u64::from(milliseconds) * clock::TICKS_PER_MS;
    let start = clock::ticks();
    while !over(id) {
        if clock::ticks().wrapping_sub(start) >= interval {
            return true;
        }
        sched_yield();
    }
    false
}

/// The managed overloads validate the interval before calling this function.
/// Zero polls the thread once. An infinite wait uses the same path as Join().
#[export_name = concat!($prefix, "lamella_thread_join_timeout_impl")]
extern "C" fn lamella_thread_join_timeout_impl(id: i32, milliseconds: i32) {
    unsafe {
        let expired = if milliseconds < 0 {
            lamella_thread_join_impl(id);
            false
        } else if thread_finished(id) {
            false
        } else {
            milliseconds == 0 || expires_first(thread_finished, id, milliseconds as u32)
        };
        record_expired(expired);
    }
}

/// Keeps how the caller's last wait with a time ended, for [`lamella_thread_join_timed_out`].
unsafe fn record_expired(expired: bool) {
    let s = &mut *SCHED;
    let mask = 1 << s.current;
    if expired {
        s.join_timeouts |= mask;
    } else {
        s.join_timeouts &= !mask;
    }
}

/// Whether the calling thread's last wait with a time ran out. `Thread.Join`, `Monitor.Wait` and
/// `Monitor.TryEnter` return the opposite.
#[export_name = concat!($prefix, "lamella_thread_join_timed_out")]
extern "C" fn lamella_thread_join_timed_out() -> i32 {
    let s = unsafe { &*SCHED };
    i32::from(s.join_timeouts & (1 << s.current) != 0)
}

/// C# `Thread.IsAlive`'s and `Thread.ThreadState`'s backing seam: has thread `id` finished? It answers from
/// [`thread_finished`], the question [`lamella_thread_join_impl`] loops on. It neither parks nor allocates, so it needs no
/// anchor shim and carries no `_impl`.
#[export_name = concat!($prefix, "lamella_thread_finished")]
pub extern "C" fn lamella_thread_finished(id: i32) -> i32 {
    i32::from(unsafe { thread_finished(id) })
}

/// Thread.Sleep(0) yields once. A finite wait gives other runnable threads
/// turns until the same clock that Stopwatch reads has measured the delay.
#[export_name = concat!($prefix, "lamella_thread_sleep_impl")]
extern "C" fn lamella_thread_sleep_impl(milliseconds: i32) {
    if milliseconds < 0 {
        unsafe {
            sched_ensure_init();
            sched_park_forever()
        }
    }
    let interval = milliseconds as u64 * clock::TICKS_PER_MS;
    let start = clock::ticks();
    loop {
        lamella_thread_yield_impl();
        if clock::ticks().wrapping_sub(start) >= interval {
            return;
        }
    }
}


/// One per-object lock: the interp `LockState`'s fixed-RAM twin.
#[repr(C)]
struct LockEntry {
    /// The locked object's address (the managed reference, marshalled RefToInt); 0 = a free slot.
    /// Keying on the ADDRESS makes every locked object part of the GC pin/relocate contract, the
    /// same family as `SCHED.entry_args`.
    obj: u32,
    /// The owning thread id; meaningful only while `recursion != 0`.
    owner: u32,
    /// The owner's Enter depth (a recursive `lock` re-enters); 0 = unowned, free to take -- the
    /// entry then lives only for its `wait_set`.
    recursion: u32,
    /// Threads blocked in Enter (bit = thread id), each woken by a release's hand-off.
    waiters: u32,
    /// Threads parked in `Monitor.Wait` (bit = thread id), each moved to `waiters` by a Pulse.
    wait_set: u32,
}

/// The lock table plus the per-thread depth a hand-off restores: 1 for an Enter contender, the
/// saved Enter depth for a `Monitor.Wait` re-acquire (the interp `LockWaiter.depth`'s twin).
#[repr(C)]
struct LockTable {
    entries: [LockEntry; MAX_LOCKS],
    grant_depth: [u32; PLACES],
}

/// The lock table follows the scheduler counter in fixed RAM. It must
/// end before the reactor cells even with a private grant depth.
const LOCKS: *mut LockTable = (SCHED_BASE + 0x810) as *mut LockTable;
const _: () = assert!(core::mem::size_of::<LockTable>() <= 0x3f0);

/// More than [`MAX_LOCKS`] DISTINCT objects locked/awaited at once: the fixed table cannot grow,
/// and proceeding without a slot would drop mutual exclusion. Writes the virt test-finisher FAIL
/// with exit code 3 -- the trap-code map at [`sched_deadlock_trap`] (the ARM twin prints
/// `LOCKFULL`; this target has no console in the e2e harnesses).
fn monitor_table_full_trap() -> ! {
    const FINISHER: *mut u32 = 0x0010_0000 as *mut u32;
    unsafe { core::ptr::write_volatile(FINISHER, 0x0003_3333) };
    loop {}
}

/// A `Monitor.Wait`, `Pulse` or `PulseAll` seam reached by a thread that does not own the lock. A
/// native seam cannot raise a managed exception, so this fails LOUD (finisher FAIL with exit code 4
/// -- the trap-code map at [`sched_deadlock_trap`]; the ARM twin prints `MONITOR`). It is a
/// backstop: the compiled `ExitLock`, `WaitLock`, `PulseLock` and `PulseAllLock` ask
/// [`lamella_monitor_is_entered`] first and raise `SynchronizationLockException` themselves, as the
/// library text requires, so through `Monitor` only the owner reaches [`lamella_monitor_exit`],
/// `lamella_monitor_wait`, [`lamella_monitor_pulse`] and [`lamella_monitor_pulse_all`].
fn monitor_not_owner_trap() -> ! {
    const FINISHER: *mut u32 = 0x0010_0000 as *mut u32;
    unsafe { core::ptr::write_volatile(FINISHER, 0x0004_3333) };
    loop {}
}

/// `Monitor.Enter(null)`/`TryEnter(null)`: the interp traps LOUD (`Trap::TypeMismatch` on a
/// non-Object), but this table's key 0 doubles as the free-slot sentinel, so accepting it risks a
/// held/awaited null lock being clobbered by a later new-slot scan. Finisher FAIL exit 5 (the
/// trap-code map at [`sched_deadlock_trap`]; the ARM twin prints `NULLLOCK`).
fn monitor_null_trap() -> ! {
    const FINISHER: *mut u32 = 0x0010_0000 as *mut u32;
    unsafe { core::ptr::write_volatile(FINISHER, 0x0005_3333) };
    loop {}
}

/// The interp's `lock_try`: take a free slot or an unowned entry, or bump the owner's recursion;
/// `false` on contention (NO enqueue). Fails loud when a NEW entry is needed and the table is full
/// -- also for `TryEnter`, where returning 0 would misreport a capacity failure as contention.
unsafe fn lock_try_acquire(obj: u32, me: u32) -> bool {
    let t = &mut *LOCKS;
    for e in t.entries.iter_mut() {
        if e.obj == obj {
            if e.recursion == 0 {
                e.owner = me;
                e.recursion = 1;
                return true;
            }
            if e.owner == me {
                e.recursion += 1;
                return true;
            }
            return false;
        }
    }
    for e in t.entries.iter_mut() {
        if e.obj == 0 {
            *e = LockEntry {
                obj,
                owner: me,
                recursion: 1,
                waiters: 0,
                wait_set: 0,
            };
            return true;
        }
    }
    monitor_table_full_trap()
}

/// The outermost release (the interp `lock_release`'s tail): hand the lock to the lowest-id
/// Enter-waiter -- owner + its grant depth restored BEFORE it can run -- and WAKE it (the hand-off
/// wake); else leave the lock unowned, freeing the slot only when no `Monitor.Wait`-er keeps the
/// entry alive.
unsafe fn lock_release_outermost(t: &mut LockTable, i: usize) {
    let waiters = t.entries[i].waiters;
    if waiters != 0 {
        let w = waiters.trailing_zeros() as usize;
        t.entries[i].waiters &= !(1u32 << w);
        t.entries[i].owner = w as u32;
        t.entries[i].recursion = t.grant_depth[w];
        sched_wake(w);
    } else {
        t.entries[i].recursion = 0;
        if t.entries[i].wait_set == 0 {
            t.entries[i].obj = 0;
        }
    }
}

/// Whether `me` holds the lock on `obj` right now -- what a woken contender re-checks (it may only
/// run after further hand-offs), the Wait/Pulse ownership precondition, and `Monitor.IsEntered`'s
/// answer.
unsafe fn lock_owned_by(obj: u32, me: u32) -> bool {
    (*LOCKS)
        .entries
        .iter()
        .any(|e| e.obj == obj && e.recursion != 0 && e.owner == me)
}

/// C# `Monitor.Enter(obj)`: acquire the object's lock for the running thread, BLOCKING on
/// contention. The uncontended/recursive path is one table scan; a contender enrolls in the
/// entry's `waiters` and blocks until the release hand-off wakes it already owning the lock.
#[export_name = concat!($prefix, "lamella_monitor_enter_impl")]
extern "C" fn lamella_monitor_enter_impl(obj: u32) {
    if obj == 0 {
        monitor_null_trap();
    }
    unsafe {
        sched_ensure_init();
        let me = (*SCHED).current;
        loop {
            if lock_try_acquire(obj, me) {
                return;
            }
            {
                let t = &mut *LOCKS;
                t.grant_depth[me as usize] = 1;
                if let Some(e) = t.entries.iter_mut().find(|e| e.obj == obj) {
                    e.waiters |= 1u32 << me;
                }
            }
            sched_block_for_handoff();
            if lock_owned_by(obj, me) {
                return;
            }
        }
    }
}

/// C# `Monitor.Exit(obj)`: release one level; the outermost release hands the lock to the
/// lowest-id waiter and wakes it. A non-owner (or never-entered) Exit releases nothing and returns;
/// `Monitor.Exit` never brings one here, since its compiled body raises
/// `SynchronizationLockException` for anyone but the owner, as the library text requires.
#[export_name = concat!($prefix, "lamella_monitor_exit")]
pub extern "C" fn lamella_monitor_exit(obj: u32) {
    unsafe {
        sched_ensure_init();
        let me = (*SCHED).current;
        let t = &mut *LOCKS;
        let Some(i) = t.entries.iter().position(|e| e.obj == obj) else {
            return;
        };
        if t.entries[i].recursion == 0 || t.entries[i].owner != me {
            return;
        }
        t.entries[i].recursion -= 1;
        if t.entries[i].recursion == 0 {
            lock_release_outermost(t, i);
        }
    }
}

/// C# `Monitor.TryEnter(obj)`: the non-blocking arm -- 1 if the lock is now held by this thread
/// (free, unowned, or recursive), 0 on contention with NO enqueue (the interp's `lock_try`).
#[export_name = concat!($prefix, "lamella_monitor_try_enter")]
pub extern "C" fn lamella_monitor_try_enter(obj: u32) -> i32 {
    if obj == 0 {
        monitor_null_trap();
    }
    unsafe {
        sched_ensure_init();
        let me = (*SCHED).current;
        i32::from(lock_try_acquire(obj, me))
    }
}

/// C# `Monitor.IsEntered(obj)`: 1 while the running thread holds the object's lock, at any
/// recursion depth, and 0 otherwise -- for a lock another thread holds, one released at its
/// outermost level, and one never entered. It reads the table and changes nothing. The managed
/// wrapper refuses a null `obj` before this runs; a 0 here would match no held entry, since only a
/// free slot has the key 0 and a free slot's depth is 0.
#[export_name = concat!($prefix, "lamella_monitor_is_entered")]
pub extern "C" fn lamella_monitor_is_entered(obj: u32) -> i32 {
    unsafe {
        sched_ensure_init();
        let me = (*SCHED).current;
        i32::from(lock_owned_by(obj, me))
    }
}

/// C# `Monitor.Wait(obj)`: park in the object's condition wait-set at the CURRENT recursion depth
/// and FULLY release the lock (hand-off if contended; the entry survives -- its wait-set is
/// nonempty), then block until a Pulse moves us to the acquire set AND a later release hands the
/// lock back at the saved depth. Ownership is the precondition: the compiled `Monitor.WaitLock`
/// raises `SynchronizationLockException` for anyone else before calling here, and this seam fails
/// loud ([`monitor_not_owner_trap`]) if a caller that skipped that check arrives anyway.
#[export_name = concat!($prefix, "lamella_monitor_wait_impl")]
extern "C" fn lamella_monitor_wait_impl(obj: u32) {
    unsafe {
        sched_ensure_init();
        let me = (*SCHED).current;
        enter_wait_set(obj, me);
        loop {
            sched_block_for_handoff();
            if lock_owned_by(obj, me) {
                return;
            }
        }
    }
}

/// Puts thread `me`, which owns the lock on `obj`, into the wait set at its recursion depth, and
/// releases the lock.
unsafe fn enter_wait_set(obj: u32, me: u32) {
    let t = &mut *LOCKS;
    let Some(i) = t.entries.iter().position(|e| e.obj == obj) else {
        monitor_not_owner_trap();
    };
    if t.entries[i].recursion == 0 || t.entries[i].owner != me {
        monitor_not_owner_trap();
    }
    t.grant_depth[me as usize] = t.entries[i].recursion;
    t.entries[i].wait_set |= 1u32 << me;
    lock_release_outermost(t, i);
}

/// Whether the running thread owns the lock on the object at address `obj`.
unsafe fn holds_lock(obj: i32) -> bool {
    lock_owned_by(obj as u32, (*SCHED).current)
}

/// C# `Monitor.Wait(obj, milliseconds)`: [`lamella_monitor_wait_impl`] with a limit to the wait for
/// a pulse. A thread whose time runs out leaves the wait set and queues for the lock as a pulsed one
/// does, so it comes back holding the lock at its old depth either way, however long the lock takes
/// (ECMA-335 6th ed IV.5.3, System.Threading.Monitor.Wait). [`lamella_thread_join_timed_out`] then
/// tells the two apart.
#[export_name = concat!($prefix, "lamella_monitor_wait_timeout_impl")]
extern "C" fn lamella_monitor_wait_timeout_impl(obj: u32, milliseconds: i32) {
    unsafe {
        sched_ensure_init();
        let me = (*SCHED).current;
        let bit = 1u32 << me;
        enter_wait_set(obj, me);
        let mut expired = milliseconds == 0 || expires_first(holds_lock, obj as i32, milliseconds as u32);
        if expired {
            let t = &mut *LOCKS;
            if let Some(e) = t.entries.iter_mut().find(|e| e.obj == obj) {
                expired = e.wait_set & bit != 0;
                e.wait_set &= !bit;
                if e.recursion == 0 {
                    e.owner = me;
                    e.recursion = t.grant_depth[me as usize];
                } else {
                    e.waiters |= bit;
                }
            }
        }
        record_expired(expired);
        while !lock_owned_by(obj, me) {
            sched_block_for_handoff();
        }
    }
}

/// C# `Monitor.TryEnter(obj, milliseconds)` for a lock that another thread owns: queues for it as
/// [`lamella_monitor_enter_impl`] does, and leaves the queue when the time runs out.
/// [`lamella_thread_join_timed_out`] then says whether it did.
#[export_name = concat!($prefix, "lamella_monitor_try_enter_timeout_impl")]
extern "C" fn lamella_monitor_try_enter_timeout_impl(obj: u32, milliseconds: i32) {
    unsafe {
        sched_ensure_init();
        let me = (*SCHED).current;
        let mut expired = false;
        if !lock_try_acquire(obj, me) {
            let t = &mut *LOCKS;
            t.grant_depth[me as usize] = 1;
            if let Some(i) = t.entries.iter().position(|e| e.obj == obj) {
                t.entries[i].waiters |= 1u32 << me;
                expired = expires_first(holds_lock, obj as i32, milliseconds as u32);
                if expired {
                    (*LOCKS).entries[i].waiters &= !(1u32 << me);
                }
            }
        }
        record_expired(expired);
    }
}

/// C# `Monitor.Pulse(obj)`: move ONE `Monitor.Wait`-er (lowest id) into the acquire set; it is
/// handed the lock -- and woken -- by a later release, not now. Owner-only: the compiled
/// `Monitor.PulseLock` raises `SynchronizationLockException` for anyone else first.
#[export_name = concat!($prefix, "lamella_monitor_pulse")]
pub extern "C" fn lamella_monitor_pulse(obj: u32) {
    unsafe {
        sched_ensure_init();
        monitor_pulse_impl(obj, true);
    }
}

/// C# `Monitor.PulseAll(obj)`: move EVERY `Monitor.Wait`-er into the acquire set; each is handed
/// the lock by successive releases. Owner-only: the compiled `Monitor.PulseAllLock` raises
/// `SynchronizationLockException` for anyone else first.
#[export_name = concat!($prefix, "lamella_monitor_pulse_all")]
pub extern "C" fn lamella_monitor_pulse_all(obj: u32) {
    unsafe {
        sched_ensure_init();
        monitor_pulse_impl(obj, false);
    }
}

/// The shared Pulse/PulseAll body (the interp's `lock_pulse`): ownership-checked, then move the
/// lowest-id / every wait-set thread into `waiters`. Their saved grant depths ride
/// `LockTable::grant_depth` untouched.
unsafe fn monitor_pulse_impl(obj: u32, one: bool) {
    let me = (*SCHED).current;
    let t = &mut *LOCKS;
    let Some(i) = t.entries.iter().position(|e| e.obj == obj) else {
        monitor_not_owner_trap();
    };
    if t.entries[i].recursion == 0 || t.entries[i].owner != me {
        monitor_not_owner_trap();
    }
    let ws = t.entries[i].wait_set;
    if one {
        if ws != 0 {
            let w = ws.trailing_zeros();
            t.entries[i].wait_set &= !(1u32 << w);
            t.entries[i].waiters |= 1u32 << w;
        }
    } else {
        t.entries[i].wait_set = 0;
        t.entries[i].waiters |= ws;
    }
}
    };
}


extern "C" {
    /// The bus table of the board the build names, as the AOT link lays it: a STRONG
    /// `lamella_board_buses` over the table's words when the build names a board with one, or else
    /// the WEAK one-word default below, whose first word is not the table's `LBUS` header -- no
    /// table, so every bus is absent. `Lamella.Hardware.BoardBuses` reads it through the two entries
    /// after it, as on ARM.
    #[link_name = "lamella_board_buses"]
    static BOARD_BUSES: u32;
}

core::arch::global_asm!(
    ".weak lamella_board_buses",
    ".align 2",
    ".type lamella_board_buses, @object",
    "lamella_board_buses:",
    ".word 0",
    ".size lamella_board_buses, 4",
);

/// Word `index` of the linked bus table, for `lamella-board-buses`' lookups. Unbounded by design: the
/// link checks the table it lays (`lamella_board_buses::check`), and the lookups read only what its
/// header and rows declare -- the default's one word included, since a first word other than `LBUS`
/// ends every lookup there.
fn board_buses_word_at(index: usize) -> Option<u32> {
    Some(unsafe { core::ptr::addr_of!(BOARD_BUSES).add(index).read() })
}

/// `Lamella.Hardware.BoardBuses.Length(kind, bus)` on a linked image: -1 when the image carries no
/// table, 0 for a bus the table lacks or a negative argument, and that bus's descriptor word count
/// otherwise -- the answers the interpreter gives from a baked image's table.
#[no_mangle]
extern "C" fn lamella_board_buses_length(kind: i32, bus: i32) -> i32 {
    lamella_board_buses::length(board_buses_word_at, kind, bus)
}

/// `Lamella.Hardware.BoardBuses.Word(kind, bus, index)` on a linked image: word `index` of that bus's
/// descriptor, and 0 outside it.
#[no_mangle]
extern "C" fn lamella_board_buses_word(kind: i32, bus: i32, index: i32) -> u32 {
    lamella_board_buses::word(board_buses_word_at, kind, bus, index)
}

core::arch::global_asm!(
    ".weak __lamella_stackmaps_start",
    ".weak __lamella_stackmaps_end",
    ".align 2",
    ".type __lamella_stackmaps_start, @object",
    "__lamella_stackmaps_start:",
    ".word 0",
    ".size __lamella_stackmaps_start, 4",
    "__lamella_stackmaps_end:",
);

extern "C" {
    /// The pointer table's count word (see the weak fallback above).
    static __lamella_stackmaps_start: u32;
}

/// One `.lamella_stackmaps` record header -- the backend's shared `encode_stackmap_record`
/// layout, little-endian: `[func_addr u32][code_size u32][mode u16][frame_words u16]`
/// `[ret_ra_word u16][root_count u16]`, then `root_count` u16 root entries (bits 13:0 = word
/// offset from the stopped SP -- or from the region base for a mode-2 record -- bits 15:14 =
/// kind). The field the ARM walker calls `ret_lr_word` holds the saved-`ra` slot here; the wire
/// format is identical.
#[repr(C)]
struct StackMapRecord {
    func_addr: u32,
    code_size: u32,
    mode: u16,
    frame_words: u16,
    ret_ra_word: u16,
    root_count: u16,
}

/// Record modes (mirrors `lamella_aot`'s shared `stackmaps` constants).
const STACKMAP_MODE_METHOD_SLOTS: u16 = 1;
const STACKMAP_MODE_STATICS: u16 = 2;

macro_rules! scheduler_roots {
    ($prefix:literal) => {
/// The gathered table as (first record pointer word, record count).
unsafe fn stackmap_table() -> (*const u32, usize) {
    let table = core::ptr::addr_of!(__lamella_stackmaps_start);
    (table.add(1), core::ptr::read(table) as usize)
}

/// The METHOD_SLOTS record covering `pc`, or None -- a PC no record covers is a Rust trampoline /
/// boot stub / thread entry, which is exactly where a walk terminates. (No Thumb-bit masking
/// here: a RISC-V code address has no mode bit.)
unsafe fn stackmap_record_for(pc: u32) -> Option<*const StackMapRecord> {
    let (records, count) = stackmap_table();
    for i in 0..count {
        let record = core::ptr::read(records.add(i)) as *const StackMapRecord;
        if (*record).mode != STACKMAP_MODE_METHOD_SLOTS {
            continue;
        }
        let start = (*record).func_addr;
        if pc >= start && pc < start.wrapping_add((*record).code_size) {
            return Some(record);
        }
    }
    None
}

/// The collector's per-root callback: `(slot address, kind)` with kind = 0 ObjectRef / 1
/// ManagedPtr / 2 Pinned / 3 tagged (the record encoding's two kind bits). Null = count-only.
type RootVisitor = Option<extern "C" fn(*mut u32, u32)>;

/// Enumerate one root slot: report it, and count it live when its current content is nonzero (a
/// zero-initialized never-written slot enumerates without counting -- mirroring what a collector
/// would actually trace).
unsafe fn visit_root(slot: *mut u32, kind: u32, visit: RootVisitor, live: &mut u32) {
    if let Some(f) = visit {
        f(slot, kind);
    }
    if core::ptr::read_volatile(slot) != 0 {
        *live += 1;
    }
}

/// Walks ONE thread's managed frames from its anchor: enumerate the covering record's root slots
/// against the frame SP, then hop -- `next_pc = *(sp + ret_ra_word*4)`, `next_sp = sp +
/// frame_words*4` -- until a PC no record covers ends the walk. Every mode-1 record's
/// `frame_words >= 1` (a safepoint-bearing function always saves `ra` in a nonempty frame), so SP
/// strictly increases and the walk terminates by construction.
unsafe fn walk_thread_stack(mut sp: u32, mut pc: u32, visit: RootVisitor, live: &mut u32) {
    while let Some(record) = stackmap_record_for(pc) {
        let roots =
            (record as *const u8).add(core::mem::size_of::<StackMapRecord>()) as *const u16;
        for i in 0..(*record).root_count as usize {
            let entry = core::ptr::read(roots.add(i));
            let slot = sp + u32::from(entry & 0x3FFF) * 4;
            visit_root(slot as *mut u32, u32::from(entry >> 14), visit, live);
        }
        pc = core::ptr::read((sp + u32::from((*record).ret_ra_word) * 4) as *const u32);
        sp += u32::from((*record).frame_words) * 4;
    }
}

/// Walk every live thread's managed stack from its anchor, including the caller's.
/// Then visit the thread entry arguments, suspended exceptions, lock keys and static
/// roots. A moving collector updates the locks because each key is an object address.
/// Return the number of nonzero root slots.
#[export_name = concat!($prefix, "lamella_gc_walk_roots_impl")]
extern "C" fn lamella_gc_walk_roots_impl(visit: RootVisitor) -> u32 {
    unsafe {
        let mut live = 0u32;
        let s = &mut *SCHED;
        let thread_count = (s.count as usize).clamp(1, PLACES);
        for i in 0..thread_count {
            if s.done & (1u32 << i) != 0 || s.anchor_pc[i] == 0 {
                continue;
            }
            walk_thread_stack(s.anchor_sp[i], s.anchor_pc[i], visit, &mut live);
        }
        for i in 1..thread_count {
            if s.done & (1u32 << i) == 0 {
                visit_root(core::ptr::addr_of_mut!(s.entry_args[i]), 0, visit, &mut live);
            }
        }
        if let Some(visit_scheduler_roots) = s.roots {
            visit_scheduler_roots(s, visit, &mut live);
        }
        let table = &mut *LOCKS;
        for entry in table.entries.iter_mut() {
            if entry.obj != 0 {
                visit_root(core::ptr::addr_of_mut!(entry.obj), 0, visit, &mut live);
            }
        }
        let (records, count) = stackmap_table();
        for i in 0..count {
            let record = core::ptr::read(records.add(i)) as *const StackMapRecord;
            if (*record).mode != STACKMAP_MODE_STATICS {
                continue;
            }
            let base = (*record).func_addr;
            let roots =
                (record as *const u8).add(core::mem::size_of::<StackMapRecord>()) as *const u16;
            for r in 0..(*record).root_count as usize {
                let entry = core::ptr::read(roots.add(r));
                let slot = base + u32::from(entry & 0x3FFF) * 4;
                // Only the program's statics record lists word one. It holds the
                // running thread's payload while the tag in word zero is set.
                if entry == (1 | ((IN_FLIGHT_ROOT_KIND as u16) << 14))
                    && core::ptr::read_volatile(base as *const u32) == 0
                {
                    core::ptr::write_volatile(slot as *mut u32, 0);
                    continue;
                }
                visit_root(slot as *mut u32, u32::from(entry >> 14), visit, &mut live);
            }
        }
        live
    }
}

/// Count-only root walk (the e2e probe, and a cheap liveness sanity for the collector).
#[export_name = concat!($prefix, "lamella_gc_count_roots_impl")]
extern "C" fn lamella_gc_count_roots_impl() -> u32 {
    lamella_gc_walk_roots_impl(None)
}
    };
}

macro_rules! scheduler {
    ($places:expr, $prefix:literal) => {
        const PLACES: usize = $places;
        scheduler_state!();
        scheduler_queue!();
        scheduler_reactor!();
        scheduler_threads!($prefix);
        scheduler_roots!($prefix);
        macro_rules! anchor_seam_shim {
            ($name:literal) => {
                emit_anchor!($prefix, $name);
            };
        }
        scheduler_anchors!();
    };
}

scheduler!(MAX_THREADS, "");
#[cfg(target_arch = "riscv32")]
#[path = "../../runtime-support/src/gc_controls.rs"]
mod gc_controls;
#[cfg(target_arch = "riscv32")]
#[path = "../../runtime-support/src/finalizers.rs"]
mod finalizers;

/// THE DEVICE COLLECTOR'S WIRING, IN A MODULE OF ITS OWN SO AN IMAGE THAT DOES NOT COLLECT PAYS
/// NOTHING FOR IT: this archive builds with a codegen unit per module so that an entry point no
/// program references costs that program nothing, and wiring left in the crate root would share a unit
/// with symbols every image does reference.
///
/// The RV32 twin of the thumb crate's collector wiring, to the same contract: the same pin pre-pass,
/// the same root kinds, the same refusal rather than a partial collection, and the same lazy adoption
/// of the heap band, with its mark bitmap and forwarding index carved off the band's top. Two things
/// differ. The band is the one [`super::lamella_gc_seed_heap`] was handed, where the thumb crate reads
/// two words its reset stub seeded. And the heap has one segment.
///
/// A payload is word-aligned, as the heap reserves every block: RV32IM loads and stores nothing wider
/// than a word, so a 64-bit field is two word accesses.
mod collector {
    use super::lamella_gc_walk_roots_impl;

    /// The root kind a stack-map entry carries in its top two bits: an object reference the collector
    /// traces and relocates. See [`lamella_gc_walk_roots_impl`].
    const ROOT_KIND_OBJECT: u32 = 0;
    /// A managed interior pointer: it addresses the inside of an object, so it is relocated by the same
    /// delta as the object containing it.
    const ROOT_KIND_MANAGED_PTR: u32 = 1;
    /// A PINNED slot -- a `fixed` statement's holder, which holds an object or an address inside one.
    /// The object must survive AND must not move, so the slot is reported as a root as well as being
    /// listed as a pin: a pinned root left out of the root set would let the collection reclaim the
    /// very object the pin exists to hold still.
    const ROOT_KIND_PINNED: u32 = 2;
    /// A TAGGED word: a managed reference only when its low two bits are clear and it is non-null. A
    /// fixnum or singleton sets a low bit and must be left exactly as it is.
    const ROOT_KIND_TAGGED: u32 = 3;

    /// The most PINNED objects one collection can carry.
    ///
    /// A pin list cannot grow -- there is no allocator on this path -- so it is a fixed array, and
    /// overflow is not something to absorb quietly. **A pin the collector does not know about is an
    /// object it may MOVE**, which leaves a parked native callee holding an address that now names
    /// something else: a silent wrong answer, not a crash. So an overflow REFUSES the collection
    /// instead, and a request that still cannot fit returns an allocation failure.
    const MAX_PINS: usize = 32;

    /// The mark bitmap the device collection works in: the TOP of the image's own heap band, carved
    /// off before the heap is handed over, so its cost scales with the heap -- one bit per 4-byte word,
    /// about 3% of the band.
    static mut MARK_BASE: *mut u32 = core::ptr::null_mut();
    /// How many `u32` words [`MARK_BASE`] addresses. Zero until the heap is adopted.
    static mut MARK_WORDS: usize = 0;

    /// The heap band's FORWARDING INDEX, carved off the top of the band below its mark bitmap: what
    /// lets a collection find where each survivor lands by replaying one 256-byte chunk of the heap
    /// rather than the heap from its base, once per reference it rewrites. Two words per 256 bytes,
    /// about 3% of the band, as the bitmap is.
    static mut INDEX_BASE: *mut u32 = core::ptr::null_mut();
    /// How many `u32` words [`INDEX_BASE`] addresses. Zero until the heap is adopted.
    static mut INDEX_WORDS: usize = 0;

    /// The pinned payload addresses gathered for the collection in progress; `PIN_COUNT` is how many of
    /// them are live, and `PIN_OVERFLOW` records that there were more than [`MAX_PINS`].
    static mut PINS: [u32; MAX_PINS] = [0u32; MAX_PINS];
    /// How many entries of [`PINS`] the current gather filled.
    static mut PIN_COUNT: usize = 0;
    /// Set when a pin did not fit, which REFUSES the collection -- see [`MAX_PINS`].
    static mut PIN_OVERFLOW: bool = false;

    /// The collector's per-slot visitor: the slot, and what kind of root it is.
    type RootVisitor<'a> = &'a mut dyn FnMut(&mut lamella_gc::Ref, lamella_gc::RootKind);

    /// The visitor the collector handed us, parked so the C-ABI walker can reach it.
    ///
    /// [`lamella_gc_walk_roots_impl`] takes an `extern "C" fn`, which cannot close over anything, while
    /// the collector supplies a [`RootVisitor`]. This is the one place the two meet, and it is
    /// sound because the walk is driven synchronously from the allocator's masked call: the pointer is
    /// set, the walk runs to completion, and it is cleared before anything else can observe it.
    static mut ACTIVE_VISITOR: *mut core::ffi::c_void = core::ptr::null_mut();

    /// Gathers the PINNED roots, as a read-only pre-pass.
    ///
    /// The compaction has to know which objects may not move before it places the first survivor, so
    /// this runs before the collection rather than during it.
    extern "C" fn gather_pin(slot: *mut u32, kind: u32) {
        if kind != ROOT_KIND_PINNED {
            return;
        }
        let value = unsafe { core::ptr::read_volatile(slot) };
        if value == 0 {
            return;
        }
        unsafe {
            let count = PIN_COUNT;
            if count < MAX_PINS {
                PINS[count] = value;
                PIN_COUNT = count + 1;
            } else {
                PIN_OVERFLOW = true;
            }
        }
    }

    /// Reports ONE root slot to the parked visitor and writes back whatever the collector left there.
    ///
    /// **A TAGGED slot is reported only when it actually holds a reference** -- low two bits clear and
    /// non-null. A fixnum or singleton sets a low bit, and handing one to the collector would have it
    /// treated as an address.
    extern "C" fn report_root(slot: *mut u32, kind: u32) {
        let value = unsafe { core::ptr::read_volatile(slot) };
        let root_kind = match kind {
            ROOT_KIND_TAGGED if value == 0 || value & 0b11 != 0 => return,
            ROOT_KIND_OBJECT | ROOT_KIND_TAGGED => lamella_gc::RootKind::Object,
            ROOT_KIND_MANAGED_PTR | ROOT_KIND_PINNED => lamella_gc::RootKind::Interior,
            _ => return,
        };
        let visitor = unsafe { ACTIVE_VISITOR };
        if visitor.is_null() {
            return;
        }
        let mut reference = lamella_gc::Ref(value);
        let visit = unsafe { &mut *(visitor as *mut RootVisitor<'_>) };
        visit(&mut reference, root_kind);
        if reference.0 != value {
            unsafe { core::ptr::write_volatile(slot, reference.0) };
        }
    }

    /// Runs ONE device collection: gather the pins, then drive the allocation-free mark-compact with the
    /// archive's own root walker. Answers whether it ran.
    ///
    /// **This is the hook `lamella-gc` calls when the heap is exhausted**, and the division of labour is
    /// why it lives here: this side owns the stack maps, so it is the only side that knows where the
    /// roots are, which of them are pinned, and where a mark bitmap can live.
    ///
    /// **It REFUSES rather than collecting partially.** A pin list that overflowed would let the
    /// compaction move an object a parked native callee still addresses; a bitmap short of the region
    /// would report everything past its end as unreachable. Both conditions return `false` and
    /// leave all objects in place. The allocator then reports failure if the request still cannot fit.
    pub(super) fn collect_device_heap(heap: &mut lamella_gc::DeviceHeap) -> bool {
        collect(heap, None, |visit| lamella_gc_walk_roots_impl(visit))
    }

    // Specialize the same root walk for each hook so only images with
    // finalizable objects need the code that traces their registry.
    #[inline(always)]
    pub(super) fn collect(
        heap: &mut lamella_gc::DeviceHeap,
        registry: Option<&mut lamella_gc::finalization::Finalizers<'_>>,
        walk: impl Fn(super::RootVisitor) -> u32,
    ) -> bool {
        unsafe {
            PIN_COUNT = 0;
            PIN_OVERFLOW = false;
        }
        walk(Some(gather_pin));
        if unsafe { PIN_OVERFLOW } {
            return false;
        }
        let (pins, marks, index) = unsafe {
            (
                &*core::ptr::addr_of!(PINS),
                carved(MARK_BASE, MARK_WORDS),
                carved(INDEX_BASE, INDEX_WORDS),
            )
        };
        if marks.is_empty() {
            return false;
        }
        let pin_count = unsafe { PIN_COUNT };
        let roots = |visit: &mut dyn FnMut(&mut lamella_gc::Ref, lamella_gc::RootKind)| {
            let mut parked: RootVisitor<'_> = visit;
            unsafe {
                ACTIVE_VISITOR = core::ptr::addr_of_mut!(parked) as *mut core::ffi::c_void;
            }
            walk(Some(report_root));
            unsafe {
                ACTIVE_VISITOR = core::ptr::null_mut();
            }
        };
        let scratch = lamella_gc::SegmentScratch { marks, index };
        match registry {
            None => heap.collect_no_alloc(roots, &pins[..pin_count], scratch),
            Some(pool) => heap.collect_with_registry(roots, &pins[..pin_count], scratch, pool),
        }
    }

    /// The `words` words at `base` that [`ensure_device_heap`] carved, or the empty slice for none.
    ///
    /// # Safety
    /// Inside the allocator's masked call, with `base` and `words` as the carving set them: a band of
    /// the heap's region that nothing else addresses, or zero words.
    unsafe fn carved(base: *mut u32, words: usize) -> &'static mut [u32] {
        if words == 0 {
            return &mut [];
        }
        unsafe { core::slice::from_raw_parts_mut(base, words) }
    }

    /// Whether the `DeviceHeap` has adopted the image's heap band yet.
    static mut HEAP_ADOPTED: bool = false;

    // Startup can reserve space only before the heap takes ownership.
    #[inline(never)]
    pub(super) unsafe fn heap_adopted() -> bool {
        unsafe { HEAP_ADOPTED }
    }

    /// Gives the region named by [`super::lamella_gc_seed_heap`] to `lamella-gc` and
    /// installs the collection hook. An image with finalizers does this at startup
    /// after reserving the stack and records. Other images do it on the first allocation.
    /// Since `DeviceHeap::from_raw` clears the entire region, a second call must
    /// leave the existing heap alone.
    ///
    /// Returns whether the seed supplies a usable heap.
    ///
    /// # Safety
    /// Interrupts must be masked. The seeded band must be owned by the GC for the
    /// program's lifetime and aliased by nothing else.
    pub(super) unsafe fn ensure_device_heap() -> bool {
        unsafe {
            if HEAP_ADOPTED {
                return true;
            }
            let base = core::ptr::read_volatile(&raw const super::HEAP_SEED_BASE);
            let end = core::ptr::read_volatile(&raw const super::HEAP_SEED_END);
            if end <= base {
                return false;
            }

            let total = (end - base) as usize;
            let mark_bytes = lamella_gc::mark_words_for(total) * 4;
            let index_bytes = lamella_gc::forwarding_index_words_for(total) * 4;
            let heap_len = total.saturating_sub(mark_bytes + index_bytes) & !3;
            if heap_len <= super::HEAP_MIN_BYTES {
                return false;
            }
            HEAP_ADOPTED = true;
            INDEX_BASE = base.wrapping_add(heap_len as u32) as *mut u32;
            INDEX_WORDS = index_bytes / 4;
            MARK_BASE = base.wrapping_add((heap_len + index_bytes) as u32) as *mut u32;
            MARK_WORDS = (total - heap_len - index_bytes) / 4;

            lamella_gc::lamella_gc_init_device_heap(base as *mut u8, heap_len);
            lamella_gc::set_device_collect_hook(collect_device_heap);
            true
        }
    }

    /// Installs the collection this archive runs when the managed heap is exhausted.
    ///
    /// An embedder with its own allocator can use this hook to reach the root walker.
    /// Images using [`ensure_device_heap`] install their own hook. An image with
    /// finalizers must keep the hook that traces its registry.
    #[no_mangle]
    pub extern "C" fn lamella_gc_install_collector() {
        lamella_gc::set_device_collect_hook(collect_device_heap);
    }
}


/// The base of the RAM the managed heap may use, as [`lamella_gc_seed_heap`] was given it. Zero until
/// then, which reads as "no heap".
static mut HEAP_SEED_BASE: u32 = 0;

/// One past the last byte the managed heap may use, as [`lamella_gc_seed_heap`] was given it. Zero
/// until then: a zero end is "no heap", not "unbounded".
static mut HEAP_SEED_END: u32 = 0;

/// The smallest heap, in bytes, that is worth handing to the collector: the reserved null word plus
/// one header plus one payload word. Below this the band cannot hold an object at all, so the first
/// allocation would fail anyway -- and saying so at adoption names the cause instead of the symptom.
const HEAP_MIN_BYTES: usize = 12;

/// Hands this archive the RAM its managed heap may use: `[base, end)`, with `base` on a word. The
/// image's startup calls it once, before the program's entry point runs.
///
/// **A call rather than a pair of words at a fixed address**, because where a board's free RAM lies
/// is that board's fact, and this archive is built once for every board on this instruction set. The
/// startup knows the image's memory plan; the archive keeps what it is told wherever the link lays
/// the archive's own state.
///
/// Supply the bounds before starting the program. An image with finalizers reserves
/// part of this region before entering managed code. After the heap takes ownership
/// of the region, changing the seed cannot resize it.
#[no_mangle]
pub extern "C" fn lamella_gc_seed_heap(base: u32, end: u32) {
    unsafe {
        core::ptr::write_volatile(&raw mut HEAP_SEED_BASE, base);
        core::ptr::write_volatile(&raw mut HEAP_SEED_END, end);
    }
}

/// The device GC-alloc entry the AOT emits `newobj`/`box`/array-alloc calls against:
/// `lamella_gc_alloc(payload_size [a0], &TypeDesc [a1]) -> payload* [a0]`. Serves the request from
/// the image's [`lamella_gc::DeviceHeap`], laid over the band [`lamella_gc_seed_heap`] named, writes
/// the object's header word and returns the payload pointer.
///
/// Both `lamella_gc_alloc` and the registration wrapper `lamella_gc_new` reach this body.
/// Each shim saves the caller's stack pointer and return address so that the collector
/// can find the thread's roots.
///
/// A request that does not fit runs a collection and retries. On exhaustion the entry records the
/// requested and available bytes in `__lamella_heap_failure` for the startup code and returns null
/// to the managed caller. The stress build (feature `gc-stress`) also runs a collection before every
/// request, the seams' requests included.
///
/// **Machine interrupts are masked for the whole call** (`mstatus.MIE`) and restored as they were, so
/// a bump or a collection cannot be interleaved with an interrupt handler that allocates.
/// `lamella-gc`'s own critical section masks interrupts on Arm only.
#[no_mangle]
extern "C" fn lamella_gc_alloc_impl(payload_size: u32, type_desc: *const u32) -> *mut u8 {
    with_interrupts_masked(|| {
        unsafe {
            if !collector::ensure_device_heap() {
                record_heap_failure(block_bytes(payload_size), 0);
                return core::ptr::null_mut();
            }
            // The stress build collects here, whether or not the request fits. A collection that
            // declines leaves every object where it was, so the request goes on either way.
            #[cfg(feature = "gc-stress")]
            lamella_gc::lamella_gc_device_collect_now();
            let payload = lamella_gc::lamella_gc_alloc_impl(
                payload_size,
                type_desc as *const lamella_gc::DeviceTypeDesc,
                0,
                0,
            );
            if payload.is_null() {
                record_heap_failure(block_bytes(payload_size), lamella_gc::lamella_gc_device_free_bytes());
            }
            payload
        }
    })
}

/// Runs `body` with machine interrupts masked (`mstatus.MIE` clear), then sets the bit again only if
/// it was set on entry.
#[inline(always)]
fn with_interrupts_masked<R>(body: impl FnOnce() -> R) -> R {
    let status: usize;
    unsafe { core::arch::asm!("csrrci {}, mstatus, 8", out(reg) status, options(nostack)) };
    let result = body();
    if status & 8 != 0 {
        unsafe { core::arch::asm!("csrsi mstatus, 8", options(nostack)) };
    }
    result
}

/// Diagnostic data for an uncaught allocation failure: the bytes asked for, the bytes free, and the
/// function that reports them. The startup reads it when the program's entry returns with an
/// out-of-memory exception still in flight. The function pointer keeps the console diagnostic
/// reachable in images that discard unused runtime code.
#[repr(C)]
struct HeapFailure {
    asked: u32,
    free: u32,
    report: Option<extern "C" fn(u32, u32) -> !>,
}

#[no_mangle]
static mut __lamella_heap_failure: HeapFailure = HeapFailure { asked: 0, free: 0, report: None };

fn record_heap_failure(asked: u32, free: u32) {
    let failure = HeapFailure { asked, free, report: Some(lamella_heap_exhausted) };
    unsafe { core::ptr::write_volatile(&raw mut __lamella_heap_failure, failure) };
}

/// Allocates for native code whose ABI requires a usable pointer.
fn required_allocation(bytes: u32, descriptor: *const u32) -> *mut u8 {
    let object = lamella_gc_alloc_impl(bytes, descriptor);
    if object.is_null() {
        let failure = unsafe { core::ptr::read_volatile(&raw const __lamella_heap_failure) };
        lamella_heap_exhausted(failure.asked, failure.free);
    }
    object
}

/// The bytes the heap is asked for when an object's payload is `payload_size` bytes: its header word
/// and its payload rounded up to a word, as the heap reserves them. A request too large to state in 32
/// bits answers `u32::MAX`, more than any heap holds.
fn block_bytes(payload_size: u32) -> u32 {
    payload_size.checked_add(3).map_or(u32::MAX, |rounded| (rounded & !3).saturating_add(4))
}

/// Ends the program because the heap cannot serve an allocation: `HEAPFULL`, the bytes the
/// allocation asked for and the bytes the heap had free, on the console, then the QEMU `virt`
/// test-finisher FAIL with exit code 7, then a halt -- real silicon has no finisher and stops in the
/// loop. The line reads `HEAPFULL: asked for 40 B, 28 B free`, as the ARM twin's does: both figures
/// count header words, as the heap reserves them, so they compare directly. The exit codes are listed
/// at [`sched_deadlock_trap`].
///
/// Exported so the image's startup can end a program whose entry returned with an out-of-memory
/// exception in flight, with the figures the allocator recorded in `__lamella_heap_failure`, and so
/// a debugger halted in it names the cause.
#[no_mangle]
pub extern "C" fn lamella_heap_exhausted(asked: u32, free: u32) -> ! {
    write_ascii(b"HEAPFULL: asked for ");
    write_figure(asked);
    write_ascii(b" B, ");
    write_figure(free);
    write_ascii(b" B free\n");
    const FINISHER: *mut u32 = 0x0010_0000 as *mut u32;
    unsafe { core::ptr::write_volatile(FINISHER, 0x0007_3333) };
    loop {}
}

/// Writes `text` to the console, a byte at a time. One copy, shared by every piece of a report.
#[inline(never)]
fn write_ascii(text: &[u8]) {
    for &byte in text {
        console_put(byte);
    }
}

/// The powers of ten a 32-bit figure is written with, most significant first.
static POW10_U32: [u32; 10] = [1_000_000_000, 100_000_000, 10_000_000, 1_000_000, 100_000, 10_000, 1_000, 100, 10, 1];

/// Writes a 32-bit figure in decimal, most significant digit first, by repeated SUBTRACTION of powers
/// of ten -- division-free, as [`write_udec`] is, and in 32 bits, so a report of two byte counts does
/// not carry that function's 64-bit walk. Leading zeros are suppressed; `0` prints `0`.
#[inline(never)]
fn write_figure(mut value: u32) {
    let mut started = false;
    for &power in POW10_U32.iter() {
        let mut digit = 0u8;
        while value >= power {
            value -= power;
            digit += 1;
        }
        started |= digit != 0 || power == 1;
        if started {
            console_put(b'0' + digit);
        }
    }
}

unsafe extern "C" {
    /// The AMBIENT `System.String` descriptor, one word, laid by the AOT image (`riscv32.rs`, under
    /// the shared `resolver::STRING_TYPEDESC_SYMBOL` name the ARM emitter also uses). 0 when that
    /// build could not name `System.String`.
    ///
    /// **THIS ARCHIVE CANNOT SPELL A DESCRIPTOR SYMBOL**, which is the whole reason the word exists:
    /// the emitter qualifies a reference-owned type's symbol with the owning build's hash, so
    /// `System.String`'s name differs per image while this one does not.
    static __lamella_string_typedesc: u32;
}

/// Allocate a `[len: u32][u16 units ...]` string of `units` code units, WITH ITS OBJECT HEADER, and
/// return the OBJECT pointer -- the payload after the header, which is what every string reader is
/// handed.
///
/// **THE ONE WAY THIS ARCHIVE MAKES A STRING, AND THAT IS THE POINT RATHER THAN A TIDINESS.** A seam
/// that allocated its own string without naming the descriptor would make a virtual call through any
/// string it produced read its method table through a bogus word. A seam that produces a string
/// calls this, and then it cannot get it wrong, because naming the descriptor is this function's job
/// and not the seam's.
///
/// `None` (a null return) when the ambient descriptor is 0 -- a build that could not name
/// `System.String` at all. **Every caller already treats a null string as the empty string**, so such
/// an image degrades to empty text rather than dispatching through a zero. That path is unreachable
/// once the emitter refuses such a build on the host, and it is kept because a degradation that is
/// dead is still cheaper than a fault that is not.
///
/// A length that overflows or exceeds the available heap ends the program through
/// [`lamella_heap_exhausted`].
fn alloc_string(units: u32) -> *mut u32 {
    let type_desc = unsafe { core::ptr::read_volatile(&raw const __lamella_string_typedesc) };
    if type_desc == 0 {
        return core::ptr::null_mut();
    }
    // The zeroed payload includes the terminator required by ECMA-334 2nd ed 25.6 (4th ed 27.6).
    let Some(payload) = units.checked_mul(2).and_then(|n| n.checked_add(6)) else {
        lamella_heap_exhausted(u32::MAX, lamella_gc::lamella_gc_device_free_bytes());
    };
    let obj = required_allocation(payload, type_desc as *const u32) as *mut u32;
    unsafe { core::ptr::write(obj, units) };
    obj
}

/// `System.String.Substring(start, len)` on device: allocate a fresh `[len: u32][u16 units ...]`
/// string and copy `len` code units starting at index `start` from the source string `s`. No
/// bounds check -- an in-range call matches the interpreter exactly; the .NET
/// `ArgumentOutOfRangeException` for an out-of-range range is a program contract, not raised on
/// device. Backs `String.Substring` and, through it, `Trim`/`TrimStart`/`TrimEnd`/`Remove`.
#[no_mangle]
extern "C" fn lamella_string_substring_impl(s: *const u32, start: u32, len: u32) -> *mut u32 {
    let obj = alloc_string(len);
    if obj.is_null() {
        return obj;
    }
    unsafe {
        let src = (s as *const u8).add(4) as *const u16;
        let dst = (obj as *mut u8).add(4) as *mut u16;
        for i in 0..len {
            core::ptr::write(
                dst.add(i as usize),
                core::ptr::read_volatile(src.add((start + i) as usize)),
            );
        }
    }
    obj
}

#[path = "../../runtime-support/src/string_repeat.rs"]
mod string_repeat;

/// `System.Char.ToString()` on device: a one-unit string holding the code unit `c`.
#[no_mangle]
extern "C" fn lamella_char_to_string_impl(c: u32) -> *mut u32 {
    let obj = alloc_string(1);
    if obj.is_null() {
        return obj;
    }
    unsafe {
        core::ptr::write((obj as *mut u8).add(4) as *mut u16, c as u16);
    }
    obj
}

/// The longest `Double.ToString` rendering (the thumb crate's sizing: scientific ~24 chars, fixed
/// ~24; 64 is ample margin -- a too-small buffer would truncate and break parity).
const F64_STR_CAP: usize = 64;

/// A `core::fmt::Write` sink into a byte slice; writes past the end are dropped (the caller sizes
/// the buffer).
struct ByteSink<'a> {
    buf: &'a mut [u8],
    len: usize,
}
impl core::fmt::Write for ByteSink<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for &b in s.as_bytes() {
            if self.len < self.buf.len() {
                self.buf[self.len] = b;
                self.len += 1;
            }
        }
        Ok(())
    }
}

/// Parse an ASCII base-10 integer with an optional leading `-`; `None` if empty or non-digit.
fn parse_ascii_i32(bytes: &[u8]) -> Option<i32> {
    let (neg, digits) = match bytes.first() {
        Some(b'-') => (true, &bytes[1..]),
        _ => (false, bytes),
    };
    if digits.is_empty() {
        return None;
    }
    let mut v: i32 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as i32)?;
    }
    Some(if neg { -v } else { v })
}

/// Formats `value` into `buf` EXACTLY as the interpreter's `format_double` does (the thumb
/// crate's body, unchanged): `Infinity`/`-Infinity` spelled out; otherwise .NET's G notation --
/// scientific `<mantissa>E<+/-><exp>` iff the base-10 exponent is `<= -5` or `>= 17`, else the
/// plain `to_string()` rendering. Both forms come from `core::fmt` (which IS Rust's float
/// formatting, the interpreter's source of digits), so device text stays byte-identical by
/// construction. Returns the length.
fn format_f64(value: f64, buf: &mut [u8; F64_STR_CAP]) -> usize {
    use core::fmt::Write;
    if value.is_infinite() {
        let s: &[u8] = if value < 0.0 { b"-Infinity" } else { b"Infinity" };
        buf[..s.len()].copy_from_slice(s);
        return s.len();
    }
    let mut sci = [0u8; F64_STR_CAP];
    let sci_len = {
        let mut sink = ByteSink {
            buf: &mut sci,
            len: 0,
        };
        let _ = write!(sink, "{value:e}");
        sink.len
    };
    if let Some(epos) = sci[..sci_len].iter().position(|&b| b == b'e') {
        if let Some(exp) = parse_ascii_i32(&sci[epos + 1..sci_len]) {
            if exp <= -5 || exp >= 17 {
                buf[..epos].copy_from_slice(&sci[..epos]);
                let sign = if exp < 0 { '-' } else { '+' };
                let mut sink = ByteSink { buf, len: epos };
                let _ = write!(sink, "E{sign}{:02}", exp.abs());
                return sink.len;
            }
        }
    }
    let mut sink = ByteSink { buf, len: 0 };
    let _ = write!(sink, "{value}");
    sink.len
}

/// `System.Double.ToString()` on device: format `value` (byte-identical to the interpreter) and
/// return a managed string -- the same `[len: u32][u16 code units ...]` shape every string reader
/// consumes (each ASCII digit widens to one code unit).
///
/// The result carries a real object header, like every other string: it is returned as a
/// `System.String` and `Console.Write(double)` reaches it, so a caller may dispatch on it.
#[no_mangle]
extern "C" fn lamella_double_to_string_impl(value: f64) -> *mut u32 {
    let mut buf = [0u8; F64_STR_CAP];
    let len = format_f64(value, &mut buf);
    let obj = alloc_string(len as u32);
    if obj.is_null() {
        return obj;
    }
    unsafe {
        let units = (obj as *mut u8).add(4) as *mut u16;
        for (i, &b) in buf[..len].iter().enumerate() {
            core::ptr::write(units.add(i), b as u16);
        }
    }
    obj
}

/// Formats `value` into `buf` EXACTLY as the interpreter's `format_single` does: the rule of
/// [`format_f64`] with a float's own shortest digits, and scientific iff the base-10 exponent is
/// `<= -5` or `>= 9`, so `1000000000f` is `1E+09`. A float widened to a double and printed by
/// `format_f64` keeps the double's digits and the double's switch point, and both differ. Returns
/// the length.
fn format_f32(value: f32, buf: &mut [u8; F64_STR_CAP]) -> usize {
    use core::fmt::Write;
    if value.is_infinite() {
        let s: &[u8] = if value < 0.0 { b"-Infinity" } else { b"Infinity" };
        buf[..s.len()].copy_from_slice(s);
        return s.len();
    }
    let mut sci = [0u8; F64_STR_CAP];
    let sci_len = {
        let mut sink = ByteSink {
            buf: &mut sci,
            len: 0,
        };
        let _ = write!(sink, "{value:e}");
        sink.len
    };
    if let Some(epos) = sci[..sci_len].iter().position(|&b| b == b'e') {
        if let Some(exp) = parse_ascii_i32(&sci[epos + 1..sci_len]) {
            if exp <= -5 || exp >= 9 {
                buf[..epos].copy_from_slice(&sci[..epos]);
                let sign = if exp < 0 { '-' } else { '+' };
                let mut sink = ByteSink { buf, len: epos };
                let _ = write!(sink, "E{sign}{:02}", exp.abs());
                return sink.len;
            }
        }
    }
    let mut sink = ByteSink { buf, len: 0 };
    let _ = write!(sink, "{value}");
    sink.len
}

/// `System.Single.ToString()` on device. The argument arrives WIDENED, as the other `Single` seams'
/// do: every `f32` is exact in an `f64`, so narrowing it here recovers the value, and a NaN is still
/// a NaN.
#[no_mangle]
extern "C" fn lamella_single_to_string_impl(value: f64) -> *mut u32 {
    let mut buf = [0u8; F64_STR_CAP];
    let len = format_f32(value as f32, &mut buf);
    let obj = alloc_string(len as u32);
    if obj.is_null() {
        return obj;
    }
    unsafe {
        let units = (obj as *mut u8).add(4) as *mut u16;
        for (i, &b) in buf[..len].iter().enumerate() {
            core::ptr::write(units.add(i), b as u16);
        }
    }
    obj
}

/// A `core::fmt::Write` sink that widens each formatted ASCII byte to one UTF-16 code unit and writes
/// it into a managed string's payload -- and, with a zero `cap`, MEASURES instead of writing.
///
/// **The two uses are the point.** A `no_std` archive cannot grow a buffer, and the length of
/// `{:.*}` over an arbitrary `f64` is not bounded by anything this crate gets to choose: the managed
/// `Double.Format` accumulates a precision specifier up to 1,000,000 before it clamps, so `"F1000"`
/// is a legal call and its answer is a thousand-odd characters. A fixed stack buffer would silently
/// TRUNCATE that -- a wrong answer, and the kind that reads as a bug in the program rather than in
/// the runtime. So the seams run `write!` TWICE against the same value and format: once with
/// `dst = null, cap = 0` to learn the exact byte count, then again into the string [`alloc_string`]
/// sized from it. `core::fmt` is deterministic over the same value and spec, so the passes agree by
/// construction.
///
/// `len` counts every byte OFFERED, not every byte stored, which is what makes pass 1 a measurement.
/// `cap` still bounds the writes, so pass 2 cannot run past the allocation even if that premise were
/// ever false -- a bound that costs one comparison and removes the need to trust the argument.
///
/// Byte-to-code-unit widening is exact here because every byte `core::fmt` produces for a FINITE
/// `f64` under `{:.*}` / `{:.*e}` is ASCII (digits, `-`, `.`, `e`); the specials never reach a sink,
/// being answered from their spelled-out text before any formatting runs.
struct Utf16Sink {
    dst: *mut u16,
    cap: usize,
    len: usize,
}
impl core::fmt::Write for Utf16Sink {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for &b in s.as_bytes() {
            if self.len < self.cap {
                unsafe { core::ptr::write(self.dst.add(self.len), b as u16) };
            }
            self.len += 1;
        }
        Ok(())
    }
}

/// How many bytes `write!(sink, "{value:.decimals$}")` would produce.
fn measure_fixed(value: f64, decimals: usize) -> usize {
    use core::fmt::Write;
    let mut sink = Utf16Sink {
        dst: core::ptr::null_mut(),
        cap: 0,
        len: 0,
    };
    let _ = write!(sink, "{value:.decimals$}");
    sink.len
}

/// A managed string holding `text`, which must be ASCII (each byte widens to one code unit). Null
/// when the heap or the ambient descriptor cannot serve it -- see [`alloc_string`], and note that
/// every string READER treats a null string as the empty one.
fn string_from_ascii(text: &[u8]) -> *mut u32 {
    let obj = alloc_string(text.len() as u32);
    if obj.is_null() {
        return obj;
    }
    unsafe {
        let units = (obj as *mut u8).add(4) as *mut u16;
        for (i, &b) in text.iter().enumerate() {
            core::ptr::write(units.add(i), b as u16);
        }
    }
    obj
}

/// The spelled-out text of a non-finite `f64`, or `None` when it is finite. .NET's spelling is NOT
/// `core::fmt`'s (`{}` gives `inf` / `-inf`), so the specials are answered from here rather than
/// delegated -- exactly as the interpreter's `double_to_fixed` and `format_exponential` do.
fn nonfinite_text(value: f64) -> Option<&'static [u8]> {
    if value.is_nan() {
        return Some(b"NaN");
    }
    if value.is_infinite() {
        return Some(if value < 0.0 { b"-Infinity" } else { b"Infinity" });
    }
    None
}

/// `System.Double.ToFixed(double, int)` on device: the value with EXACTLY `decimals` fractional
/// digits -- .NET's "F" body, and the digits the managed "N"/"C"/"P" specifiers then decorate.
///
/// The digits come from `core::fmt`'s `{:.*}`, which rounds the EXACT decimal value of the IEEE-754
/// double half-to-even, byte-for-byte as .NET's fixed-point formatter does: `(2.005).ToString("F2")`
/// is `2.00`, not `2.01`. That is the same call the INTERPRETER's `double_to_fixed` makes, so the two
/// tiers agree by shared semantics rather than by two digit engines kept in step. A negative
/// `decimals` clamps to zero, as there.
///
/// **`System.Single.ToFixed` has no seam of its own and must not get one**: the interpreter's Single
/// body is `format!("{:.*}", decimals, f64::from(value))` -- this function applied to the widened
/// value, and an `f32` widens to `f64` exactly. The AOT lowers the Single overload as a
/// `Float32ToFloat64` convert into THIS symbol, which is one implementation instead of two that a
/// later fix could reach only one of.
#[no_mangle]
extern "C" fn lamella_double_to_fixed_impl(value: f64, decimals: i32) -> *mut u32 {
    use core::fmt::Write;
    if let Some(text) = nonfinite_text(value) {
        return string_from_ascii(text);
    }
    let decimals = if decimals > 0 { decimals as usize } else { 0 };
    let len = measure_fixed(value, decimals);
    let obj = alloc_string(len as u32);
    if obj.is_null() {
        return obj;
    }
    let mut sink = Utf16Sink {
        dst: unsafe { (obj as *mut u8).add(4) as *mut u16 },
        cap: len,
        len: 0,
    };
    let _ = write!(sink, "{value:.decimals$}");
    obj
}

/// How many bytes of `{value:.precision$e}` precede the `e`, and the exponent text that follows it.
///
/// `core::fmt` may deliver a formatted float in SEVERAL `write_str` chunks, so the split is tracked
/// across calls rather than searched for in a finished buffer -- which is also why this cannot reuse
/// [`Utf16Sink`]. `mantissa` counts the bytes before the `e`; `exp_len` bytes of `exp` hold the
/// exponent's own text (`-308`, `0`, `100` -- Rust writes no `+` and no padding). An `f64`'s decimal
/// exponent is at most three digits and a sign, so 8 bytes cannot overflow; the guard is kept anyway,
/// because a dropped digit would be a silently wrong exponent rather than a visible failure.
struct ExpScanSink {
    mantissa: usize,
    seen_e: bool,
    exp: [u8; 8],
    exp_len: usize,
}
impl core::fmt::Write for ExpScanSink {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for &b in s.as_bytes() {
            if self.seen_e {
                if self.exp_len < self.exp.len() {
                    self.exp[self.exp_len] = b;
                    self.exp_len += 1;
                }
            } else if b == b'e' {
                self.seen_e = true;
            } else {
                self.mantissa += 1;
            }
        }
        Ok(())
    }
}

/// `System.Double.ToExponential(double, int, bool)` on device: .NET's "E"/"e" layout -- a normalized
/// mantissa carrying EXACTLY `precision` fractional digits, the `E`/`e` letter (`upper` picks the
/// case), a MANDATORY sign, and an exponent padded to at least three digits: `1.234500E+003`.
///
/// `core::fmt`'s `{:.*e}` supplies the value-accurate normalized digits -- the same float engine
/// behind `{:.*}`, so the mantissa matches .NET -- and only the exponent's sign-and-width layout is
/// reshaped, because Rust writes `e-308` where .NET writes `E-308`, and `e0` where .NET writes
/// `E+000`. That reshaping is character-for-character the interpreter's `format_exponential`.
///
/// `upper` arrives as `i32`, not `bool`: the managed parameter is a `bool`, but the AOT hands a seam
/// the CIL representation, and an `extern "C"` `bool` holding anything but 0 or 1 is undefined
/// behavior. It is tested `!= 0`, which is what the interpreter's
/// `matches!(.., Value::Int32(flag) if flag != 0)` also does.
///
/// **`System.Single.ToExponential` has no seam of its own**, for the reason given on
/// [`lamella_double_to_fixed_impl`]: the interpreter's Single body is this one applied to
/// `f64::from(value)`, and the AOT widens at the call rather than duplicating the body.
#[no_mangle]
extern "C" fn lamella_double_to_exponential_impl(value: f64, precision: i32, upper: i32) -> *mut u32 {
    use core::fmt::Write;
    if let Some(text) = nonfinite_text(value) {
        return string_from_ascii(text);
    }
    let precision = if precision > 0 { precision as usize } else { 0 };

    let mut scan = ExpScanSink {
        mantissa: 0,
        seen_e: false,
        exp: [0u8; 8],
        exp_len: 0,
    };
    let _ = write!(scan, "{value:.precision$e}");

    let mut tail = [0u8; 12];
    let mut tail_len = 0usize;
    if scan.seen_e {
        let exp = parse_ascii_i32(&scan.exp[..scan.exp_len]).unwrap_or(0);
        tail[0] = if upper != 0 { b'E' } else { b'e' };
        tail[1] = if exp < 0 { b'-' } else { b'+' };
        let mut digits = [0u8; 10];
        let mut count = 0usize;
        let mut magnitude = exp.unsigned_abs();
        loop {
            digits[count] = b'0' + (magnitude % 10) as u8;
            count += 1;
            magnitude /= 10;
            if magnitude == 0 {
                break;
            }
        }
        while count < 3 {
            digits[count] = b'0';
            count += 1;
        }
        for i in 0..count {
            tail[2 + i] = digits[count - 1 - i];
        }
        tail_len = 2 + count;
    }

    let obj = alloc_string((scan.mantissa + tail_len) as u32);
    if obj.is_null() {
        return obj;
    }
    let units = unsafe { (obj as *mut u8).add(4) as *mut u16 };

    let mut sink = Utf16Sink {
        dst: units,
        cap: scan.mantissa,
        len: 0,
    };
    let _ = write!(sink, "{value:.precision$e}");
    unsafe {
        for (i, &b) in tail[..tail_len].iter().enumerate() {
            core::ptr::write(units.add(scan.mantissa + i), b as u16);
        }
    }
    obj
}

/// The float PARSE entry points, in a module of their own so that they land in a codegen unit of
/// their own and therefore in an archive member of their own -- the same boundary
/// [`decimal_seams`] draws, and for a much larger reason.
///
/// `f64::from_str` is the correct decimal-to-nearest rounding and it is not small: it carries
/// `core::num::dec2flt`, whose slow path is a big-decimal fallback, and that path divides -- which
/// pulls `compiler_builtins`' float division in behind it, including a 3,640-byte `f128` routine.
/// Written INLINE in this file the whole of that landed in the member every image already links, and
/// measured over the linked images it charged **+26,732 bytes to every one of them, including a
/// program whose only statement prints a string literal**.
///
/// A program that parses no numbers references neither of these names, so with the boundary here the
/// link never pulls the member and none of it reaches the image. The profile section of `Cargo.toml`
/// carries the measurement behind why the LTO mode is what decides whether a module boundary is an
/// archive boundary at all.
mod float_parse_seams {
    /// The cap, in ASCII bytes, on a validated number literal this tier will convert -- measured after
    /// padding is trimmed and group separators are removed.
    ///
    /// A BOUND IS NECESSARY AND IT IS NOT FREE. The managed validator accepts an unbounded digit run, so
    /// there is no length this cannot be handed; a `no_std` archive cannot grow a buffer to meet it. .NET
    /// itself bounds the same problem at 769 significant digits, because beyond that the digits cannot
    /// change an `f64` except through a sticky bit it tracks separately. This cap is well above that and
    /// far above any literal a program writes.
    ///
    /// A literal LONGER than this is REFUSED (NaN) rather than truncated. Truncation would answer a
    /// different number and look like a successful parse; refusing is wrong in one visible way instead of
    /// silently wrong. See the seams below for the disposition and the follow-up.
    const PARSE_TEXT_CAP: usize = 1024;

    /// The padding a number parse trims, which is `NumberText.IsPad`'s set: ASCII 0x09-0x0D and 0x20.
    /// Rust's own `str::trim` removes exactly these from ASCII text, so the device and the interpreter
    /// agree on the boundary for every string the managed validator can pass through.
    const fn is_number_pad(b: u8) -> bool {
        (b >= 0x09 && b <= 0x0D) || b == 0x20
    }

    /// Narrow a managed `[len: u32][u16 units ...]` string into `buf` as the ASCII text a float parser
    /// wants, applying the two normalizations the interpreter applies and in its order: trim the padding
    /// from both ends, then drop GROUP SEPARATORS.
    ///
    /// The separator rule is not this function's to police. `Double.Parse`'s default style is
    /// `NumberStyles.Float | NumberStyles.AllowThousands`, so `"1,5"` is fifteen; WHERE a separator is
    /// legal is decided by the managed validator, which has already run. This only has to remove them.
    ///
    /// Returns the byte count, or `None` when the text does not fit `buf` or carries a unit outside
    /// ASCII -- neither of which a validated literal can be, which is why both are refusals rather than
    /// best-effort conversions.
    fn managed_number_text(s: *const u32, buf: &mut [u8; PARSE_TEXT_CAP]) -> Option<usize> {
        if s.is_null() {
            return None;
        }
        let len = unsafe { core::ptr::read_volatile(s) } as usize;
        let units = unsafe { (s as *const u8).add(4) as *const u16 };
        let at = |i: usize| unsafe { core::ptr::read_volatile(units.add(i)) };

        let mut start = 0usize;
        let mut end = len;
        while start < end && at(start) < 0x80 && is_number_pad(at(start) as u8) {
            start += 1;
        }
        while end > start && at(end - 1) < 0x80 && is_number_pad(at(end - 1) as u8) {
            end -= 1;
        }

        let mut n = 0usize;
        for i in start..end {
            let unit = at(i);
            if unit == u16::from(b',') {
                continue;
            }
            if unit >= 0x80 || n == buf.len() {
                return None;
            }
            buf[n] = unit as u8;
            n += 1;
        }
        Some(n)
    }

    /// `System.Double.ParseValid(string)` on device: the decimal-to-nearest-`f64` rounding behind the
    /// managed `Double.Parse` and `Double.TryParse`.
    ///
    /// Those two have ALREADY validated the format, so the only work left is the rounding managed C#
    /// cannot do without `unsafe`. The .NET specials are recognized here as the interpreter recognizes
    /// them -- `NaN`, `Infinity` and `+Infinity`/`-Infinity`, case-insensitively, after trimming -- and
    /// everything else goes to the same `from_str` the interpreter uses, so the two tiers round
    /// identically rather than similarly.
    ///
    /// No `anchor_seam_shim!`: this neither parks nor allocates, so it is not a safepoint and it is not
    /// on the string-allocating seam list. `lamella_fabs` and `lamella_rint` are the same shape.
    ///
    /// NaN IS RETURNED FOR THE INPUTS THIS CANNOT CONVERT -- a literal past [`PARSE_TEXT_CAP`], a
    /// non-ASCII unit, a null receiver -- and that answer is ambiguous, because `"NaN"` is itself a
    /// valid input producing NaN. It is chosen over `0.0` because zero is a value real input produces
    /// constantly and NaN is not, so a wrong answer here is far likelier to be noticed. The unambiguous
    /// fix is an error channel through the managed seam signature, which is a corlib change.
    #[no_mangle]
    pub extern "C" fn lamella_double_parse(s: *const u32) -> f64 {
        let mut buf = [0u8; PARSE_TEXT_CAP];
        let Some(n) = managed_number_text(s, &mut buf) else {
            return f64::NAN;
        };
        let text = &buf[..n];
        if text.eq_ignore_ascii_case(b"nan") {
            return f64::NAN;
        }
        if text.eq_ignore_ascii_case(b"infinity") || text.eq_ignore_ascii_case(b"+infinity") {
            return f64::INFINITY;
        }
        if text.eq_ignore_ascii_case(b"-infinity") {
            return f64::NEG_INFINITY;
        }
        match core::str::from_utf8(text) {
            Ok(t) => t.parse::<f64>().unwrap_or(f64::NAN),
            Err(_) => f64::NAN,
        }
    }

    /// `System.Single.ParseValid(string)` on device: the `f32` twin of [`lamella_double_parse`].
    ///
    /// A SEPARATE ENTRY POINT RATHER THAN A NARROWED `f64`, and that is the whole reason it exists.
    /// Parsing to `f64` and then narrowing rounds TWICE, and the two roundings do not compose: a decimal
    /// exactly between two `f32` values can round to an `f64` that then rounds the other way. The
    /// interpreter parses `f32` directly for the same reason. (Contrast the FORMAT seams, where widening
    /// `f32` to `f64` is exact and one implementation serves both.)
    #[no_mangle]
    pub extern "C" fn lamella_single_parse(s: *const u32) -> f32 {
        let mut buf = [0u8; PARSE_TEXT_CAP];
        let Some(n) = managed_number_text(s, &mut buf) else {
            return f32::NAN;
        };
        let text = &buf[..n];
        if text.eq_ignore_ascii_case(b"nan") {
            return f32::NAN;
        }
        if text.eq_ignore_ascii_case(b"infinity") || text.eq_ignore_ascii_case(b"+infinity") {
            return f32::INFINITY;
        }
        if text.eq_ignore_ascii_case(b"-infinity") {
            return f32::NEG_INFINITY;
        }
        match core::str::from_utf8(text) {
            Ok(t) => t.parse::<f32>().unwrap_or(f32::NAN),
            Err(_) => f32::NAN,
        }
    }
}

/// The `System.Decimal` entry points, in a module of their own so that they land in a codegen
/// unit of their own and therefore in an archive member of their own. A program that does no
/// decimal arithmetic references none of these names, so the link never pulls that member, and
/// neither these entry points nor the 96-bit kernel behind them reach the image. Nothing else in
/// this crate calls into them, which is what makes the boundary free to draw exactly here.
///
/// The profile section of `Cargo.toml` carries the measurement and the reason the LTO mode is what
/// decides whether a module boundary is an archive boundary at all.
mod decimal_seams {
    /// `System.Decimal`'s kernel on device: the operations whose intermediates exceed 96 bits and so
    /// cannot be done in the managed type's own `long` arithmetic -- the five arithmetic operators, the
    /// value comparison, and the two `double` conversions. This one is `DecAdd`, behind `operator +`.
    ///
    /// Every one of them is `lamella_decimal`, the crate the interpreter calls for the same operation,
    /// so a program gets the same sum whichever tier runs it and a rounding fix cannot land in one
    /// tier and not the other. Nothing in this section reimplements any arithmetic; it is the C ABI
    /// over that crate and nothing else.
    ///
    /// A `Decimal` crosses as a POINTER to the four inline words it already occupies -- `lo`, `mid`,
    /// `hi`, `flags`, 16 bytes in field declaration order -- rather than by value. The caller is
    /// holding those bytes already, and a pointer means the same thing in every argument position on
    /// both instruction sets.
    ///
    /// Each entry point that can fail returns a STATUS and writes its result through `result` ONLY
    /// when that status is success. A caller that ignored the status would read whatever the
    /// destination held before, so the caller tests it and raises the exception it names instead of
    /// loading. The numbering is `lamella_decimal`'s own -- `STATUS_OK`, and `Fault::status`, where 1
    /// is `OverflowException` and 2 is `DivideByZeroException` -- taken from the crate rather than
    /// restated here, so this archive and the code that calls it cannot disagree about what a 2 means.
    ///
    /// None of these allocates. Each writes into storage the caller already owns, so no collection can
    /// run inside one and none needs a stack anchor, unlike the string-returning seams above, whose
    /// allocation is exactly why they have one.
    ///
    /// # Safety
    /// See [`decimal_operand`] and [`decimal_result`].
    #[no_mangle]
    pub unsafe extern "C" fn lamella_decimal_add(
        a: *const u32,
        b: *const u32,
        result: *mut u32,
    ) -> i32 {
        decimal_result(
            lamella_decimal::add(decimal_operand(a), decimal_operand(b)),
            result,
        )
    }

    /// `System.Decimal::DecSub(a, b)`, behind binary `operator -` and, through `Decimal.Zero - d`,
    /// behind unary negation and `Decimal.Negate`.
    ///
    /// # Safety
    /// See [`decimal_operand`] and [`decimal_result`].
    #[no_mangle]
    pub unsafe extern "C" fn lamella_decimal_subtract(
        a: *const u32,
        b: *const u32,
        result: *mut u32,
    ) -> i32 {
        decimal_result(
            lamella_decimal::subtract(decimal_operand(a), decimal_operand(b)),
            result,
        )
    }

    /// `System.Decimal::DecMul(a, b)`, behind `operator *`.
    ///
    /// # Safety
    /// See [`decimal_operand`] and [`decimal_result`].
    #[no_mangle]
    pub unsafe extern "C" fn lamella_decimal_multiply(
        a: *const u32,
        b: *const u32,
        result: *mut u32,
    ) -> i32 {
        decimal_result(
            lamella_decimal::multiply(decimal_operand(a), decimal_operand(b)),
            result,
        )
    }

    /// `System.Decimal::DecDiv(a, b)`, behind `operator /`. A zero divisor produces the status for
    /// `DivideByZeroException`, decided inside the kernel so that both tiers raise it for exactly the
    /// same operands.
    ///
    /// # Safety
    /// See [`decimal_operand`] and [`decimal_result`].
    #[no_mangle]
    pub unsafe extern "C" fn lamella_decimal_divide(
        a: *const u32,
        b: *const u32,
        result: *mut u32,
    ) -> i32 {
        decimal_result(
            lamella_decimal::divide(decimal_operand(a), decimal_operand(b)),
            result,
        )
    }

    /// `System.Decimal::DecRem(a, b)`, behind `operator %`. The result carries the DIVIDEND's sign,
    /// as `Decimal.Remainder` does.
    ///
    /// # Safety
    /// See [`decimal_operand`] and [`decimal_result`].
    #[no_mangle]
    pub unsafe extern "C" fn lamella_decimal_remainder(
        a: *const u32,
        b: *const u32,
        result: *mut u32,
    ) -> i32 {
        decimal_result(
            lamella_decimal::remainder(decimal_operand(a), decimal_operand(b)),
            result,
        )
    }

    /// `System.Decimal::Compare(a, b)`: `-1`, `0` or `1` by VALUE, so `1.0m` and `1.00m` compare
    /// equal. Behind `CompareTo`, `Equals` and every relational operator.
    ///
    /// The ordering is written through `result` as one `int32` rather than returned, because the
    /// return carries the status: aligning two scales can still overflow the working buffer, and a
    /// caller has to be able to tell that from an answer of `1`.
    ///
    /// # Safety
    /// `a` and `b` address the 16 bytes of a `Decimal`; `result` addresses a 4-byte `int32`.
    #[no_mangle]
    pub unsafe extern "C" fn lamella_decimal_compare(
        a: *const u32,
        b: *const u32,
        result: *mut i32,
    ) -> i32 {
        match lamella_decimal::compare(decimal_operand(a), decimal_operand(b)) {
            Ok(ordering) => {
                core::ptr::write(result, ordering);
                lamella_decimal::STATUS_OK
            }
            Err(fault) => fault.status(),
        }
    }

    /// `System.Decimal::FromDouble(value)`: the `Decimal(double)` constructor and the explicit
    /// `(decimal)d` conversion. .NET rounds the double to 15 significant decimal digits and expresses
    /// that as a mantissa and a scale; a NaN, an infinity, or a magnitude outside the `Decimal` range
    /// produces the status for `OverflowException`.
    ///
    /// # Safety
    /// See [`decimal_result`].
    #[no_mangle]
    pub unsafe extern "C" fn lamella_decimal_from_double(value: f64, result: *mut u32) -> i32 {
        decimal_result(lamella_decimal::from_double(value), result)
    }

    /// `System.Decimal::ToDouble(value)`: the `(double)dec` conversion, the 96-bit mantissa over
    /// `10^scale`.
    ///
    /// It returns the `double` directly and carries no status, because it is the only operation in
    /// this section that cannot fail: every representable `Decimal` has a nearest `double`.
    ///
    /// # Safety
    /// See [`decimal_operand`].
    #[no_mangle]
    pub unsafe extern "C" fn lamella_decimal_to_double(value: *const u32) -> f64 {
        lamella_decimal::to_double(decimal_operand(value))
    }

    /// Reads the four inline words a `Decimal` pointer addresses and decodes them.
    ///
    /// # Safety
    /// `words` addresses the 16 bytes of a `Decimal`: four little-endian 32-bit words, `lo`, `mid`,
    /// `hi`, `flags`.
    unsafe fn decimal_operand(words: *const u32) -> lamella_decimal::Dec {
        lamella_decimal::decode(*(words.cast::<[u32; 4]>()))
    }

    /// Writes the four result words on success and returns the status word either way: the one place
    /// the seams above turn a kernel outcome into the two things a caller needs.
    ///
    /// The result is written only on success, and both operands have already been decoded into
    /// registers by then, so `result` may safely alias either of them.
    ///
    /// # Safety
    /// `result` addresses the 16 bytes of a `Decimal`.
    unsafe fn decimal_result(
        outcome: Result<[u32; 4], lamella_decimal::Fault>,
        result: *mut u32,
    ) -> i32 {
        match outcome {
            Ok(words) => {
                core::ptr::write(result.cast::<[u32; 4]>(), words);
                lamella_decimal::STATUS_OK
            }
            Err(fault) => fault.status(),
        }
    }
}


/// DEV PROBE: read a RAM/flash word from managed code -- the memory-inspection tool a QEMU fatal
/// lockup cannot provide (QEMU exits before a monitor can look). Bisecting a heap/statics stomp
/// from C# needs exactly one primitive: peek.
#[no_mangle]
extern "C" fn lamella_debug_peek(addr: u32) -> u32 {
    unsafe { core::ptr::read_volatile(addr as *const u32) }
}

/// DEV PROBE: print `value` as 8 hex digits + newline -- [`lamella_debug_peek`]'s output half, so a
/// C# bisect probe can show a raw word on the console. Routed through
/// [`lamella_console_write_bytes`] rather than poking the UART directly, so this probe reaches
/// whatever channel that seam names and a new board changes one function, not two.
#[no_mangle]
extern "C" fn lamella_debug_print_hex(value: u32) {
    let mut line = [0u8; 9];
    for shift in 0..8 {
        let nibble = ((value >> ((7 - shift) * 4)) & 0xF) as u8;
        line[shift] = if nibble < 10 { b'0' + nibble } else { b'a' + nibble - 10 };
    }
    line[8] = b'\n';
    lamella_console_write_bytes(line.as_ptr(), line.len());
}
