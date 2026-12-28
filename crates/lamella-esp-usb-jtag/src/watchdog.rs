//! The watchdogs an Espressif chip keeps counting while its hart is held in Debug Mode.
//!
//! The Debug Module's `ndmreset` resets only the ESP32-C6's CPU: the reset cause it leaves is 0x18,
//! "JTAG CPU reset", of the CPU reset type (the ESP32-C6 Technical Reference Manual, version 1.2,
//! Table 8.1-1), and only a core, system or chip reset resets the peripherals (section 8.1.5). So
//! the watchdogs the firmware started keep counting after such a reset, with nothing left to feed
//! them, and the first to time out resets the chip in the middle of whatever the debugger is
//! doing. [`stop`] saves and stops them; [`restore`] writes back what it saved.
//!
//! The two main system watchdogs (MWDT0 and MWDT1, one in each timer group) and the RTC watchdog
//! (RWDT) are stopped by clearing their enable and flash boot protection bits. The super watchdog
//! (SWD) is left to feed itself, which its controller does by hardware (section 15.3.2.2). Each
//! register block is unlocked with its write protection key around the writes and locked again as
//! it was found.
//!
//! A timer group's watchdog counts only while its own clock is on and the group is out of reset,
//! and the group's registers answer only while their clock is on. The chip's clock and reset
//! controller holds those three bits ([`TimerGroup`]), and [`stop`] reads them before it writes
//! anything to the group:
//! - a group whose watchdog cannot count, its clock off or the group held in reset, is left alone.
//!   Nothing is written to it, and neither that clock nor that reset is changed;
//! - a group whose registers answer has its watchdog stopped as above;
//! - a group whose watchdog can count while its registers do not answer has its registers' clock
//!   turned on, then its watchdog stopped. [`restore`] puts the watchdog's registers back while the
//!   group is still clocked, then turns that clock off again.
//!
//! Turning a clock off again clears that one bit in its word as the word then stands. On the ESP32-P4
//! the word also holds the other timer group's bit and those of other peripherals, and the chip's
//! other hart may have changed them since.

use lamella_probe_core::{ProbeError, TargetAccess};

/// Where a chip's watchdogs are, and the ESP32-C6's and the ESP32-S31's, from the chip table every
/// route reads.
pub use lamella_esp_chip::{ESP32_C6_WATCHDOGS, ESP32_S31_WATCHDOGS, RegisterBit, TimerGroup, Watchdogs};

/// The key that unlocks each watchdog's registers (Registers 14.17, 15.7 and 15.9).
const UNLOCK: u32 = 0x50D8_3AA1;

const TIMG_WDTCONFIG0: u32 = 0x48;
const TIMG_WDTFEED: u32 = 0x60;
const TIMG_WDTWPROTECT: u32 = 0x64;
/// `TIMG_WDT_EN`.
const TIMG_WDT_EN: u32 = 1 << 31;
/// `TIMG_WDT_CONF_UPDATE_EN`, which makes a configuration written to the register take effect;
/// it reads 0.
const TIMG_WDT_CONF_UPDATE_EN: u32 = 1 << 22;
/// `TIMG_WDT_FLASHBOOT_MOD_EN`.
const TIMG_WDT_FLASHBOOT_MOD_EN: u32 = 1 << 14;

const RTC_WDT_CONFIG0: u32 = 0x00;
const RTC_WDT_FEED: u32 = 0x14;
const RTC_WDT_WPROTECT: u32 = 0x18;
const RTC_WDT_SWD_CONFIG: u32 = 0x1C;
const RTC_WDT_SWD_WPROTECT: u32 = 0x20;
/// `RTC_WDT_EN`.
const RTC_WDT_EN: u32 = 1 << 31;
/// `RTC_WDT_FLASHBOOT_MOD_EN`.
const RTC_WDT_FLASHBOOT_MOD_EN: u32 = 1 << 12;
/// `RTC_WDT_RTC_WDT_FEED`.
const RTC_WDT_FEED_BIT: u32 = 1 << 31;
/// `RTC_WDT_SWD_AUTO_FEED_EN`.
const SWD_AUTO_FEED_EN: u32 = 1 << 18;
/// The super watchdog configuration's bits that read back as written: all but the feed and
/// flag-clearing triggers (bits 31 and 19) and the reset flag (bit 0).
const SWD_CONFIG_KEPT: u32 = !((1 << 31) | (1 << 19) | 1);

