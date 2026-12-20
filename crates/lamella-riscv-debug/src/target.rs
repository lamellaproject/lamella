//! [`TargetAccess`] for a RISC-V target: the seam the flash routes, deploy tools and diagnostics
//! consume, implemented over the Debug Module.
//!
//! The trait's register and breakpoint members were shaped by Arm's Cortex-M. On a RISC-V target
//! they mean:
//! - A core register selector numbers the registers in order: x0 to x31 are 0 to 31, the pc (`dpc`)
//!   is 32, and f0 to f31 are 33 to 64.
//! - The reset catch is the selected hart's halt-on-reset request (`setresethaltreq`).
//! - The hardware breakpoints are the hart's triggers that take `mcontrol` or `mcontrol6`, in the
//!   order enumeration finds them, leaving out any that code on the hart has set.
//! - `call_target` plants an `ebreak` at the frame's trap address and points `ra` at it. The callee
//!   runs in M-mode with interrupts masked, and `dcsr.ebreakm` set so the `ebreak` enters Debug Mode.
//! - `set_reset` sets and clears the Debug Module's `ndmreset`. The release returns once the reset
//!   has happened, and a hart halted with no reset catch armed comes out running, as after
//!   `reset_and_run`.
//!
//! [`BackgroundCall`] splits `call_target` in two, so that the host can use the link while the
//! hart runs the callee. Memory then goes over the system bus, which needs no hart.
//!
//! What a selector cannot reach, such as the CSRs, hart selection and watchpoints, is on the [`Dm`],
//! which [`RiscvTarget::dm`] hands out.

use lamella_jtag::JtagAdapter;
use lamella_probe_core::{CallFrame, ProbeError, TargetAccess};
use lamella_asm_riscv32::Encoder;

use crate::dm::cmderr;
use crate::program_buffer::assemble;
use crate::{AccessSize, DCSR, DPC, Dm, DmError, DmStatus, Dmi, DtmError, JtagDtm, fpr, gpr};

/// `mstatus`, whose `MIE` bit masks M-mode interrupts.
const MSTATUS: u16 = 0x300;
const MSTATUS_MIE: u32 = 1 << 3;
const DCSR_PRV_MASK: u32 = 0x3;
const PRV_MACHINE: u32 = 3;
const DCSR_EBREAKM: u32 = 1 << 15;
/// The register selector of the pc.
const SELECTOR_PC: u8 = 32;
/// The register selector of f0; f31 is 31 past it.
const SELECTOR_F0: u8 = 33;
/// The registers that carry a call's arguments, `a0` to `a7`.
const ARGUMENT_REGISTERS: core::ops::Range<u16> = 10..18;
const RA: u16 = 1;
const SP: u16 = 2;
const A0: u16 = 10;

/// A Debug Module link that can be brought up, and that reads the chip's identification code: what
/// [`RiscvTarget`] needs beyond the DMI itself.
pub trait DebugTransport: Dmi {
    /// Brings the link up, so that the DMI can be used.
    fn connect(&mut self) -> Result<(), DmError>;
    /// The chip's identification code, as the link reads it: the JTAG IDCODE for a JTAG DTM.
    fn idcode(&mut self) -> Result<u32, DmError>;
}

impl<A: JtagAdapter> DebugTransport for JtagDtm<A> {
    fn connect(&mut self) -> Result<(), DmError> {
        match JtagDtm::connect(self) {
            Ok(_) => Ok(()),
            Err(DtmError::Jtag(error)) => Err(DmError::Transport(error.to_string())),
            Err(error) => Err(DmError::Dmi(error.to_string())),
        }
    }

    fn idcode(&mut self) -> Result<u32, DmError> {
        self.read_idcode().map(|idcode| idcode.0).map_err(|error| DmError::Transport(error.to_string()))
    }
}

