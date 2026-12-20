//! Triggers, the hart's hardware breakpoints and watchpoints, configured through `tselect`, `tdata1`
//! and `tdata2` (RISC-V Debug Specification 1.0, chapter 5: section 5.1 for enumeration, 5.7 for the
//! registers, 5.7.11 for `mcontrol`, type 2, and 5.7.12 for `mcontrol6`, type 6).
//!
//! Every trigger set here enters Debug Mode when it fires, and is owned by the debugger (`dmode`
//! set), so code on the hart cannot change it. Where a trigger supports both types, `mcontrol6` is
//! used, as section 5.7.11 advises. `tselect` is put back after every operation, since code on the
//! hart may use it too (section 5.7.1). The hart must be halted throughout.

use crate::dm::cmderr;
use crate::{Dm, DmError, Dmi};

pub(crate) const TSELECT: u16 = 0x7a0;
pub(crate) const TDATA1: u16 = 0x7a1;
pub(crate) const TDATA2: u16 = 0x7a2;
pub(crate) const TINFO: u16 = 0x7a4;

const TYPE_SHIFT: u32 = 28;
const TYPE_MCONTROL: u32 = 2;
const TYPE_MCONTROL6: u32 = 6;
const DMODE: u32 = 1 << 27;
const ACTION_MASK: u32 = 0xf << 12;
const ACTION_DEBUG_MODE: u32 = 1 << 12;
const CHAIN: u32 = 1 << 11;
const MATCH_SHIFT: u32 = 7;
const MATCH_MASK: u32 = 0xf << MATCH_SHIFT;
const MATCH_EQUAL: u32 = 0;
const MATCH_NAPOT: u32 = 1;
const MODE_M: u32 = 1 << 6;
const MODE_S: u32 = 1 << 4;
const MODE_U: u32 = 1 << 3;
const EXECUTE: u32 = 1 << 2;
const STORE: u32 = 1 << 1;
const LOAD: u32 = 1 << 0;
const MCONTROL_HIT: u32 = 1 << 20;
const MCONTROL6_HIT1: u32 = 1 << 25;
const MCONTROL6_VS: u32 = 1 << 24;
const MCONTROL6_VU: u32 = 1 << 23;
const MCONTROL6_HIT0: u32 = 1 << 22;

/// `tinfo.info`'s answer for an index with no trigger (section 5.7.5).
const INFO_NO_TRIGGER: u32 = 1;
/// How many indexes enumeration tries before it stops, whatever the hart answers.
const TRIGGER_LIMIT: u32 = 64;

/// One trigger, as enumeration found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TriggerInfo {
    /// Its index, the value of `tselect` that selects it.
    pub index: u32,
    /// The types it supports, bit N for type N (`tinfo.info`, or the one type `tdata1` shows where
    /// `tinfo` is not implemented).
    pub types: u16,
}

impl TriggerInfo {
    /// Whether the trigger supports type `kind` (2 for `mcontrol`, 6 for `mcontrol6`).
    pub const fn supports(self, kind: u32) -> bool {
        kind < 16 && self.types & (1 << kind) != 0
    }
}

/// The accesses a watchpoint fires on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchKind {
    /// Loads.
    Load,
    /// Stores.
    Store,
    /// Loads and stores.
    Access,
}

