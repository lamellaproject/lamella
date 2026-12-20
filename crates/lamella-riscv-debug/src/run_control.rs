//! Run control beyond halting and resuming: single step, why a hart halted, which `ebreak`
//! instructions enter Debug Mode, and reset (RISC-V Debug Specification 1.0, sections 3.2, 3.5,
//! 3.14.2, 4.5 and 4.9.1).

use crate::dm::{
    DMCONTROL_ACKHAVERESET, DMCONTROL_CLRRESETHALTREQ, DMCONTROL_HALTREQ, DMCONTROL_HARTRESET, DMCONTROL_NDMRESET,
    DMCONTROL_SETRESETHALTREQ, POLL_LIMIT,
};
use crate::{Dm, DmError, DmStatus, Dmi, reg};

/// `dcsr`, the hart's Debug Control and Status register (section 4.9.1).
pub const DCSR: u16 = 0x7b0;
/// `dpc`, the address the hart resumes at (section 4.9.2).
pub const DPC: u16 = 0x7b1;

const DCSR_STEP: u32 = 1 << 2;
const DCSR_CAUSE_SHIFT: u32 = 6;
const DCSR_EBREAKU: u32 = 1 << 12;
const DCSR_EBREAKS: u32 = 1 << 13;
const DCSR_EBREAKM: u32 = 1 << 15;

/// How a reset catches the selected hart halted as it comes out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResetCatch {
    /// Whether the module implements halt-on-reset.
    has_reset_halt: bool,
    /// Whether [`Dm::set_reset_halt`] had set the hart's halt-on-reset request before the reset.
    armed: bool,
    /// `haltreq`, held across the reset where the module has no halt-on-reset, or 0.
    hold: u32,
}

/// Why a hart entered Debug Mode (`dcsr.cause`, section 4.9.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HaltCause {
    /// An `ebreak` instruction executed (cause 1).
    Ebreak,
    /// A trigger fired with the Debug Mode action (cause 2).
    Trigger,
    /// The debugger requested the halt with `haltreq` (cause 3).
    HaltRequest,
    /// The hart single stepped (cause 4).
    Step,
    /// The hart halted as it came out of reset, by its halt-on-reset request (cause 5).
    ResetHaltRequest,
    /// Another member of the hart's halt group halted (cause 6, from spec 1.0).
    Group,
    /// Any other value of `cause`.
    Other(u8),
}

impl HaltCause {
    /// The cause a `dcsr` value records.
    pub const fn from_dcsr(dcsr: u32) -> HaltCause {
        match (dcsr >> DCSR_CAUSE_SHIFT) & 0x7 {
            1 => HaltCause::Ebreak,
            2 => HaltCause::Trigger,
            3 => HaltCause::HaltRequest,
            4 => HaltCause::Step,
            5 => HaltCause::ResetHaltRequest,
            6 => HaltCause::Group,
            other => HaltCause::Other(other as u8),
        }
    }
}

impl<T: Dmi> Dm<T> {
    /// Why the selected hart, which must be halted, entered Debug Mode.
    pub fn halt_cause(&mut self) -> Result<HaltCause, DmError> {
        Ok(HaltCause::from_dcsr(self.read_csr(DCSR)?))
    }

    /// Executes one instruction on the selected hart, which must be halted, and returns why it halted
    /// again: [`HaltCause::Step`], or [`HaltCause::Trigger`] when a trigger fired on the way (section
    /// 4.5.1). `dcsr.step` is set for the resume and cleared once the hart has halted.
    ///
    /// Whether an interrupt can be taken during the step is `dcsr.stepie`'s, which this leaves as it
    /// is. A hart that takes one halts at the first instruction of its handler, having executed none
    /// of it.
    pub fn step(&mut self) -> Result<HaltCause, DmError> {
        self.step_on()?;
        let after = self.clear_step()?;
        Ok(HaltCause::from_dcsr(after))
    }

    /// Executes one instruction on the selected hart, which must be halted, as one of a run of single
    /// steps: the first sets `dcsr.step` and leaves it set, so each step after it is only a resume
    /// request and the wait for the hart to halt again, with no register of the hart read or
    /// written. [`Dm::resume`] clears it before the hart runs, [`Dm::step`] after its own step, and
    /// [`Dm::stop_stepping`] whenever it is called; a reset clears it in the hart (section 4.9.1).
    ///
    /// It does not read why the hart halted, as [`Dm::step`] does: a trigger that fires on the way
    /// halts it as well (section 4.5.1). A privilege change the step makes is kept, since nothing
    /// writes `dcsr` between the steps.
    pub fn step_on(&mut self) -> Result<(), DmError> {
        let hart = self.hart();
        if !self.stepping.contains(&hart) {
            let dcsr = self.read_csr(DCSR)?;
            // Recorded before the write, so a write that fails partway is still undone by the next
            // resume rather than left to turn that resume into a step.
            self.stepping.insert(hart);
            self.write_csr(DCSR, dcsr | DCSR_STEP)?;
        }
        // The status that shows the resume acknowledged also shows whether the hart has halted
        // again, as one instruction's step usually has by the time the link reads it.
        if !self.request_resume()?.all_halted() {
            self.poll(DmStatus::all_halted, DmError::HaltTimeout)?;
        }
        Ok(())
    }

