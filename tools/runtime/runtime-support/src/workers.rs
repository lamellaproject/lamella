// A worker can have just 1 KiB of stack. Run collection below Main's
// saved stack pointer. Small stacks use it for double conversion too.
// Neither call can yield.

// A frame can skip a word for alignment or leave a local unwritten.
// Reserve two words with different values at the bottom of each stack.
const STACK_WORD: u32 = 0x574f_524b;

// The image builder raises this lower bound to the floor in the startup
// memory plan. Each scheduler carries the word with its own stack switch.
#[export_name = concat!(worker_prefix!(), "__lamella_main_stack_floor")]
static MAIN_STACK_FLOOR: u32 = super::MAIN_FLOOR;

// The call budgets include the frames below the aligned SP. Conversion
// can collect while allocating its result. Reserve another 256 bytes for
// interrupt entry and the handler in both cases.
const INTERRUPT_BYTES: u32 = 256;
const COLLECTION_BYTES: u32 = 1792 + INTERRUPT_BYTES;
const CONVERSION_BYTES: u32 = 2816 + INTERRUPT_BYTES;

#[inline(always)]
fn check_main<const FORMAT: bool>(main: &ThreadContext, place: usize) {
    let floor = unsafe { ptr::read_volatile(&MAIN_STACK_FLOOR) };
    #[cfg(target_arch = "arm")]
    #[cfg(guarded_stacks)]
    let floor = floor.max(main.limit);
    // AAPCS32 §6.2.1.2 requires eight bytes at a public interface.
    // The RISC-V integer calling convention requires sixteen.
    let mask = if cfg!(target_arch = "arm") { 7 } else { 15 };
    let aligned = main.sp & !mask;
    let budget = if FORMAT { CONVERSION_BYTES } else { COLLECTION_BYTES };
    if aligned.saturating_sub(floor) < budget {
        let needed = budget + (main.sp - aligned);
        let left = main.sp.saturating_sub(floor);
        unsafe { stop(current_stack_top(place), report_main::<FORMAT>, needed, left) }
    }
}

extern "C" fn report_main<const FORMAT: bool>(needed: u32, left: u32) -> ! {
    if FORMAT {
        super::write_ascii(b"Converting a double to text needs ");
    } else {
        super::write_ascii(b"Garbage collection needs ");
    }
    super::write_figure(needed);
    super::write_ascii(b" bytes on Main's stack, but only ");
    super::write_figure(left);
    super::write_ascii(b" bytes remain.\n");
    abort()
}

fn low_word(place: usize) -> *mut u32 {
    super::worker_stack_top(place - 1) as *mut u32
}

// Check every stack that has been used, including the one being left on
// exit. Its done bit is already set by the time the scheduler switches.
// Main and the finalizer service have their own stacks.
#[inline(never)]
fn check_workers() {
    for place in 1..MAX_THREADS {
        unsafe {
            let low = low_word(place);
            if (*state()).ids[place] != 0
                && (ptr::read_volatile(low) != STACK_WORD || ptr::read_volatile(low.add(1)) != !STACK_WORD)
            {
                stop(super::worker_stack_top(place), report::<false>, super::worker_stacks().bytes, 0);
            }
        }
    }
}

// The program will never resume. Give the console the space above the
// changed words, without a further push on a full stack. A higher stack
// can have a higher hardware limit, in which case stay on it.
#[unsafe(naked)]
unsafe extern "C" fn stop(top: u32, print: extern "C" fn(u32, u32) -> !, size: u32, left: u32) -> ! {
    #[cfg(target_arch = "arm")]
    core::arch::naked_asm!(
        "mov r12, r1",
        "mov r1, sp",
        "cmp r1, r0",
        "bhi 2f",
        "mov sp, r0",
        "2: mov r0, r2",
        "mov r1, r3",
        "bx r12",
    );
    #[cfg(target_arch = "riscv32")]
    core::arch::naked_asm!("mv sp, a0", "mv t0, a1", "mv a0, a2", "mv a1, a3", "jr t0");
}

extern "C" fn report<const FINALIZER: bool>(size: u32, _: u32) -> ! {
    if FINALIZER {
        super::write_ascii(b"The finalizer's stack is too small (");
    } else {
        super::write_ascii(b"The worker's stack is too small (");
    }
    super::write_figure(size);
    if size == 1024 {
        super::write_ascii(b" bytes). Use fewer nested calls or move the work to Main.\n");
    } else {
        super::write_ascii(b" bytes).\n");
    }
    abort()
}