/// A chip's watchdog registers, as [`stop`] found them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchdogState {
    /// Each timer group.
    pub groups: [GroupState; 2],
    /// `RTC_WDT_CONFIG0_REG` and `RTC_WDT_WPROTECT_REG`.
    pub rtc: (u32, u32),
    /// `RTC_WDT_SWD_CONFIG_REG` and `RTC_WDT_SWD_WPROTECT_REG`.
    pub super_watchdog: (u32, u32),
}

/// A timer group as it was found: the words of the clock and reset controller that hold its three
/// bits, and its main system watchdog's registers where they were read. One word may hold more than
/// one of the bits, and is then read once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupState {
    /// The word holding the group's reset bit.
    pub reset_word: u32,
    /// The word holding the bit that clocks the group's watchdog.
    pub watchdog_clock_word: u32,
    /// The word holding the bit that clocks the group's registers.
    pub registers_clock_word: u32,
    /// The watchdog's `TIMG_WDTCONFIG0_REG` and `TIMG_WDTWPROTECT_REG`: from [`stop`], for a watchdog
    /// it stopped, and from [`read`], where the group's registers answer. `None` where they were not
    /// read.
    pub main: Option<(u32, u32)>,
}

impl GroupState {
    /// Whether `group`'s watchdog can count, as these words have it: its clock on and the group out of
    /// reset.
    #[must_use]
    pub const fn can_count(&self, group: &TimerGroup) -> bool {
        group.watchdog_clock.is_set(self.watchdog_clock_word) && !group.reset.is_set(self.reset_word)
    }

    /// Whether `group`'s registers answer, as these words have it: their clock on.
    #[must_use]
    pub const fn registers_answer(&self, group: &TimerGroup) -> bool {
        group.registers_clock.is_set(self.registers_clock_word)
    }

    /// Whether [`stop`] turned `group`'s registers' clock on to stop its watchdog, so that
    /// [`restore`] turns it off again.
    #[must_use]
    pub const fn clocked_by_the_hold(&self, group: &TimerGroup) -> bool {
        self.main.is_some() && !self.registers_answer(group)
    }
}

/// Reads the words holding `group`'s three bits, each word once.
fn read_controls<T: TargetAccess>(target: &mut T, group: &TimerGroup) -> Result<GroupState, ProbeError> {
    let reset_word = target.read_word(group.reset.register)?;
    let watchdog_clock_word = if group.watchdog_clock.register == group.reset.register {
        reset_word
    } else {
        target.read_word(group.watchdog_clock.register)?
    };
    let registers_clock_word = if group.registers_clock.register == group.reset.register {
        reset_word
    } else if group.registers_clock.register == group.watchdog_clock.register {
        watchdog_clock_word
    } else {
        target.read_word(group.registers_clock.register)?
    };
    Ok(GroupState { reset_word, watchdog_clock_word, registers_clock_word, main: None })
}

/// Reads a timer group's watchdog registers.
fn read_main<T: TargetAccess>(target: &mut T, base: u32) -> Result<(u32, u32), ProbeError> {
    Ok((target.read_word(base + TIMG_WDTCONFIG0)?, target.read_word(base + TIMG_WDTWPROTECT)?))
}

/// Stops `group`'s watchdog, as [`stop`] says, and returns the group as found.
fn stop_group<T: TargetAccess>(target: &mut T, group: &TimerGroup) -> Result<GroupState, ProbeError> {
    let mut found = read_controls(target, group)?;
    if !found.can_count(group) {
        return Ok(found);
    }
    if !found.registers_answer(group) {
        target.write_word(group.registers_clock.register, found.registers_clock_word | group.registers_clock.mask())?;
    }
    let base = group.base;
    let (config, lock) = read_main(target, base)?;
    found.main = Some((config, lock));
    let stopped = config & !(TIMG_WDT_EN | TIMG_WDT_FLASHBOOT_MOD_EN | TIMG_WDT_CONF_UPDATE_EN);
    target.write_word(base + TIMG_WDTWPROTECT, UNLOCK)?;
    target.write_word(base + TIMG_WDTCONFIG0, stopped | TIMG_WDT_CONF_UPDATE_EN)?;
    target.write_word(base + TIMG_WDTFEED, 1)?;
    target.write_word(base + TIMG_WDTWPROTECT, lock)?;
    Ok(found)
}

