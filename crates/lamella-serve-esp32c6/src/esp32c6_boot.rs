//! What every ESP32-C6 image in this crate does before it is anything else: the entry the ROM jumps
//! to, the trap vector, the watchdogs a flash boot starts, and the RAM the program's statics live in.
//!
//! None of it is language- or firmware-specific: a firmware that serves the wire and one that runs
//! a single program reach their own `rust_start` through exactly this preamble.
//!
//! The chip boots these images directly from flash (ESP32-C6 Technical Reference Manual, version
//! 1.2, section 9.2.2, "Direct Boot"): the image is the flash from offset 0, its first two words
//! select direct boot, and the ROM maps the flash at `0x4200_0000` and jumps to the first
//! instruction after them, `_start`. No bootloader runs and nothing is loaded into RAM, so `_start`
//! itself does what a loader would have done. In order:
//! 1. **Interrupts off.** The ROM hands over with `mstatus.MIE` set and its own trap vector in
//!    `mtvec`; clearing MIE first means no interrupt can reach that vector while this one is
//!    installed.
//! 2. **`gp` and `sp`.** The ROM leaves `gp` 0 and `sp` on its own stack.
//! 3. **The trap vector.** The chip's `mtvec` is vectored only, with a base aligned to 256 bytes
//!    (Register 1.9): an exception enters at the base and interrupt `i` at base + 4i. The table
//!    sends all 32 entries to one handler, since this image enables no interrupt and anything that
//!    arrives there is a fault to report.
//! 4. **The stack's guard.** The addresses below the stack are closed with the processor's memory
//!    protection (`esp32c6_memory.rs`), before the first call.
//! 5. **The watchdogs.** A flash boot starts two of them; [`watchdogs::stop`] stops every one that
//!    would reset an image that never feeds one.
//! 6. **RAM.** `.data`'s initial values are copied from flash, and `.bss` is zeroed. Then a word in
//!    `.data` that only the copy can have set, [`LAMELLA_ESP32C6_DATA_CANARY`], is compared with its
//!    initial value; a mismatch stops at an `ebreak`, which the trap vector reports as a breakpoint
//!    (`mcause` 3) inside `_start`.
//! 7. **The clock.** The ROM leaves the processor at 40 MHz, and `esp32c6_clock.rs` puts it at 160.
//!
//! Then it jumps to `rust_start`, with every static valid.
//!
//! Callers include this by `#[path]`, beside `esp32c6_memory.rs` and `esp32c6_clock.rs` at the crate root, and
//! must supply two things the preamble deliberately does NOT define, because both need a console the including binary
//! owns:
//! - `rust_start` -- where [`_start`] jumps once the above is done.
//! - `trap_handler` -- where every entry of the trap vector lands, on a fresh stack. [`fault`] tells it
//!   what the processor holds of the fault.

use crate::esp32c6_memory::{Fault, GUARD_PMPADDR, GUARD_PMPCFG};

#[path = "../../lamella-serve-core/src/esp32c6_watchdogs.rs"]
mod watchdogs;

core::arch::global_asm!(
    ".section .text.start",
    ".global _start",
    "_start:",
    "  csrci mstatus, 8",
    "  .option push",
    "  .option norelax",
    "  la gp, __global_pointer$",
    "  .option pop",
    "  la sp, _stack_top",
    "  la t0, _vector_table",
    "  ori t0, t0, 1",
    "  csrw mtvec, t0",
    "  li t0, {guard_address}",
    "  csrw pmpaddr0, t0",
    "  li t0, {guard_config}",
    "  csrw pmpcfg0, t0",
    "  call lamella_esp32c6_stop_watchdogs",
    "  la t0, _sidata",
    "  la t1, _sdata",
    "  la t2, _edata",
    "1:",
    "  bgeu t1, t2, 2f",
    "  lw t3, 0(t0)",
    "  sw t3, 0(t1)",
    "  addi t0, t0, 4",
    "  addi t1, t1, 4",
    "  j 1b",
    "2:",
    "  la t1, _sbss",
    "  la t2, _ebss",
    "3:",
    "  bgeu t1, t2, 4f",
    "  sw zero, 0(t1)",
    "  addi t1, t1, 4",
    "  j 3b",
    "4:",
    "  la t0, LAMELLA_ESP32C6_DATA_CANARY",
    "  lw t1, 0(t0)",
    "  li t2, {canary}",
    "  beq t1, t2, 5f",
    "  ebreak",
    "5:",
    "  call lamella_esp32c6_raise_clock",
    "  tail rust_start",
    canary = const DATA_CANARY,
    guard_address = const GUARD_PMPADDR,
    guard_config = const GUARD_PMPCFG,
);

/// The value [`LAMELLA_ESP32C6_DATA_CANARY`] starts with.
const DATA_CANARY: u32 = 0x1DA7_AC0D;

/// A word in `.data`, so that every image has `.data` for `_start` to copy, and so that the copy is
/// checked on every boot: in RAM it holds [`DATA_CANARY`] only if `_start` copied it there.
/// Without it, an image whose statics all start at zero would never run the copy, and a fault in it
/// would surface only in some later image, as a static with a wrong initial value.
#[unsafe(no_mangle)]
#[used]
static mut LAMELLA_ESP32C6_DATA_CANARY: u32 = DATA_CANARY;

core::arch::global_asm!(
    ".section .text.vectors",
    ".balign 256",
    ".global _vector_table",
    "_vector_table:",
    "  .option push",
    "  .option norvc",
    "  .rept 32",
    "  j _trap",
    "  .endr",
    "  .option pop",
    ".global _trap",
    "_trap:",
    "  csrw mscratch, sp",
    "  la sp, _stack_top",
    "  tail trap_handler",
);

/// The chip's registers, read and written where they are.
struct Mmio;

impl watchdogs::Registers for Mmio {
    fn read32(&mut self, address: u32) -> u32 {
        // SAFETY: `address` is one of the watchdog registers `watchdogs::stop` names, each a
        // word-aligned register of the chip's memory map.
        unsafe { core::ptr::read_volatile(address as usize as *const u32) }
    }

    fn write32(&mut self, address: u32, value: u32) {
        // SAFETY: as for `read32`.
        unsafe { core::ptr::write_volatile(address as usize as *mut u32, value) }
    }
}

/// Stops the watchdogs a flash boot starts. Called by `_start` before `.data` is copied and `.bss`
/// is zeroed, which is sound because it reads and writes the watchdogs' registers and nothing else.
#[unsafe(no_mangle)]
extern "C" fn lamella_esp32c6_stop_watchdogs() {
    watchdogs::stop(&mut Mmio);
}

/// What the processor holds of the fault that brought it to `trap_handler`.
pub fn fault() -> Fault {
    let (sp, mcause, mepc, mtval): (u32, u32, u32, u32);
    // SAFETY: four reads of the processor's own registers, which change nothing. `_trap` left the stack
    // pointer of the fault in `mscratch`.
    unsafe {
        core::arch::asm!("csrr {}, mscratch", out(reg) sp, options(nomem, nostack));
        core::arch::asm!("csrr {}, mcause", out(reg) mcause, options(nomem, nostack));
        core::arch::asm!("csrr {}, mepc", out(reg) mepc, options(nomem, nostack));
        core::arch::asm!("csrr {}, mtval", out(reg) mtval, options(nomem, nostack));
    }
    Fault { sp, mcause, mepc, mtval }
}
