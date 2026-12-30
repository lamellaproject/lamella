//! The ESP32-C6 firmware's reset of its own chip: the chip boots the firmware from its flash again, and a
//! boot runs the program stored on the board. The firmware resets the chip when a host asks for the stored
//! program, and after a panic or a fault, which leave a word for the boots that follow ([`at_start`],
//! [`at_stop`]).
//!
//! The reset is the chip's software system reset, which a write to `LP_AON_SYS_CFG_REG` triggers
//! (ESP32-C6 Technical Reference Manual, version 1.2, Register 12.61). It resets the CPU, the
//! peripherals and the GPIO pins, and leaves the chip's low-power system and the contents of its RAM as
//! they are (8.1). So a program finds each pin and each peripheral as a boot leaves it, whatever the
//! program before it did to them.
//!
//! A firmware binary includes this file and `esp32c6_usj.rs` with `#[path]`, each at its crate root. The
//! reset goes through a [`Chip`], so that its tests can run it on a model of the register.

use crate::esp32c6_usj::{Console, Controller};

/// `LP_AON_SYS_CFG_REG`, whose bit 31 resets the chip.
const LP_AON_SYS_CFG: usize = 0x600B_1034;
/// `LP_AON_HPSYS_SW_RESET`: a 1 written here resets the chip.
const HPSYS_SW_RESET: u32 = 1 << 31;

/// The register a reset writes. [`LpAon`] is the chip's own.
pub trait Chip {
    /// Writes the whole of `LP_AON_SYS_CFG_REG`.
    fn write_sys_cfg(&mut self, value: u32);
}

/// The ESP32-C6's own `LP_AON` registers, the always-on registers of its low-power system.
pub struct LpAon;

impl Chip for LpAon {
    fn write_sys_cfg(&mut self, value: u32) {
        // SAFETY: the address is `LP_AON_SYS_CFG_REG`'s, a word-aligned register of the chip.
        unsafe { core::ptr::write_volatile(LP_AON_SYS_CFG as *mut u32, value) };
    }
}

/// Resets the chip, once the host has read what `console` sent last or the console's bound has passed
/// without that.
///
/// What was sent last is the acknowledgment of the host's request for the start. The host learns from it
/// that the board took the request, and after the reset the board does not send it again.
///
/// The register is written whole and never read first, because its bit 30,
/// `LP_AON_FORCE_DOWNLOAD_BOOT`, boots the chip into its download mode, where no firmware runs.
pub fn reset_to_run(console: &Console, controller: &mut impl Controller, chip: &mut impl Chip) {
    console.drain(controller);
    chip.write_sys_cfg(HPSYS_SW_RESET);
}

/// The word that a reset keeps, once a panic or a fault has stopped the firmware and no boot has read it yet.
pub const STOPPED: u32 = 0xB007_5E11;
/// The same word during the boot that follows such a stop, until a host has asked for something.
pub const AFTER_A_STOP: u32 = 0xB007_5E12;
/// The word when there is nothing to know. RAM that has just got its power almost never holds one of the two
/// others by chance, and whatever else it holds counts as this one.
pub const NOTHING: u32 = 0;

/// What a boot does with the word that it finds: whether it serves the host in place of running the stored
/// program, which most likely stopped the firmware, and the word that it leaves.
///
/// The boot after that runs the stored program again, so a board without a host is not lost to it: a reset by
/// hand is all it needs.
pub fn at_start(kept: u32) -> (bool, u32) {
    if kept == STOPPED { (true, AFTER_A_STOP) } else { (false, NOTHING) }
}

/// What the firmware does when a panic or a fault stops it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// It tells the host why, and resets the chip.
    ReportAndReset,
    /// It tells the host why, and stands still until somebody resets the board.
    ReportAndStay,
    /// It stands still at once.
    Stay,
}

/// What to do at a stop with the word that is kept. The word is [`STOPPED`] from then on.
///
/// The firmware restarts by itself once, and then not again before a host has asked for something. So a fault
/// that comes back at every boot ends in a board that stands still, whose USB port stays where it is for the
/// tool that writes a better firmware, and never in one that starts over and over. A stop that finds
/// [`STOPPED`] comes from a boot that did not get as far as reading the word, or from the report itself, and the
/// host has been told already.
pub fn at_stop(kept: u32) -> Stop {
    match kept {
        STOPPED => Stop::Stay,
        AFTER_A_STOP => Stop::ReportAndStay,
        _ => Stop::ReportAndReset,
    }
}
