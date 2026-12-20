//! The Debug Module: its registers and the standard flows over them -- activating the module, finding
//! and selecting harts, halting and resuming them, and reading and writing their registers through
//! abstract commands -- driven over any [`Dmi`] link (RISC-V Debug Specification 1.0, chapter 3).

use core::fmt;

/// A Debug Module Interface: reads and writes one Debug Module register, by its address, 32 bits at
/// a time.
pub trait Dmi {
    /// Reads the DM register at `addr`.
    fn dmi_read(&mut self, addr: u8) -> Result<u32, DmError>;
    /// Writes `data` to the DM register at `addr`.
    fn dmi_write(&mut self, addr: u8, data: u32) -> Result<(), DmError>;

    /// Whether [`Dmi::dmi_batch`] sends its operations together, rather than one at a time as the
    /// default does.
    fn batches(&self) -> bool {
        false
    }

    /// Makes `ops` in order and returns the value of each read among them, in order.
    ///
    /// `Ok(None)` when the link stopped partway, with a busy status: which of the operations took
    /// effect is then unknown, and the link is ready for the next access. The default makes them
    /// one at a time, and so never stops partway.
    fn dmi_batch(&mut self, ops: &[DmiOp]) -> Result<Option<Vec<u32>>, DmError> {
        let mut reads = Vec::new();
        for op in ops {
            match *op {
                DmiOp::Read(addr) => reads.push(self.dmi_read(addr)?),
                DmiOp::Write(addr, data) => self.dmi_write(addr, data)?,
            }
        }
        Ok(Some(reads))
    }
}

/// One operation of a [`Dmi::dmi_batch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmiOp {
    /// Read the DM register at this address.
    Read(u8),
    /// Write the value to the DM register at this address.
    Write(u8, u32),
}

impl<T: Dmi + ?Sized> Dmi for &mut T {
    fn dmi_read(&mut self, addr: u8) -> Result<u32, DmError> {
        (**self).dmi_read(addr)
    }

    fn dmi_write(&mut self, addr: u8, data: u32) -> Result<(), DmError> {
        (**self).dmi_write(addr, data)
    }

    fn batches(&self) -> bool {
        (**self).batches()
    }

    fn dmi_batch(&mut self, ops: &[DmiOp]) -> Result<Option<Vec<u32>>, DmError> {
        (**self).dmi_batch(ops)
    }
}

/// Debug Module register addresses (section 3.14, Table 3).
pub mod reg {
    /// Abstract data 0: an Access Register command's value, an Access Memory command's data.
    pub const DATA0: u8 = 0x04;
    /// Abstract data 1: an Access Memory command's address.
    pub const DATA1: u8 = 0x05;
    /// Debug Module control.
    pub const DMCONTROL: u8 = 0x10;
    /// Debug Module status.
    pub const DMSTATUS: u8 = 0x11;
    /// Hart info.
    pub const HARTINFO: u8 = 0x12;
    /// Halt summary 1.
    pub const HALTSUM1: u8 = 0x13;
    /// Abstract control and status.
    pub const ABSTRACTCS: u8 = 0x16;
    /// Abstract command.
    pub const COMMAND: u8 = 0x17;
    /// Abstract command autoexec.
    pub const ABSTRACTAUTO: u8 = 0x18;
    /// Program buffer 0, the first of up to sixteen words.
    pub const PROGBUF0: u8 = 0x20;
    /// System bus access control and status.
    pub const SBCS: u8 = 0x38;
    /// System bus address, bits 31:0.
    pub const SBADDRESS0: u8 = 0x39;
    /// System bus data, bits 31:0.
    pub const SBDATA0: u8 = 0x3c;
    /// Halt summary 0.
    pub const HALTSUM0: u8 = 0x40;
}

pub(crate) const DMCONTROL_DMACTIVE: u32 = 1 << 0;
pub(crate) const DMCONTROL_NDMRESET: u32 = 1 << 1;
pub(crate) const DMCONTROL_CLRRESETHALTREQ: u32 = 1 << 2;
pub(crate) const DMCONTROL_SETRESETHALTREQ: u32 = 1 << 3;
pub(crate) const DMCONTROL_ACKHAVERESET: u32 = 1 << 28;
pub(crate) const DMCONTROL_HARTRESET: u32 = 1 << 29;
pub(crate) const DMCONTROL_RESUMEREQ: u32 = 1 << 30;
pub(crate) const DMCONTROL_HALTREQ: u32 = 1 << 31;
const DMCONTROL_HARTSELLO_SHIFT: u32 = 16;
const DMCONTROL_HARTSELHI_SHIFT: u32 = 6;
/// The most hartsel can hold: twenty bits, ten in hartsello and ten in hartselhi.
const HARTSEL_MAX: u32 = (1 << 20) - 1;

