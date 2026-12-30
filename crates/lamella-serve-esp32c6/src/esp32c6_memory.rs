//! The RAM of the ESP32-C6 firmwares: the stack, the guard that a stack without room runs into, and the
//! heap, which gets everything that is left.
//!
//! The link script (`memory-esp32c6.x`) puts the stack at the first byte of the chip's RAM, and the
//! addresses below it hold no memory. The start code (`esp32c6_boot.rs`) closes them with the processor's
//! memory protection (ESP32-C6 Technical Reference Manual, version 1.2, section 1.8): a call that finds no
//! room on the stack ends in an access fault, however large its frame is, and never writes over the
//! firmware's data. [`describe_fault`] tells such a fault from any other.
//!
//! The heap is two regions: the main RAM from the end of the firmware's own data up to the boot ROM's
//! variables, and the low-power RAM, from which it takes a block once the main RAM has no room left. The
//! low-power RAM is the heap's only while the chip's low-power processor stands still ([`quiet_low_power`]).
//!
//! A firmware binary includes this file with `#[path]`, at its crate root.

use core::fmt::{Result, Write};

/// The first address that the guard closes. It closes every address from here to the stack.
pub const GUARD_START: u32 = 0x4040_0000;
/// How many bytes the guard closes: a power of two, of which [`GUARD_START`] is a multiple, as one entry of
/// the memory protection asks.
pub const GUARD_LEN: u32 = 4 << 20;
/// `pmpaddr0` for the guard: the start of a naturally aligned range, with the range's length in the low bits
/// (the RISC-V privileged architecture, "Physical Memory Protection").
pub const GUARD_PMPADDR: u32 = (GUARD_START >> 2) | ((GUARD_LEN >> 3) - 1);
/// `pmpcfg0` for the guard: such a range (3 in bits 4:3), no permission to read, write or execute (bits 2:0
/// clear), and the lock (bit 7), without which the entry would not bind machine mode, in which the firmware
/// runs. A reset of the processor clears the lock.
pub const GUARD_PMPCFG: u32 = 1 << 7 | 3 << 3;

/// What the processor holds of a fault: the stack pointer at the fault and three of its registers.
#[derive(Clone, Copy)]
pub struct Fault {
    /// The stack pointer.
    pub sp: u32,
    /// The kind of the fault.
    pub mcause: u32,
    /// The instruction that faulted.
    pub mepc: u32,
    /// The address that it could not reach, or the instruction itself.
    pub mtval: u32,
}

impl Fault {
    /// Whether the stack had no room left: an access (`mcause` 5 for a read, 7 for a write) that the guard
    /// refused, by a frame that reaches below the stack.
    pub fn is_a_full_stack(&self) -> bool {
        let guarded = GUARD_START..GUARD_START + GUARD_LEN;
        matches!(self.mcause, 5 | 7) && guarded.contains(&self.mtval) && guarded.contains(&self.sp)
    }
}

/// Writes the sentence that tells a program's user why the firmware stopped at `fault`, with the numbers
/// that find the place in the firmware behind it.
///
/// # Errors
/// Whatever `out` refuses.
pub fn describe_fault(out: &mut dyn Write, fault: &Fault) -> Result {
    out.write_str(if fault.is_a_full_stack() {
        "The firmware stopped because its stack is full: the program's calls or its data are nested too deep"
    } else {
        "The firmware stopped at a fault of the processor"
    })?;
    let Fault { sp, mcause, mepc, mtval } = fault;
    write!(out, " (mcause=0x{mcause:08x} mepc=0x{mepc:08x} mtval=0x{mtval:08x} sp=0x{sp:08x}).")
}

/// Text that is built without the heap, for a report of a firmware that has just stopped. Text for which there
/// is no room is cut off at a whole character, and nothing is added behind a cut.
pub struct Text {
    bytes: [u8; 384],
    len: usize,
    cut: bool,
}

impl Text {
    /// No text yet.
    pub const fn new() -> Self {
        Self { bytes: [0; 384], len: 0, cut: false }
    }

    /// The text, without the line breaks around it.
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("").trim()
    }
}

impl Write for Text {
    fn write_str(&mut self, text: &str) -> Result {
        if self.cut {
            return Ok(());
        }
        let mut len = text.len().min(self.bytes.len() - self.len);
        while !text.is_char_boundary(len) {
            len -= 1;
        }
        self.bytes[self.len..self.len + len].copy_from_slice(&text.as_bytes()[..len]);
        self.len += len;
        self.cut = len < text.len();
        Ok(())
    }
}

/// The chip's registers, by their addresses. The firmware has the chip's own, and the tests a model of them.
pub trait Registers {
    /// Reads the register at `address`.
    fn read(&mut self, address: usize) -> u32;
    /// Writes the register at `address`.
    fn write(&mut self, address: usize, value: u32);
}

/// The chip's own registers, read and written where they are.
#[cfg(target_os = "none")]
pub struct Mmio;

#[cfg(target_os = "none")]
impl Registers for Mmio {
    fn read(&mut self, address: usize) -> u32 {
        // SAFETY: `address` is one of the word-aligned registers that this file and `esp32c6_clock.rs` name.
        unsafe { core::ptr::read_volatile(address as *const u32) }
    }

    fn write(&mut self, address: usize, value: u32) {
        // SAFETY: as for `read`. What each register does is said where it is named, and nothing else in the
        // firmware uses the low-power processor, the clocks' settings or timer group 0's timer.
        unsafe { core::ptr::write_volatile(address as *mut u32, value) }
    }
}

