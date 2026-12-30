//! Runtime-support object for the AOT linked image, cross-compiled for thumbv6m and linked in on demand
//! (lamella-linker's archive path pulls only the members a program reaches). It supplies the two runtime
//! symbol groups the backend emits but does not define itself: `lamella_gc_alloc`, the device GC-alloc
//! entry, and the `__aeabi_*` soft-float helpers a `double`/`float` op lowers to.
#![no_std]
#![allow(
    clippy::not_unsafe_ptr_arg_deref,
    clippy::while_immutable_condition,
    clippy::empty_loop,
    clippy::neg_cmp_op_on_partial_ord
)]

use core::panic::PanicInfo;

/// Ends the program because Rust code in this archive panicked: the collector refusing a heap it
/// cannot walk, or any other refusal the runtime's own code makes by panicking. Prints one line on the
/// console sink, `PANIC at <file>:<line>:<column>: <message>`, then ends as [`fatal_end`] does: the
/// console ring, where the build keeps one, records the end as aborted with code 1, and the core halts.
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
    fatal_end()
}

/// The console sink as a [`core::fmt::Write`], for the message on the line a panic prints. A line
/// break is written as a space.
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
    use super::{console_put, record_fatal_stop};

    /// Stops the program when an invocation exhausts its local memory pool.
    #[no_mangle]
    pub extern "C" fn lamella_local_overflow() -> ! {
        for byte in *b"Stack overflow.\n" {
            console_put(byte);
        }
        record_fatal_stop();
        #[cfg(feature = "console-semihosting")]
        unsafe {
            // SYS_EXIT_EXTENDED reports the application exit reason and its nonzero status.
            let reason = [0x0002_0026u32, 8];
            core::arch::asm!("bkpt 0xAB", inout("r0") 0x20u32 => _, in("r1") reason.as_ptr(), options(nostack));
        }
        loop {}
    }
}

#[cfg(feature = "net")]
pub use lamella_runtime_support_net as net_support;

#[cfg(feature = "net")]
mod net_alloc {
    struct NetHeap;

    unsafe impl core::alloc::GlobalAlloc for NetHeap {
        unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
            crate::net_support::rt_alloc(layout)
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: core::alloc::Layout) {
            unsafe { crate::net_support::rt_dealloc(pointer, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: NetHeap = NetHeap;
}

#[cfg(all(feature = "own-network", not(any(feature = "network-loopback", feature = "wifi"))))]
compile_error!("`own-network` alone names no network: select `wifi`, the board's radio, or `network-loopback`");
#[cfg(all(feature = "network-loopback", feature = "wifi"))]
compile_error!("an image starts one network: select `wifi` or `network-loopback`, not both");

#[cfg(feature = "own-network")]
mod program_network {
    use super::net_support;

    /// What the image's startup runs the program through.
    type Program = extern "C" fn() -> i32;

    /// Starts the image's network in the `length` bytes at `memory`, runs `program`, ends the network, and answers what
    /// `program` answered.
    ///
    /// The image's startup enters the program through this function when the link kept it. The link keeps it for a program
    /// that opens a socket or looks up a name, because those calls refer to it (`lamella-runtime-support-net`). The memory is
    /// the image's to give, and not a static of this archive, so that the image of any other program has neither this
    /// function nor the network's memory.
    ///
    /// Nothing here waits for a connection. The program starts at once, and the network comes up beside it, in the passes
    /// that the program's socket calls and its waits give the stack.
    ///
    /// # Safety
    /// `memory` must be 8-aligned, and its `length` bytes must be writable and used by nothing else for as long as the image
    /// runs.
    #[no_mangle]
    pub unsafe extern "C" fn lamella_run_with_network(program: Program, memory: *mut u8, length: usize) -> i32 {
        unsafe { begin(memory, length) };
        let code = program();
        end();
        code
    }

    /// [`lamella_run_with_network`], with the image's TLS engine beside the network.
    ///
    /// The image's startup enters the program through this function when the link kept it, which it does for a program that
    /// can speak TLS: the calls that begin a TLS session refer to it. The memory is then larger, because the engine's state and
    /// its stack lie there too.
    ///
    /// The engine starts whether or not the network has come up, and whether or not the program will use it. A start that
    /// finds no room leaves the program without an engine, and its first TLS session throws.
    ///
    /// # Safety
    /// As for [`lamella_run_with_network`].
    #[cfg(feature = "tls-rustls")]
    #[no_mangle]
    pub unsafe extern "C" fn lamella_run_with_tls(program: Program, memory: *mut u8, length: usize) -> i32 {
        let records = records();
        unsafe {
            begin(memory, length);
            net_support::install_rustls(net_support::RustlsPlatform {
                random,
                unix_seconds: super::wall_clock::unix_seconds,
                records,
                #[cfg(feature = "tls-test-server")]
                server: Some((SECOND_RAM.wrapping_add(SESSION_RECORD_BYTES), SECOND_RAM_BYTES - SESSION_RECORD_BYTES)),
            });
        }
        let code = program();
        net_support::remove_tls();
        end();
        code
    }

    /// Gives the network its memory and starts it.
    ///
    /// # Safety
    /// As for [`lamella_run_with_network`].
    unsafe fn begin(memory: *mut u8, length: usize) {
        unsafe {
            net_support::lamella_net_rt_init_ram(memory, length);
            super::NETWORK = Some(&net_support::REACTOR);
        }
        start();
    }

    /// Ends the network, after the program.
    fn end() {
        net_support::remove_net();
        #[cfg(feature = "wifi")]
        lamella_board_support::network::end();
    }

    /// The stack's loopback, 127.0.0.1, on a clock that counts its own readings.
    #[cfg(feature = "network-loopback")]
    fn start() {
        net_support::lamella_net_support_init_loopback();
    }

    /// The board's radio. A board that has no network to give leaves the program without one, and its first socket
    /// throws.
    #[cfg(feature = "wifi")]
    fn start() {
        if let Some(network) = lamella_board_support::network::start() {
            net_support::install_net(network);
            net_support::set_now_ms(lamella_board_support::network::now_ms);
        }
    }

    /// The chip's random number generator.
    #[cfg(all(feature = "tls-rustls", feature = "wifi"))]
    use lamella_board_support::network::random;

    /// The same numbers on every run, for a test harness that has no generator. They protect nothing.
    #[cfg(all(feature = "tls-rustls", feature = "network-loopback"))]
    fn random(buffer: &mut [u8]) -> bool {
        use core::sync::atomic::{AtomicU32, Ordering};
        static DRAWN: AtomicU32 = AtomicU32::new(0);
        for byte in buffer {
            let drawn = DRAWN.load(Ordering::Relaxed).wrapping_add(1);
            DRAWN.store(drawn, Ordering::Relaxed);
            let mut mixed = drawn.wrapping_mul(0x9E37_79B9);
            mixed = (mixed ^ (mixed >> 16)).wrapping_mul(0x85EB_CA6B);
            mixed = (mixed ^ (mixed >> 13)).wrapping_mul(0xC2B2_AE35);
            *byte = (mixed ^ (mixed >> 16)) as u8;
        }
        true
    }

    /// How much of the PSRAM the records of the TLS sessions get: room for five sessions and the copies of their certificates.
    #[cfg(all(feature = "tls-rustls", feature = "wifi"))]
    const RECORD_BYTES: usize = 1024 * 1024;

    /// The memory for the records of the TLS sessions, from the board's PSRAM.
    #[cfg(all(feature = "tls-rustls", feature = "wifi"))]
    fn records() -> Option<(*mut u8, usize)> {
        unsafe { super::collector::keep_for_records(RECORD_BYTES) }
    }

    /// The second RAM of the machine that runs an RP2350 image without a board, QEMU's `musca-b1`.
    #[cfg(feature = "tls-test-server")]
    const SECOND_RAM: *mut u8 = 0x1A40_0000 as *mut u8;
    #[cfg(feature = "tls-test-server")]
    const SECOND_RAM_BYTES: usize = 512 * 1024;
    /// How much of it the records get: room for two sessions. The harness's server has the rest.
    #[cfg(feature = "tls-test-server")]
    const SESSION_RECORD_BYTES: usize = 348 * 1024;

    /// The memory for the records of the TLS sessions, where a board has its PSRAM.
    #[cfg(feature = "tls-test-server")]
    fn records() -> Option<(*mut u8, usize)> {
        Some((SECOND_RAM, SESSION_RECORD_BYTES))
    }

    /// A harness without a server of its own names no second memory: its records come from the network's.
    #[cfg(all(feature = "tls-rustls", feature = "network-loopback", not(feature = "tls-test-server")))]
    fn records() -> Option<(*mut u8, usize)> {
        None
    }
}

#[cfg(all(feature = "tls", feature = "tls-rustls"))]
compile_error!("an archive has one TLS engine: select `tls`, which is Mbed TLS, or `tls-rustls`, not both");
#[cfg(all(feature = "tls-test-server", not(feature = "network-loopback")))]
compile_error!("`tls-test-server` is for a test harness, whose network is `network-loopback`");
#[cfg(all(feature = "tls-rustls", feature = "wifi", not(feature = "psram-heap")))]
compile_error!("`tls-rustls` needs a board with a PSRAM, where the records of its sessions lie");

/// The date as the TLS engine reads it, in step with the class library's clock. A module of its own, for the reason
/// [`no_listener`] is: a program that sets its clock has this and nothing of TLS.
#[cfg(feature = "tls-rustls")]
mod wall_clock {
    #[path = "../../../../../crates/lamella-serve-core/src/tls_clock.rs"]
    mod tls_clock;

    static CLOCK: tls_clock::Mirror = tls_clock::Mirror::new();

    /// `Lamella.Runtime.Clock.WallClockChanged(utcTicks, isSet)`: the program's clock was set, or is unset again.
    #[no_mangle]
    pub extern "C" fn lamella_clock_wall_changed(utc_ticks: i64, is_set: u32) {
        CLOCK.set((is_set != 0).then_some(utc_ticks), super::lamella_clock_now_ms());
    }

    /// The date in seconds since 1970, or 0 as long as the program has not set its clock.
    pub fn unix_seconds() -> u64 {
        CLOCK.unix_seconds(super::lamella_clock_now_ms())
    }
}

/// `Lamella.Runtime.Clock.WallClockChanged` in an archive whose TLS engine, if it has one, reads no clock: nobody has to be
/// told.
#[cfg(not(feature = "tls-rustls"))]
mod no_wall_clock {
    /// See the module.
    #[no_mangle]
    pub extern "C" fn lamella_clock_wall_changed(_utc_ticks: i64, _is_set: u32) {}
}

#[cfg(feature = "link-host")]
pub use lamella_runtime_support_debug as debug_support;

#[cfg(any(
    feature = "board-raspberrypi-pico-2",
    feature = "board-raspberrypi-pico-2-w",
    feature = "board-pimoroni-pico-plus-2",
    feature = "board-pimoroni-pico-plus-2-w",
    feature = "board-adafruit-feather-rp2350-hstx",
    feature = "board-adafruit-feather-rp2350-hstx-psram",
    feature = "board-adafruit-metro-rp2350",
    feature = "board-adafruit-metro-rp2350-psram",
    feature = "board-pimoroni-pico-lipo-2",
    feature = "board-pimoroni-pico-lipo-2-xl-w",
    feature = "board-sparkfun-iot-redboard-rp2350",
    feature = "board-st-nucleo-u5a5zj-q",
    feature = "board-st-stm32f746g-disco",
    feature = "board-st-stm32f769i-disco"
))]
pub use lamella_board_support as board_support;

#[cfg(all(feature = "link-host", not(feature = "net")))]
mod link_alloc {
    struct LinkHeap;

    unsafe impl core::alloc::GlobalAlloc for LinkHeap {
        unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
            crate::debug_support::rt_alloc(layout)
        }

        unsafe fn dealloc(&self, _pointer: *mut u8, _layout: core::alloc::Layout) {}
    }

    #[global_allocator]
    static ALLOCATOR: LinkHeap = LinkHeap;
}

/// A RAM word holding the bump allocator's high-water pointer (the reset stub seeds it before the entry).
const HEAP_PTR: *mut u32 = 0x2000_0100 as *mut u32;

/// The word beside the cursor holding the heap's END -- one past the last byte the allocator may
/// hand out. The reset stub seeds it alongside [`HEAP_PTR`].
///
/// It cannot be a constant in this archive. A board's RAM extent is a board FACT -- how much SRAM,
/// which bank, what else already lives in it -- and this archive is built once per ISA for EVERY
/// board, exactly like the console sink. So the image supplies the number and the archive enforces
/// it, which is the same split the `console_sink` knob makes for the UART.
///
/// A zero end leaves no space to allocate. The provider returns null and records zero free bytes.
const HEAP_END: *mut u32 = 0x2000_0104 as *mut u32;

/// The smallest heap, in bytes, that is worth handing to the collector: the reserved null word plus
/// one header plus one payload word. Below this the band cannot hold an object at all, so the first
/// allocation would fail anyway -- and saying so at adoption names the cause instead of the symptom.
const HEAP_MIN_BYTES: usize = 12;

/// The device GC-alloc entry the AOT emits `newobj`/`box`/array-alloc calls against:
/// `lamella_gc_alloc(payload_size [r0], &TypeDesc [r1]) -> payload* [r0]`. Serves the request from
/// the image's [`lamella_gc::DeviceHeap`], laid over the band the reset stub seeded, and returns the
/// payload pointer.
///
/// Both `lamella_gc_alloc` and the registration wrapper `lamella_gc_new` reach this body.
/// Each shim saves the caller's stack pointer and return address so that the collector
/// can find the thread's roots.
///
/// The reset stub writes the base of the heap to [`HEAP_PTR`]. Startup can read that base
/// to reserve room for finalizers. Only the `DeviceHeap` tracks the next free byte.
///
/// A request that does not fit runs a collection and retries. On exhaustion the entry saves
/// the requested and available bytes for the startup code and returns null to the managed caller.
/// The stress build (feature `gc-stress`) also runs a collection before every request.
#[no_mangle]
extern "C" fn lamella_gc_alloc_impl(payload_size: u32, type_desc: *const u32) -> *mut u8 {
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
}

/// Diagnostic data for an uncaught allocation failure. The reporting function pointer keeps
/// the console diagnostic reachable in images that discard unused runtime code.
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

/// Ends the program because the heap cannot serve an allocation: prints `HEAPFULL`, the bytes the
/// allocation asked for and the bytes the heap had free, on the console sink, records a fatal stop
/// in the console ring where the build keeps one, and halts.
///
/// The line reads `HEAPFULL: asked for 40 B, 28 B free`. Both figures count header words, as the
/// heap reserves them, so they compare directly: the request did not fit in what was free. From
/// [`lamella_gc_alloc_impl`] the free figure is the one after the collection that request ran, so
/// it is what the program's live objects left. A request whose size does not fit 32 bits asks for
/// `4294967295` bytes.
///
/// A native seam cannot raise a managed exception, so this ends the way `DEADLOCK`, `LOCKFULL`,
/// `MONITOR` and `NULLLOCK` do: a word on the console, visibly wrong next to a harness's one-byte
/// verdict, and a loop that never resumes. It is exported so an allocator other than
/// [`lamella_gc_alloc_impl`] can end an exhausted heap the same way, and so a debugger halted in it
/// names the cause.
#[no_mangle]
pub extern "C" fn lamella_heap_exhausted(asked: u32, free: u32) -> ! {
    write_ascii(b"HEAPFULL: asked for ");
    write_figure(asked);
    write_ascii(b" B, ");
    write_figure(free);
    write_ascii(b" B free\n");
    fatal_end()
}