pub(crate) const ABSTRACTCS_BUSY: u32 = 1 << 12;
pub(crate) const ABSTRACTCS_CMDERR_SHIFT: u32 = 8;
pub(crate) const ABSTRACTCS_CMDERR_MASK: u32 = 0x7 << ABSTRACTCS_CMDERR_SHIFT;

/// The `cmderr` codes (section 3.14.6).
pub mod cmderr {
    /// An abstract command was running when `command`, `abstractcs` or `abstractauto` was written,
    /// or a data or program buffer register was accessed.
    pub const BUSY: u8 = 1;
    /// The command is not supported, with these options or at all.
    pub const NOT_SUPPORTED: u8 = 2;
    /// An exception occurred while the command ran, for example in the program buffer.
    pub const EXCEPTION: u8 = 3;
    /// The hart was not in the state the command needs (halted or running), or was unavailable.
    pub const HALT_RESUME: u8 = 4;
    /// A bus error: alignment, access size or timeout.
    pub const BUS: u8 = 5;
    /// Any other failure.
    pub const OTHER: u8 = 7;
}

pub(crate) const CMD_ACCESS_REGISTER: u32 = 0 << 24;
pub(crate) const CMD_AARSIZE_32: u32 = 2 << 20;
pub(crate) const CMD_POSTEXEC: u32 = 1 << 18;
pub(crate) const CMD_TRANSFER: u32 = 1 << 17;
pub(crate) const CMD_WRITE: u32 = 1 << 16;

/// The abstract register number of GPR `n` (section 3.7.1.1, Table 4: `0x1000` to `0x101f`).
pub const fn gpr(n: u16) -> u16 {
    0x1000 + n
}

/// The abstract register number of CSR `n`, which is the CSR's own number (Table 4: `0x0000` to
/// `0x0fff`); `dcsr` is `0x7b0`, `dpc` `0x7b1`.
pub const fn csr(n: u16) -> u16 {
    n
}

/// The last CSR number: CSR numbers are 12 bits, the abstract register numbers `0x0000` to
/// `0x0fff` (Table 4).
const LAST_CSR: u16 = 0x0fff;

/// The GPR numbers of `a0` and `s0`, which a Debug Module's own code may borrow ([`Dm::guarded`]).
const A0: u16 = 10;
const S0: u16 = 8;

/// Refuses a CSR number past [`LAST_CSR`].
fn check_csr(n: u16) -> Result<(), DmError> {
    if n > LAST_CSR { Err(DmError::NoSuchCsr(n)) } else { Ok(()) }
}

/// The abstract register number of floating-point register `n` (Table 4: `0x1020` to `0x103f`).
pub const fn fpr(n: u16) -> u16 {
    0x1020 + n
}

/// How many times a status poll (halt, resume, activation, or a busy abstract command) is retried
/// before it is a timeout.
pub(crate) const POLL_LIMIT: u32 = 4096;

/// What `dmstatus` reports (section 3.14.1), for the harts currently selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmStatus(pub u32);

impl DmStatus {
    const fn bit(self, n: u32) -> bool {
        (self.0 >> n) & 1 == 1
    }

    /// `version`, bits 3:0: 0 none, 1 spec 0.11, 2 spec 0.13, 3 spec 1.0, 15 custom.
    pub const fn version(self) -> u8 {
        (self.0 & 0xf) as u8
    }
    /// `hasresethaltreq`, bit 5: halt-on-reset is supported.
    pub const fn has_reset_halt_req(self) -> bool {
        self.bit(5)
    }
    /// `authenticated`, bit 7.
    pub const fn authenticated(self) -> bool {
        self.bit(7)
    }
    /// `anyhalted`, bit 8.
    pub const fn any_halted(self) -> bool {
        self.bit(8)
    }
    /// `allhalted`, bit 9.
    pub const fn all_halted(self) -> bool {
        self.bit(9)
    }
    /// `anyrunning`, bit 10.
    pub const fn any_running(self) -> bool {
        self.bit(10)
    }
    /// `allrunning`, bit 11.
    pub const fn all_running(self) -> bool {
        self.bit(11)
    }
    /// `anyunavail`, bit 12.
    pub const fn any_unavailable(self) -> bool {
        self.bit(12)
    }
    /// `allunavail`, bit 13.
    pub const fn all_unavailable(self) -> bool {
        self.bit(13)
    }
    /// `anynonexistent`, bit 14.
    pub const fn any_nonexistent(self) -> bool {
        self.bit(14)
    }
    /// `allnonexistent`, bit 15.
    pub const fn all_nonexistent(self) -> bool {
        self.bit(15)
    }
    /// `allresumeack`, bit 17.
    pub const fn all_resume_ack(self) -> bool {
        self.bit(17)
    }
    /// `anyhavereset`, bit 18.
    pub const fn any_have_reset(self) -> bool {
        self.bit(18)
    }
    /// `allhavereset`, bit 19: every selected hart has been reset since its `havereset` was last
    /// acknowledged.
    pub const fn all_have_reset(self) -> bool {
        self.bit(19)
    }
    /// `impebreak`, bit 22: an implicit `ebreak` follows the program buffer.
    pub const fn implicit_ebreak(self) -> bool {
        self.bit(22)
    }
    /// `ndmresetpending`, bit 24: `ndmreset` is set, or the reset it started is still in progress.
    /// Defined from spec 1.0; a module of an earlier version reads it as 0.
    pub const fn ndm_reset_pending(self) -> bool {
        self.bit(24)
    }
}