/// `PMU_LP_CPU_PWR0_REG`: what the low-power processor does while it sleeps (ESP32-C6 Technical Reference
/// Manual, version 1.2, Register 12.54).
pub const PMU_LP_CPU_PWR0: usize = 0x600B_017C;
/// `PMU_LP_CPU_SLP_STALL_EN`: it stands still.
pub const STALLED_ASLEEP: u32 = 1 << 29;
/// Two bits of the same register, of which one is set while the low-power processor stands still, however it
/// came to that, and none while it runs.
pub const STANDS_STILL: u32 = 0b11;
/// `PMU_LP_CPU_PWR1_REG`: what may wake it (bits 15:0), and the request that it sleep (Register 12.55).
pub const PMU_LP_CPU_PWR1: usize = 0x600B_0180;
/// `PMU_LP_CPU_SLEEP_REQ`, with nothing beside it that may wake the low-power processor.
pub const SLEEP: u32 = 1 << 31;
/// The main processor may wake it, by [`WAKE`].
pub const WOKEN_BY_MAIN: u32 = 1;
/// `PMU_HP_LP_CPU_COMM_REG`, and in it `PMU_HP_TRIGGER_LP`, by which the main processor wakes the low-power
/// one (Register 12.56).
pub const PMU_HP_LP_CPU_COMM: usize = 0x600B_0184;
/// `PMU_HP_TRIGGER_LP`.
pub const WAKE: u32 = 1 << 31;
/// `LP_AON_LPBUS_REG`: which processor's clock the low-power RAM runs in (Register 12.63).
pub const LP_AON_LPBUS: usize = 0x600B_1048;
/// `LP_AON_FAST_MEM_MUX_SEL` (bit 31): the main processor's. `LP_AON_FAST_MEM_MUX_SEL_UPDATE` (bit 30) puts the
/// choice into effect.
pub const MAIN_CLOCK: u32 = 1 << 31 | 1 << 30;
/// How often the low-power processor's state is read before it counts as one that does not stop.
const LOOKS: u32 = 20_000;

/// Makes the low-power RAM the main processor's: stops the low-power processor, and chooses the main
/// processor's clock for that RAM. Returns whether the low-power processor stands still. If it does not, it may
/// still run a program in that RAM, which then belongs to nobody else.
///
/// A reset over USB leaves the low-power system as the firmware before this one had it: its processor may be
/// running, and its RAM may run in that processor's clock, which makes it slow for the main one. A processor
/// that sleeps is left asleep, with nothing that may wake it.
pub fn quiet_low_power(chip: &mut impl Registers) -> bool {
    fn still(chip: &mut impl Registers) -> bool {
        (0..LOOKS).any(|_| chip.read(PMU_LP_CPU_PWR0) & STANDS_STILL != 0)
    }
    let asleep = chip.read(PMU_LP_CPU_PWR0) | STALLED_ASLEEP;
    chip.write(PMU_LP_CPU_PWR0, asleep);
    chip.write(PMU_LP_CPU_PWR1, SLEEP);
    if !still(chip) {
        chip.write(PMU_LP_CPU_PWR1, WOKEN_BY_MAIN);
        chip.write(PMU_HP_LP_CPU_COMM, WAKE);
        chip.write(PMU_LP_CPU_PWR1, SLEEP);
    }
    let clock = chip.read(LP_AON_LPBUS) | MAIN_CLOCK;
    chip.write(LP_AON_LPBUS, clock);
    still(chip)
}

/// The two regions of the heap.
#[cfg(target_os = "none")]
pub use heap::{give_to, len};

#[cfg(target_os = "none")]
mod heap {
    use core::sync::atomic::{AtomicUsize, Ordering};

    unsafe extern "C" {
        /// The first byte that the firmware's own data leaves of the main RAM (memory-esp32c6.x).
        static mut _heap_start: u8;
        /// The byte after the last one below the boot ROM's variables.
        static _heap_end: u8;
        /// The low-power RAM's first byte.
        static mut _low_power_ram_start: u8;
        /// The byte after its last.
        static _low_power_ram_end: u8;
    }

    /// How many bytes [`give_to`] gave.
    static GIVEN: AtomicUsize = AtomicUsize::new(0);

    /// The bytes that the heap has.
    pub fn len() -> usize {
        GIVEN.load(Ordering::Relaxed)
    }

    /// Gives `heap` the main RAM that the firmware leaves, then the low-power RAM, unless the low-power
    /// processor cannot be stopped.
    ///
    /// # Safety
    /// Called once, before anything allocates.
    pub unsafe fn give_to(heap: &lamella_heap::LockedHeap) {
        let (start, end) = (&raw mut _heap_start as usize, &raw const _heap_end as usize);
        // SAFETY: the link script gives this span to nothing else, it starts on 16 bytes, and the caller gives it
        // once.
        unsafe { heap.init(start as *mut u8, end - start) };
        let mut given = end - start;
        if super::quiet_low_power(&mut super::Mmio) {
            let (start, end) = (&raw mut _low_power_ram_start as usize, &raw const _low_power_ram_end as usize);
            // SAFETY: as above, and the low-power processor, the only other one that could use this RAM, stands still.
            if unsafe { heap.add_region(start as *mut u8, end - start) } {
                given += end - start;
            }
        }
        GIVEN.store(given, Ordering::Relaxed);
    }
}
