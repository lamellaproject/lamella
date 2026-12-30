//! The two watchdogs that the reset over a chip's own USB serial port leaves running, and what stops them.
//!
//! That reset starts the chip's cores and its peripherals anew and leaves its low-power system as it is, and the RTC
//! watchdog and the super watchdog are a part of the low-power system. So one that a program left running counts on while
//! the chip's ROM waits in its loader. Nothing feeds it there, and it resets the chip in the middle of a write. ESP-IDF's
//! bootloader, for one, runs the RTC watchdog until the program that it starts has come up, so a board whose program
//! stops early, or starts over and over, is likely to have one running.
//!
//! [`stopped`] is what the loader is asked to write before it uses the flash. The RTC watchdog has two enables, its own
//! and flash boot protection's, and both are cleared. The super watchdog is set to feed itself, which its controller then
//! does. A watchdog's registers take nothing while they are locked, so each is unlocked first and locked again after.
//! Both stay so through the reset that starts what was written, until a program starts them or the chip loses its power.
//!
//! Every chip in the chip table keeps these registers at the same offsets from its RTC watchdog's base, with the same bits
//! and the same key: Registers 15.1 and 15.7 to 15.9 of the ESP32-C6's manual, 8.1 and 8.7 to 8.9 of the ESP32-S31's, and
//! 19.1 and 19.7 to 19.9 of the ESP32-P4's.

#[cfg(test)]
mod tests;

/// The key that unlocks the registers of either watchdog.
const UNLOCK: u32 = 0x50D8_3AA1;
/// Any other value locks them again.
const LOCK: u32 = 0;

/// `RTC_WDT_CONFIG0_REG`, from the RTC watchdog's base.
const CONFIG0: u32 = 0x00;
/// `RTC_WDT_WPROTECT_REG`.
const WPROTECT: u32 = 0x18;
/// `RTC_WDT_SWD_CONFIG_REG`.
const SWD_CONFIG: u32 = 0x1C;
/// `RTC_WDT_SWD_WPROTECT_REG`.
const SWD_WPROTECT: u32 = 0x20;

/// `RTC_WDT_EN`: the RTC watchdog's own enable.
const ENABLED: u32 = 1 << 31;
/// `RTC_WDT_FLASHBOOT_MOD_EN`: its enable for flash boot protection.
const FLASH_BOOT_PROTECTION: u32 = 1 << 12;
/// `RTC_WDT_SWD_AUTO_FEED_EN`: the super watchdog's controller feeds it.
const SWD_FEEDS_ITSELF: u32 = 1 << 18;
/// `RTC_WDT_SWD_FEED` and `RTC_WDT_SWD_RST_FLAG_CLR`, which do something when they are written as 1.
const SWD_TRIGGERS: u32 = 1 << 31 | 1 << 19;

/// The four words of one entry of a [`WriteReg`](crate::Command::WriteReg) request: the bits of `mask` in `register` take
/// their values from `value`, without a wait before it.
const fn change(register: u32, value: u32, mask: u32) -> [u32; 4] {
    [register, value, mask, 0]
}

/// The entries of the [`WriteReg`](crate::Command::WriteReg) request that stops both watchdogs, on a chip whose RTC
/// watchdog has its registers from `rtc`.
pub(crate) const fn stopped(rtc: u32) -> [[u32; 4]; 6] {
    [
        change(rtc + WPROTECT, UNLOCK, u32::MAX),
        change(rtc + CONFIG0, 0, ENABLED | FLASH_BOOT_PROTECTION),
        change(rtc + WPROTECT, LOCK, u32::MAX),
        change(rtc + SWD_WPROTECT, UNLOCK, u32::MAX),
        change(rtc + SWD_CONFIG, SWD_FEEDS_ITSELF, SWD_FEEDS_ITSELF | SWD_TRIGGERS),
        change(rtc + SWD_WPROTECT, LOCK, u32::MAX),
    ]
}