/// The abstract command interface, as `abstractcs` and `dmstatus` describe it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AbstractCaps {
    /// The program buffer's size in words (`abstractcs.progbufsize`).
    pub(crate) progbuf_words: u8,
    /// Whether an implicit `ebreak` follows the program buffer (`dmstatus.impebreak`).
    pub(crate) implicit_ebreak: bool,
    /// How many abstract data registers there are (`abstractcs.datacount`).
    pub(crate) data_count: u8,
}

/// What the Debug Module offers, as [`Dm::examine`] finds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmInfo {
    /// `dmstatus.version`.
    pub version: u8,
    /// How many bits of hartsel the module implements (HARTSELLEN, section 3.14.2).
    pub hartsel_bits: u8,
    /// How many harts the module reaches: indexes from 0 up to the first nonexistent one (section 3.3).
    pub harts: u32,
    /// The program buffer's size in words (`abstractcs.progbufsize`).
    pub progbuf_words: u8,
    /// How many abstract data registers the module implements (`abstractcs.datacount`).
    pub data_count: u8,
    /// Whether an implicit `ebreak` follows the program buffer (`dmstatus.impebreak`).
    pub implicit_ebreak: bool,
    /// Whether halt-on-reset is supported (`dmstatus.hasresethaltreq`).
    pub reset_halt: bool,
    /// The system bus access block, when the module has one.
    pub system_bus: Option<crate::SystemBus>,
}

/// A Debug Module reached over a [`Dmi`] link, with one hart selected (hart 0 to begin with).
///
/// Every `dmcontrol` write keeps the selected hart and `dmactive` set, so selecting a hart sticks.
pub struct Dm<T: Dmi> {
    pub(crate) dmi: T,
    hartsel: u32,
    /// The system bus access block as last read from `sbcs`, once it has been.
    pub(crate) bus: Option<Option<crate::SystemBus>>,
    /// The abstract command interface, once it has been read.
    caps: Option<AbstractCaps>,
    /// Whether `abstractauto.autoexecdata[0]` can be set, once it has been tried.
    pub(crate) autoexec: Option<bool>,
    /// Whether the Access Memory command works at each access size (byte, halfword, word), once it
    /// has been tried. `Some(false)` after the module answers "not supported".
    pub(crate) abstract_memory: [Option<bool>; 3],
    /// The harts whose halt-on-reset request [`Dm::set_reset_halt`] last set.
    pub(crate) reset_halt: std::collections::BTreeSet<u32>,
    /// `Some` while [`Dm::hold_reset`] holds the platform in reset, with how it catches the hart
    /// as the reset ends, where it does.
    pub(crate) held_reset: Option<Option<crate::run_control::ResetCatch>>,
    /// The harts whose `dcsr.step` [`Dm::step_on`] left set: a resume of one clears it first. A
    /// reset clears the bit in the hart and leaves the record, so that hart's next resume reads
    /// `dcsr` once to find the bit clear and writes nothing.
    pub(crate) stepping: std::collections::BTreeSet<u32>,
    /// The harts whose `tselect` has answered, so that they have the trigger registers.
    pub(crate) trigger_registers: std::collections::BTreeSet<u32>,
    /// Whether each hart's `tinfo` answers, once it has been read: a hart on which it raises an
    /// exception is not asked again.
    pub(crate) tinfo: std::collections::BTreeMap<u32, bool>,
}