fn abort() -> ! {
    #[cfg(target_arch = "arm")]
    {
        super::record_fatal_stop();
        #[cfg(feature = "console-semihosting")]
        super::semihost_exit(134);
        loop {}
    }
    #[cfg(target_arch = "riscv32")]
    unsafe {
        // The virt machine's test finisher reports the same abort status.
        ptr::write_volatile(0x0010_0000 as *mut u32, (134 << 16) | 0x3333);
        loop {}
    }
}

// The scheduler sets current before switching. Publish the incoming
// stack's limit, including the guard words. The finalizer uses its own
// top inside the heap. Collection on Main never calls managed callbacks.
unsafe fn publish_callback_limit(place: usize) {
    #[cfg(target_arch = "arm")]
    use super::stack_plan::{ARM_LARGE as LARGE, ARM_MEDIUM, ARM_SMALL as SMALL};
    #[cfg(target_arch = "riscv32")]
    use super::stack_plan::{RISCV_LARGE as LARGE, RISCV_SMALL as SMALL};
    let limit = if place == 0 {
        ptr::read_volatile(&MAIN_STACK_FLOOR) + LARGE
    } else {
        let bytes = super::worker_stacks().bytes;
        let reserve = if bytes <= LARGE { SMALL } else { LARGE };
        #[cfg(target_arch = "arm")]
        let reserve = if bytes == 4096 { ARM_MEDIUM } else { reserve };
        current_stack_top(place) - bytes + 8 + reserve
    };
    ptr::write_volatile(super::CALLBACK_LIMIT, limit);
}

#[export_name = concat!(worker_prefix!(), "__lamella_worker_switch")]
unsafe extern "C" fn checked_switch(save: *mut ThreadContext, restore: *const ThreadContext) {
    check_workers();
    publish_callback_limit((*state()).current as usize);
    #[cfg(target_arch = "arm")]
    super::lamella_thread_switch(save, restore);
    #[cfg(target_arch = "riscv32")]
    super::lamella_thread_switch_riscv(save, restore);
}

// Start and Thread.IsBackground record the foreground workers. After a
// normal return from Main only unfinished foreground workers count
// (ECMA-335 6th ed IV.5.3, System.Threading.Thread.IsBackground).
static mut FOREGROUND: u32 = 0;

unsafe fn record_background(place: usize, background: i32) {
    let bit = 1 << place;
    if background == 0 {
        FOREGROUND |= bit;
    } else {
        FOREGROUND &= !bit;
    }
}

#[export_name = concat!(worker_prefix!(), "lamella_thread_set_background")]
extern "C" fn set_background(thread: u32, background: i32) {
    unsafe {
        // Start roots the Thread object in entry_args. An unstarted thread
        // has no place, and the callback helper shares its reserved ID
        // with other runtime threads. Only the object identifies the worker.
        let s = &*state();
        for place in 1..MAX_THREADS {
            if s.entry_args[place] == thread && s.done & (1 << place) == 0 {
                record_background(place, background);
                return;
            }
        }
    }
}

#[export_name = concat!(worker_prefix!(), "lamella_thread_start")]
extern "C" fn start(entry: u32, argument: u32, background: i32) -> i32 {
    let id = lamella_thread_start(entry, argument, background);
    if id > 0 {
        // Start has allocated the Thread and its delegate, so the heap
        // already has its ordinary hook. No worker can run until we yield.
        // A program with finalizers installs the service hook at startup.
        if PLACES == MAX_THREADS {
            #[cfg(target_arch = "arm")]
            lamella_gc::set_device_collect_hook(worker_collect);
            #[cfg(target_arch = "riscv32")]
            with_interrupts_masked(|| lamella_gc::set_device_collect_hook(worker_collect));
        }
        let place = id as usize % MAX_THREADS;
        unsafe {
            // A successful Start owns the entire stack until the first
            // switch to the worker, including on reuse of a place.
            let low = low_word(place);
            ptr::write_volatile(low, STACK_WORD);
            ptr::write_volatile(low.add(1), !STACK_WORD);
            record_background(place, background);
        }
    }
    id
}