/// Writes `text` to the console sink, a byte at a time. One copy, shared by every piece of a report.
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

/// The magnitude of a double: clears the IEEE-754 sign bit. Branch-free and correct for the
/// signed-zero case (`-0.0 -> +0.0`), which a `x < 0.0 ? -x : x` select is not -- that select answers
/// `-0.0`, because `-0.0 < 0.0` is false.
///
/// **Serves two languages, which agree here rather than by coincidence**: Python's `abs(<float>)`
/// and C#'s `System.Math.Abs(double)` are the same function, and both specify the signed-zero case
/// the same way. The Python frontend emits an `Inst::PInvoke` to this; the C# AOT backend
/// synthesizes `Math.Abs`'s `[RuntimeProvided]` body as a call to it. Neither lowering can compute
/// it inline -- there is no F64 bitwise op in the IR.
#[no_mangle]
pub extern "C" fn lamella_fabs(x: f64) -> f64 {
    lamella_softmath::abs(x)
}

/// Round to the nearest integer, ties to EVEN (banker's rounding).
///
/// **Serves two languages that specify the same rule**: Python's `round(<float>)` and C#'s
/// `System.Math.Round(double)`, whose default is `MidpointRounding.ToEven`. Both give
/// `round(2.5) == 2` and `round(3.5) == 4`. The Python frontend PInvokes this for `round`; the C#
/// AOT backend synthesizes `Math.Round(double)`'s `[RuntimeProvided]` body as a call to it, so one
/// archive member serves both rather than two rounding rules being maintained in parallel.
#[no_mangle]
pub extern "C" fn lamella_rint(x: f64) -> f64 {
    lamella_softmath::round_half_to_even(x)
}

/// `System.Math.Truncate(double)` on device: the integer part, toward zero.
#[no_mangle]
pub extern "C" fn lamella_math_truncate(value: f64) -> f64 {
    lamella_softmath::truncate(value)
}

/// `System.Math.Floor(double)` on device: the largest integer not greater than `value`.
#[no_mangle]
pub extern "C" fn lamella_math_floor(value: f64) -> f64 {
    lamella_softmath::floor(value)
}

/// `System.Math.Ceiling(double)` on device: the smallest integer not less than `value`.
#[no_mangle]
pub extern "C" fn lamella_math_ceiling(value: f64) -> f64 {
    lamella_softmath::ceiling(value)
}

/// `System.Math.Max(double, double)` on device: the larger, or NaN when either operand is NaN --
/// .NET propagates NaN where IEEE `fmax` returns the other operand.
#[no_mangle]
pub extern "C" fn lamella_math_max(a: f64, b: f64) -> f64 {
    lamella_softmath::max(a, b)
}

/// `System.Math.Min(double, double)` on device: the smaller, or NaN when either operand is NaN.
#[no_mangle]
pub extern "C" fn lamella_math_min(a: f64, b: f64) -> f64 {
    lamella_softmath::min(a, b)
}

/// Ensure a growable Python list's backing has room for `needed_cap` elements, growing it if not:
/// `py_list_grow(header [r0], needed_cap [r1], element_size [r2])`. The Python frontend PInvokes this
/// at the head of every `append`, which is why the FIRST thing it does is return when the capacity
/// already suffices -- that check living here is what lets `append` lower without a branch of its own.
///
/// `header` is `[i32 len][i32 cap][ObjectRef backing]`; `backing` is a packed array `[u32 cap][elems]`.
/// Growing allocates a larger backing, copies the `len` live elements across, and updates `backing` and
/// `cap` in place, so every alias of the header sees the new storage. `element_size` is a parameter
/// because the backing does not record it; the caller knows it at compile time.
///
/// The new backing inherits the old one's TypeDesc (the word at `backing - 4`, per the GC ABI) rather
/// than a null or a fresh one, so a grown list stays exactly the kind of object the frontend allocated.
///
/// # Returns
///
/// **1** when the list has room for `needed_cap` -- whether it already did or was grown to fit.
/// **0** when the heap is exhausted, in which case NOTHING WAS CHANGED: the old backing, the old
/// capacity and `len` are exactly as they were, so a caller that reports the failure leaves a
/// coherent list behind rather than a half-grown one.
///
/// A caller may ignore the value and behave exactly as it did while this returned `()` -- which is
/// what lets the two halves of the fix land independently. But ignoring it re-opens the defect
/// below, so a caller that appends MUST branch on it.
///
/// **WHY THIS IS FALLIBLE AT ALL:** while
/// this seam was `void` it could not report exhaustion, so an append past a full heap wrote ONE PAST
/// the capacity it had asked for -- a memory-safety defect, not a formatting one. The alternative
/// considered was storing an exception tag here and letting the caller's existing after-call check
/// route it; that was refused because **setting a tag does not skip the store that follows**, so it
/// needed the same caller change while additionally making the only allocating seam in this archive
/// that raises. Every sibling here (`lamella_string_substring_impl`, `lamella_char_to_string_impl`,
/// `lamella_double_to_string_impl`) already reports exhaustion by RETURN VALUE; this rejoins them.
#[no_mangle]
pub extern "C" fn py_list_grow(header: *mut u32, needed_cap: u32, element_size: u32) -> u32 {
    unsafe {
        let cap = core::ptr::read(header.add(1));
        if cap >= needed_cap {
            return 1;
        }
        let new_cap = needed_cap.max(cap.saturating_mul(2));
        let len = core::ptr::read(header);
        let old_backing = core::ptr::read(header.add(2)) as *mut u32;
        let type_desc = core::ptr::read(old_backing.offset(-1)) as *const u32;
        let new_backing =
            lamella_gc_alloc_impl(4 + new_cap.saturating_mul(element_size), type_desc) as *mut u32;
        if new_backing.is_null() {
            return 0;
        }
        core::ptr::write(new_backing, new_cap);
        core::ptr::copy_nonoverlapping(
            old_backing.add(1) as *const u8,
            new_backing.add(1) as *mut u8,
            (len.saturating_mul(element_size)) as usize,
        );
        core::ptr::write(header.add(2), new_backing as u32);
        core::ptr::write(header.add(1), new_cap);
        1
    }
}

/// Python's `min(a, b)` for two floats: `b` when it is less than `a`, otherwise `a`.
///
/// Equal values are a tie and the tie goes to `a`; the two zeros are equal, so `min(0.0, -0.0)`
/// is `0.0` and `min(-0.0, 0.0)` is `-0.0`. No ordered comparison with a NaN is true, so a NaN
/// in either position also leaves `a` as the result: `min(nan, 1.0)` is that NaN and
/// `min(1.0, nan)` is `1.0`. The result is one of the two arguments, unchanged, so a returned
/// NaN keeps its sign and payload bits.
#[no_mangle]
pub extern "C" fn lamella_fmin(a: f64, b: f64) -> f64 {
    if b < a {
        b
    } else {
        a
    }
}

/// Python's `max(a, b)` for two floats: `b` when it is greater than `a`, otherwise `a`.
///
/// Equal values are a tie and the tie goes to `a`; the two zeros are equal, so `max(0.0, -0.0)`
/// is `0.0` and `max(-0.0, 0.0)` is `-0.0`. No ordered comparison with a NaN is true, so a NaN
/// in either position also leaves `a` as the result: `max(nan, 1.0)` is that NaN and
/// `max(1.0, nan)` is `1.0`. The result is one of the two arguments, unchanged, so a returned
/// NaN keeps its sign and payload bits.
#[no_mangle]
pub extern "C" fn lamella_fmax(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// Semihosting `SYS_WRITEC` (0x03): write one byte to the host debug console -- QEMU stdout, or a
/// probe's console on real silicon. `r0` = the op, `r1` = a pointer to the byte; the `bkpt 0xAB` is
/// trapped by the emulator/debugger. This is the device analog of the interpreter's console seam.
///
/// `#[inline(always)]` so it folds into the exported `lamella_console_write*` -- the size-tuned LTO
/// otherwise keeps it (and `write_string`) as separate internal symbols, which the archive link then
/// leaves undefined (it pulls the exported member, not each internal callee).
#[cfg(feature = "console-semihosting")]
#[inline(always)]
fn semihost_writec(byte: u8) {
    let b = byte;
    unsafe {
        core::arch::asm!(
            "bkpt 0xAB",
            inout("r0") 0x03u32 => _,
            in("r1") &b,
            options(nostack),
        );
    }
}

#[cfg(all(feature = "console-semihosting", feature = "console-board"))]
compile_error!(
    "console_sink picks ONE destination: enable at most one of `console-semihosting` and \
     `console-board` (and `console-none` to drop the bytes)"
);
#[cfg(all(feature = "console-none", any(feature = "console-semihosting", feature = "console-board")))]
compile_error!(
    "console_sink picks ONE destination: `console-none` drops the bytes, so it cannot be combined \
     with `console-semihosting` or `console-board`"
);
#[cfg(all(feature = "gc-stress", board_build))]
compile_error!("`gc-stress` is for testing on an emulator and must not be built for a board");
#[cfg(all(feature = "net", feature = "net-mock"))]
compile_error!(
    "the socket entry points have one definition each: `net` takes the net layer's, `net-mock` the \
     canned answers of the `qemu-net-recv` example, so select at most one of them"
);

/// The board's byte sink, supplied by the IMAGE rather than this archive.
///
/// A board's console is a board FACT -- which UART instance, which pins, which baud -- and this
/// archive is built once per ISA for every board, so it cannot name one. Under `console-board` the
/// image supplies this symbol and the archive routes every console byte to it. Selecting the
/// feature without providing it fails the LINK, which is the loud failure: the alternative is an
/// archive that silently picks a UART the board does not have.
#[cfg(feature = "console-board")]
unsafe extern "C" {
    fn lamella_board_console_putc(byte: u8);
}

/// The console ring's transcript size in bytes: 16 KiB on the RP2350, whose statics window is most
/// of its RAM, and on a Thumb-1 board build that asks for it (`console-ring-16k`), an STM32 board's.
#[cfg(all(feature = "console-memory", console_ring_16k))]
const CONSOLE_RING_BYTES: usize = 16 * 1024;
/// The console ring's transcript size in bytes on every other build. On a micro:bit the link lays the
/// ring among the program's statics and this archive's own, and the heap takes the RAM they leave, so
/// every byte the ring keeps is a byte the heap does not have.
#[cfg(all(feature = "console-memory", not(console_ring_16k)))]
const CONSOLE_RING_BYTES: usize = 256;

/// The console ring this build keeps.
#[cfg(feature = "console-memory")]
type ConsoleRing = lamella_console_ring::Ring<CONSOLE_RING_BYTES>;

/// The console ring a debug probe reads while the program runs: every console byte, and how the
/// program ended. All zeros, so it lies in the RAM the image's startup zeroes, unarmed until
/// [`lamella_console_arm`].
#[cfg(feature = "console-memory")]
#[no_mangle]
#[allow(non_upper_case_globals)]
pub static mut __lamella_console_log: ConsoleRing = ConsoleRing::new();

/// [`__lamella_console_log`] as a raw pointer: a debug probe reads it while the program runs, so
/// nothing here ever borrows it.
#[cfg(feature = "console-memory")]
#[inline(always)]
fn console_ring() -> *mut ConsoleRing {
    core::ptr::addr_of_mut!(__lamella_console_log)
}

/// Arms the console ring for this boot, so a reader sees the program as running before it prints
/// anything. The image's startup calls this after it has zeroed RAM and before the program's entry
/// point.
#[cfg(feature = "console-memory")]
#[no_mangle]
pub extern "C" fn lamella_console_arm() {
    unsafe { ConsoleRing::arm(console_ring()) }
}

/// Ends the console ring when the program's entry point has come back with `code`: returned with that
/// code, or aborted with code 134 when an exception was still in flight as it came back
/// (`exception_in_flight` is the image's in-flight exception word, nonzero while one is). Returns the
/// code it recorded, which an image that also stamps a result stamps. The image's startup calls this
/// once the entry point returns, and parks after it.
#[cfg(feature = "console-memory")]
#[no_mangle]
pub extern "C" fn lamella_console_finish(code: i32, exception_in_flight: u32) -> i32 {
    unsafe { ConsoleRing::finish(console_ring(), code, exception_in_flight) }
}

/// ONE console byte, to whichever sink this build selected.
///
/// Every console entry point bottoms out here, and that is the point. A sink written
/// inline at every call site, so "where does console output go" had no single answer and no place
/// to bind a different one -- which is why the ARM console was semihosting-only, and why it
/// HARDFAULTS on bare silicon with no debugger attached to service the `bkpt`.
///
/// `#[inline(always)]` so it folds into the exported `lamella_console_write*` members: the
/// size-tuned LTO would otherwise leave it a separate internal symbol, which the archive link then
/// leaves undefined (it pulls the exported member, not each internal callee).
#[inline(always)]
fn console_put(byte: u8) {
    #[cfg(feature = "console-memory")]
    unsafe {
        ConsoleRing::put(console_ring(), byte);
    }
    #[cfg(feature = "console-semihosting")]
    semihost_writec(byte);
    #[cfg(feature = "console-board")]
    unsafe {
        lamella_board_console_putc(byte);
    }
    #[cfg(not(any(feature = "console-semihosting", feature = "console-board")))]
    let _ = byte;
}

/// Ends the program because the runtime cannot go on: prints `word` on the console sink, then ends it
/// as [`fatal_end`] does. A native seam cannot raise a managed exception, so the runtime's own
/// failures end this way: a word that reads as wrong next to a harness's one-byte verdict, and a loop
/// that never resumes.
#[inline(always)]
fn fatal_stop<const N: usize>(word: [u8; N]) -> ! {
    for byte in word {
        console_put(byte);
    }
    fatal_end()
}

/// Ends the program once the console sink holds the words of its stop: records the end in the console
/// ring, where the build keeps one, as aborted with code 1, and halts.
#[inline(always)]
fn fatal_end() -> ! {
    record_fatal_stop();
    loop {}
}

#[inline(always)]
fn record_fatal_stop() {
    #[cfg(feature = "console-memory")]
    unsafe {
        ConsoleRing::end(
            console_ring(),
            lamella_console_ring::ABORTED,
            lamella_console_ring::abort::FATAL_STOP,
        );
    }
}

/// Emit one UTF-16 code unit UTF-8-encoded (BMP; a lone surrogate is emitted per-unit). The interpreter
/// likewise writes the string's code units to its console.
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

/// Writes a managed string's characters. `s` is the ObjectRef an `ldstr` produces -- a pointer at the
/// AOT string layout `[len: u32][u16 code units ...]`. A null string writes nothing.
#[inline(always)]
fn write_string(s: *const u32) {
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

/// Powers of ten from 10^19 down to 1 (10^19 < u64::MAX), in `.rodata` -- lamella-linker now lays out
/// read-only data and resolves the `.rodata` section-symbol relocation that loads this table.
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

/// Write an unsigned decimal, most-significant digit first, by repeated SUBTRACTION of powers of ten
/// (still division-free -- a `/10` would drag in compiler_builtins' 64-bit divide). Leading zeros are
/// suppressed; `0` prints `0`.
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

/// Bounds the formatted `f64` text. With G-notation (below) an extreme magnitude renders in scientific
/// form (~24 chars, e.g. `-1.7976931348623157E-308`), and an in-range value's fixed form is at most ~24
/// chars, so 64 is ample; kept generous for margin. A too-small buffer would truncate and break parity.
const F64_STR_CAP: usize = 64;

/// A `core::fmt::Write` sink into a byte slice; writes past the end are dropped (the caller sizes the buffer).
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

/// Formats `value` into `buf` EXACTLY as the interpreter's `format_double` does. Both spell out
/// `Infinity`/`-Infinity`; for the rest the interpreter's `apply_g_notation` chooses between the
/// non-scientific `to_string()` and .NET-style scientific `<mantissa>E<+/-><exp>` -- scientific iff the
/// base-10 exponent is `<= -5` or `>= 17`. We take the SAME decision from `core::fmt`'s `{:e}` (which, like
/// the interpreter, IS Rust's float formatting), so the device text stays byte-identical by construction --
/// including the notation switch at extreme magnitudes, which is where the two last diverged. Returns the length.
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

unsafe extern "C" {
    /// The AMBIENT `System.String` descriptor, one word, laid by the AOT image (`arm32.rs`'s
    /// `STRING_TYPEDESC_SYMBOL`). 0 when that build could not name `System.String`.
    ///
    /// **THIS ARCHIVE CANNOT SPELL A DESCRIPTOR SYMBOL**, which is the whole reason the word exists:
    /// the emitter qualifies a reference-owned type's symbol with the owning build's hash, so
    /// `System.String`'s name differs per image while this one does not.
    static __lamella_string_typedesc: u32;
}

/// Allocate a `[len: u32][u16 units ...]` string of `units` code units, WITH ITS OBJECT HEADER.
///
/// **THE ONE WAY THIS ARCHIVE MAKES A STRING, AND THAT IS THE POINT RATHER THAN A TIDINESS.** A seam
/// that allocated its own and passed `core::ptr::null()` as the descriptor would make a virtual call
/// through any string it produced read its vtable through a null pointer and branch to a garbage
/// PC -- a board LOCKUP, not a wrong answer. A seam that produces a string calls this, and then it
/// cannot get it wrong, because naming the descriptor is this function's job and not the seam's.
///
/// `None` (a null return) when the ambient descriptor is 0 -- a build that could not name
/// `System.String` at all. **Every caller already treats a null string as the empty string**, so such
/// an image degrades to empty text rather than hanging. That path is unreachable once the emitter
/// refuses such a build on the host, and it is kept because a degradation that is dead is still
/// cheaper than a hang that is not.
///
/// A length that overflows or exceeds the available heap ends the program through the native
/// allocation failure reporter.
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

/// `System.String.Substring(start, len)` on device: allocate a fresh `[len: u32][u16 units ...]` string
/// and copy `len` code units starting at index `start` from the source string `s` (the same layout an
/// `ldstr`/heap string presents). No bounds check -- an in-range call matches the interpreter exactly; the
/// .NET `ArgumentOutOfRangeException` for an out-of-range range is a program contract, not raised on device.
/// Backs `String.Substring` and, through it, `Trim`/`TrimStart`/`TrimEnd`/`Remove`.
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
            core::ptr::write(dst.add(i as usize), core::ptr::read_volatile(src.add((start + i) as usize)));
        }
    }
    obj
}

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