impl<T: Dmi> Dm<T> {
    /// Wraps a DMI link, with hart 0 selected. Call [`Dm::activate`] (or [`Dm::enable`]) first.
    pub fn new(dmi: T) -> Self {
        Self {
            dmi,
            hartsel: 0,
            bus: None,
            caps: None,
            autoexec: None,
            abstract_memory: [None; 3],
            reset_halt: std::collections::BTreeSet::new(),
            held_reset: None,
            stepping: std::collections::BTreeSet::new(),
            trigger_registers: std::collections::BTreeSet::new(),
            tinfo: std::collections::BTreeMap::new(),
        }
    }

    /// The link, for what only it offers.
    pub fn dmi_mut(&mut self) -> &mut T {
        &mut self.dmi
    }

    /// Gives the link back.
    pub fn into_dmi(self) -> T {
        self.dmi
    }

    /// The selected hart's index.
    pub const fn hart(&self) -> u32 {
        self.hartsel
    }

    /// Writes `dmactive` and returns `dmstatus.version` (`2` = spec 0.13, `3` = 1.0), without waiting
    /// for `dmactive` to read back as set. [`Dm::activate`] waits, as spec 1.0 requires.
    pub fn enable(&mut self) -> Result<u8, DmError> {
        self.dmi.dmi_write(reg::DMCONTROL, self.control(0))?;
        Ok(self.status()?.version())
    }

    /// Activates the module and returns `dmstatus.version`: writes `dmactive`, then polls `dmcontrol`
    /// until `dmactive` reads 1 before anything else, since the module may ignore writes until it has
    /// (section 3.14.2).
    pub fn activate(&mut self) -> Result<u8, DmError> {
        self.dmi.dmi_write(reg::DMCONTROL, self.control(0))?;
        let mut tries = 0;
        while self.dmi.dmi_read(reg::DMCONTROL)? & DMCONTROL_DMACTIVE == 0 {
            tries += 1;
            if tries >= POLL_LIMIT {
                return Err(DmError::ActivateTimeout);
            }
        }
        Ok(self.status()?.version())
    }

    /// Reads `dmstatus`.
    pub fn status(&mut self) -> Result<DmStatus, DmError> {
        Ok(DmStatus(self.dmi.dmi_read(reg::DMSTATUS)?))
    }

    /// Finds what the module offers: how many hartsel bits it implements, by writing all ones and
    /// reading back what stuck; how many harts there are, by selecting each from 0 until
    /// `anynonexistent` (section 3.3); and its program buffer, data registers and system bus. Hart 0
    /// is selected after.
    pub fn examine(&mut self) -> Result<DmInfo, DmError> {
        self.hartsel = HARTSEL_MAX;
        self.dmi.dmi_write(reg::DMCONTROL, self.control(0))?;
        let written = self.dmi.dmi_read(reg::DMCONTROL)?;
        let hartsel = ((written >> DMCONTROL_HARTSELLO_SHIFT) & 0x3ff) | (((written >> DMCONTROL_HARTSELHI_SHIFT) & 0x3ff) << 10);
        let hartsel_bits = (32 - hartsel.leading_zeros()) as u8;
        let highest = if hartsel_bits == 0 { 0 } else { (1u32 << hartsel_bits) - 1 };
        let mut harts = 0;
        while harts <= highest {
            self.select_hart(harts)?;
            if self.status()?.any_nonexistent() {
                break;
            }
            harts += 1;
        }
        self.select_hart(0)?;
        let status = self.status()?;
        let abstractcs = self.dmi.dmi_read(reg::ABSTRACTCS)?;
        let system_bus = self.system_bus()?;
        Ok(DmInfo {
            version: status.version(),
            hartsel_bits,
            harts,
            progbuf_words: ((abstractcs >> 24) & 0x1f) as u8,
            data_count: (abstractcs & 0xf) as u8,
            implicit_ebreak: status.implicit_ebreak(),
            reset_halt: status.has_reset_halt_req(),
            system_bus,
        })
    }

    /// Selects hart `hart`: later halts, resumes and abstract commands apply to it.
    ///
    /// # Errors
    /// [`DmError::NoSuchHart`] for an index past the twenty bits hartsel has, and the link's errors.
    pub fn select_hart(&mut self, hart: u32) -> Result<(), DmError> {
        if hart > HARTSEL_MAX {
            return Err(DmError::NoSuchHart(hart));
        }
        if hart != self.hartsel {
            self.abstract_memory = [None; 3];
        }
        self.hartsel = hart;
        self.dmi.dmi_write(reg::DMCONTROL, self.control(0))
    }