/// Saves the watchdogs' registers and stops them: each main system watchdog that can count and the
/// RTC watchdog disabled, its flash boot protection off and its counter fed, and the super watchdog
/// feeding itself. A timer group is reached as the module documentation says.
///
/// # Errors
/// The probe's.
pub fn stop<T: TargetAccess>(target: &mut T, watchdogs: &Watchdogs) -> Result<WatchdogState, ProbeError> {
    let [first, second] = &watchdogs.timer_groups;
    let groups = [stop_group(target, first)?, stop_group(target, second)?];
    let rtc = watchdogs.rtc;
    let (config, lock) = (target.read_word(rtc + RTC_WDT_CONFIG0)?, target.read_word(rtc + RTC_WDT_WPROTECT)?);
    target.write_word(rtc + RTC_WDT_WPROTECT, UNLOCK)?;
    target.write_word(rtc + RTC_WDT_CONFIG0, config & !(RTC_WDT_EN | RTC_WDT_FLASHBOOT_MOD_EN))?;
    target.write_word(rtc + RTC_WDT_FEED, RTC_WDT_FEED_BIT)?;
    target.write_word(rtc + RTC_WDT_WPROTECT, lock)?;
    let rtc_state = (config, lock);
    let (config, lock) = (target.read_word(rtc + RTC_WDT_SWD_CONFIG)?, target.read_word(rtc + RTC_WDT_SWD_WPROTECT)?);
    target.write_word(rtc + RTC_WDT_SWD_WPROTECT, UNLOCK)?;
    target.write_word(rtc + RTC_WDT_SWD_CONFIG, (config & SWD_CONFIG_KEPT) | SWD_AUTO_FEED_EN)?;
    target.write_word(rtc + RTC_WDT_SWD_WPROTECT, lock)?;
    Ok(WatchdogState { groups, rtc: rtc_state, super_watchdog: (config, lock) })
}

/// Writes back the watchdog registers [`stop`] saved, so each watchdog counts again as it did,
/// and returns the first register that does not read back as written, as (address, written, read).
/// A timer group's watchdog registers are read back while the group is clocked, and a registers'
/// clock that [`stop`] turned on is turned off again last, by its bit alone. The main system
/// watchdogs restart from a fed counter, so a chip whose firmware had them running should be reset
/// soon after.
///
/// # Errors
/// The probe's.
pub fn restore<T: TargetAccess>(
    target: &mut T,
    watchdogs: &Watchdogs,
    state: &WatchdogState,
) -> Result<Option<(u32, u32, u32)>, ProbeError> {
    let rtc = watchdogs.rtc;
    let (config, lock) = state.super_watchdog;
    target.write_word(rtc + RTC_WDT_SWD_WPROTECT, UNLOCK)?;
    target.write_word(rtc + RTC_WDT_SWD_CONFIG, config & SWD_CONFIG_KEPT)?;
    target.write_word(rtc + RTC_WDT_SWD_WPROTECT, lock)?;
    let (config, lock) = state.rtc;
    target.write_word(rtc + RTC_WDT_WPROTECT, UNLOCK)?;
    target.write_word(rtc + RTC_WDT_CONFIG0, config)?;
    target.write_word(rtc + RTC_WDT_WPROTECT, lock)?;
    let mut checks = Vec::new();
    for (group, found) in watchdogs.timer_groups.iter().zip(&state.groups) {
        let Some((config, lock)) = found.main else {
            continue;
        };
        let base = group.base;
        target.write_word(base + TIMG_WDTWPROTECT, UNLOCK)?;
        target.write_word(base + TIMG_WDTCONFIG0, config | TIMG_WDT_CONF_UPDATE_EN)?;
        target.write_word(base + TIMG_WDTWPROTECT, lock)?;
        let (now_config, now_lock) = read_main(target, base)?;
        let mask = !TIMG_WDT_CONF_UPDATE_EN;
        checks.push((base + TIMG_WDTCONFIG0, config & mask, now_config & mask));
        checks.push((base + TIMG_WDTWPROTECT, lock, now_lock));
        if found.clocked_by_the_hold(group) {
            let clock = group.registers_clock;
            let gated = target.read_word(clock.register)? & !clock.mask();
            target.write_word(clock.register, gated)?;
            checks.push((clock.register, gated, target.read_word(clock.register)?));
        }
    }
    let now_rtc = (target.read_word(rtc + RTC_WDT_CONFIG0)?, target.read_word(rtc + RTC_WDT_WPROTECT)?);
    let now_swd = (target.read_word(rtc + RTC_WDT_SWD_CONFIG)?, target.read_word(rtc + RTC_WDT_SWD_WPROTECT)?);
    checks.push((rtc + RTC_WDT_CONFIG0, state.rtc.0, now_rtc.0));
    checks.push((rtc + RTC_WDT_WPROTECT, state.rtc.1, now_rtc.1));
    checks.push((rtc + RTC_WDT_SWD_CONFIG, state.super_watchdog.0 & SWD_CONFIG_KEPT, now_swd.0 & SWD_CONFIG_KEPT));
    checks.push((rtc + RTC_WDT_SWD_WPROTECT, state.super_watchdog.1, now_swd.1));
    Ok(checks.into_iter().find(|(_, saved, read)| saved != read))
}