    /// Clears the selected hart's `dcsr.step`, which must be halted, whoever set it, keeping the
    /// register's other fields as the hart has them: the next resume runs the hart on. Where the
    /// bit is already clear, nothing is written.
    pub fn stop_stepping(&mut self) -> Result<(), DmError> {
        self.clear_step().map(|_| ())
    }

    /// [`Dm::stop_stepping`]; returns `dcsr` as it was read.
    pub(crate) fn clear_step(&mut self) -> Result<u32, DmError> {
        let dcsr = self.read_csr(DCSR)?;
        if dcsr & DCSR_STEP != 0 {
            self.write_csr(DCSR, dcsr & !DCSR_STEP)?;
        }
        self.stepping.remove(&self.hart());
        Ok(dcsr)
    }

    /// Sets which privilege modes' `ebreak` instructions enter Debug Mode rather than raise a
    /// breakpoint exception (`dcsr.ebreakm`, `ebreaks` and `ebreaku`): software breakpoints. A mode
    /// the hart does not have keeps its bit 0. The selected hart must be halted.
    pub fn set_ebreak_entry(&mut self, machine: bool, supervisor: bool, user: bool) -> Result<(), DmError> {
        let dcsr = self.read_csr(DCSR)? & !(DCSR_EBREAKM | DCSR_EBREAKS | DCSR_EBREAKU);
        let bits = if machine { DCSR_EBREAKM } else { 0 }
            | if supervisor { DCSR_EBREAKS } else { 0 }
            | if user { DCSR_EBREAKU } else { 0 };
        self.write_csr(DCSR, dcsr | bits)
    }

    /// Acknowledges the selected hart's reset (`ackhavereset`), so that `havereset` is set again only
    /// by a reset that comes after (section 3.12.2). A reset this module makes is acknowledged once it
    /// has happened, so a `havereset` seen later is one the module did not make.
    pub fn acknowledge_reset(&mut self) -> Result<(), DmError> {
        self.dmi.dmi_write(reg::DMCONTROL, self.control(DMCONTROL_ACKHAVERESET))
    }

    /// Sets or clears the selected hart's halt-on-reset request. While it is set, the hart halts as
    /// it comes out of every reset, whatever its cause (sections 3.5 and 3.14.2).
    ///
    /// # Errors
    /// [`DmError::NoResetHalt`] where the module does not implement it (`hasresethaltreq` is 0).
    pub fn set_reset_halt(&mut self, halt: bool) -> Result<(), DmError> {
        if !self.status()?.has_reset_halt_req() {
            return Err(DmError::NoResetHalt);
        }
        let request = if halt { DMCONTROL_SETRESETHALTREQ } else { DMCONTROL_CLRRESETHALTREQ };
        self.dmi.dmi_write(reg::DMCONTROL, self.control(request))?;
        let hart = self.hart();
        if halt {
            self.reset_halt.insert(hart);
        } else {
            self.reset_halt.remove(&hart);
        }
        Ok(())
    }

    /// Sets or clears `ndmreset`, holding the platform in reset while it is set (section 3.2). While
    /// it is set, only `dmcontrol` may be accessed. [`Dm::reset`] makes a whole reset and waits for it.
    ///
    /// Releasing a reset this held waits until the selected hart reports it and is available
    /// again, so the reset has happened when the release returns. A hart that was halted as the
    /// reset was set, with no halt-on-reset request set by [`Dm::set_reset_halt`], is caught halted
    /// as it comes out and then resumed, as [`Dm::reset`] does for a reset to run.
    pub fn hold_reset(&mut self, assert: bool) -> Result<(), DmError> {
        if assert {
            if self.held_reset.is_none() {
                let catch = if !self.reset_halt.contains(&self.hart()) && self.status()?.all_halted() {
                    Some(self.begin_catch()?)
                } else {
                    self.dmi.dmi_write(reg::DMCONTROL, self.control(DMCONTROL_ACKHAVERESET))?;
                    None
                };
                self.held_reset = Some(catch);
            }
            let hold = self.held_reset.flatten().map_or(0, |catch| catch.hold);
            return self.dmi.dmi_write(reg::DMCONTROL, self.control(hold | DMCONTROL_NDMRESET));
        }
        let Some(catch) = self.held_reset.take() else {
            return self.dmi.dmi_write(reg::DMCONTROL, self.control(0));
        };
        self.dmi.dmi_write(reg::DMCONTROL, self.control(catch.map_or(0, |catch| catch.hold)))?;
        match catch {
            Some(catch) => self.finish_catch(catch, false),
            None => self.wait_reset_reported(),
        }
    }

    /// Resets the platform, every hart and everything else but the Debug Module, with `ndmreset`, and
    /// leaves the selected hart halted at its first instruction (`halt`) or running (section 3.2).
    /// See [`Dm::reset_hart`] for how the reset is made and finished.
    pub fn reset(&mut self, halt: bool) -> Result<(), DmError> {
        self.reset_with(DMCONTROL_NDMRESET, halt)
    }