/// A call into the target that the host need not wait on: [`BackgroundCall::start_call`] sets the
/// call up as [`TargetAccess::call_target`] does and lets the hart run it, and
/// [`BackgroundCall::finish_call`] waits for it to return. In between, the host may read and write
/// memory where [`BackgroundCall::memory_while_running`] says it can, so that the link works while
/// the hart does: a routine fills one buffer while the host reads the one before it.
///
/// Between the two the hart runs, so a register or run-control access fails or disturbs the call.
/// A reset abandons a call in flight.
pub trait BackgroundCall: TargetAccess {
    /// Whether the target's memory can be read and written while the hart runs, without
    /// disturbing it.
    ///
    /// # Errors
    /// The probe's.
    fn memory_while_running(&mut self) -> Result<bool, ProbeError>;

    /// Sets up a call of the function at `address` with `args` on `frame`, as
    /// [`TargetAccess::call_target`] does, and returns once the hart runs it.
    ///
    /// # Errors
    /// [`ProbeError::Debugger`] while another call is in flight, and for more arguments than a
    /// call passes; the probe's errors.
    fn start_call(&mut self, address: u32, args: &[u32], frame: &CallFrame) -> Result<(), ProbeError>;

    /// Waits for the call [`BackgroundCall::start_call`] began to return, polling for it as many
    /// times as its frame allows, and returns what it returned.
    ///
    /// # Errors
    /// [`ProbeError::Debugger`] when no call is in flight; otherwise as
    /// [`TargetAccess::call_target`].
    fn finish_call(&mut self) -> Result<u32, ProbeError>;
}

/// A RISC-V target behind a Debug Module link, as [`TargetAccess`] presents a target.
pub struct RiscvTarget<L: DebugTransport> {
    dm: Dm<L>,
    /// The triggers that can be breakpoints, once enumerated.
    breakpoint_triggers: Option<Vec<u32>>,
    /// The call in flight, from [`BackgroundCall::start_call`] to [`BackgroundCall::finish_call`].
    call: Option<CallInFlight>,
}

/// A call [`BackgroundCall::start_call`] began: the trap it returns to, how many times to poll for
/// that, and the hart's own `dcsr` and `mstatus`, which [`BackgroundCall::finish_call`] puts back.
#[derive(Clone, Copy, Debug)]
struct CallInFlight {
    trap: u32,
    poll_tries: u32,
    dcsr: u32,
    mstatus: u32,
}

impl<L: DebugTransport> RiscvTarget<L> {
    /// A target behind `link`, with hart 0 selected. [`TargetAccess::connect`] brings it up.
    pub fn new(link: L) -> Self {
        Self { dm: Dm::new(link), breakpoint_triggers: None, call: None }
    }

    /// The Debug Module, for what the trait does not reach: CSRs, other harts, watchpoints.
    pub fn dm(&mut self) -> &mut Dm<L> {
        &mut self.dm
    }

    /// Gives the Debug Module back.
    pub fn into_dm(self) -> Dm<L> {
        self.dm
    }

    /// Replaces the breakpoints with `addresses`, one trigger each, halting the hart for it if it
    /// runs and resuming it after.
    fn place_breakpoints(&mut self, addresses: &[u32]) -> Result<(), DmError> {
        let running = !self.dm.is_halted()?;
        if running {
            self.dm.halt()?;
        }
        let placed = self.place_breakpoints_halted(addresses);
        if running {
            let resumed = self.dm.resume();
            placed?;
            return resumed;
        }
        placed
    }

    fn place_breakpoints_halted(&mut self, addresses: &[u32]) -> Result<(), DmError> {
        let triggers = match &self.breakpoint_triggers {
            Some(triggers) => triggers.clone(),
            None => {
                let found = self.dm.triggers()?;
                let triggers: Vec<u32> =
                    found.iter().filter(|trigger| trigger.supports(2) || trigger.supports(6)).map(|trigger| trigger.index).collect();
                self.breakpoint_triggers = Some(triggers.clone());
                triggers
            }
        };
        let mut pending = addresses.iter().copied().peekable();
        for index in triggers {
            if self.dm.trigger_in_use(index)? {
                continue;
            }
            match pending.peek() {
                Some(&address) => match self.dm.set_breakpoint(index, address) {
                    Ok(()) => {
                        pending.next();
                    }
                    Err(DmError::TriggerRefused(_)) => {}
                    Err(error) => return Err(error),
                },
                None => self.dm.clear_trigger(index)?,
            }
        }
        Ok(())
    }