/// Reads the watchdog registers, and writes nothing: each timer group's clock and reset words, and
/// its watchdog's registers where the group's registers answer.
///
/// # Errors
/// The probe's.
pub fn read<T: TargetAccess>(target: &mut T, watchdogs: &Watchdogs) -> Result<WatchdogState, ProbeError> {
    let mut groups = [GroupState { reset_word: 0, watchdog_clock_word: 0, registers_clock_word: 0, main: None }; 2];
    for (slot, group) in groups.iter_mut().zip(&watchdogs.timer_groups) {
        *slot = read_controls(target, group)?;
        if slot.registers_answer(group) {
            slot.main = Some(read_main(target, group.base)?);
        }
    }
    let rtc = watchdogs.rtc;
    Ok(WatchdogState {
        groups,
        rtc: (target.read_word(rtc + RTC_WDT_CONFIG0)?, target.read_word(rtc + RTC_WDT_WPROTECT)?),
        super_watchdog: (target.read_word(rtc + RTC_WDT_SWD_CONFIG)?, target.read_word(rtc + RTC_WDT_SWD_WPROTECT)?),
    })
}

/// A chip's watchdogs held stopped while its hart is halted, as a debug session needs them: the
/// first [`Held::hold`] of a halt stops them and saves them as found, a later one keeps that, and
/// [`Held::let_go`] writes back what was saved, before the hart runs again.
#[derive(Clone, Copy, Debug)]
pub struct Held {
    watchdogs: Watchdogs,
    saved: Option<WatchdogState>,
}

impl Held {
    /// The `watchdogs`, not yet held.
    pub const fn new(watchdogs: Watchdogs) -> Self {
        Self { watchdogs, saved: None }
    }

    /// Stops the watchdogs, unless they are held already.
    ///
    /// # Errors
    /// The probe's.
    pub fn hold<T: TargetAccess>(&mut self, target: &mut T) -> Result<(), ProbeError> {
        if self.saved.is_none() {
            self.saved = Some(stop(target, &self.watchdogs)?);
        }
        Ok(())
    }

    /// Writes back the watchdogs as [`Held::hold`] found them, if they are held, and returns the first
    /// register that does not read back as saved, as [`restore`] does.
    ///
    /// # Errors
    /// The probe's; the watchdogs are then still held.
    pub fn let_go<T: TargetAccess>(&mut self, target: &mut T) -> Result<Option<(u32, u32, u32)>, ProbeError> {
        let Some(saved) = self.saved else {
            return Ok(None);
        };
        let check = restore(target, &self.watchdogs, &saved)?;
        self.saved = None;
        Ok(check)
    }

    /// The watchdogs as the hold found them, while they are held.
    pub const fn saved(&self) -> Option<&WatchdogState> {
        self.saved.as_ref()
    }
}

#[cfg(test)]
mod tests;