    /// Resets the selected hart with `hartreset`, and leaves it halted at its first instruction
    /// (`halt`) or running. The module may reset other harts with it (section 3.2).
    ///
    /// Before the reset, the hart's `havereset` is acknowledged, so the one seen after is this
    /// reset's. The reset bit is set and cleared, and the hart is waited for until it reports the
    /// reset, is available again and is halted; its `havereset` is then acknowledged. The hart is
    /// caught by its halt-on-reset request where the module has one, and otherwise by `haltreq` held
    /// across the reset. A reset to run catches it halted too, then resumes it, so the hart and the
    /// module agree on its state: a module of spec 0.13 keeps a halted hart's halt across a reset,
    /// and can then report the hart halted while it runs. A halt-on-reset request set with
    /// [`Dm::set_reset_halt`] is as it was after.
    ///
    /// # Errors
    /// [`DmError::NoHartReset`] where the module does not implement `hartreset`: the bit reads back
    /// 0 (section 3.14.2). [`DmError::ResetTimeout`] when the hart does not report the reset.
    pub fn reset_hart(&mut self, halt: bool) -> Result<(), DmError> {
        self.reset_with(DMCONTROL_HARTRESET, halt)
    }

    /// The reset sequence of [`Dm::reset`] and [`Dm::reset_hart`], with `reset_bit` the bit that
    /// makes it. Each `dmcontrol` write sets at most one of `resumereq`, `hartreset`,
    /// `ackhavereset`, `setresethaltreq` and `clrresethaltreq`, as section 3.14.2 requires.
    fn reset_with(&mut self, reset_bit: u32, halt: bool) -> Result<(), DmError> {
        self.held_reset = None;
        let catch = self.begin_catch()?;
        self.dmi.dmi_write(reg::DMCONTROL, self.control(catch.hold | reset_bit))?;
        if reset_bit == DMCONTROL_HARTRESET && self.dmi.dmi_read(reg::DMCONTROL)? & DMCONTROL_HARTRESET == 0 {
            self.dmi.dmi_write(reg::DMCONTROL, self.control(0))?;
            self.restore_reset_halt(catch.has_reset_halt, catch.armed)?;
            return Err(DmError::NoHartReset);
        }
        self.dmi.dmi_write(reg::DMCONTROL, self.control(catch.hold))?;
        self.finish_catch(catch, halt)
    }

    /// Readies a reset to catch the selected hart halted as it comes out: acknowledges the hart's
    /// `havereset`, so the one seen after is this reset's, and sets its halt-on-reset request
    /// where the module has one and [`Dm::set_reset_halt`] has not set it, or else holds
    /// `haltreq` across the reset.
    fn begin_catch(&mut self) -> Result<ResetCatch, DmError> {
        let has_reset_halt = self.status()?.has_reset_halt_req();
        let armed = self.reset_halt.contains(&self.hart());
        self.dmi.dmi_write(reg::DMCONTROL, self.control(DMCONTROL_ACKHAVERESET))?;
        let mut hold = 0;
        if has_reset_halt && !armed {
            self.dmi.dmi_write(reg::DMCONTROL, self.control(DMCONTROL_SETRESETHALTREQ))?;
        } else if !has_reset_halt {
            hold = DMCONTROL_HALTREQ;
        }
        Ok(ResetCatch { has_reset_halt, armed, hold })
    }

    /// Finishes a reset that [`Dm::begin_catch`] readied, its reset bit already cleared: waits for
    /// the hart to report the reset, be available and be halted, acknowledges its `havereset`,
    /// puts its halt-on-reset request back, and resumes it unless `halt`.
    fn finish_catch(&mut self, catch: ResetCatch, halt: bool) -> Result<(), DmError> {
        self.wait_reset_reported()?;
        self.poll(DmStatus::all_halted, DmError::HaltTimeout)?;
        self.dmi.dmi_write(reg::DMCONTROL, self.control(DMCONTROL_ACKHAVERESET))?;
        self.restore_reset_halt(catch.has_reset_halt, catch.armed)?;
        if !halt {
            self.resume()?;
        }
        Ok(())
    }

    /// Waits until the selected hart reports a reset, no `ndmreset` is pending, and it is
    /// available again.
    fn wait_reset_reported(&mut self) -> Result<(), DmError> {
        let mut tries = 0;
        loop {
            let status = self.status()?;
            if status.all_have_reset() && !status.ndm_reset_pending() && !status.any_unavailable() {
                return Ok(());
            }
            tries += 1;
            if tries >= POLL_LIMIT {
                return Err(DmError::ResetTimeout);
            }
        }
    }

    /// Puts the halt-on-reset request back as [`Dm::set_reset_halt`] left it, after a reset that
    /// set it.
    fn restore_reset_halt(&mut self, has_reset_halt: bool, armed: bool) -> Result<(), DmError> {
        if has_reset_halt && !armed {
            self.dmi.dmi_write(reg::DMCONTROL, self.control(DMCONTROL_CLRRESETHALTREQ))?;
        }
        Ok(())
    }
}