    /// Sets up the call of [`BackgroundCall::start_call`] and resumes the hart into it.
    fn start(&mut self, address: u32, args: &[u32], frame: &CallFrame) -> Result<(), ProbeError> {
        if args.len() > ARGUMENT_REGISTERS.len() {
            return Err(ProbeError::Debugger("a call passes at most eight arguments, in a0 to a7"));
        }
        if self.call.is_some() {
            return Err(ProbeError::Debugger("a call is in flight on the hart: finish it first"));
        }
        if !self.dm.is_halted().map_err(probe_error)? {
            self.dm.halt().map_err(probe_error)?;
        }
        let ebreak = assemble(Encoder::ebreak).map_err(probe_error)?;
        self.dm.write_word(frame.trap, ebreak[0]).map_err(probe_error)?;
        for (register, value) in ARGUMENT_REGISTERS.zip(args.iter().copied().chain(core::iter::repeat(0))) {
            self.dm.write_gpr(register, value).map_err(probe_error)?;
        }
        self.dm.write_gpr(SP, frame.sp).map_err(probe_error)?;
        self.dm.write_gpr(RA, frame.trap).map_err(probe_error)?;
        self.dm.write_csr(DPC, address).map_err(probe_error)?;
        let dcsr = self.dm.read_csr(DCSR).map_err(probe_error)?;
        let mstatus = self.dm.read_csr(MSTATUS).map_err(probe_error)?;
        self.dm.write_csr(DCSR, (dcsr & !DCSR_PRV_MASK) | PRV_MACHINE | DCSR_EBREAKM).map_err(probe_error)?;
        self.dm.write_csr(MSTATUS, mstatus & !MSTATUS_MIE).map_err(probe_error)?;
        self.dm.resume().map_err(probe_error)?;
        self.call = Some(CallInFlight { trap: frame.trap, poll_tries: frame.poll_tries, dcsr, mstatus });
        Ok(())
    }

    /// Waits for the call in flight to return, as [`BackgroundCall::finish_call`] does.
    fn finish(&mut self) -> Result<u32, ProbeError> {
        let Some(call) = self.call.take() else {
            return Err(ProbeError::Debugger("no call is in flight on the hart: start one first"));
        };
        let mut returned = false;
        for _ in 0..call.poll_tries {
            if self.dm.is_halted().map_err(probe_error)? {
                returned = true;
                break;
            }
        }
        if !returned {
            self.dm.halt().map_err(probe_error)?;
        }
        let stopped_at = self.dm.read_csr(DPC).map_err(probe_error)?;
        let result = self.dm.read_gpr(A0).map_err(probe_error)?;
        let now = self.dm.read_csr(DCSR).map_err(probe_error)?;
        let restored_dcsr = (now & !(DCSR_PRV_MASK | DCSR_EBREAKM)) | (call.dcsr & (DCSR_PRV_MASK | DCSR_EBREAKM));
        self.dm.write_csr(DCSR, restored_dcsr).map_err(probe_error)?;
        let now = self.dm.read_csr(MSTATUS).map_err(probe_error)?;
        self.dm.write_csr(MSTATUS, (now & !MSTATUS_MIE) | (call.mstatus & MSTATUS_MIE)).map_err(probe_error)?;
        if !returned {
            return Err(ProbeError::Timeout("call_target: the callee did not return"));
        }
        if stopped_at != call.trap {
            return Err(ProbeError::Device("call_target: the callee stopped before it returned to its trap"));
        }
        Ok(result)
    }
}

impl<L: DebugTransport> TargetAccess for RiscvTarget<L> {
    fn connect(&mut self) -> Result<(), ProbeError> {
        self.dm.dmi_mut().connect().map_err(probe_error)?;
        self.dm.activate().map(|_| ()).map_err(probe_error)
    }