/// Keep the native caller of Main on its stack until the last foreground
/// worker exits. A worker can start another one or reuse a finished place.
#[export_name = concat!(worker_prefix!(), "lamella_thread_main")]
extern "C" fn run() -> u32 {
    unsafe {
        publish_callback_limit(0);
        let result = f0();
        if ptr::read_volatile(in_flight_pair()) != 0 {
            return result;
        }
        let s = state();
        // Main has no managed frames left. The scheduler saves a
        // fresh stack pointer on every switch without writing an anchor.
        (*s).anchor_pc[0] = 0;
        (*s).anchor_sp[0] = 0;
        // A worker can change its own flag or another worker's at any
        // turn, including while the other worker sleeps indefinitely.
        while FOREGROUND & !(*s).done != 0 {
            join_turn();
        }
        result
    }
}

// A class's flag holds the address of a word on the stack of the thread
// that runs its type initializer. The compiled thunk writes it. Any other
// value up to this one says that nobody runs it.
const NOT_RUNNING: u32 = 3;

// The flag that each thread waits for in `initializer_wait`, or null.
static mut AWAITED: [*const u32; PLACES] = [ptr::null(); PLACES];

// The place whose stack holds `address`. What no other stack holds is Main's.
fn place_of_stack(address: u32) -> usize {
    let bytes = super::worker_stacks().bytes;
    let holds = |&place: &usize| current_stack_top(place).wrapping_sub(address).wrapping_sub(1) < bytes;
    (1..PLACES).find(holds).unwrap_or(0)
}

/// Whether the initializer behind `flag` can end only after the thread in
/// `place` goes on: that thread runs it, or runs another one that the
/// first is waiting for, however many stand between them. No thread waits
/// where this is so, and therefore the walk always comes to an end.
unsafe fn initializer_needs(mut flag: *const u32, place: usize) -> bool {
    while !flag.is_null() {
        let running = ptr::read_volatile(flag);
        if running <= NOT_RUNNING {
            return false;
        }
        let owner = place_of_stack(running);
        if owner == place {
            return true;
        }
        flag = AWAITED[owner];
    }
    false
}

/// An access to a class whose type initializer has begun. The thread that
/// runs it goes on, and so does one that would otherwise wait for itself:
/// both see the class as it is. Any other thread waits until it has ended
/// (ECMA-335 6th ed II.10.5.3.3, Races and deadlocks).
#[export_name = concat!(worker_prefix!(), "lamella_initializer_wait_impl")]
extern "C" fn initializer_wait(flag: *const u32) {
    unsafe {
        let place = (*state()).current as usize;
        if initializer_needs(flag, place) {
            return;
        }
        AWAITED[place] = flag;
        while ptr::read_volatile(flag) > NOT_RUNNING {
            join_turn();
        }
        AWAITED[place] = ptr::null();
    }
}

/// The allocator masks interrupts and holds the heap until this hook
/// returns. No managed code or scheduler switch runs inside the hook.
/// The current thread, both managed stack anchors and any exception
/// stay in place. The stack maps name the slots to update when objects move.
#[cfg(target_arch = "arm")]
fn worker_collect(
    heap: &mut DeviceHeap,
    #[cfg(feature = "second-segment")] second: Option<&mut DeviceHeap>,
) -> bool {
    #[cfg(not(feature = "second-segment"))]
    let second = None;
    collect_on_main(heap, second)
}

#[cfg(target_arch = "riscv32")]
fn worker_collect(heap: &mut DeviceHeap) -> bool {
    collect_on_main(heap, None)
}

fn collect_on_main(heap: &mut DeviceHeap, second: Option<&mut DeviceHeap>) -> bool {
    check_workers();
    let s = state();
    unsafe {
        if (*s).current == 0 || FORMATTING_ON_MAIN {
            return collect_here(heap, second);
        }
        check_main::<false>(&(*s).contexts[0], (*s).current as usize);
        on_main(heap, second, ptr::addr_of!((*s).contexts[0]), collect_here)
    }
}

// Native string allocation calls the ordinary allocator directly. It can
// collect, but cannot yield. During that call the collector already has
// Main's stack and must stay below the formatter's frames.
static mut FORMATTING_ON_MAIN: bool = false;

// The RP2350's 16 KiB workers have room for the native formatter.
// Leave the original call in place there. Its allocation can still
// collect on Main's stack.
#[cfg_attr(target_arch = "arm", cfg(not(guarded_stacks)))]
type Formatter = extern "C" fn(f64) -> *mut u32;