    /// Requests a halt of the selected hart and waits until it reports halted, then drops `haltreq`
    /// (so a later [`Dm::resume`] is not immediately re-halted).
    pub fn halt(&mut self) -> Result<(), DmError> {
        self.dmi.dmi_write(reg::DMCONTROL, self.control(DMCONTROL_HALTREQ))?;
        self.poll(DmStatus::all_halted, DmError::HaltTimeout)?;
        self.dmi.dmi_write(reg::DMCONTROL, self.control(0))?;
        Ok(())
    }

    /// Requests a resume of the selected hart and waits for its resume acknowledgement. Where
    /// [`Dm::step_on`] left the hart's `dcsr.step` set, it is cleared first, so the hart runs on
    /// rather than executing one instruction.
    pub fn resume(&mut self) -> Result<(), DmError> {
        if self.stepping.contains(&self.hart()) {
            self.clear_step()?;
        }
        self.request_resume().map(|_| ())
    }

    /// Writes `resumereq`, waits for the selected hart's resume acknowledgement, then drops the
    /// request; returns the `dmstatus` that showed the acknowledgement.
    pub(crate) fn request_resume(&mut self) -> Result<DmStatus, DmError> {
        self.dmi.dmi_write(reg::DMCONTROL, self.control(DMCONTROL_RESUMEREQ))?;
        let status = self.poll(DmStatus::all_resume_ack, DmError::ResumeTimeout)?;
        self.dmi.dmi_write(reg::DMCONTROL, self.control(0))?;
        Ok(status)
    }

    /// True if the selected hart currently reports halted.
    pub fn is_halted(&mut self) -> Result<bool, DmError> {
        Ok(self.status()?.all_halted())
    }

    /// Reads abstract register `regno` (build one with [`gpr`], [`csr`] or [`fpr`]) with an Access
    /// Register abstract command. A read that ends in an exception leaves the hart's other registers
    /// as they were ([`Dm::guarded`]).
    pub fn read_register(&mut self, regno: u16) -> Result<u32, DmError> {
        let command = CMD_ACCESS_REGISTER | CMD_AARSIZE_32 | CMD_TRANSFER | u32::from(regno);
        self.guarded(self.may_raise(regno, false), |dm| {
            dm.run_abstract(command)?;
            dm.dmi.dmi_read(reg::DATA0)
        })
    }

    /// Writes `value` to abstract register `regno`. A write that ends in an exception leaves the
    /// hart's other registers as they were ([`Dm::guarded`]).
    pub fn write_register(&mut self, regno: u16, value: u32) -> Result<(), DmError> {
        let command = CMD_ACCESS_REGISTER | CMD_AARSIZE_32 | CMD_TRANSFER | CMD_WRITE | u32::from(regno);
        self.guarded(self.may_raise(regno, true), |dm| {
            dm.dmi.dmi_write(reg::DATA0, value)?;
            dm.run_abstract(command)
        })
    }

    /// Runs `command` on the selected hart so that the hart's registers are as they were should it
    /// end in an exception, where `may_raise` says it can.
    ///
    /// A Debug Module may lose registers of the hart's when a command ends in an exception: on the
    /// ESP32-C6, `a0` then holds the module's own base address, and after a register write `s0` holds
    /// the value written. So `a0` and `s0` are read before such a command and written back after one
    /// that raised an exception, which is then the error returned.
    pub(crate) fn guarded<R>(
        &mut self,
        may_raise: bool,
        command: impl FnOnce(&mut Self) -> Result<R, DmError>,
    ) -> Result<R, DmError> {
        if !may_raise {
            return command(self);
        }
        let kept = [(A0, self.read_gpr(A0)?), (S0, self.read_gpr(S0)?)];
        let result = command(self);
        if matches!(result, Err(DmError::AbstractCommand(cmderr::EXCEPTION))) {
            for (register, value) in kept {
                self.write_gpr(register, value)?;
            }
        }
        result
    }

    /// Whether a transfer of abstract register `regno` can end in an exception on the selected hart:
    /// one of a register the hart may lack, or a write of one its number makes read-only (the
    /// privileged architecture's section 2.1). Every hart has the general registers; in Debug Mode,
    /// `dcsr` and `dpc` (the debug specification's section 4.9); and the machine-mode registers the
    /// privileged architecture asks of every hart. The trigger registers count once the hart's
    /// `tselect` has answered, and `tinfo` once it has.
    pub(crate) fn may_raise(&self, regno: u16, write: bool) -> bool {
        // mstatus, misa, mie and mtvec; mscratch, mepc, mcause, mtval and mip; mvendorid, marchid,
        // mimpid and mhartid.
        const MACHINE: [u16; 13] = [0x300, 0x301, 0x304, 0x305, 0x340, 0x341, 0x342, 0x343, 0x344, 0xf11, 0xf12, 0xf13, 0xf14];
        use crate::triggers::{TDATA1, TDATA2, TINFO, TSELECT};
        match regno {
            0x1000..=0x101f => false,
            0..=LAST_CSR if write && regno >> 10 == 0b11 => true,
            crate::DCSR | crate::DPC => false,
            TSELECT | TDATA1 | TDATA2 => !self.trigger_registers.contains(&self.hartsel),
            TINFO => self.tinfo.get(&self.hartsel) != Some(&true),
            0..=LAST_CSR => !MACHINE.contains(&regno),
            _ => true,
        }
    }