impl<T: Dmi> Dm<T> {
    /// Lists the selected hart's triggers by the algorithm of section 5.1: select each index from 0,
    /// stop where `tselect` does not keep it, and read what the trigger supports from `tinfo`, or
    /// from `tdata1`'s type where reading `tinfo` raises an exception, after which that hart is not
    /// asked for `tinfo` again. A hart on which `tselect` raises an exception has none.
    pub fn triggers(&mut self) -> Result<Vec<TriggerInfo>, DmError> {
        let saved = match self.read_csr(TSELECT) {
            Ok(saved) => saved,
            Err(DmError::AbstractCommand(cmderr::EXCEPTION)) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let found = self.enumerate_triggers();
        let restored = self.write_csr(TSELECT, saved);
        let found = found?;
        restored.map(|()| found)
    }

    /// Sets trigger `index` as a breakpoint: the hart halts before the instruction at `address`
    /// executes, in every privilege mode the trigger supports.
    pub fn set_breakpoint(&mut self, index: u32, address: u32) -> Result<(), DmError> {
        self.with_tselect(|dm| dm.configure(index, address, EXECUTE, MATCH_EQUAL))
    }

    /// Sets trigger `index` as a watchpoint over the `len` bytes at `address`: the hart halts at an
    /// access of `kind` to any of them. `len` is a power of two and `address` a multiple of it; one
    /// byte is matched exactly, more as a naturally aligned power-of-two range (`match` 1, section
    /// 5.7.11).
    ///
    /// # Errors
    /// [`DmError::TriggerRefused`] for a range that cannot be expressed so, or one the trigger does
    /// not keep.
    pub fn set_watchpoint(&mut self, index: u32, address: u32, len: u32, kind: WatchKind) -> Result<(), DmError> {
        if !len.is_power_of_two() || !address.is_multiple_of(len) {
            return Err(DmError::TriggerRefused(index));
        }
        let (tdata2, matching) =
            if len == 1 { (address, MATCH_EQUAL) } else { (address | ((len >> 1) - 1), MATCH_NAPOT) };
        let access = match kind {
            WatchKind::Load => LOAD,
            WatchKind::Store => STORE,
            WatchKind::Access => LOAD | STORE,
        };
        self.with_tselect(|dm| dm.configure(index, tdata2, access, matching))
    }

    /// Disables trigger `index` by writing 0 to its `tdata1` (section 5.7).
    pub fn clear_trigger(&mut self, index: u32) -> Result<(), DmError> {
        self.with_tselect(|dm| {
            dm.select_trigger(index)?;
            dm.write_csr(TDATA1, 0)
        })
    }

    /// Whether trigger `index` has fired since its hit bits were last cleared: `hit` in `mcontrol`,
    /// `hit0` or `hit1` in `mcontrol6`. A trigger that does not implement them always answers false.
    pub fn trigger_hit(&mut self, index: u32) -> Result<bool, DmError> {
        self.with_tselect(|dm| {
            dm.select_trigger(index)?;
            let tdata1 = dm.read_csr(TDATA1)?;
            Ok(tdata1 & hit_bits(tdata1) != 0)
        })
    }

    /// Whether code on the hart has set trigger `index`: it is not the debugger's (`dmode` clear) and
    /// it matches some execution, load or store. A debugger leaves such a trigger alone.
    pub fn trigger_in_use(&mut self, index: u32) -> Result<bool, DmError> {
        self.with_tselect(|dm| {
            dm.select_trigger(index)?;
            let tdata1 = dm.read_csr(TDATA1)?;
            let kind = tdata1 >> TYPE_SHIFT;
            let matching = kind == TYPE_MCONTROL || kind == TYPE_MCONTROL6;
            Ok(matching && tdata1 & DMODE == 0 && tdata1 & (EXECUTE | STORE | LOAD) != 0)
        })
    }

    /// Clears trigger `index`'s hit bits, leaving the rest of its configuration.
    pub fn clear_trigger_hit(&mut self, index: u32) -> Result<(), DmError> {
        self.with_tselect(|dm| {
            dm.select_trigger(index)?;
            let tdata1 = dm.read_csr(TDATA1)?;
            dm.write_csr(TDATA1, tdata1 & !hit_bits(tdata1))
        })
    }

    /// Section 5.1's loop, `tselect` not yet restored.
    fn enumerate_triggers(&mut self) -> Result<Vec<TriggerInfo>, DmError> {
        let mut found = Vec::new();
        for index in 0..TRIGGER_LIMIT {
            match self.select_trigger(index) {
                Ok(types) => found.push(TriggerInfo { index, types }),
                Err(DmError::NoTrigger(_)) => break,
                Err(error) => return Err(error),
            }
        }
        Ok(found)
    }

    /// Selects trigger `index` and returns the types it supports (section 5.1, steps 2 to 6).
    fn select_trigger(&mut self, index: u32) -> Result<u16, DmError> {
        self.write_csr(TSELECT, index)?;
        if self.read_csr(TSELECT)? != index {
            return Err(DmError::NoTrigger(index));
        }
        let tinfo = match self.tinfo.get(&self.hart()) {
            Some(false) => Err(DmError::AbstractCommand(cmderr::EXCEPTION)),
            _ => self.read_csr(TINFO),
        };
        match tinfo {
            Ok(tinfo) => match tinfo & 0xffff {
                INFO_NO_TRIGGER => Err(DmError::NoTrigger(index)),
                info => Ok(info as u16),
            },
            Err(DmError::AbstractCommand(cmderr::EXCEPTION)) => match self.read_csr(TDATA1)? >> TYPE_SHIFT {
                0 => Err(DmError::NoTrigger(index)),
                kind => Ok(1 << kind),
            },
            Err(error) => Err(error),
        }
    }

    /// Writes trigger `index` by the sequence of section 5.7: `tdata1` 0, then `tdata2`, then
    /// `tdata1`, and reads both back. A trigger that does not keep the type, `dmode`, the action,
    /// the match, M-mode or the accesses asked for is disabled again and refused.
    fn configure(&mut self, index: u32, tdata2: u32, access: u32, matching: u32) -> Result<(), DmError> {
        if index > 0 {
            let previous = self.select_trigger(index - 1).and_then(|_| self.read_csr(TDATA1))?;
            let kind = previous >> TYPE_SHIFT;
            if (kind == TYPE_MCONTROL || kind == TYPE_MCONTROL6) && previous & DMODE == 0 && previous & CHAIN != 0 {
                return Err(DmError::TriggerRefused(index));
            }
        }
        let types = self.select_trigger(index)?;
        let common = DMODE | ACTION_DEBUG_MODE | (matching << MATCH_SHIFT) | MODE_M | MODE_S | MODE_U | access;
        let tdata1 = if types & (1 << TYPE_MCONTROL6) != 0 {
            (TYPE_MCONTROL6 << TYPE_SHIFT) | MCONTROL6_VS | MCONTROL6_VU | common
        } else if types & (1 << TYPE_MCONTROL) != 0 {
            (TYPE_MCONTROL << TYPE_SHIFT) | common
        } else {
            return Err(DmError::NoTrigger(index));
        };
        self.write_csr(TDATA1, 0)?;
        self.write_csr(TDATA2, tdata2)?;
        self.write_csr(TDATA1, tdata1)?;
        let essential = (0xf << TYPE_SHIFT) | DMODE | ACTION_MASK | MATCH_MASK | MODE_M | EXECUTE | STORE | LOAD;
        let kept = self.read_csr(TDATA1)? & essential == tdata1 & essential && self.read_csr(TDATA2)? == tdata2;
        if !kept {
            self.write_csr(TDATA1, 0)?;
            return Err(DmError::TriggerRefused(index));
        }
        Ok(())
    }

    /// Runs `body` with `tselect` saved before and written back after, even when `body` fails.
    fn with_tselect<R>(&mut self, body: impl FnOnce(&mut Self) -> Result<R, DmError>) -> Result<R, DmError> {
        let saved = self.read_csr(TSELECT)?;
        let result = body(self);
        let restored = self.write_csr(TSELECT, saved);
        let value = result?;
        restored.map(|()| value)
    }
}

/// The hit bits of a `tdata1` value, by its type.
const fn hit_bits(tdata1: u32) -> u32 {
    match tdata1 >> TYPE_SHIFT {
        TYPE_MCONTROL => MCONTROL_HIT,
        TYPE_MCONTROL6 => MCONTROL6_HIT0 | MCONTROL6_HIT1,
        _ => 0,
    }
}