/// `System.Double.ToString()` on device: format `value` (byte-identical to the interpreter) and return a
/// managed string -- a GC-allocated `[len: u32][u16 code units ...]` blob, the same layout `ldstr` produces
/// and every string reader / `Console.Write(string)` consumes (each ASCII digit widens to one code unit).
/// The AOT synthesizes `Double.ToString`'s `[RuntimeProvided]` body to call this, and the managed
/// `Console.Write/WriteLine(double)` = `Write(value.ToString())` reaches it in turn. The header word at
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

/// The `System.Console` output primitives the AOT backend synthesizes `[RuntimeProvided]` bodies against.
/// Each writes one value with NO terminator; `WriteLine` is the value writer followed by
/// [`lamella_console_newline`]. Formatting matches the interpreter / .NET: signed/unsigned decimal,
/// `Boolean.ToString` = `True`/`False`, a `char` = its UTF-16 code unit.
#[no_mangle]
pub extern "C" fn lamella_console_write(s: *const u32) {
    write_string(s);
}

/// The ONE byte-oriented console sink: write `len` raw bytes from `ptr` to this target's debug
/// channel. The AOT's `Debug.WriteLine` / `Console.WriteLine(int)` intrinsics format front-end-side
/// and call THIS, so a new target (or a new RISC-V ISA profile) is a new implementation of the same
/// symbol with no front-end change. Byte-oriented because every console is a byte channel -- it also
/// lets one symbol carry both a literal blob and formatted digits.
///
/// Distinct from the utf16 [`lamella_console_write`] above, which stays the corlib
/// `Console.Write(string)` path over the `[len][utf16]` layout; the two are different ABIs and must
/// not share a symbol name. Both bottom out in the same [`console_put`], so which DESTINATION they
/// reach is the `console_sink` build knob's answer and never this function's: a byte seam that went
/// straight to semihosting would be a second, unknobbed console -- which is exactly what it was
/// when this and the sink knob first met in a merge, and it did not even compile without
/// `console-semihosting` selected.
#[no_mangle]
pub extern "C" fn lamella_console_write_bytes(ptr: *const u8, len: usize) {
    for i in 0..len {
        console_put(unsafe { *ptr.add(i) });
    }
}

#[no_mangle]
pub extern "C" fn lamella_console_write_i32(v: i32) {
    write_idec(v as i64);
}