#[cfg_attr(target_arch = "arm", cfg(not(guarded_stacks)))]
#[export_name = concat!(worker_prefix!(), "__lamella_worker_double")]
extern "C" fn double_to_string(value: f64) -> *mut u32 {
    let format: Formatter = super::lamella_double_to_string_impl;
    let s = state();
    unsafe {
        if (*s).current == 0 {
            return format(value);
        }
        check_workers();
        check_main::<true>(&(*s).contexts[0], (*s).current as usize);
        FORMATTING_ON_MAIN = true;
        let result = on_main(&value, format, ptr::addr_of!((*s).contexts[0]), format_here);
        FORMATTING_ON_MAIN = false;
        result
    }
}

#[cfg_attr(target_arch = "arm", cfg(not(guarded_stacks)))]
extern "C" fn format_here(value: &f64, format: Formatter) -> *mut u32 {
    format(*value)
}

#[cfg(target_arch = "riscv32")]
extern "C" fn collect_here(heap: &mut DeviceHeap, _: Option<&mut DeviceHeap>) -> bool {
    collect(heap)
}

#[cfg(target_arch = "arm")]
extern "C" fn collect_here(heap: &mut DeviceHeap, second: Option<&mut DeviceHeap>) -> bool {
    #[cfg(not(feature = "second-segment"))]
    let _ = second;
    collect(
        heap,
        #[cfg(feature = "second-segment")]
        second,
    )
}

// Each argument and the result must fit one register (a thin pointer
// or a bool). The type parameters keep the pointers and call paired.
// A callee-saved register holds the worker's stack pointer across the call.
// Save the return address on the worker. A managed caller can leave Main
// only word aligned. Round down for the native call without changing the
// saved context the scheduler will restore.
#[cfg(target_arch = "arm")]
#[cfg(not(guarded_stacks))]
#[unsafe(naked)]
unsafe extern "C" fn on_main<A, B, R>(
    first: A,
    second: B,
    main: *const ThreadContext,
    call: extern "C" fn(A, B) -> R,
) -> R {
    core::arch::naked_asm!(
        "push {{r4, lr}}",
        "mov r4, sp",
        "ldr r2, [r2, #{sp}]",
        "lsrs r2, r2, #3",
        "lsls r2, r2, #3",
        "mov sp, r2",
        "blx r3",
        "mov sp, r4",
        "pop {{r4, pc}}",
        sp = const core::mem::offset_of!(ThreadContext, sp),
    )
}

// The two stacks can lie in either order. As in the scheduler switch,
// clear the old limit before changing SP and install the matching limit
// before the first call on the new stack.
#[cfg(target_arch = "arm")]
#[cfg(guarded_stacks)]
#[unsafe(naked)]
unsafe extern "C" fn on_main<A, B, R>(
    first: A,
    second: B,
    main: *const ThreadContext,
    call: extern "C" fn(A, B) -> R,
) -> R {
    core::arch::naked_asm!(
        "push {{r4-r6, lr}}",
        "mov r4, sp",
        "mrs r5, MSPLIM",
        "movs r6, #0",
        "msr MSPLIM, r6",
        "ldr r6, [r2, #{sp}]",
        "bic r6, r6, #7",
        "mov sp, r6",
        "ldr r6, [r2, #{limit}]",
        "msr MSPLIM, r6",
        "blx r3",
        "movs r6, #0",
        "msr MSPLIM, r6",
        "mov sp, r4",
        "msr MSPLIM, r5",
        "pop {{r4-r6, pc}}",
        sp = const core::mem::offset_of!(ThreadContext, sp),
        limit = const core::mem::offset_of!(ThreadContext, limit),
    )
}

#[cfg(target_arch = "riscv32")]
#[unsafe(naked)]
unsafe extern "C" fn on_main<A, B, R>(
    first: A,
    second: B,
    main: *const ThreadContext,
    call: extern "C" fn(A, B) -> R,
) -> R {
    core::arch::naked_asm!(
        "addi sp, sp, -16",
        "sw ra, 12(sp)",
        "sw s0, 8(sp)",
        "mv s0, sp",
        "lw a2, {sp}(a2)",
        "andi sp, a2, -16",
        "jalr a3",
        "mv sp, s0",
        "lw s0, 8(sp)",
        "lw ra, 12(sp)",
        "addi sp, sp, 16",
        "ret",
        sp = const core::mem::offset_of!(ThreadContext, sp),
    )
}