    /// Reads GPR `n`.
    pub fn read_gpr(&mut self, n: u16) -> Result<u32, DmError> {
        self.read_register(gpr(n))
    }

    /// Writes GPR `n`.
    pub fn write_gpr(&mut self, n: u16, value: u32) -> Result<(), DmError> {
        self.write_register(gpr(n), value)
    }

    /// Reads CSR `n` (e.g. `dpc` = `0x7b1`) with an Access Register command. Where the module does
    /// not support that command for CSRs, the value is moved through `s0` by the program buffer
    /// instead (section 3.7.1.1 requires abstract access to the GPRs only; B.2.6.2).
    ///
    /// # Errors
    /// [`DmError::NoSuchCsr`] for a number past `0x0fff`, before anything is sent: the abstract
    /// register numbers above the CSRs name the GPRs and the floating-point registers (Table 4).
    pub fn read_csr(&mut self, n: u16) -> Result<u32, DmError> {
        check_csr(n)?;
        let mut result = self.read_register(csr(n));
        if result == Err(DmError::AbstractCommand(cmderr::NOT_SUPPORTED)) && self.abstract_caps()?.progbuf_words > 0 {
            result = self.read_csr_by_program(n);
        }
        self.learn(n, result.as_ref().map(|_| ()));
        result
    }

    /// Writes CSR `n`, through the program buffer where abstract CSR access is not supported, as
    /// [`Dm::read_csr`] does, and refuses a number past `0x0fff` as it does.
    pub fn write_csr(&mut self, n: u16, value: u32) -> Result<(), DmError> {
        check_csr(n)?;
        let mut result = self.write_register(csr(n), value);
        if result == Err(DmError::AbstractCommand(cmderr::NOT_SUPPORTED)) && self.abstract_caps()?.progbuf_words > 0 {
            result = self.write_csr_by_program(n, value);
        }
        self.learn(n, result.as_ref().copied());
        result
    }

    /// Records what an access of CSR `n` showed of the selected hart: that it has the trigger
    /// registers, where `tselect` answered, and whether it has `tinfo` ([`Dm::may_raise`]).
    fn learn(&mut self, n: u16, outcome: Result<(), &DmError>) {
        use crate::triggers::{TINFO, TSELECT};
        let hart = self.hartsel;
        match (n, outcome) {
            (TSELECT, Ok(())) => {
                self.trigger_registers.insert(hart);
            }
            (TINFO, Ok(())) => {
                self.tinfo.insert(hart, true);
            }
            (TINFO, Err(DmError::AbstractCommand(cmderr::EXCEPTION))) => {
                self.tinfo.insert(hart, false);
            }
            _ => {}
        }
    }

    /// The abstract command interface's description, read from `abstractcs` and `dmstatus` the first
    /// time it is needed.
    pub(crate) fn abstract_caps(&mut self) -> Result<AbstractCaps, DmError> {
        if let Some(caps) = self.caps {
            return Ok(caps);
        }
        let abstractcs = self.dmi.dmi_read(reg::ABSTRACTCS)?;
        let status = self.status()?;
        let caps = AbstractCaps {
            progbuf_words: ((abstractcs >> 24) & 0x1f) as u8,
            implicit_ebreak: status.implicit_ebreak(),
            data_count: (abstractcs & 0xf) as u8,
        };
        self.caps = Some(caps);
        Ok(caps)
    }

    /// A `dmcontrol` value: `bits`, with `dmactive` set and the selected hart in hartsel.
    pub(crate) const fn control(&self, bits: u32) -> u32 {
        bits | DMCONTROL_DMACTIVE
            | ((self.hartsel & 0x3ff) << DMCONTROL_HARTSELLO_SHIFT)
            | (((self.hartsel >> 10) & 0x3ff) << DMCONTROL_HARTSELHI_SHIFT)
    }

