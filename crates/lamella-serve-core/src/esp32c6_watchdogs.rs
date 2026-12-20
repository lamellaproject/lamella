//! The ESP32-C6's watchdogs, stopped by an image's startup before it does anything else.
//!
//! An image that never feeds a watchdog has to stop every one that is counting, or it is reset a
//! few seconds into a long-running program, which reads as the program crashing rather than as a
//! timer nobody turned off. [`stop`] is that step, over a [`Registers`] its caller supplies: the
//! memory map on the part, a register file in a test.
//!
//! Three rules of the hardware shape it, and each is a way to get it silently wrong (ESP32-C6
//! Technical Reference Manual, version 1.2):
//! - **A flash boot starts two watchdogs in flash boot protection** (section 15.2.2.4): timer group
//!   0's main system watchdog, which resets the core when it times out, and the RTC watchdog, which
//!   resets the whole system. Flash boot protection is an enable of its own beside each watchdog's
//!   ordinary one, so clearing the ordinary enable alone leaves the watchdog counting. Both are
//!   cleared, on both main system watchdogs and on the RTC watchdog.
//! - **A timer group's watchdog runs on the configuration last written with
//!   `TIMG_WDT_CONF_UPDATE_EN`** (Register 14.10). A configuration written without it reads back as
//!   written while the watchdog goes on with the old one, so the stop writes the bit with it.
//! - **Every block is write-protected** (section 15.2.2.3): a write to it is ignored unless its key
//!   was written to its protection register first. Each block is unlocked around its writes and
//!   locked again after, whatever state the boot left it in.
//!
//! The super watchdog is set to feed itself, which its controller then does in hardware (section
//! 15.3).
//!
//! Facts: timer group 0 is at `0x6000_8000` and timer group 1 at `0x6000_9000`, each with its main
//! system watchdog; the RTC watchdog, with the super watchdog's registers beside it, is at
//! `0x600B_1C00` (Table 5.3-2).

/// Register access at absolute addresses: the memory map on the part, a register file on the host.
pub(crate) trait Registers {
    fn read32(&mut self, address: u32) -> u32;
    fn write32(&mut self, address: u32, value: u32);
}

/// The timer groups' bases, each with its main system watchdog.
const TIMER_GROUPS: [u32; 2] = [0x6000_8000, 0x6000_9000];
/// The RTC watchdog's base, with the super watchdog's registers.
const RTC_WDT: u32 = 0x600B_1C00;

/// The key that unlocks a watchdog's registers (Registers 14.17, 15.7 and 15.9).
const UNLOCK: u32 = 0x50D8_3AA1;
/// Any other value locks them again.
const LOCK: u32 = 0;

/// `TIMG_WDTCONFIG0_REG`, from a timer group's base (Register 14.10).
const TIMG_WDTCONFIG0: u32 = 0x48;
/// `TIMG_WDTWPROTECT_REG` (Register 14.17).
const TIMG_WDTWPROTECT: u32 = 0x64;
/// `TIMG_WDT_EN`: the watchdog's ordinary enable.
const TIMG_WDT_EN: u32 = 1 << 31;
/// `TIMG_WDT_CONF_UPDATE_EN`: the configuration written with it takes effect. It reads 0.
const TIMG_WDT_CONF_UPDATE_EN: u32 = 1 << 22;
/// `TIMG_WDT_FLASHBOOT_MOD_EN`: flash boot protection.
const TIMG_WDT_FLASHBOOT_MOD_EN: u32 = 1 << 14;

/// `RTC_WDT_CONFIG0_REG`, from the RTC watchdog's base (Register 15.1).
const RTC_WDT_CONFIG0: u32 = 0x00;
/// `RTC_WDT_WPROTECT_REG` (Register 15.7).
const RTC_WDT_WPROTECT: u32 = 0x18;
/// `RTC_WDT_SWD_CONFIG_REG` (Register 15.8).
const RTC_WDT_SWD_CONFIG: u32 = 0x1C;
/// `RTC_WDT_SWD_WPROTECT_REG` (Register 15.9).
const RTC_WDT_SWD_WPROTECT: u32 = 0x20;
/// `RTC_WDT_EN`: the watchdog's ordinary enable.
const RTC_WDT_EN: u32 = 1 << 31;
/// `RTC_WDT_FLASHBOOT_MOD_EN`: flash boot protection.
const RTC_WDT_FLASHBOOT_MOD_EN: u32 = 1 << 12;
/// `RTC_WDT_SWD_AUTO_FEED_EN`: the super watchdog fed by hardware.
const SWD_AUTO_FEED_EN: u32 = 1 << 18;
/// The super watchdog configuration's bits written back as read: all but its two write triggers,
/// `RTC_WDT_SWD_FEED` (bit 31) and `RTC_WDT_SWD_RST_FLAG_CLR` (bit 19), and its read-only reset
/// flag (bit 0).
const SWD_CONFIG_KEPT: u32 = !((1 << 31) | (1 << 19) | 1);

/// Stops every watchdog that would reset an image that never feeds one: both enables of each main
/// system watchdog and of the RTC watchdog cleared, and the super watchdog feeding itself. Every
/// other field of each configuration is written back as it was read.
///
/// It reads and writes the watchdogs' registers and nothing else, so it can run before `.data` is
/// copied and `.bss` is zeroed.
pub(crate) fn stop(registers: &mut impl Registers) {
    for group in TIMER_GROUPS {
        registers.write32(group + TIMG_WDTWPROTECT, UNLOCK);
        let config = registers.read32(group + TIMG_WDTCONFIG0);
        let stopped = config & !(TIMG_WDT_EN | TIMG_WDT_FLASHBOOT_MOD_EN | TIMG_WDT_CONF_UPDATE_EN);
        registers.write32(group + TIMG_WDTCONFIG0, stopped | TIMG_WDT_CONF_UPDATE_EN);
        registers.write32(group + TIMG_WDTWPROTECT, LOCK);
    }

    registers.write32(RTC_WDT + RTC_WDT_WPROTECT, UNLOCK);
    let config = registers.read32(RTC_WDT + RTC_WDT_CONFIG0);
    registers.write32(RTC_WDT + RTC_WDT_CONFIG0, config & !(RTC_WDT_EN | RTC_WDT_FLASHBOOT_MOD_EN));
    registers.write32(RTC_WDT + RTC_WDT_WPROTECT, LOCK);

    registers.write32(RTC_WDT + RTC_WDT_SWD_WPROTECT, UNLOCK);
    let config = registers.read32(RTC_WDT + RTC_WDT_SWD_CONFIG);
    registers.write32(RTC_WDT + RTC_WDT_SWD_CONFIG, (config & SWD_CONFIG_KEPT) | SWD_AUTO_FEED_EN);
    registers.write32(RTC_WDT + RTC_WDT_SWD_WPROTECT, LOCK);
}