    fn read_idcode(&mut self) -> Result<u32, ProbeError> {
        self.dm.dmi_mut().idcode().map_err(probe_error)
    }

    fn init_mem(&mut self) -> Result<(), ProbeError> {
        self.dm.system_bus().map(|_| ()).map_err(probe_error)
    }

    fn read_word(&mut self, address: u32) -> Result<u32, ProbeError> {
        self.dm.read_word(address).map_err(probe_error)
    }

    fn write_word(&mut self, address: u32, value: u32) -> Result<(), ProbeError> {
        self.dm.write_word(address, value).map_err(probe_error)
    }

    fn read_words_into(&mut self, address: u32, out: &mut [u32]) -> Result<(), ProbeError> {
        self.dm.read_words(address, out).map_err(probe_error)
    }

    fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        self.dm.write_words(address, words).map_err(probe_error)
    }

    fn read_byte(&mut self, address: u32) -> Result<u8, ProbeError> {
        self.dm.read_byte(address).map_err(probe_error)
    }

    fn write_byte(&mut self, address: u32, value: u8) -> Result<(), ProbeError> {
        self.dm.write_byte(address, value).map_err(probe_error)
    }

    fn read_halfword(&mut self, address: u32) -> Result<u16, ProbeError> {
        self.dm.read_halfword(address).map_err(probe_error)
    }

    fn write_halfword(&mut self, address: u32, value: u16) -> Result<(), ProbeError> {
        self.dm.write_halfword(address, value).map_err(probe_error)
    }

    fn halt(&mut self) -> Result<(), ProbeError> {
        self.dm.halt().map_err(probe_error)
    }

    fn resume(&mut self) -> Result<(), ProbeError> {
        self.dm.resume().map_err(probe_error)
    }

    fn step(&mut self) -> Result<(), ProbeError> {
        self.dm.step().map(|_| ()).map_err(probe_error)
    }

    fn is_halted(&mut self) -> Result<bool, ProbeError> {
        self.dm.is_halted().map_err(probe_error)
    }

    fn wait_halted(&mut self) -> Result<(), ProbeError> {
        self.dm.poll(DmStatus::all_halted, DmError::HaltTimeout).map(|_| ()).map_err(probe_error)
    }

    fn reset_and_run(&mut self) -> Result<(), ProbeError> {
        self.call = None;
        self.dm.reset(false).map_err(probe_error)
    }

    fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
        self.call = None;
        self.dm.reset(true).map_err(probe_error)
    }

    fn set_reset(&mut self, assert: bool) -> Result<u8, ProbeError> {
        self.call = None;
        self.dm.hold_reset(assert).map_err(probe_error)?;
        Ok(u8::from(!assert))
    }

    fn read_core_reg(&mut self, selector: u8) -> Result<u32, ProbeError> {
        match selector {
            0..SELECTOR_PC => self.dm.read_register(gpr(u16::from(selector))),
            SELECTOR_PC => self.dm.read_csr(DPC),
            SELECTOR_F0..=64 => self.dm.read_register(fpr(u16::from(selector - SELECTOR_F0))),
            _ => return Err(ProbeError::Debugger("no RISC-V register has that number")),
        }
        .map_err(probe_error)
    }

    fn write_core_reg(&mut self, selector: u8, value: u32) -> Result<(), ProbeError> {
        match selector {
            0..SELECTOR_PC => self.dm.write_register(gpr(u16::from(selector)), value),
            SELECTOR_PC => self.dm.write_csr(DPC, value),
            SELECTOR_F0..=64 => self.dm.write_register(fpr(u16::from(selector - SELECTOR_F0)), value),
            _ => return Err(ProbeError::Debugger("no RISC-V register has that number")),
        }
        .map_err(probe_error)
    }

    fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
        self.dm.set_reset_halt(true).map_err(probe_error)
    }

    fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
        match self.dm.set_reset_halt(false) {
            Err(DmError::NoResetHalt) => Ok(()),
            other => other.map_err(probe_error),
        }
    }

    fn set_breakpoint(&mut self, address: u32) -> Result<(), ProbeError> {
        self.place_breakpoints(&[address]).map_err(probe_error)
    }

    fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
        self.place_breakpoints(&[]).map_err(probe_error)
    }

    fn set_breakpoints(&mut self, addresses: &[u32]) -> Result<(), ProbeError> {
        self.place_breakpoints(addresses).map_err(probe_error)
    }

    fn call_target(&mut self, address: u32, args: &[u32], frame: &CallFrame) -> Result<u32, ProbeError> {
        self.start(address, args, frame)?;
        self.finish()
    }
}