    /// Issues an abstract command and waits for it to finish, surfacing any `cmderr`.
    pub(crate) fn run_abstract(&mut self, command: u32) -> Result<(), DmError> {
        self.dmi.dmi_write(reg::COMMAND, command)?;
        let cmderr = self.wait_abstract()?;
        if cmderr != 0 {
            self.dmi.dmi_write(reg::ABSTRACTCS, ABSTRACTCS_CMDERR_MASK)?;
            return Err(DmError::AbstractCommand(cmderr));
        }
        Ok(())
    }

    /// Polls `dmstatus` until `done` holds, and returns the status that held; fails with `timeout`
    /// after [`POLL_LIMIT`] tries.
    pub(crate) fn poll(&mut self, done: impl Fn(DmStatus) -> bool, timeout: DmError) -> Result<DmStatus, DmError> {
        let mut tries = 0;
        loop {
            let status = self.status()?;
            if done(status) {
                return Ok(status);
            }
            tries += 1;
            if tries >= POLL_LIMIT {
                return Err(timeout);
            }
        }
    }
}

/// A Debug Module operation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DmError {
    /// A DMI operation failed, or the link reported something it should not (its message).
    Dmi(String),
    /// The transport under the DMI failed, the adapter or its USB link (its message).
    Transport(String),
    /// `dmactive` did not read back as set within the poll limit.
    ActivateTimeout,
    /// The hart did not report halted within the poll limit.
    HaltTimeout,
    /// The hart did not acknowledge resume within the poll limit.
    ResumeTimeout,
    /// An abstract command stayed busy past the poll limit.
    AbstractTimeout,
    /// An abstract command reported a `cmderr` (the RISC-V Debug `cmderr` code).
    AbstractCommand(u8),
    /// A hart index past what hartsel can hold.
    NoSuchHart(u32),
    /// A CSR number past `0x0fff`: CSR numbers are 12 bits.
    NoSuchCsr(u16),
    /// The module has no system bus access block, or none that takes this access size.
    NoSystemBus,
    /// A system bus access failed with `sberror` (section 3.14.22: 1 timeout, 2 bad address, 3
    /// alignment, 4 unsupported size, 7 other).
    SystemBus(u8),
    /// The system bus stayed busy past the poll limit.
    SystemBusTimeout,
    /// A system bus access was made while the bus manager was busy, and was lost (`sbbusyerror`).
    SystemBusBusy,
    /// A program does not fit the program buffer: its length in instructions, and how many fit with
    /// the `ebreak` that must end it (none when the module has no program buffer).
    ProgramTooLong {
        /// The program's length in instructions.
        words: usize,
        /// How many instructions fit.
        capacity: usize,
    },
    /// No way to reach memory takes this access: no system bus for its size, no Access Memory
    /// command, and no program buffer large enough.
    NoMemoryAccess,
    /// After a reset, the selected hart did not report it within the poll limit.
    ResetTimeout,
    /// The module does not implement `hartreset`.
    NoHartReset,
    /// The module does not implement halt-on-reset (`dmstatus.hasresethaltreq` is 0).
    NoResetHalt,
    /// There is no trigger at this index, or it has no type this host drives.
    NoTrigger(u32),
    /// The trigger at this index did not keep the configuration written to it, or the range asked
    /// for cannot be expressed.
    TriggerRefused(u32),
    /// A program-buffer instruction could not be encoded (what the encoder refused).
    Unencodable(String),
}

impl fmt::Display for DmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DmError::Dmi(message) => write!(f, "DMI error: {message}"),
            DmError::Transport(message) => write!(f, "debug transport error: {message}"),
            DmError::ActivateTimeout => write!(f, "dmactive did not read back as set within the poll limit"),
            DmError::HaltTimeout => write!(f, "hart did not halt within the poll limit"),
            DmError::ResumeTimeout => write!(f, "hart did not acknowledge resume within the poll limit"),
            DmError::AbstractTimeout => write!(f, "abstract command stayed busy past the poll limit"),
            DmError::AbstractCommand(code) => write!(f, "abstract command failed (cmderr {code})"),
            DmError::NoSuchHart(hart) => write!(f, "no hart {hart}: hartsel holds at most 20 bits"),
            DmError::NoSuchCsr(n) => write!(f, "no CSR {n:#x}: CSR numbers are 12 bits, 0x000 to 0xfff"),
            DmError::NoSystemBus => write!(f, "the Debug Module has no system bus access for this size"),
            DmError::SystemBus(code) => write!(f, "system bus access failed (sberror {code})"),
            DmError::SystemBusTimeout => write!(f, "the system bus stayed busy past the poll limit"),
            DmError::SystemBusBusy => write!(f, "a system bus access came while the bus was busy, and was lost"),
            DmError::ProgramTooLong { words, capacity } => {
                write!(f, "a program of {words} instructions does not fit the program buffer, which holds {capacity}")
            }
            DmError::NoMemoryAccess => write!(f, "the Debug Module offers no way to make this memory access"),
            DmError::ResetTimeout => write!(f, "the hart did not report its reset within the poll limit"),
            DmError::NoHartReset => write!(f, "the Debug Module does not implement hartreset"),
            DmError::NoResetHalt => write!(f, "the Debug Module does not implement halt-on-reset"),
            DmError::NoTrigger(index) => write!(f, "no trigger this host can drive at index {index}"),
            DmError::TriggerRefused(index) => write!(f, "trigger {index} did not keep the configuration written to it"),
            DmError::Unencodable(what) => write!(f, "a program-buffer instruction could not be encoded: {what}"),
        }
    }
}

