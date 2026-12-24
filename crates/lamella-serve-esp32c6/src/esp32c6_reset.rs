//! The ESP32-C6 firmware's reset of its own chip, by which it starts the program stored on the board
//! when a host asks for that: the chip boots the firmware from its flash again, and every boot runs the
//! stored program.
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