impl<L: DebugTransport> BackgroundCall for RiscvTarget<L> {
    /// Memory goes over the system bus where the module has one that takes words: it needs no
    /// hart.
    fn memory_while_running(&mut self) -> Result<bool, ProbeError> {
        self.dm.bus_supports(AccessSize::Word).map_err(probe_error)
    }

    fn start_call(&mut self, address: u32, args: &[u32], frame: &CallFrame) -> Result<(), ProbeError> {
        self.start(address, args, frame)
    }

    fn finish_call(&mut self) -> Result<u32, ProbeError> {
        self.finish()
    }
}

/// A Debug Module error in the terms [`TargetAccess`] reports.
fn probe_error(error: DmError) -> ProbeError {
    match error {
        DmError::Transport(message) => ProbeError::Transport(message),
        DmError::Dmi(message) | DmError::Unencodable(message) => ProbeError::Protocol(message),
        DmError::ActivateTimeout => ProbeError::Timeout("the Debug Module to become active"),
        DmError::HaltTimeout => ProbeError::Timeout("the hart to halt"),
        DmError::ResumeTimeout => ProbeError::Timeout("the hart to resume"),
        DmError::AbstractTimeout => ProbeError::Timeout("an abstract command to finish"),
        DmError::SystemBusTimeout => ProbeError::Timeout("the system bus"),
        DmError::ResetTimeout => ProbeError::Timeout("the hart to come out of reset"),
        DmError::AbstractCommand(code) => ProbeError::Device(match code {
            cmderr::BUSY => "an abstract command was still running when the next access came",
            cmderr::NOT_SUPPORTED => "the Debug Module does not support that abstract command",
            cmderr::EXCEPTION => "the hart raised an exception: no such register, or a faulting address",
            cmderr::HALT_RESUME => "the hart was not in the state the command needs: halt it first",
            cmderr::BUS => "a bus error: alignment, access size or timeout",
            _ => "an abstract command failed",
        }),
        DmError::SystemBus(code) => ProbeError::Device(match code {
            1 => "the system bus timed out",
            2 => "the system bus refused the address",
            3 => "the system bus refused a misaligned access",
            4 => "the system bus does not take that access size",
            _ => "the system bus access failed",
        }),
        DmError::SystemBusBusy => ProbeError::Device("a system bus access came while the bus was busy"),
        DmError::NoSuchHart(_) => ProbeError::Debugger("there is no such hart"),
        DmError::NoSuchCsr(_) => ProbeError::Debugger("there is no such CSR: CSR numbers are 12 bits"),
        DmError::NoSystemBus | DmError::NoMemoryAccess => {
            ProbeError::Debugger("the Debug Module offers no way to make this memory access")
        }
        DmError::ProgramTooLong { .. } => ProbeError::Debugger("the program buffer is too small for this operation"),
        DmError::NoHartReset => ProbeError::Debugger("the Debug Module cannot reset a single hart"),
        DmError::NoResetHalt => ProbeError::Debugger("the Debug Module cannot halt a hart as it comes out of reset"),
        DmError::NoTrigger(_) => ProbeError::Debugger("there is no trigger to use there"),
        DmError::TriggerRefused(_) => ProbeError::Device("a trigger did not keep the breakpoint written to it"),
    }
}