impl std::error::Error for DmError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A minimal Debug Module model: halt/resume flags and an Access Register engine over a GPR file,
    /// with abstract commands completing immediately (never busy, no cmderr).
    #[derive(Default)]
    struct MockDm {
        dmcontrol: u32,
        halted: bool,
        resumeack: bool,
        data0: u32,
        gprs: BTreeMap<u16, u32>,
    }

    impl Dmi for MockDm {
        fn dmi_read(&mut self, addr: u8) -> Result<u32, DmError> {
            Ok(match addr {
                reg::DMCONTROL => self.dmcontrol,
                reg::DMSTATUS => {
                    let mut s = 2u32;
                    if self.halted {
                        s |= 1 << 9;
                    }
                    if self.resumeack {
                        s |= 1 << 17;
                    }
                    s
                }
                reg::ABSTRACTCS => 0,
                reg::DATA0 => self.data0,
                _ => 0,
            })
        }

        fn dmi_write(&mut self, addr: u8, data: u32) -> Result<(), DmError> {
            match addr {
                reg::DMCONTROL => {
                    self.dmcontrol = data & !(DMCONTROL_HALTREQ | DMCONTROL_RESUMEREQ);
                    if data & DMCONTROL_HALTREQ != 0 {
                        self.halted = true;
                    }
                    if data & DMCONTROL_RESUMEREQ != 0 {
                        self.halted = false;
                        self.resumeack = true;
                    }
                }
                reg::DATA0 => self.data0 = data,
                reg::COMMAND => {
                    let regno = (data & 0xffff) as u16;
                    if data & CMD_WRITE != 0 {
                        self.gprs.insert(regno, self.data0);
                    } else {
                        self.data0 = *self.gprs.get(&regno).unwrap_or(&0);
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn enable_reports_the_debug_version() {
        let mut mock = MockDm::default();
        assert_eq!(Dm::new(&mut mock).enable().unwrap(), 2);
    }

    #[test]
    fn activate_waits_for_dmactive_to_read_back() {
        let mut mock = MockDm::default();
        assert_eq!(Dm::new(&mut mock).activate().unwrap(), 2);
        assert_eq!(mock.dmcontrol & DMCONTROL_DMACTIVE, DMCONTROL_DMACTIVE);
    }

    #[test]
    fn halt_and_resume_track_hart_state() {
        let mut mock = MockDm::default();
        let mut dm = Dm::new(&mut mock);
        dm.enable().unwrap();
        dm.halt().unwrap();
        assert!(dm.is_halted().unwrap());
        dm.resume().unwrap();
        assert!(!dm.is_halted().unwrap());
    }

    #[test]
    fn writes_then_reads_a_gpr_via_abstract_commands() {
        let mut mock = MockDm::default();
        let mut dm = Dm::new(&mut mock);
        dm.enable().unwrap();
        dm.write_gpr(15, 0xDEAD_BEEF).unwrap();
        assert_eq!(dm.read_gpr(15).unwrap(), 0xDEAD_BEEF);
        assert_eq!(*mock.gprs.get(&0x100f).unwrap(), 0xDEAD_BEEF);
    }

    #[test]
    fn the_selected_hart_rides_in_every_dmcontrol_write() {
        let mut mock = MockDm::default();
        let mut dm = Dm::new(&mut mock);
        dm.select_hart(0x1001).unwrap();
        dm.halt().unwrap();
        assert_eq!(dm.hart(), 0x1001);
        assert_eq!(mock.dmcontrol, (1 << 16) | (4 << 6) | DMCONTROL_DMACTIVE);
        assert_eq!(Dm::new(&mut mock).select_hart(1 << 20), Err(DmError::NoSuchHart(1 << 20)));
    }
}