#[no_mangle]
pub extern "C" fn lamella_console_write_u32(v: u32) {
    write_udec(v as u64);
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

/// Name resolution in an image built WITHOUT the net layer, in a module of its own for the reason
/// [`collector`] is: code in the crate root shares a codegen unit with symbols every image links, and
/// grew each of them by 16 B there.
#[cfg(not(feature = "net"))]
mod no_resolver {
    /// There is no resolver, so every name fails and `Dns` throws `SocketException`, as it does
    /// wherever nothing answers. Not a mock -- an honest answer. It exists so a program whose `Dns`
    /// call only ever sees IP literals (which never reach the resolver) still links; the net layer's
    /// real `lamella_net_resolve_host` replaces it under `net`.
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


/// The managed `Socket`'s error sentinel (`SockError`), which an archive without the net layer
/// answers to each socket entry point that returns a handle or a byte count: there is no stack, so
/// each answers as `lamella-runtime-support-net` does when no stack is installed (its local port -1,
/// and a close does nothing). The class library's `Socket` (`corlib/System/Net/Sockets/Socket.cs`)
/// throws SocketException on the sentinel, as `Dns` does on [`no_resolver`]'s answer: the exception
/// .NET documents for a socket error (.NET API reference, `Socket.Connect(EndPoint)`, Exceptions:
/// "An error occurred when attempting to access the socket."). Signatures mirror that crate's: a
/// socket buffer is `(buf*, len)` with the offset already folded into `buf*`, and an address is
/// `(addr*, addr_len)`.
#[cfg(not(feature = "net"))]
const NO_NETWORK: i32 = -2;

/// `Socket.ReceivePoll` without the net layer: no socket is open ([`NO_NETWORK`]).
#[cfg(not(any(feature = "net", feature = "net-mock")))]
#[no_mangle]
pub extern "C" fn lamella_net_recv_poll(_handle: i32, _buf_ptr: *mut u8, _len: i32) -> i32 {
    NO_NETWORK
}

/// `Socket.SendPoll` without the net layer: no socket is open ([`NO_NETWORK`]).
#[cfg(not(any(feature = "net", feature = "net-mock")))]
#[no_mangle]
pub extern "C" fn lamella_net_send_poll(_handle: i32, _buf_ptr: *const u8, _len: i32) -> i32 {
    NO_NETWORK
}

/// `Socket.ConnectStart` without the net layer: there is no stack to open a socket on
/// ([`NO_NETWORK`]).
#[cfg(not(any(feature = "net", feature = "net-mock")))]
#[no_mangle]
pub extern "C" fn lamella_net_connect_start(_addr_ptr: *const u8, _addr_len: i32, _port: i32) -> i32 {
    NO_NETWORK
}

/// `Socket.ConnectPoll` without the net layer: no socket is connecting ([`NO_NETWORK`]).
#[cfg(not(any(feature = "net", feature = "net-mock")))]
#[no_mangle]
pub extern "C" fn lamella_net_connect_poll(_handle: i32) -> i32 {
    NO_NETWORK
}

/// `Socket.AcceptPoll` without the net layer: no socket is listening ([`NO_NETWORK`]).
#[cfg(not(any(feature = "net", feature = "net-mock")))]
#[no_mangle]
pub extern "C" fn lamella_net_accept_poll(_handle: i32) -> i32 {
    NO_NETWORK
}

/// `Socket.LocalPort` without the net layer: no socket is bound, so no port, as the net layer
/// answers for one.
#[cfg(not(any(feature = "net", feature = "net-mock")))]
#[no_mangle]
pub extern "C" fn lamella_net_local_port(_handle: i32) -> i32 {
    -1
}

/// `Socket.CloseSocket` without the net layer: nothing to close.
#[cfg(not(any(feature = "net", feature = "net-mock")))]
#[no_mangle]
pub extern "C" fn lamella_net_close(_handle: i32) {}

/// `Socket.ListenStart` without the net layer: there is no stack to listen on, so a listener's
/// `Start` throws SocketException ([`NO_NETWORK`]), the exception .NET documents for it (.NET API
/// reference, `TcpListener.Start()`, Exceptions: SocketException). A module of its own, so the crate
/// root's codegen unit, which every image links, is unchanged.
#[cfg(not(any(feature = "net", feature = "net-mock")))]
mod no_listener {
    /// See the module.
    #[no_mangle]
    pub extern "C" fn lamella_net_listen_start(_addr: *const u8, _addr_len: u32, _port: u32, _backlog: i32) -> i32 {
        super::NO_NETWORK
    }
}

/// The entry points of a datagram socket and of a receive's timeout without the net layer. A module of
/// its own, for the reason [`no_listener`] is.
#[cfg(not(any(feature = "net", feature = "net-mock")))]
mod no_datagrams {
    /// `Socket.SetRecvTimeout`: no socket is open, so nothing waits.
    #[no_mangle]
    pub extern "C" fn lamella_net_set_recv_timeout(_handle: i32, _millis: i32) {}

    /// `Socket.UdpBind`: there is no stack to bind on, so `Socket.Bind` throws SocketException
    /// ([`super::NO_NETWORK`]).
    #[no_mangle]
    pub extern "C" fn lamella_net_udp_bind(_addr: *const u8, _addr_len: u32, _port: u32) -> i32 {
        super::NO_NETWORK
    }

    /// `Socket.UdpMaxDatagram`: 65,536, room for every UDP payload, the class library's own answer
    /// where nothing answers for it (`corlib/System/Net/Sockets/Socket.cs`).
    #[no_mangle]
    pub extern "C" fn lamella_net_udp_max_datagram(_handle: i32) -> i32 {
        65_536
    }
}

/// The TLS entry points of an archive built without a TLS engine (features `tls` and `tls-rustls`), which every
/// board's archive is: each answers as the TLS layer of `lamella-runtime-support-net` does with no
/// engine installed, so the class library's `SslStream` (`corlib/System/Net/Security/SslStream.cs`)
/// throws AuthenticationException. A program that names TLS without reaching it -- an `http`
/// request, whose `HttpWebRequest` also holds the `https` path -- links, and fails as its connection
/// does, with the WebException .NET documents (.NET API reference, `HttpWebRequest.GetResponse()`,
/// Exceptions: "An error occurred while processing the request."). A module of its own, for the
/// reason [`no_listener`] is.
#[cfg(not(any(feature = "tls", feature = "tls-rustls")))]
mod no_tls {
    /// `TlsNative.DefaultStack`: the stack the TLS layer names when it has no engine.
    #[no_mangle]
    pub extern "C" fn lamella_tls_default_stack() -> i32 {
        1
    }

    /// `TlsNative.ClientConfig`: no engine to configure.
    #[no_mangle]
    pub extern "C" fn lamella_tls_client_config(_stack: i32, _verify: i32, _protocols: i32) -> i32 {
        -1
    }

    /// `TlsNative.ClientConfigIdentity`: no engine to configure.
    #[no_mangle]
    pub extern "C" fn lamella_tls_client_config_identity(
        _stack: i32,
        _verify: i32,
        _protocols: i32,
        _chain: *const u8,
        _chain_len: u32,
        _key: *const u8,
        _key_len: u32,
    ) -> i32 {
        -1
    }

    /// `TlsNative.CheckIdentity`: nothing is checked.
    #[no_mangle]
    pub extern "C" fn lamella_tls_check_identity(
        _chain: *const u8,
        _chain_len: u32,
        _key: *const u8,
        _key_len: u32,
    ) -> i32 {
        0
    }

    /// `TlsNative.ClientNew`: no engine to open a session on.
    #[no_mangle]
    pub extern "C" fn lamella_tls_client_new(_config: i32, _host: *const u16, _host_len: u32) -> i32 {
        -1
    }

    /// `TlsNative.ServerConfig`: no engine here serves.
    #[no_mangle]
    pub extern "C" fn lamella_tls_server_config(
        _stack: i32,
        _identity: *const u8,
        _identity_len: u32,
        _password: *const u16,
        _password_len: u32,
    ) -> i32 {
        -2
    }

    /// `TlsNative.ServerNew`: no engine to open a session on.
    #[no_mangle]
    pub extern "C" fn lamella_tls_server_new(_config: i32) -> i32 {
        -1
    }

    /// `TlsNative.Process`: the session's state is `Error` (3).
    #[no_mangle]
    pub extern "C" fn lamella_tls_process(_tls: i32) -> i32 {
        3
    }

    /// `TlsNative.WantsWrite`: nothing to write.
    #[no_mangle]
    pub extern "C" fn lamella_tls_wants_write(_tls: i32) -> i32 {
        0
    }

    /// `TlsNative.WriteTls`: no bytes produced.
    #[no_mangle]
    pub extern "C" fn lamella_tls_write_tls(_tls: i32, _out: *mut u8, _len: u32) -> i32 {
        0
    }

    /// `TlsNative.ReadTls`: no bytes taken.
    #[no_mangle]
    pub extern "C" fn lamella_tls_read_tls(_tls: i32, _input: *const u8, _len: u32) -> i32 {
        0
    }

    /// `TlsNative.ReadPlain`: the peer has closed (-2).
    #[no_mangle]
    pub extern "C" fn lamella_tls_read_plain(_tls: i32, _out: *mut u8, _len: u32) -> i32 {
        -2
    }

    /// `TlsNative.WritePlain`: no bytes taken.
    #[no_mangle]
    pub extern "C" fn lamella_tls_write_plain(_tls: i32, _input: *const u8, _len: u32) -> i32 {
        0
    }

    /// `TlsNative.PeerCert`: no certificate.
    #[no_mangle]
    pub extern "C" fn lamella_tls_peer_cert(_tls: i32, _out: *mut u8, _len: u32) -> i32 {
        0
    }

    /// `TlsNative.PeerAlert`: no peer sent one.
    #[no_mangle]
    pub extern "C" fn lamella_tls_peer_alert(_tls: i32) -> i32 {
        -1
    }

    /// `TlsNative.SessionFlags`: no report on a certificate.
    #[no_mangle]
    pub extern "C" fn lamella_tls_session_flags(_tls: i32) -> i32 {
        0
    }

    /// `TlsNative.CloseNotify`: nobody to tell.
    #[no_mangle]
    pub extern "C" fn lamella_tls_close_notify(_tls: i32) {}

    /// `TlsNative.CloseTls`: nothing to close.
    #[no_mangle]
    pub extern "C" fn lamella_tls_close(_tls: i32) {}
}

/// Canned socket answers for the `qemu-net-recv` example (feature `net-mock`, which no board's
/// archive selects): it checks the `(ptr, len)` marshalling, the offset fold and the extern's
/// resolution against fixed answers, with no stack and no peer. Signatures as
/// `lamella-runtime-support-net`'s.
#[cfg(feature = "net-mock")]
mod canned {
    /// `recv_poll(handle, buf*, len)`: writes one canned byte (`40`) at `buf*` and reports 2 bytes
    /// read. `buf*` is already the element pointer at the offset, so `s.Receive(buf)` then reads
    /// `buf[0] + n = 40 + 2 = 42` -- wrong unless the seam produced `arr + 4 + offset` and the `i32`
    /// return marshalled back. Ignores `handle` and `len`.
    #[no_mangle]
    pub extern "C" fn lamella_net_recv_poll(_handle: i32, buf_ptr: *mut u8, _len: i32) -> i32 {
        unsafe {
            core::ptr::write_volatile(buf_ptr, 40u8);
        }
        2
    }

    /// `send_poll(handle, buf*, len)`: accepts everything, reporting `len` bytes sent.
    #[no_mangle]
    pub extern "C" fn lamella_net_send_poll(_handle: i32, _buf_ptr: *const u8, len: i32) -> i32 {
        len
    }

    /// `Socket.ConnectStart`: accepts any address, returning handle 0.
    #[no_mangle]
    pub extern "C" fn lamella_net_connect_start(_addr_ptr: *const u8, _addr_len: i32, _port: i32) -> i32 {
        0
    }

    /// `Socket.ConnectPoll`: reports connected (0).
    #[no_mangle]
    pub extern "C" fn lamella_net_connect_poll(_handle: i32) -> i32 {
        0
    }

    /// `Socket.ListenStart`: accepts any address, returning handle 0, as `ConnectStart` does, so
    /// the canned set answers every socket entry point the AOT seam table names.
    #[no_mangle]
    pub extern "C" fn lamella_net_listen_start(_addr: *const u8, _addr_len: u32, _port: u32, _backlog: i32) -> i32 {
        0
    }

    /// `Socket.AcceptPoll`: reports a canned connected-socket handle (1).
    #[no_mangle]
    pub extern "C" fn lamella_net_accept_poll(_handle: i32) -> i32 {
        1
    }

    /// `Socket.LocalPort`: a fixed ephemeral port.
    #[no_mangle]
    pub extern "C" fn lamella_net_local_port(_handle: i32) -> i32 {
        54321
    }

    /// `Socket.CloseSocket`: nothing to close.
    #[no_mangle]
    pub extern "C" fn lamella_net_close(_handle: i32) {}

    /// `Socket.SetRecvTimeout`: no canned receive waits.
    #[no_mangle]
    pub extern "C" fn lamella_net_set_recv_timeout(_handle: i32, _millis: i32) {}

    /// `Socket.UdpBind`: no canned datagrams, so a bind fails.
    #[no_mangle]
    pub extern "C" fn lamella_net_udp_bind(_addr: *const u8, _addr_len: u32, _port: u32) -> i32 {
        super::NO_NETWORK
    }

    /// `Socket.UdpMaxDatagram`: room for every UDP payload.
    #[no_mangle]
    pub extern "C" fn lamella_net_udp_max_datagram(_handle: i32) -> i32 {
        65_536
    }
}
#[cfg(feature = "net-mock")]
use canned::{lamella_net_accept_poll, lamella_net_connect_poll, lamella_net_recv_poll, lamella_net_send_poll};

/// Never called -- it exists only to force the soft-float helpers a float method references into this
/// archive from `compiler_builtins`, so lamella-linker can pull whichever a given program reaches:
/// `__aeabi_dmul`/`dsub`/`dadd`/`dcmpeq`/`dcmplt`, `__aeabi_fcmpeq`, and the int<->float conversions a
/// `conv.r8`/`conv.r4`/`conv.r.un` lowers to (`i2d`/`l2d`/`f2d`, `d2f`/`l2f`, unsigned `ui2d`/`ul2d`).
#[allow(clippy::eq_op)]
#[no_mangle]
pub extern "C" fn __lamella_force_softfloat(a: f64, b: f64, c: f32, i: i32, l: i64) -> i32 {
    let m = a * b;
    let s = a - b;
    let p = a + b;
    let ci = i as f64;
    let cl = l as f64;
    let cf = c as f64;
    let cd = a as f32;
    let ll = l as f32;
    let ui = (i as u32) as f64;
    let ul = (l as u64) as f64;
    ((a == b) as i32)
        + ((a < b) as i32)
        + ((c == c) as i32)
        + (m as i32)
        + (s as i32)
        + (p as i32)
        + (ci as i32)
        + (cl as i32)
        + (cf as i32)
        + (cd as i32)
        + (ll as i32)
        + (ui as i32)
        + (ul as i32)
}


/// A saved thread context: r4-r11 (callee-saved), then SP, then the resume address (LR). Laid out to
/// match [`lamella_thread_switch`]'s stores: `saved[0..8]` = r4..r11 at byte offsets 0..32, `sp` at 32,
/// `lr` at 36. A fresh thread is built with `sp` = its stack top and `lr` = its entry (Thumb bit set).
/// Where the stacks have a limit, it is the word at 40.
#[repr(C)]
struct ThreadContext {
    saved: [u32; 8],
    sp: u32,
    lr: u32,
    /// The lowest address the thread's stack may reach, which the switch gives the core as the limit of its
    /// stack pointer (`MSPLIM`), or 0 for none. A push past it faults and writes nothing.
    #[cfg(guarded_stacks)]
    limit: u32,
}

impl ThreadContext {
    /// A thread that starts at `lr` on an empty stack, from `sp` down to `limit`.
    const fn starting(sp: u32, lr: u32, limit: u32) -> Self {
        #[cfg(not(guarded_stacks))]
        let _ = limit;
        ThreadContext {
            saved: [0; 8],
            sp,
            lr,
            #[cfg(guarded_stacks)]
            limit,
        }
    }
}

/// The switch's step onto the next thread's stack, with r2 = its SP and r1 = the address of its limit.
#[cfg(guarded_stacks)]
macro_rules! take_the_next_stack {
    () => {
        "movs  r4, #0\nmsr   MSPLIM, r4\nmov   sp, r2\nldr   r4, [r1]\nmsr   MSPLIM, r4"
    };
}
#[cfg(not(guarded_stacks))]
macro_rules! take_the_next_stack {
    () => {
        "mov   sp, r2"
    };
}

core::arch::global_asm!(
    ".syntax unified",
    ".thumb",
    ".global lamella_thread_switch",
    ".thumb_func",
    ".type  lamella_thread_switch, %function",
    "lamella_thread_switch:",
    "mov   r2, sp",
    "mov   r3, lr",
    "stmia r0!, {{r4-r7}}",
    "mov   r4, r8",
    "mov   r5, r9",
    "mov   r6, r10",
    "mov   r7, r11",
    "stmia r0!, {{r4-r7}}",
    "stmia r0!, {{r2-r3}}",
    "adds  r1, #16",
    "ldmia r1!, {{r4-r7}}",
    "mov   r8, r4",
    "mov   r9, r5",
    "mov   r10, r6",
    "mov   r11, r7",
    "ldmia r1!, {{r2-r3}}",
    take_the_next_stack!(),
    "subs  r1, #40",
    "ldmia r1!, {{r4-r7}}",
    "bx    r3",
    ".size  lamella_thread_switch, . - lamella_thread_switch",
);

extern "C" {
    fn lamella_thread_switch(save: *mut ThreadContext, restore: *const ThreadContext);
}

const CTX_MAIN: *mut ThreadContext = 0x2000_2000 as *mut ThreadContext;
const CTX_WORKER: *mut ThreadContext = 0x2000_2040 as *mut ThreadContext;
const PING_COUNT: *mut u32 = 0x2000_2080 as *mut u32;
const WORKER_STACK_TOP: u32 = 0x2000_2500;

/// The worker green thread: on each turn bump the shared counter, then yield back to main. It never
/// returns (a green thread runs until the scheduler drops it); the loop parks via the switch.
extern "C" fn worker_entry() -> ! {
    loop {
        unsafe {
            let n = core::ptr::read_volatile(PING_COUNT);
            core::ptr::write_volatile(PING_COUNT, n.wrapping_add(1));
            lamella_thread_switch(CTX_WORKER, CTX_MAIN);
        }
    }
}

/// A self-contained proof of the context switch: spawn one worker green thread and ping-pong with it 21
/// times. `main` keeps a running `sum` LIVE across each switch (so a broken save/restore of the caller's
/// callee-saved regs corrupts it), and the worker bumps `PING_COUNT` on its own stack (so a broken SP or
/// resume address faults). Returns `sum + PING_COUNT` = 21 + 21 = **42** iff both register sets and both
/// stacks round-tripped every switch. The boot harness prints '1' on 42.
#[no_mangle]
pub extern "C" fn lamella_thread_pingpong_demo() -> u32 {
    unsafe {
        core::ptr::write_volatile(PING_COUNT, 0);
        core::ptr::write(
            CTX_WORKER,
            ThreadContext::starting(WORKER_STACK_TOP & !7, (worker_entry as *const () as usize as u32) | 1, 0),
        );
        let mut sum = 0u32;
        for _ in 0..21 {
            sum = sum.wrapping_add(1);
            lamella_thread_switch(CTX_MAIN, CTX_WORKER);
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

// A direct archive link uses its boot layout. A board link fills both
// words from the RAM plan. Read them at run time even with LTO.
#[cfg(guarded_stacks)]
const DEFAULT_WORKERS: stack_plan::WorkerStacks = stack_plan::ARM_GUARDED;
#[cfg(all(not(guarded_stacks), feature = "net"))]
const DEFAULT_WORKERS: stack_plan::WorkerStacks = stack_plan::ARM_NETWORK;
#[cfg(all(not(guarded_stacks), not(feature = "net")))]
const DEFAULT_WORKERS: stack_plan::WorkerStacks = stack_plan::ARM_EMULATOR;

const MAIN_FLOOR: u32 = DEFAULT_WORKERS.end();
const CALLBACK_LIMIT: *mut u32 = stack_plan::ARM_CALLBACK_LIMIT as *mut u32;
#[export_name = "__lamella_worker_stacks"]
static WORKER_STACKS: stack_plan::WorkerStacks = DEFAULT_WORKERS;

fn worker_stacks() -> stack_plan::WorkerStacks {
    unsafe { core::ptr::read_volatile(&WORKER_STACKS) }
}

fn worker_stack_top(place: usize) -> u32 {
    worker_stacks().top(place)
}

/// Why a parked thread is waiting, for the reactor block point below. Mirrors
/// `lamella_cil_runtime::reactor::WaitReason` (the interp's shipping set) plus a `NotParked` slot so the
/// per-thread array needs no `Option`. A `Join`/`Monitor`-lock park is woken by hand-off, not the
/// reactor, so it is simply `NotParked` here (the runnable bit stays clear until `wake`). So is a
/// thread asleep for good, which nothing wakes: it is marked in [`Scheduler::asleep_forever`] instead.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ParkReason {
    /// Runnable or lock/join-blocked -- not on the reactor's timer/socket set.
    NotParked,
    /// `Thread.Sleep` until this monotonic-millisecond deadline.
    Sleep(u64),
    /// A socket op returned WouldBlock; parked until this handle is ready.
    Io(u32),
    /// The same, and no longer than this monotonic-millisecond deadline: a receive with a timeout.
    IoUntil(u32, u64),
}

macro_rules! scheduler_state {
    () => {
/// The zero-initialized [`SCHED_STATE`] holds each thread's context, GC
/// anchors, reason for parking and managed entry point. The scheduler
/// tracks the running place and the sets of runnable and finished threads.
///
/// LAYOUT CONTRACT (the anchor shims read these by offset): every field up to and including
/// `anchor_pc` is `repr(C)`-deterministic. The shims take each offset from `offset_of!` rather than
/// from a number written into the assembly, so the contract is checked by the compiler.
/// `parks` (a Rust enum, unspecified layout) and everything after it are Rust-only.
#[repr(C)]
struct Scheduler {
    contexts: [ThreadContext; PLACES],
    /// The scheduler scans this many places, including any vacant
    /// worker places before the finalizer.
    count: u32,
    current: u32,
    runnable: u32,
    /// The managed-frame ANCHOR the GC stack walk starts from (design sec 2.3 refinement 1): the
    /// SP at the thread's last managed->runtime seam call. Written by the asm entry shim of every
    /// anchor seam ([`ANCHOR-SEAM shims`](self) below); a switched-away thread's SAVED context PC
    /// points into Rust code, so the walk must start here instead.
    anchor_sp: [u32; PLACES],
    /// The anchor's PC twin: the seam call's return address -- a PC inside the innermost MANAGED
    /// frame (the caller of the seam), which the walker matches against a method record. 0 = the
    /// thread has never crossed an anchor seam (no managed frames to walk; its entry argument is
    /// rooted globally via `entry_args`).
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
    /// Each caller has one bit for the result of its last timed join or timed wait for a lock.
    join_timeouts: u32,
}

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

/// The one scheduler, zero-initialized so that it is `.bss`: the linker places it in the statics
/// window beside the managed statics, and a boot path clears that window before managed code runs.
/// All-zero is the designed initial state -- `count == 0` means "never used", and
/// [`sched_ensure_init`] turns it into a live thread 0.
static mut SCHED_STATE: core::mem::MaybeUninit<Scheduler> = core::mem::MaybeUninit::zeroed();

/// [`SCHED_STATE`] as a raw pointer. No reference to the `static mut` itself is ever formed; each
/// caller reborrows through this for exactly as long as it holds the scheduler.
#[inline(always)]
fn sched() -> *mut Scheduler {
    core::ptr::addr_of_mut!(SCHED_STATE).cast()
}
    };
}

/// The scheduler demos' shared counter, zero-initialized for the same reason as [`SCHED_STATE`].
static mut SCHED_COUNTER_CELL: u32 = 0;

#[inline(always)]
fn sched_counter() -> *mut u32 {
    core::ptr::addr_of_mut!(SCHED_COUNTER_CELL)
}

macro_rules! emit_anchor {
    ($prefix:literal, $name:literal) => {
        core::arch::global_asm!(
            ".syntax unified",
            ".thumb",
            concat!(".global ", $prefix, $name),
            ".thumb_func",
            concat!(".type ", $prefix, $name, ", %function"),
            concat!($prefix, $name, ":"),
            "push {{r0-r3}}",
            "ldr  r0, ={sched}+{current}",
            "ldr  r0, [r0]",
            "lsls r0, r0, #2",
            "ldr  r1, ={sched}+{anchor_sp}",
            "adds r1, r0",
            "mov  r2, sp",
            "adds r2, #16",
            "str  r2, [r1, #0]",
            "mov  r2, lr",
            "str  r2, [r1, #{pc_from_sp}]",
            concat!("ldr  r3, =", $name, "_impl"),
            "movs r0, #1",
            "orrs r3, r0",
            "mov  r12, r3",
            "pop  {{r0-r3}}",
            "bx   r12",
            ".ltorg",
            concat!(".size ", $prefix, $name, ", . - ", $prefix, $name),
            sched = sym SCHED_STATE,
            current = const core::mem::offset_of!(Scheduler, current),
            anchor_sp = const core::mem::offset_of!(Scheduler, anchor_sp),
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
anchor_seam_shim!("lamella_thread_connect_poll");
anchor_seam_shim!("lamella_thread_accept_poll");
anchor_seam_shim!("lamella_thread_send_poll");
anchor_seam_shim!("lamella_thread_recv_poll");
anchor_seam_shim!("lamella_thread_udp_send_to");
anchor_seam_shim!("lamella_thread_udp_receive_from");
anchor_seam_shim!("lamella_gc_alloc");
anchor_seam_shim!("lamella_monitor_enter");
anchor_seam_shim!("lamella_monitor_wait");
anchor_seam_shim!("lamella_monitor_wait_timeout");
anchor_seam_shim!("lamella_monitor_try_enter_timeout");
anchor_seam_shim!("lamella_initializer_wait");
anchor_seam_shim!("lamella_string_substring");
anchor_seam_shim!("lamella_string_repeat");
anchor_seam_shim!("lamella_char_to_string");
anchor_seam_shim!("lamella_double_to_string");
anchor_seam_shim!("lamella_single_to_string");
anchor_seam_shim!("lamella_double_to_fixed");
anchor_seam_shim!("lamella_double_to_exponential");
anchor_seam_shim!("lamella_gc_walk_roots");
anchor_seam_shim!("lamella_gc_count_roots");
    };
}

macro_rules! scheduler_queue {
    () => {
/// The next runnable thread after `from`, round-robin; `from` itself if nothing else is ready.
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

/// Yield the CPU: pick the next runnable thread and switch to it (a no-op if the caller is the only one
/// runnable). The caller resumes here on its next turn, its callee-saved state restored by the switch.
unsafe fn sched_yield() {
    let s = &mut *sched();
    let from = s.current as usize;
    let next = sched_next_runnable(s, from);
    if next == from {
        return;
    }
    s.current = next as u32;
    swap_in_flight(s, from, next);
    lamella_thread_switch(&mut s.contexts[from], &s.contexts[next]);
}

/// End the current thread: clear its runnable bit, set its done bit (what a Join waits on), and switch
/// away for good (its context is abandoned into a scratch save nothing reads). With nothing else
/// runnable the exiting thread drives the reactor block point until a parked thread wakes (its own
/// stack hosts that wait -- still valid, nothing reclaims stacks; switching to a stale saved context
/// instead would re-run dead code). Never returns -- a cleared thread is never scheduled again.
unsafe fn sched_exit() -> ! {
    let s = &mut *sched();
    let cur = s.current as usize;
    s.runnable &= !(1u32 << cur);
    s.done |= 1u32 << cur;
    loop {
        if s.runnable != 0 {
            let next = sched_next_runnable(s, cur);
            s.current = next as u32;
            let mut dead = ThreadContext::starting(0, 0, 0);
            swap_in_flight(s, cur, next);
            lamella_thread_switch(&mut dead, &s.contexts[next]);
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
    (*locks()).entries.iter().any(|e| e.recursion != 0 && e.owner == place)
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
    let s = &*sched();
    let place = id as usize % MAX_THREADS;
    id < 0 || s.ids[place] != id as u32 || s.done & (1u32 << place) != 0
}

/// Start a green thread running `entry` in `place`, on that place's stack from its top; add it to the ready
/// set and return its id. The place's GC anchor is cleared here (NOT in `sched_ensure_init`, which runs
/// INSIDE an anchor seam -- after the entry shim already wrote the calling thread's anchor): a thread that
/// has not run yet has no managed frames, and anchor_pc 0 is how the root walk knows to skip its stack.
unsafe fn sched_spawn(place: usize, entry: extern "C" fn() -> !) -> u32 {
    let s = &mut *sched();
    core::ptr::write(
        &mut s.contexts[place],
        ThreadContext::starting(
            worker_stack_top(place) & !7,
            (entry as *const () as usize as u32) | 1,
            worker_stack_top(place - 1),
        ),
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

/// A worker green thread: bump the shared counter by 2 and yield, seven times, then exit. The loop index
/// is per-thread state carried across each yield (so a broken save/restore corrupts the total).
extern "C" fn sched_worker() -> ! {
    unsafe {
        let mut i = 0u32;
        while i < 7 {
            let c = core::ptr::read_volatile(sched_counter());
            core::ptr::write_volatile(sched_counter(), c.wrapping_add(2));
            sched_yield();
            i += 1;
        }
        sched_exit();
    }
}

/// A self-contained proof of the cooperative scheduler: spawn THREE worker green threads and round-robin
/// with them until all have exited. Each worker bumps the shared counter 7 times by 2 on its own stack, so
/// the total is 3 * 7 * 2 = **42** iff spawn, the round-robin ready queue, per-thread stacks, per-thread
/// callee-saved state across yields, and thread exit all work. The boot harness prints '1' on 42.
#[no_mangle]
pub extern "C" fn lamella_sched_demo() -> u32 {
    unsafe {
        let s = &mut *sched();
        s.count = 1;
        s.current = 0;
        s.runnable = 1;
        core::ptr::write_volatile(sched_counter(), 0);
        for place in 1..=3 {
            sched_spawn(place, sched_worker);
        }
        while (*sched()).runnable != 1 {
            sched_yield();
        }
        core::ptr::read_volatile(sched_counter())
    }
}


#[cfg(feature = "clock-board")]
unsafe extern "C" {
    /// A board's monotonic millisecond counter, supplied by the IMAGE.
    ///
    /// A board's timebase is a board fact -- which timer peripheral, what tick rate, which
    /// prescaler -- and this archive is built once per ISA for every board, so it cannot name one.
    /// Under `clock-board` the image supplies this symbol and every timed operation here reads it.
    /// Selecting the feature without providing it fails the LINK, which is the loud failure: the
    /// alternative is an image whose `Thread.Sleep` returns at once and reports nothing.
    fn lamella_board_now_ms() -> u64;
}

/// The monotonic millisecond reading a TIMED OPERATION may rely on, or `None` where this build has
/// no real clock.
///
/// # WHY THIS IS NOT `reactor_env::now_millis`, WHICH LOOKS LIKE THE SAME QUESTION
///
/// That one answers "what time does the reactor think it is", and on the featureless build it
/// answers from a MOCK the block point advances by whatever it was asked to wait -- which is what
/// makes the self-contained demo deterministic and is exactly the wrong thing to compute a sleep
/// deadline from on real silicon. A mock clock that advances only when something sleeps reports
/// that the sleep happened; nothing did.
///
/// So this is the narrower question -- **is there a clock a deadline can be trusted to reach** --
/// and it is deliberately answered by REAL sources only.
///
/// # WHY A BOARD SYMBOL RATHER THAN THE NET STACK'S CLOCK
///
/// The wall clock is a VES-global resource, not a networking feature. The other monotonic source
/// an image can have is `lamella_net_now_ms`, which lives in the NETWORKING support crate and
/// answers 0 until a firmware registers one -- so an image with no net stack has no monotonic
/// reading through that route.
///
/// The net stack's clock is a FALLBACK: an image that registers one and selects no board clock still
/// has a monotonic reading. A firmware providing BOTH should hand the net backend the same source it
/// exports here -- then the reactor's timers and the stack's own read agree by construction rather
/// than by luck, which is the property `lamella_net_now_ms`'s own documentation asks for.
fn monotonic_now_ms() -> Option<u64> {
    #[cfg(feature = "clock-board")]
    {
        let now = unsafe { lamella_board_now_ms() };
        if now != 0 {
            return Some(now);
        }
    }
    #[cfg(all(feature = "net", not(feature = "clock-board")))]
    {
        let now = reactor_env::network().map_or(0, |stack| (stack.now_ms)());
        if now != 0 {
            return Some(now);
        }
    }
    None
}

/// The monotonic millisecond read an AOT image's managed clock reaches, in milliseconds since some
/// origin this archive does not define.
///
/// # WHY THE COMPILED CODE CALLS THIS AND NOT THE BOARD SYMBOL DIRECTLY
///
/// `Lamella.Runtime.Clock.MonotonicMilliseconds` is `[RuntimeProvided]`, and the back end
/// synthesizes a call to whatever names the clock. If that call named `lamella_board_now_ms`, then
/// EVERY image using `DateTime` would fail to link unless its board supplied one -- turning a
/// documented degradation into a build error for programs that never asked for a clock.
///
/// So the compiled code calls THIS, and the archive decides where the reading comes from: the
/// board's counter where `clock-board` is selected, the net stack's where it is not, and `0` where
/// neither exists. **The feature question stays inside the archive**, which is the same shape as the
/// console sink -- one entry point, a build-time choice behind it, and nothing in the emitted code
/// that names a peripheral.
///
/// `0` means "no clock", which is what the managed side reads as an unset clock: `DateTime.UtcNow`
/// answers the epoch and `Clock.IsSet()` stays false. That is the documented no-clock behavior and
/// it is the honest one -- a program with no timebase should not be told a plausible time.
#[no_mangle]
extern "C" fn lamella_clock_now_ms() -> u64 {
    monotonic_now_ms().unwrap_or(0)
}

extern "C" {
    /// The bus table of the board the build names, as the AOT link lays it: a STRONG
    /// `lamella_board_buses` over the table's words when the build names a board with one, or else
    /// the WEAK one-word default below, whose first word is not the table's `LBUS` header -- no
    /// table, so every bus is absent. `Lamella.Hardware.BoardBuses` reads it through the two entries
    /// after it.
    #[link_name = "lamella_board_buses"]
    static BOARD_BUSES: u32;
}

core::arch::global_asm!(
    ".weak lamella_board_buses",
    ".align 2",
    ".type lamella_board_buses, %object",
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

/// Mock monotonic clock (ms) for the self-contained reactor demo; the `net` build reads the real clock
/// seam. Zero-initialized, so it is `.bss` in the statics window a boot path clears -- the clock
/// starts at zero, which is the no-clock answer, rather than at whatever RAM held.
#[cfg(not(feature = "net"))]
static mut REACTOR_NOW_CELL: u64 = 0;
/// The one socket handle the mock poll reports ready (0 = none); the `net` build calls the real
/// network poll. Zero-initialized for the same reason as [`REACTOR_NOW_CELL`].
#[cfg(not(feature = "net"))]
static mut REACTOR_NET_READY_CELL: u32 = 0;

#[cfg(not(feature = "net"))]
#[inline(always)]
fn reactor_now() -> *mut u64 {
    core::ptr::addr_of_mut!(REACTOR_NOW_CELL)
}

#[cfg(not(feature = "net"))]
#[inline(always)]
fn reactor_net_ready() -> *mut u32 {
    core::ptr::addr_of_mut!(REACTOR_NET_READY_CELL)
}

/// The image's own network for the scheduler, once the image has started it (`program_network`).
///
/// It lies here and not beside the stack, because a link keeps the zeroed RAM of every object that it pulls, and the scheduler
/// is in nearly every image.
#[cfg(feature = "own-network")]
static mut NETWORK: Option<&'static net_support::Reactor> = None;

/// The `net` reactor environment: the real C-ABI seams over the installed network stack
/// (lamella-runtime-support-net). One monotonic clock -- `lamella_net_now_ms` forwards to the SAME
/// `now_ms` the firmware handed the net backend -- and the single blocking wait is the stack's
/// (`net_support::Reactor::wait`) into a caller stack buffer: ready handles past the buffer stay
/// registered and re-report next call, so none is lost. A `0` clock reading means none is registered
/// yet; the block point then treats a timer as already due (the canonical no-clock degradation).
#[cfg(feature = "net")]
mod reactor_env {
    use super::net_support;
    include!("worker_entry.rs");
    /// The network stack, or `None` in an image that starts its own network and has started none.
    ///
    /// An image's own network is reached through the pointer that its start sets ([`super::NETWORK`]), so an image whose
    /// program uses no network holds none of the stack, although its threads sleep and wait here. Any other image with the
    /// stack in its archive is a harness's, which starts the stack itself, so it is called directly.
    pub fn network() -> Option<&'static net_support::Reactor> {
        #[cfg(feature = "own-network")]
        return unsafe { super::NETWORK };
        #[cfg(not(feature = "own-network"))]
        Some(&net_support::REACTOR)
    }

    pub fn now_millis() -> Option<u64> {
        super::monotonic_now_ms()
    }

    pub fn sleep_millis(millis: u64) {
        net_poll_into(Some(millis), &mut []);
    }

    pub fn net_poll_into(timeout: Option<u64>, ready: &mut [u32]) -> usize {
        network().map_or(0, |stack| (stack.wait)(timeout.unwrap_or(u64::MAX), ready))
    }

    pub fn net_deregister(handle: u32) {
        if let Some(stack) = network() {
            (stack.deregister)(handle as i32);
        }
    }
}

/// The featureless (mock) reactor environment over [`REACTOR_NOW_CELL`] and
/// [`REACTOR_NET_READY_CELL`], for the self-contained reactor demo -- no clock hardware, no net
/// stack. The mock "wait" ADVANCES the clock by the timeout (there is no real time source), so a
/// timed park deterministically wakes.
#[cfg(not(feature = "net"))]
mod reactor_env {
    use super::{reactor_net_ready, reactor_now};
    include!("worker_entry.rs");
    pub fn now_millis() -> Option<u64> {
        if let Some(now) = super::monotonic_now_ms() {
            return Some(now);
        }
        Some(unsafe { core::ptr::read_volatile(reactor_now()) })
    }

    pub fn sleep_millis(millis: u64) {
        unsafe {
            let now = core::ptr::read_volatile(reactor_now());
            core::ptr::write_volatile(reactor_now(), now + millis);
        }
    }

    pub fn net_poll_into(timeout: Option<u64>, ready: &mut [u32]) -> usize {
        if let Some(millis) = timeout {
            sleep_millis(millis);
        }
        let handle = unsafe { core::ptr::read_volatile(reactor_net_ready()) };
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
#[cfg(not(feature = "net"))]
fn sched_any_parked(s: &Scheduler) -> bool {
    s.parks[..s.count as usize].iter().any(|p| *p != ParkReason::NotParked)
}

macro_rules! scheduler_reactor {
    () => {
/// A parked/exiting/joining thread found NOTHING runnable, the block point NOTHING external to wait
/// on, and no thread asleep for good: every live thread is blocked on a join/lock nobody can satisfy.
/// Fail LOUD -- print a marker on the semihosting console (visibly wrong next to the harnesses'
/// single-'0'/'1' protocol) and halt, rather than silently spinning a scheduler that can never make
/// progress again.
fn sched_deadlock_trap() -> ! {
    fatal_stop(*b"DEADLOCK")
}

/// How long the scheduler idles at a time while a thread sleeps forever and nothing can run or be
/// waited on, before it looks again. One slice of the reactor's own sleep, which on a `net` build
/// also services the network stack. The C# interpreter idles the same 16 ms in the same state.
const FOREVER_IDLE_SLICE_MS: u64 = 16;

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

/// Give the turn to the next thread that can run, for a caller that stays runnable while it waits.
/// With another such thread one of them can always run, and the scheduler never comes to its one
/// blocking wait. So look first, without waiting, which sleeping threads and sockets are due.
unsafe fn sched_turn() {
    let s = &mut *sched();
    if s.parks[..s.count as usize].iter().any(|park| *park != ParkReason::NotParked) {
        sched_wait_until(s, Some(0));
    }
    sched_yield();
}

/// Park the current thread on `reason`: clear its runnable bit, record the reason, and run others
/// through the shared re-entry loop. The thread resumes here once woken and rescheduled -- by the
/// block point's wake pass (its `reason` came due) or, single-threaded, by its own wait completing.
unsafe fn sched_park(reason: ParkReason) {
    let s = &mut *sched();
    let cur = s.current as usize;
    s.parks[cur] = reason;
    s.runnable &= !(1u32 << cur);
    sched_block_current(s);
}

/// Park the current thread for good (`Thread.Sleep(Timeout.Infinite)`): clear its runnable bit and
/// mark it asleep forever. It waits on no timer or socket, so nothing wakes it; the other threads run
/// on, and once none can run the scheduler idles ([`sched_idle`]). Never returns: a wake that reached
/// it anyway would only park it again.
unsafe fn sched_park_forever() -> ! {
    loop {
        let s = &mut *sched();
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
            lamella_thread_switch(&mut s.contexts[cur], &s.contexts[next]);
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
    let s = &mut *sched();
    let cur = s.current as usize;
    s.runnable &= !(1u32 << cur);
    sched_block_current(s);
}

/// The Monitor hand-off wake (the interp scheduler's `WakeThread` twin): make thread `id` runnable
/// again. A lock-blocked thread is `NotParked`, so only the runnable bit changes.
unsafe fn sched_wake(id: usize) {
    (*sched()).runnable |= 1u32 << id;
}

/// The poll buffer can hold a ready socket for every place. The reactor
/// keeps any further handles registered for its next poll.
const READY_BATCH: usize = 8;

/// Whether a thread other than `except` is parked on the socket `handle`.
fn sched_waits_on(s: &Scheduler, handle: u32, except: usize) -> bool {
    (0..s.count as usize).any(|i| {
        i != except && matches!(s.parks[i], ParkReason::Io(other) | ParkReason::IoUntil(other, _) if other == handle)
    })
}

/// The single block point: with no thread runnable, block ONCE on the nearest timer deadline and/or the
/// socket poll, then mark the due sleepers + ready io-waiters runnable. Returns `false` when nothing is
/// waited on (the remaining threads are lock/join-deadlocked and the caller must stop --
/// [`sched_deadlock_trap`]). A `true` return may wake NOBODY (the poll timed out or drained early);
/// the caller loops. Faithful no-alloc twin of `reactor::block_point_into` (the CANONICAL reference)
/// over the fixed park array + the [`reactor_env`] seams.
unsafe fn sched_block_point(s: &mut Scheduler) -> bool {
    sched_wait_until(s, None)
}

/// A timed join can limit the wait even when every parked thread is waiting for I/O.
unsafe fn sched_wait_until(s: &mut Scheduler, mut nearest_deadline: Option<u64>) -> bool {
    let mut any_io = false;
    for i in 0..s.count as usize {
        match s.parks[i] {
            ParkReason::Sleep(deadline) => {
                nearest_deadline = Some(nearest_deadline.map_or(deadline, |n| n.min(deadline)));
            }
            ParkReason::Io(_) => any_io = true,
            ParkReason::IoUntil(_, deadline) => {
                any_io = true;
                nearest_deadline = Some(nearest_deadline.map_or(deadline, |n| n.min(deadline)));
            }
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
            ParkReason::IoUntil(handle, deadline) => {
                let is_ready = ready.contains(&handle);
                let hit = is_ready || deadline <= now;
                if is_ready || (hit && !sched_waits_on(s, handle, i)) {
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
#[cfg(not(feature = "net"))]
unsafe fn reactor_worker(reason: ParkReason) -> ! {
    let c = core::ptr::read_volatile(sched_counter());
    core::ptr::write_volatile(sched_counter(), c.wrapping_add(14));
    sched_park(reason);
    let c = core::ptr::read_volatile(sched_counter());
    core::ptr::write_volatile(sched_counter(), c.wrapping_add(7));
    sched_exit();
}

#[cfg(not(feature = "net"))]
extern "C" fn reactor_worker_io() -> ! {
    unsafe { reactor_worker(ParkReason::Io(7)) }
}
#[cfg(not(feature = "net"))]
extern "C" fn reactor_worker_sleep() -> ! {
    unsafe { reactor_worker(ParkReason::Sleep(50)) }
}

/// A self-contained proof of the PARKING half + the reactor block point: spawn two workers -- one parks on
/// a SOCKET (Io), one on a TIMER (Sleep) -- so `runnable` drops to just `main` with both parked. `main` then
/// reaches the block point, which (mock clock + mock ready socket) wakes BOTH in the one wait: the socket
/// readies and the timer fires. Each worker bumps the counter 14 before parking and 7 after waking, so the
/// total is 2*(14+7) = 42 iff park, the block point (nearest-deadline + socket-poll + wake pass), and the
/// resume-after-wake all work. The boot harness prints '1' on 42. Featureless only: the demo scripts the
/// MOCK reactor env; the `net` build's block point reads the real clock/poll seams instead.
#[cfg(not(feature = "net"))]
#[no_mangle]
pub extern "C" fn lamella_reactor_demo() -> u32 {
    unsafe {
        (*sched()).count = 1;
        (*sched()).current = 0;
        (*sched()).runnable = 1;
        for i in 0..MAX_THREADS {
            (*sched()).parks[i] = ParkReason::NotParked;
        }
        core::ptr::write_volatile(sched_counter(), 0);
        core::ptr::write_volatile(reactor_now(), 0);
        core::ptr::write_volatile(reactor_net_ready(), 7);
        sched_spawn(1, reactor_worker_io);
        sched_spawn(2, reactor_worker_sleep);
        loop {
            if (*sched()).runnable & !1u32 != 0 {
                sched_yield();
            } else if sched_any_parked(&*sched()) {
                if !sched_block_point(&mut *sched()) {
                    break;
                }
            } else {
                break;
            }
        }
        core::ptr::read_volatile(sched_counter())
    }
}

// Thread.Start passes the address of the managed entry point and the object
// it runs on. The trampoline calls that entry point on the worker stack.

macro_rules! scheduler_threads {
    ($prefix:literal) => {
/// The generic native entry of every C#-spawned thread: call the slot's managed entry helper with its
/// argument on this thread's fresh stack, then exit through the scheduler. Runs as the scheduler's `current`
/// (the switch that first ran this thread set `current` to its slot).
extern "C" fn thread_entry_trampoline() -> ! {
    unsafe {
        let cur = (*sched()).current as usize;
        let entry: extern "C" fn(u32) =
            core::mem::transmute(((*sched()).entries[cur] | 1) as usize);
        let arg = (*sched()).entry_args[cur];
        entry(arg);
        let tag = core::ptr::read_volatile(in_flight_pair());
        if tag != 0 {
            unhandled_thread_exception(tag);
        }
        sched_exit();
    }
}

/// Ends the program because a thread's delegate let an exception escape: .NET ends the process then,
/// whatever its other threads are doing (.NET documentation, "Exceptions in Managed Threads": "In
/// most cases, this means that the unhandled exception causes the application to terminate."), and
/// so does this, as the program ends when its entry point comes back with an exception in flight.
/// The console ring records the program aborted with an exception in flight, and a semihosting build
/// exits with status 134, the code that record carries. No thread runs again, so none observes the
/// exception.
fn unhandled_thread_exception(tag: u32) -> ! {
    #[cfg(feature = "console-memory")]
    unsafe {
        let _ = ConsoleRing::finish(console_ring(), 0, tag);
    }
    #[cfg(feature = "console-semihosting")]
    semihost_exit(134);
    let _ = tag;
    loop {}
}

/// Ends a semihosting session with `status` as the program's exit status (`SYS_EXIT_EXTENDED`, 0x20,
/// with `ADP_Stopped_ApplicationExit`), which a host such as QEMU passes on as its own.
#[cfg(feature = "console-semihosting")]
#[inline(always)]
fn semihost_exit(status: u32) {
    let block: [u32; 2] = [0x0002_0026, status];
    unsafe {
        core::arch::asm!(
            "bkpt 0xAB",
            inout("r0") 0x20u32 => _,
            in("r1") &block,
            options(nostack),
        );
    }
}

/// First-use scheduler init: the CALLER becomes thread 0 on the boot stack. The scheduler is `.bss`, so
/// a boot path has cleared it before managed code runs and `count == 0` marks "never used".
/// Idempotent -- a later call with threads live is a no-op. Every seam that can spawn OR park
/// calls this first, so a single-threaded program's very first park finds a coherent scheduler.
// Keep one copy of the scheduler setup even when Main joins before the first Start.
#[inline(never)]
unsafe fn sched_ensure_init() {
    let s = &mut *sched();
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
        #[cfg(guarded_stacks)]
        {
            let limit: u32;
            core::arch::asm!("mrs {0}, MSPLIM", out(reg) limit, options(nomem, nostack, preserves_flags));
            s.contexts[0].limit = limit;
        }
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
        let s = &mut *sched();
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
        let s = &mut *sched();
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
        if (*sched()).count > 1 {
            sched_turn();
        }
    }
}

/// Keep the caller runnable. Let another thread run, or wait for a
/// timer or a socket when all the other threads are parked.
unsafe fn join_turn() {
    let s = &mut *sched();
    let cur = s.current as usize;
    if sched_next_runnable(s, cur) != cur {
        sched_turn();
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

/// SYS_ELAPSED writes the low word first. A failed clock read cannot prove a timeout.
#[cfg(feature = "console-semihosting")]
fn join_ticks() -> u64 {
    let mut ticks = [0u32; 2];
    let status: u32;
    unsafe {
        core::arch::asm!(
            "bkpt 0xAB",
            inout("r0") 0x30u32 => status,
            in("r1") ticks.as_mut_ptr(),
            options(nostack),
        );
    }
    if status != 0 {
        fatal_stop(*b"NO CLOCK");
    }
    (u64::from(ticks[1]) << 32) | u64::from(ticks[0])
}

/// Runs the other threads until `over(id)` or until the time has passed, and answers whether the time
/// was first. A finite join keeps its caller runnable so the worker can hand control
/// straight back on exit. A blocked worker can still run out of time.
unsafe fn expires_first(over: unsafe fn(i32) -> bool, id: i32, milliseconds: u32) -> bool {
    // Main can wait before the first Start has created the runnable set.
    sched_ensure_init();
    if let Some(start) = monotonic_now_ms() {
        let deadline = start.saturating_add(u64::from(milliseconds));
        while !over(id) {
            let now = monotonic_now_ms().unwrap_or_else(|| fatal_stop(*b"NO CLOCK"));
            if now >= deadline {
                return true;
            }
            // Service sleeping workers and sockets even when another joiner is
            // runnable. Only the last runnable thread can afford to block.
            let s = &mut *sched();
            let limit = if s.runnable == 1 << s.current { deadline } else { now };
            sched_wait_until(s, Some(limit));
            sched_yield();
        }
        return false;
    }
    #[cfg(feature = "console-semihosting")]
    {
        // Read SYS_TICKFREQ once. Round up so a fraction of a tick cannot end the wait early.
        let frequency: u32;
        core::arch::asm!(
            "bkpt 0xAB",
            inout("r0") 0x31u32 => frequency,
            in("r1") 0u32,
            options(nostack),
        );
        if frequency == 0 || frequency == u32::MAX {
            fatal_stop(*b"NO CLOCK");
        }
        let interval = (u64::from(milliseconds) * u64::from(frequency)).div_ceil(1000);
        let start = join_ticks();
        while !over(id) {
            if join_ticks().wrapping_sub(start) >= interval {
                return true;
            }
            sched_yield();
        }
        false
    }
    #[cfg(not(feature = "console-semihosting"))]
    fatal_stop(*b"NO CLOCK")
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
    let s = &mut *sched();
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
    let s = unsafe { &*sched() };
    i32::from(s.join_timeouts & (1 << s.current) != 0)
}

/// C# `Thread.IsAlive`'s backing seam: has thread `id` finished? It answers from [`thread_finished`], the
/// SAME question [`lamella_thread_join_impl`] loops on, so "finished" here means
/// exactly what a returned `Join()` means, by construction rather than by two rules kept in step.
///
/// The class library checks for an unstarted thread before asking about a scheduler id.
///
/// No `anchor_seam_shim!`: this neither parks nor allocates, so it is not a safepoint and there is
/// nothing here for a stack walk to anchor on.
///
/// Which is also why it is not named `..._impl`. That suffix is not a house style, it is the
/// ANCHORED half of a pair: `anchor_seam_shim!("x")` emits the symbol `x`, which records the
/// safepoint and tail-calls `x_impl`. Seams that park are spelled that way
/// (`lamella_thread_join_impl`); seams that do not are named directly, as `lamella_monitor_exit`
/// and `lamella_monitor_pulse` are.
#[export_name = concat!($prefix, "lamella_thread_finished")]
pub extern "C" fn lamella_thread_finished(id: i32) -> i32 {
    i32::from(unsafe { thread_finished(id) })
}

/// C# `Thread.Sleep(ms)`: a REAL timed park -- `Sleep(now + ms)` on the reactor against whatever
/// monotonic source this build has -- degrading to one cooperative yield where there is no clock a
/// deadline could be trusted to reach.
///
/// `Timeout.Infinite` (-1) parks the thread for good on every build, clock or none: a wait that never
/// ends needs no clock to measure it. The managed `Sleep` refuses anything below -1 before this seam
/// is reached, with .NET's `ArgumentOutOfRangeException`.
///
/// # WITHOUT A CLOCK IT YIELDS, AND THAT IS THE HONEST ANSWER RATHER THAN A CHEAP ONE
///
/// A build with no monotonic source cannot wait for a stated duration, so it performs one
/// cooperative yield and returns. That is visibly wrong -- a program runs too fast and somebody
/// notices -- which is the point: for a delay, running at the wrong speed IS the whole of the
/// behavior, and it is better met loudly than covered over.
///
/// It reads [`monotonic_now_ms`] and NOT `reactor_env::now_millis`, and the difference is the reason
/// for this paragraph. The latter answers from a mock on a build with no real clock, and the block
/// point advances that mock by whatever it was asked to wait -- so a deadline computed from it would
/// report that a sleep happened when nothing did. **A plausible number nobody can question is worse
/// than a wrong one anybody can see.**
#[export_name = concat!($prefix, "lamella_thread_sleep_impl")]
extern "C" fn lamella_thread_sleep_impl(milliseconds: i32) {
    if milliseconds < 0 {
        unsafe {
            sched_ensure_init();
            sched_park_forever()
        }
    }
    if milliseconds > 0 {
        if let Some(now) = monotonic_now_ms() {
            unsafe {
                sched_ensure_init();
                sched_park(ParkReason::Sleep(now.saturating_add(milliseconds as u64)));
            }
            return;
        }
    }
    lamella_thread_yield_impl();
}
    };
}


/// The WouldBlock sentinel the raw ops report (and the corlib bakes in) -- the one value the parking
/// wrappers never return.
const WOULD_BLOCK: i32 = -1;

#[cfg(feature = "net")]
fn raw_connect_poll(handle: i32) -> i32 {
    net_support::lamella_net_connect_poll(handle)
}
#[cfg(feature = "net")]
fn raw_accept_poll(handle: i32) -> i32 {
    net_support::lamella_net_accept_poll(handle)
}
#[cfg(feature = "net")]
fn raw_send_poll(handle: i32, buf: *const u8, len: u32) -> i32 {
    unsafe { net_support::lamella_net_send_poll(handle, buf, len) }
}
#[cfg(feature = "net")]
fn raw_recv_poll(handle: i32, buf: *mut u8, len: u32) -> i32 {
    unsafe { net_support::lamella_net_recv_poll(handle, buf, len) }
}
#[cfg(feature = "net")]
fn raw_udp_send_to(handle: i32, buf: *const u8, len: u32, addr: *const u8, addr_len: u32, port: u32) -> i32 {
    unsafe { net_support::lamella_net_udp_send_to(handle, buf, len, addr, addr_len, port) }
}
#[cfg(feature = "net")]
fn raw_udp_receive_from(
    handle: i32,
    buf: *mut u8,
    len: u32,
    sender: *mut u8,
    sender_len: u32,
    meta: *mut i32,
    meta_len: u32,
) -> i32 {
    unsafe { net_support::lamella_net_udp_receive_from(handle, buf, len, sender, sender_len, meta, meta_len) }
}
/// Without the net layer no datagram socket is open: each bind was refused ([`NO_NETWORK`]).
#[cfg(not(feature = "net"))]
fn raw_udp_send_to(_: i32, _: *const u8, _: u32, _: *const u8, _: u32, _: u32) -> i32 {
    NO_NETWORK
}
#[cfg(not(feature = "net"))]
fn raw_udp_receive_from(_: i32, _: *mut u8, _: u32, _: *mut u8, _: u32, _: *mut i32, _: u32) -> i32 {
    NO_NETWORK
}
#[cfg(feature = "net")]
fn raw_recv_deadline(handle: i32, now: Option<u64>) -> Option<u64> {
    net_support::recv_deadline(handle, now)
}
/// Without the net layer no receive would-block, so nothing waits and no timeout passes.
#[cfg(not(feature = "net"))]
fn raw_recv_deadline(_handle: i32, _now: Option<u64>) -> Option<u64> {
    None
}
#[cfg(not(feature = "net"))]
fn raw_connect_poll(handle: i32) -> i32 {
    lamella_net_connect_poll(handle)
}
#[cfg(not(feature = "net"))]
fn raw_accept_poll(handle: i32) -> i32 {
    lamella_net_accept_poll(handle)
}
#[cfg(not(feature = "net"))]
fn raw_send_poll(handle: i32, buf: *const u8, len: u32) -> i32 {
    lamella_net_send_poll(handle, buf, len as i32)
}
#[cfg(not(feature = "net"))]
fn raw_recv_poll(handle: i32, buf: *mut u8, len: u32) -> i32 {
    lamella_net_recv_poll(handle, buf, len as i32)
}

macro_rules! scheduler_monitors {
    ($prefix:literal) => {
/// Park the current thread on `handle` until the reactor wakes it (the would-blocked raw op already
/// registered the interest). Lazily initializes the scheduler so a single-threaded program -- no
/// `Thread.Start` ever called -- parks straight into the block point's one real wait.
unsafe fn sched_park_io(handle: i32) {
    sched_ensure_init();
    sched_park(ParkReason::Io(handle as u32));
}

/// [`sched_park_io`], and no longer than `deadline` on the reactor's clock.
unsafe fn sched_park_io_until(handle: i32, deadline: u64) {
    sched_ensure_init();
    sched_park(ParkReason::IoUntil(handle as u32, deadline));
}

/// C# `Socket.ConnectPoll` (parking): 0 connected, -2 failed; a would-block parks until writable.
#[export_name = concat!($prefix, "lamella_thread_connect_poll_impl")]
extern "C" fn lamella_thread_connect_poll_impl(handle: i32) -> i32 {
    loop {
        let result = raw_connect_poll(handle);
        if result != WOULD_BLOCK {
            return result;
        }
        unsafe { sched_park_io(handle) };
    }
}

/// C# `Socket.AcceptPoll` (parking): a connected socket handle, or -2; a would-block parks until a
/// connection is pending.
#[export_name = concat!($prefix, "lamella_thread_accept_poll_impl")]
extern "C" fn lamella_thread_accept_poll_impl(handle: i32) -> i32 {
    loop {
        let result = raw_accept_poll(handle);
        if result != WOULD_BLOCK {
            return result;
        }
        unsafe { sched_park_io(handle) };
    }
}

/// C# `Socket.SendPoll` (parking; the seam pre-offsets the slice): bytes accepted, or -2; a
/// would-block parks until the socket is writable.
#[export_name = concat!($prefix, "lamella_thread_send_poll_impl")]
extern "C" fn lamella_thread_send_poll_impl(handle: i32, buf: *const u8, len: u32) -> i32 {
    loop {
        let result = raw_send_poll(handle, buf, len);
        if result != WOULD_BLOCK {
            return result;
        }
        unsafe { sched_park_io(handle) };
    }
}

/// C# `Socket.ReceivePoll` (parking; the seam pre-offsets the slice): bytes read (0 = clean close),
/// or -2; a would-block parks until the socket is readable, or until the socket's receive timeout
/// has passed, when it returns -1 and `Socket.Receive` throws.
#[export_name = concat!($prefix, "lamella_thread_recv_poll_impl")]
extern "C" fn lamella_thread_recv_poll_impl(handle: i32, buf: *mut u8, len: u32) -> i32 {
    receive_parking(handle, || raw_recv_poll(handle, buf, len))
}

/// C# `Socket.UdpReceiveFrom` (parking; the seam pre-offsets the slice): the bytes of one datagram, or -2; a
/// would-block parks as [`lamella_thread_recv_poll_impl`]'s does.
#[export_name = concat!($prefix, "lamella_thread_udp_receive_from_impl")]
extern "C" fn lamella_thread_udp_receive_from_impl(
    handle: i32,
    buf: *mut u8,
    len: u32,
    sender: *mut u8,
    sender_len: u32,
    meta: *mut i32,
    meta_len: u32,
) -> i32 {
    receive_parking(handle, || raw_udp_receive_from(handle, buf, len, sender, sender_len, meta, meta_len))
}

/// C# `Socket.UdpSendTo` (parking; the seam pre-offsets the slice): the bytes of the datagram, or -2; a
/// would-block parks until the socket takes it.
#[export_name = concat!($prefix, "lamella_thread_udp_send_to_impl")]
extern "C" fn lamella_thread_udp_send_to_impl(
    handle: i32,
    buf: *const u8,
    len: u32,
    addr: *const u8,
    addr_len: u32,
    port: u32,
) -> i32 {
    loop {
        let result = raw_udp_send_to(handle, buf, len, addr, addr_len, port);
        if result != WOULD_BLOCK {
            return result;
        }
        unsafe { sched_park_io(handle) };
    }
}

/// Repeats `attempt`, a receive on `handle`, until it answers something other than would-block, with this thread
/// parked in between. A socket with a receive timeout is waited for until that time has passed since the first
/// attempt, and the would-block left then goes to the managed receive, which owns the timeout and throws.
fn receive_parking(handle: i32, attempt: impl Fn() -> i32) -> i32 {
    let mut result = attempt();
    let deadline = match result {
        WOULD_BLOCK => raw_recv_deadline(handle, reactor_env::now_millis()),
        _ => return result,
    };
    while result == WOULD_BLOCK {
        match deadline {
            None => unsafe { sched_park_io(handle) },
            Some(deadline) => unsafe { sched_park_io_until(handle, deadline) },
        }
        result = attempt();
        if deadline.is_some_and(|deadline| reactor_env::now_millis().is_none_or(|now| deadline <= now)) {
            if result == WOULD_BLOCK {
                unsafe {
                    let s = &*sched();
                    if !sched_waits_on(s, handle as u32, s.current as usize) {
                        reactor_env::net_deregister(handle as u32);
                    }
                }
            }
            break;
        }
    }
    result
}


/// One per-object lock: the interp `LockState`'s fixed-RAM twin.
#[repr(C)]
struct LockEntry {
    /// The locked object's address (the managed reference, marshalled RefToInt); 0 = a free slot.
    /// Keying on the ADDRESS makes every locked object part of the GC pin/relocate contract, the
    /// same family as the scheduler's `entry_args`.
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

/// The lock table, zero-initialized so that it is `.bss` in the statics window a boot path clears:
/// an all-zero table is every slot free, which is the only state a program may start from.
static mut LOCKS_STATE: core::mem::MaybeUninit<LockTable> = core::mem::MaybeUninit::zeroed();

/// [`LOCKS_STATE`] as a raw pointer, for the reason [`sched`] gives.
#[inline(always)]
fn locks() -> *mut LockTable {
    core::ptr::addr_of_mut!(LOCKS_STATE).cast()
}

/// More than [`MAX_LOCKS`] DISTINCT objects locked/awaited at once: the fixed table cannot grow,
/// and proceeding without a slot would drop mutual exclusion. Prints `LOCKFULL` over semihosting
/// (visibly wrong next to the harnesses' single-'0'/'1' protocol) and halts.
fn monitor_table_full_trap() -> ! {
    fatal_stop(*b"LOCKFULL")
}

/// A `Monitor.Wait`, `Pulse` or `PulseAll` seam reached by a thread that does not own the lock. A
/// native seam cannot raise a managed exception, so this fails LOUD (`MONITOR` + halt). It is a
/// backstop: the compiled `ExitLock`, `WaitLock`, `PulseLock` and `PulseAllLock` ask
/// [`lamella_monitor_is_entered`] first and raise `SynchronizationLockException` themselves, as the
/// library text requires, so through `Monitor` only the owner reaches [`lamella_monitor_exit`],
/// `lamella_monitor_wait`, [`lamella_monitor_pulse`] and [`lamella_monitor_pulse_all`].
fn monitor_not_owner_trap() -> ! {
    fatal_stop(*b"MONITOR")
}

/// `Monitor.Enter(null)`/`TryEnter(null)` -- the interpreter traps LOUD (`Trap::TypeMismatch` on a
/// non-Object), but this table would ACCEPT key 0 by accident: 0 is also the free-slot sentinel,
/// so a held/awaited null lock could be clobbered by any later new-slot scan. Fail loud instead
/// (`NULLLOCK` + halt; the RISC-V twin exits 5). Wait/Pulse on null fall into
/// [`monitor_not_owner_trap`] already -- no 0-keyed entry can exist past this guard.
fn monitor_null_trap() -> ! {
    fatal_stop(*b"NULLLOCK")
}

/// The interp's `lock_try`: take a free slot or an unowned entry, or bump the owner's recursion;
/// `false` on contention (NO enqueue). Fails loud when a NEW entry is needed and the table is full
/// -- also for `TryEnter`, where returning 0 would misreport a capacity failure as contention.
unsafe fn lock_try_acquire(obj: u32, me: u32) -> bool {
    let t = &mut *locks();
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
    (*locks())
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
        let me = (*sched()).current;
        loop {
            if lock_try_acquire(obj, me) {
                return;
            }
            {
                let t = &mut *locks();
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
        let me = (*sched()).current;
        let t = &mut *locks();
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
        let me = (*sched()).current;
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
        let me = (*sched()).current;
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
        let me = (*sched()).current;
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
    let t = &mut *locks();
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
    lock_owned_by(obj as u32, (*sched()).current)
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
        let me = (*sched()).current;
        let bit = 1u32 << me;
        enter_wait_set(obj, me);
        let mut expired = milliseconds == 0 || expires_first(holds_lock, obj as i32, milliseconds as u32);
        if expired {
            let t = &mut *locks();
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
        let me = (*sched()).current;
        let mut expired = false;
        if !lock_try_acquire(obj, me) {
            let t = &mut *locks();
            t.grant_depth[me as usize] = 1;
            if let Some(i) = t.entries.iter().position(|e| e.obj == obj) {
                t.entries[i].waiters |= 1u32 << me;
                expired = expires_first(holds_lock, obj as i32, milliseconds as u32);
                if expired {
                    (*locks()).entries[i].waiters &= !(1u32 << me);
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
    let me = (*sched()).current;
    let t = &mut *locks();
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


core::arch::global_asm!(
    ".syntax unified",
    ".thumb",
    ".weak __lamella_stackmaps_start",
    ".weak __lamella_stackmaps_end",
    ".align 2",
    ".type __lamella_stackmaps_start, %object",
    "__lamella_stackmaps_start:",
    ".word 0",
    ".size __lamella_stackmaps_start, 4",
    "__lamella_stackmaps_end:",
);

extern "C" {
    /// The pointer table's count word (see the weak fallback above).
    static __lamella_stackmaps_start: u32;
}

/// One `.lamella_stackmaps` record header -- the backend's `encode_stackmap_record` layout,
/// little-endian: `[func_addr u32][code_size u32][mode u16][frame_words u16][ret_lr_word u16]`
/// `[root_count u16]`, then `root_count` u16 root entries (bits 13:0 = word offset from the
/// stopped SP -- or from the region base for a mode-2 record -- bits 15:14 = kind).
#[repr(C)]
struct StackMapRecord {
    func_addr: u32,
    code_size: u32,
    mode: u16,
    frame_words: u16,
    ret_lr_word: u16,
    root_count: u16,
}

/// Record modes (mirrors `lamella_aot::arm32::STACKMAP_MODE_*`).
const STACKMAP_MODE_METHOD_SLOTS: u16 = 1;
const STACKMAP_MODE_STATICS: u16 = 2;

macro_rules! scheduler_roots {
    ($prefix:literal) => {
/// The gathered table as (first record pointer word, record count).
unsafe fn stackmap_table() -> (*const u32, usize) {
    let table = core::ptr::addr_of!(__lamella_stackmaps_start);
    (table.add(1), core::ptr::read(table) as usize)
}

/// The METHOD_SLOTS record covering `pc` (Thumb bit masked), or None -- a PC no record covers is a
/// Rust trampoline / boot stub / thread entry, which is exactly where a walk terminates.
unsafe fn stackmap_record_for(pc: u32) -> Option<*const StackMapRecord> {
    let (records, count) = stackmap_table();
    let pc = pc & !1;
    for i in 0..count {
        let record = core::ptr::read(records.add(i)) as *const StackMapRecord;
        if (*record).mode != STACKMAP_MODE_METHOD_SLOTS {
            continue;
        }
        let start = (*record).func_addr & !1;
        if pc >= start && pc < start.wrapping_add((*record).code_size) {
            return Some(record);
        }
    }
    None
}

/// The collector's per-root callback: `(slot address, kind)` with kind = 0 ObjectRef / 1 ManagedPtr
/// / 2 Pinned / 3 tagged (the record encoding's two kind bits). Null = count-only.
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
/// against the frame SP, then hop -- `next_pc = *(sp + ret_lr_word*4)`, `next_sp = sp +
/// frame_words*4` -- until a PC no record covers ends the walk. Every mode-1 record's
/// `frame_words >= 1` (a safepoint-bearing function always pushes LR), so SP strictly increases
/// and the walk terminates by construction.
unsafe fn walk_thread_stack(mut sp: u32, mut pc: u32, visit: RootVisitor, live: &mut u32) {
    while let Some(record) = stackmap_record_for(pc) {
        let roots =
            (record as *const u8).add(core::mem::size_of::<StackMapRecord>()) as *const u16;
        for i in 0..(*record).root_count as usize {
            let entry = core::ptr::read(roots.add(i));
            let slot = sp + u32::from(entry & 0x3FFF) * 4;
            visit_root(slot as *mut u32, u32::from(entry >> 14), visit, live);
        }
        pc = core::ptr::read((sp + u32::from((*record).ret_lr_word) * 4) as *const u32);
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
        let s = &mut *sched();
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
        let table = &mut *locks();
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
        scheduler_monitors!($prefix);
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
#[cfg(target_arch = "arm")]
mod gc_controls;
#[cfg(target_arch = "arm")]
mod finalizers;

/// DEV PROBE: read a RAM/flash word from managed code (`[DllImport("lamella")]`) -- the
/// memory-inspection tool a QEMU fatal-lockup dump cannot provide (QEMU exits before a monitor
/// can look). Bisecting a heap/statics stomp from C# needs exactly one primitive: peek.
#[no_mangle]
extern "C" fn lamella_debug_peek(addr: u32) -> u32 {
    unsafe { core::ptr::read_volatile(addr as *const u32) }
}

/// DEV PROBE: print `value` as 8 hex digits + newline over semihosting -- [`lamella_debug_peek`]'s
/// output half, so a C# bisect probe can show a raw word on the QEMU console.
#[no_mangle]
extern "C" fn lamella_debug_print_hex(value: u32) {
    for shift in (0..8).rev() {
        let nibble = ((value >> (shift * 4)) & 0xF) as u8;
        console_put(if nibble < 10 { b'0' + nibble } else { b'a' + nibble - 10 });
    }
    console_put(b'\n');
}

/// THE DEVICE COLLECTOR'S WIRING, IN A MODULE OF ITS OWN SO AN IMAGE THAT DOES NOT COLLECT PAYS
/// NOTHING FOR IT.
///
/// The placement is not tidiness. This archive builds with `codegen-units = 16` precisely so that an
/// entry point sitting in a member no program references costs that program nothing -- the profile in
/// entry point sitting in a member no program references costs that program nothing. Collector
/// wiring left in the crate root shares a codegen unit with symbols every image DOES reference,
/// so every
/// image would drag it in whether or not it collects.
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
    /// off before the heap is handed over.
    ///
    /// **It is carved rather than declared, because the cost has to scale with the heap.** One bit per
    /// 4-byte word is about 3% of the region -- about 200 bytes of a micro:bit v1's 6.5 KB heap, and
    /// 3.4 KB of a micro:bit v2's 110 KB one -- so the board with a big heap pays for a big bitmap and
    /// the board with 16 KB of RAM does not pay for a heap it has not got.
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

    /// The SECOND SEGMENT's mark bitmap: the top of the PSRAM window, carved off before the rest is
    /// handed to the heap, as [`MARK_BASE`] is carved off the band. Null until the PSRAM is adopted,
    /// and for good when the board's startup did not bring it up.
    #[cfg(feature = "second-segment")]
    static mut SECOND_MARK_BASE: *mut u32 = core::ptr::null_mut();
    /// How many `u32` words [`SECOND_MARK_BASE`] addresses. Zero until the PSRAM is adopted.
    #[cfg(feature = "second-segment")]
    static mut SECOND_MARK_WORDS: usize = 0;
    /// The SECOND SEGMENT's forwarding index, carved below its bitmap: what lets a collection find
    /// where each survivor lands without replaying the segment from its base, once per reference.
    /// Null until the PSRAM is adopted.
    #[cfg(feature = "second-segment")]
    static mut SECOND_INDEX_BASE: *mut u32 = core::ptr::null_mut();
    /// How many `u32` words [`SECOND_INDEX_BASE`] addresses. Zero until the PSRAM is adopted.
    #[cfg(feature = "second-segment")]
    static mut SECOND_INDEX_WORDS: usize = 0;

    /// The two words above `HEAP_END` that a test harness's startup seeds with a SECOND SEGMENT's base
    /// and end, as it seeds the first band's: RAM at a second address, for a harness that has no board
    /// to ask. A board build with a PSRAM asks its board instead, and never reads these.
    #[cfg(all(feature = "second-segment-seeded", not(feature = "psram-heap")))]
    const SECOND_SEED: *mut u32 = 0x2000_0108 as *mut u32;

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
    /// sound because the walk is driven synchronously from the allocator's critical section: the pointer
    /// is set, the walk runs to completion, and it is cleared before anything else can observe it.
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
    ///
    /// In a build whose heap can have a SECOND SEGMENT, the PSRAM, it is handed that segment too:
    /// `None` when the board's startup did not bring the PSRAM up, and it then collects the band
    /// alone. One collection covers both, each with its own bitmap and forwarding index.
    pub(super) fn collect_device_heap(
        heap: &mut lamella_gc::DeviceHeap,
        #[cfg(feature = "second-segment")] second: Option<&mut lamella_gc::DeviceHeap>,
    ) -> bool {
        collect(
            heap,
            #[cfg(feature = "second-segment")]
            second,
            None,
            |visit| lamella_gc_walk_roots_impl(visit),
        )
    }

    // Each hook uses the same pins and root walk. Inlining lets an image
    // with no finalizable objects omit the registry and its tracing code.
    #[inline(always)]
    pub(super) fn collect(
        heap: &mut lamella_gc::DeviceHeap,
        #[cfg(feature = "second-segment")] second: Option<&mut lamella_gc::DeviceHeap>,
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
        #[cfg(not(feature = "second-segment"))]
        {
            match registry {
                None => heap.collect_no_alloc(roots, &pins[..pin_count], scratch),
                Some(pool) => heap.collect_with_registry(roots, &pins[..pin_count], scratch, pool),
            }
        }
        #[cfg(feature = "second-segment")]
        {
            let (second_marks, second_index) = unsafe {
                (
                    carved(SECOND_MARK_BASE, SECOND_MARK_WORDS),
                    carved(SECOND_INDEX_BASE, SECOND_INDEX_WORDS),
                )
            };
            let extra = lamella_gc::SegmentScratch { marks: second_marks, index: second_index };
            let pins = &pins[..pin_count];
            match registry {
                None => heap.collect_no_alloc_spanning(second, roots, pins, scratch, extra),
                Some(pool) => heap.collect_spanning_registered(second, roots, pins, scratch, extra, pool),
            }
        }
    }

    /// The `words` words at `base` that [`ensure_device_heap`] or [`adopt_second_segment`] carved, or
    /// the empty slice for none.
    ///
    /// # Safety
    /// Inside the allocator's critical section, with `base` and `words` as the carving set them: a
    /// band of the heap's region or of the window that nothing else addresses, or zero words.
    unsafe fn carved(base: *mut u32, words: usize) -> &'static mut [u32] {
        if words == 0 {
            return &mut [];
        }
        unsafe { core::slice::from_raw_parts_mut(base, words) }
    }

    /// Hands the heap its SECOND SEGMENT, beside the band [`ensure_device_heap`] has just adopted:
    /// the PSRAM the board's startup brought up, or the window a test harness seeded. Carved off the
    /// top of the window, as the band's are carved off the band: the segment's forwarding index and
    /// its mark bitmap.
    ///
    /// **No exclusive or atomic access may ever touch a word of this segment or its bitmap.** The
    /// RP2350 supports exclusive accesses only in SRAM: to any other memory a store-exclusive still
    /// WRITES and reports failure (datasheet 2.1.6), so a load/store-exclusive loop on a PSRAM word
    /// corrupts it and never finishes. The collector marks with plain loads and stores, and nothing
    /// in this archive makes an atomic read-modify-write on a heap word.
    ///
    /// A board whose startup did not bring the PSRAM up has no window, nor does a harness that seeded
    /// none, and the heap then stays the band alone. Adopting zeroes the window, as adopting the band
    /// zeroes the band.
    ///
    /// # Safety
    /// Called once, from [`ensure_device_heap`], inside the allocator's critical section. The window
    /// must be one nothing else in the image uses: the PSRAM the board's startup brought up, or RAM
    /// the harness set aside.
    #[cfg(feature = "second-segment")]
    unsafe fn adopt_second_segment() {
        let Some((base, size)) = second_segment_window() else {
            return;
        };
        #[cfg(feature = "tls-rustls")]
        let size = size - unsafe { KEPT_FOR_RECORDS };
        let mark_bytes = lamella_gc::mark_words_for(size) * 4;
        let second_index_bytes = lamella_gc::forwarding_index_words_for(size) * 4;
        let heap_len = size.saturating_sub(mark_bytes + second_index_bytes) & !3;
        if heap_len <= super::HEAP_MIN_BYTES {
            return;
        }
        let second_index = base + heap_len;
        let marks = second_index + second_index_bytes;
        unsafe {
            SECOND_INDEX_BASE = second_index as *mut u32;
            SECOND_INDEX_WORDS = second_index_bytes / 4;
            SECOND_MARK_BASE = marks as *mut u32;
            SECOND_MARK_WORDS = (base + size - marks) / 4;
            lamella_gc::lamella_gc_init_device_second_segment(base as *mut u8, heap_len);
        }
    }

    /// How many bytes at the top of the second segment's window are not the heap's ([`keep_for_records`]).
    #[cfg(all(feature = "tls-rustls", feature = "second-segment"))]
    static mut KEPT_FOR_RECORDS: usize = 0;

    /// Keeps the top `bytes` bytes of the second segment's window from the heap, for the records of TLS sessions, and answers
    /// their address and their number. `None`, with nothing kept, when there is no window, as when the PSRAM did not come up;
    /// when the heap would get less than half of it; and once the heap has it.
    ///
    /// # Safety
    /// Called before the program's threads run, with the startup done.
    #[cfg(all(feature = "tls-rustls", feature = "wifi"))]
    pub(super) unsafe fn keep_for_records(bytes: usize) -> Option<(*mut u8, usize)> {
        let (base, size) = second_segment_window()?;
        unsafe {
            if HEAP_ADOPTED || bytes > size / 2 {
                return None;
            }
            KEPT_FOR_RECORDS = bytes;
        }
        Some(((base + size - bytes) as *mut u8, bytes))
    }

    /// Where the second segment is: the board's PSRAM window, or the one the harness seeded.
    #[cfg(feature = "psram-heap")]
    fn second_segment_window() -> Option<(usize, usize)> {
        lamella_board_support::psram_window()
    }

    /// Where the second segment is: the window the harness's startup seeded above `HEAP_END`, or none
    /// when it seeded an empty one.
    #[cfg(all(feature = "second-segment-seeded", not(feature = "psram-heap")))]
    fn second_segment_window() -> Option<(usize, usize)> {
        let (base, end) = unsafe {
            (
                core::ptr::read_volatile(SECOND_SEED) as usize,
                core::ptr::read_volatile(SECOND_SEED.add(1)) as usize,
            )
        };
        (end > base).then_some((base, end - base))
    }

    /// Whether the `DeviceHeap` has adopted the image's heap band yet.
    static mut HEAP_ADOPTED: bool = false;

    // Startup can reserve space only before the heap takes ownership.
    #[inline(never)]
    pub(super) unsafe fn heap_adopted() -> bool {
        unsafe { HEAP_ADOPTED }
    }

    /// Gives the heap region to `lamella-gc` and installs the collection hook. An image
    /// with finalizers does this at startup after reserving the stack and records.
    /// Other images do it on the first allocation. Since `DeviceHeap::from_raw` clears
    /// the entire region, a second call must leave the existing heap alone.
    ///
    /// Returns whether the seed supplies a usable heap.
    ///
    /// # Safety
    /// The heap words must hold the base and end the reset stub seeded, and that band must be owned
    /// by the GC for the program's lifetime -- which is what the stub's cleared band is.
    pub(super) unsafe fn ensure_device_heap() -> bool {
        unsafe {
            if HEAP_ADOPTED {
                return true;
            }
            let base = core::ptr::read_volatile(super::HEAP_PTR);
            let end = core::ptr::read_volatile(super::HEAP_END);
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
            #[cfg(feature = "second-segment")]
            adopt_second_segment();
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

// The worker entry is in a separate archive member. Give it a name for
// the existing storage without changing the layout of the ordinary image.
core::arch::global_asm!(
    ".global __lamella_worker_scheduler",
    ".set __lamella_worker_scheduler, {scheduler}",
    scheduler = sym SCHED_STATE,
);
