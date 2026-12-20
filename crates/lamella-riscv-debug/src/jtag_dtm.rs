//! The JTAG Debug Transport Module: the Debug Module Interface reached through a TAP's `dtmcs` and
//! `dmi` registers (RISC-V Debug Specification 1.0, section 6.1).

use crate::{DmError, Dmi, DmiOp};
use core::fmt;
use lamella_jtag::{Bits, Idcode, JtagAdapter, JtagError, Tap};

/// The TAP instruction that selects IDCODE (section 6.1.2, Table 16).
pub const IR_IDCODE: u64 = 0x01;
/// The TAP instruction that selects `dtmcs`.
pub const IR_DTMCS: u64 = 0x10;
/// The TAP instruction that selects `dmi`.
pub const IR_DMI: u64 = 0x11;

/// The shortest instruction register a DTM's TAP has: five bits (section 6.1.2).
pub const MIN_IR_LEN: usize = 5;

/// `dmi.op` written: ignore address and data.
const OP_NOP: u64 = 0;
/// `dmi.op` written: read from address.
const OP_READ: u64 = 1;
/// `dmi.op` written: write data to address.
const OP_WRITE: u64 = 2;

/// `dmi.op` read back: the previous operation failed; sticky until `dtmcs.dmireset`.
const STATUS_FAILED: u64 = 2;
/// `dmi.op` read back: an operation was attempted while the previous one was in progress; sticky
/// until `dtmcs.dmireset`.
const STATUS_BUSY: u64 = 3;

/// `dtmcs.dmireset`, bit 16: clears the sticky error state.
const DTMCS_DMIRESET: u64 = 1 << 16;
/// `dtmcs.dtmhardreset`, bit 17 (`dmihardreset` in 0.13.2): resets the DTM, forgetting any
/// outstanding DMI transaction.
const DTMCS_DTMHARDRESET: u64 = 1 << 17;

/// How many times one access is retried after a busy response before it is a failure.
const BUSY_RETRIES: u32 = 64;

/// The most Run-Test/Idle cycles a busy response grows the wait after each scan to.
const MAX_IDLE: u32 = 4096;

/// What `dtmcs` reports (section 6.1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dtmcs(pub u32);

impl Dtmcs {
    /// `version`, bits 3:0: 0 for spec 0.11, 1 for 0.13 and 1.0, 15 for none described.
    pub const fn version(self) -> u8 {
        (self.0 & 0xf) as u8
    }

    /// `abits`, bits 9:4: the width of `dmi.address`.
    pub const fn abits(self) -> u8 {
        ((self.0 >> 4) & 0x3f) as u8
    }

    /// `dmistat`, bits 11:10: a read-only alias of `dmi.op`.
    pub const fn dmistat(self) -> u8 {
        ((self.0 >> 10) & 0x3) as u8
    }

    /// `idle`, bits 14:12: the fewest Run-Test/Idle cycles a debugger should spend after every DMI scan
    /// to avoid a busy response; 0 means none, 1 means enter and leave at once, and so on.
    pub const fn idle(self) -> u8 {
        ((self.0 >> 12) & 0x7) as u8
    }

    /// `errinfo`, bits 20:18, which the 1.0 edition adds: 0 when not implemented, 4 when there is
    /// nothing to report.
    pub const fn errinfo(self) -> u8 {
        ((self.0 >> 18) & 0x7) as u8
    }
}

/// Why the DTM could not be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DtmError {
    /// The TAP or its adapter failed.
    Jtag(JtagError),
    /// `dtmcs.version` names a DTM this crate does not drive: only version 1 (spec 0.13 and 1.0) is.
    UnsupportedVersion(Dtmcs),
    /// `dtmcs.abits` is outside what a `dmi` scan here carries (1 to 30), or below the 7 bits the
    /// Debug Module's registers need.
    UnsupportedAbits(Dtmcs),
}

impl fmt::Display for DtmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DtmError::Jtag(error) => write!(f, "{error}"),
            DtmError::UnsupportedVersion(dtmcs) => write!(
                f,
                "the DTM reports version {} (dtmcs {:#010x}); only version 1, of spec 0.13 and 1.0, is driven",
                dtmcs.version(),
                dtmcs.0
            ),
            DtmError::UnsupportedAbits(dtmcs) => {
                write!(f, "the DTM reports a dmi address of {} bits (dtmcs {:#010x})", dtmcs.abits(), dtmcs.0)
            }
        }
    }
}

impl std::error::Error for DtmError {}

impl From<JtagError> for DtmError {
    fn from(error: JtagError) -> Self {
        DtmError::Jtag(error)
    }
}

/// A RISC-V JTAG DTM: the Debug Module Interface through a TAP. It implements [`Dmi`], so a
/// [`crate::Dm`] drives the Debug Module through it.
pub struct JtagDtm<A: JtagAdapter> {
    tap: Tap<A>,
    ir_len: usize,
    abits: u8,
    /// Run-Test/Idle cycles spent after each `dmi` scan: `dtmcs.idle`'s hint, grown on a busy response.
    idle: u32,
    /// The instruction the TAP holds, when known.
    selected: Option<u64>,
}

impl<A: JtagAdapter> JtagDtm<A> {
    /// A DTM behind `tap`, whose instruction register is `ir_len` bits. Call [`JtagDtm::connect`]
    /// before any DMI access.
    ///
    /// # Panics
    /// If `ir_len` is shorter than [`MIN_IR_LEN`].
    pub fn new(tap: Tap<A>, ir_len: usize) -> Self {
        assert!(ir_len >= MIN_IR_LEN, "a DTM's instruction register is at least {MIN_IR_LEN} bits, not {ir_len}");
        Self { tap, ir_len, abits: 0, idle: 0, selected: None }
    }

    /// The TAP, for what only it offers.
    pub fn tap_mut(&mut self) -> &mut Tap<A> {
        &mut self.tap
    }

    /// Gives the TAP back.
    pub fn into_tap(self) -> Tap<A> {
        self.tap
    }

    /// The Run-Test/Idle cycles spent after each `dmi` scan.
    pub const fn idle_cycles(&self) -> u32 {
        self.idle
    }

    /// Resets the TAP, reads `dtmcs`, and takes the `dmi` address width and idle hint from it.
    ///
    /// # Errors
    /// [`DtmError::UnsupportedVersion`] or [`DtmError::UnsupportedAbits`] for a DTM this crate does
    /// not drive, and [`DtmError::Jtag`] when the TAP failed.
    pub fn connect(&mut self) -> Result<Dtmcs, DtmError> {
        self.tap.reset();
        self.selected = Some(IR_IDCODE);
        let dtmcs = self.read_dtmcs()?;
        if dtmcs.version() != 1 {
            return Err(DtmError::UnsupportedVersion(dtmcs));
        }
        if !(7..=30).contains(&dtmcs.abits()) {
            return Err(DtmError::UnsupportedAbits(dtmcs));
        }
        self.abits = dtmcs.abits();
        self.idle = u32::from(dtmcs.idle().saturating_sub(1));
        Ok(dtmcs)
    }

    /// Reads the IDCODE: resets the TAP, which selects IDCODE (section 6.1.2), and scans 32 bits.
    ///
    /// # Errors
    /// [`JtagError`] when the TAP failed.
    pub fn read_idcode(&mut self) -> Result<Idcode, JtagError> {
        self.tap.reset();
        self.selected = Some(IR_IDCODE);
        let scan = self.tap.scan_dr(&Bits::repeat(false, 32), true)?;
        let captured = self.tap.execute()?;
        Ok(Idcode(captured[scan.map_or(0, |id| id.index())].value(0, 32) as u32))
    }

    /// Reads `dtmcs`.
    ///
    /// # Errors
    /// [`JtagError`] when the TAP failed.
    pub fn read_dtmcs(&mut self) -> Result<Dtmcs, JtagError> {
        self.select(IR_DTMCS)?;
        let scan = self.tap.scan_dr(&Bits::repeat(false, 32), true)?;
        let captured = self.tap.execute()?;
        Ok(Dtmcs(captured[scan.map_or(0, |id| id.index())].value(0, 32) as u32))
    }

    /// Clears the sticky DMI error state with `dtmcs.dmireset`.
    ///
    /// # Errors
    /// [`JtagError`] when the TAP failed.
    pub fn dmi_reset(&mut self) -> Result<(), JtagError> {
        self.write_dtmcs(DTMCS_DMIRESET)
    }

    /// Resets the DTM with `dtmcs.dtmhardreset`, which forgets any outstanding DMI transaction.
    ///
    /// # Errors
    /// [`JtagError`] when the TAP failed.
    pub fn hard_reset(&mut self) -> Result<(), JtagError> {
        self.write_dtmcs(DTMCS_DTMHARDRESET)
    }

    fn write_dtmcs(&mut self, value: u64) -> Result<(), JtagError> {
        self.select(IR_DTMCS)?;
        self.tap.scan_dr(&Bits::from_value(value, 32), false)?;
        self.tap.execute()?;
        Ok(())
    }

    /// Queues an instruction scan selecting `instruction`, unless the TAP already holds it.
    fn select(&mut self, instruction: u64) -> Result<(), JtagError> {
        if self.selected == Some(instruction) {
            return Ok(());
        }
        self.tap.scan_ir(&Bits::from_value(instruction, self.ir_len), false)?;
        self.selected = Some(instruction);
        Ok(())
    }

    /// One `dmi` scan: `op`, `address` and `data` in; the previous operation's data and status out.
    fn dmi_scan(&mut self, op: u64, address: u8, data: u32) -> Result<(u32, u64), JtagError> {
        self.select(IR_DMI)?;
        let value = op | (u64::from(data) << 2) | (u64::from(address) << 34);
        let scan = self.tap.scan_dr(&Bits::from_value(value, 34 + usize::from(self.abits)), true)?;
        if self.idle > 0 {
            self.tap.idle(self.idle)?;
        }
        let captured = self.tap.execute()?;
        let bits = &captured[scan.map_or(0, |id| id.index())];
        Ok((bits.value(2, 32) as u32, bits.value(0, 2)))
    }

    /// One DMI access, by the sequence of section B.2.1: scan the operation in, then scan again to
    /// capture its result. A busy result is cleared with `dtmcs.dmireset` and the second scan repeated,
    /// with more Run-Test/Idle cycles after each scan from then on.
    fn access(&mut self, op: u64, address: u8, data: u32) -> Result<u32, DmError> {
        if self.abits == 0 {
            return Err(DmError::Dmi(String::from("the DTM is not connected; call connect first")));
        }
        let transport = |error: JtagError| DmError::Transport(error.to_string());
        let (_, status) = self.dmi_scan(op, address, data).map_err(transport)?;
        if status != 0 {
            self.dmi_reset().map_err(transport)?;
            self.dmi_scan(op, address, data).map_err(transport)?;
        }
        for _ in 0..BUSY_RETRIES {
            let (result, status) = self.dmi_scan(OP_NOP, 0, 0).map_err(transport)?;
            match status {
                0 => return Ok(result),
                STATUS_BUSY => {
                    self.dmi_reset().map_err(transport)?;
                    self.idle = (self.idle * 2 + 1).min(MAX_IDLE);
                }
                STATUS_FAILED => {
                    self.dmi_reset().map_err(transport)?;
                    return Err(DmError::Dmi(format!("the DMI operation at {address:#04x} failed")));
                }
                other => {
                    self.dmi_reset().map_err(transport)?;
                    return Err(DmError::Dmi(format!("the DMI returned the reserved status {other}")));
                }
            }
        }
        Err(DmError::Dmi(format!(
            "the DMI operation at {address:#04x} stayed busy after {BUSY_RETRIES} retries"
        )))
    }
}

impl<A: JtagAdapter> JtagDtm<A> {
    /// [`Dmi::dmi_batch`] for this DTM: one `dmi` scan per operation and a closing `nop`, each
    /// followed by the Run-Test/Idle wait, all executed together. Each scan's capture holds the
    /// result of the operation before it (section 6.1.5), so the results are read off the scans
    /// after their operations. A busy status is sticky and every scan after it is ignored, which is
    /// what makes a batch safe to send whole (section 6.1.5): it is cleared with `dtmcs.dmireset`,
    /// the wait grows as [`JtagDtm::access`] grows it, and the batch reports that it stopped.
    fn batch(&mut self, ops: &[DmiOp]) -> Result<Option<Vec<u32>>, DmError> {
        if self.abits == 0 {
            return Err(DmError::Dmi(String::from("the DTM is not connected; call connect first")));
        }
        let transport = |error: JtagError| DmError::Transport(error.to_string());
        self.select(IR_DMI).map_err(transport)?;
        let length = 34 + usize::from(self.abits);
        let mut scans = Vec::with_capacity(ops.len() + 1);
        let fields = ops.iter().map(|op| match *op {
            DmiOp::Read(address) => (OP_READ, address, 0),
            DmiOp::Write(address, data) => (OP_WRITE, address, data),
        });
        for (op, address, data) in fields.chain([(OP_NOP, 0, 0)]) {
            let value = op | (u64::from(data) << 2) | (u64::from(address) << 34);
            scans.push(self.tap.scan_dr(&Bits::from_value(value, length), true).map_err(transport)?);
            if self.idle > 0 {
                self.tap.idle(self.idle).map_err(transport)?;
            }
        }
        let captured = self.tap.execute().map_err(transport)?;
        let capture = |index: usize| &captured[scans[index].map_or(0, |id| id.index())];
        if capture(0).value(0, 2) != 0 {
            self.dmi_reset().map_err(transport)?;
            return Ok(None);
        }
        let mut reads = Vec::new();
        for (index, op) in ops.iter().enumerate() {
            let bits = capture(index + 1);
            match bits.value(0, 2) {
                0 => {
                    if let DmiOp::Read(_) = op {
                        reads.push(bits.value(2, 32) as u32);
                    }
                }
                STATUS_BUSY => {
                    self.dmi_reset().map_err(transport)?;
                    self.idle = (self.idle * 2 + 1).min(MAX_IDLE);
                    return Ok(None);
                }
                STATUS_FAILED => {
                    self.dmi_reset().map_err(transport)?;
                    let address = match *op {
                        DmiOp::Read(address) | DmiOp::Write(address, _) => address,
                    };
                    return Err(DmError::Dmi(format!("the DMI operation at {address:#04x} failed")));
                }
                other => {
                    self.dmi_reset().map_err(transport)?;
                    return Err(DmError::Dmi(format!("the DMI returned the reserved status {other}")));
                }
            }
        }
        Ok(Some(reads))
    }
}

impl<A: JtagAdapter> Dmi for JtagDtm<A> {
    fn batches(&self) -> bool {
        true
    }

    fn dmi_batch(&mut self, ops: &[DmiOp]) -> Result<Option<Vec<u32>>, DmError> {
        self.batch(ops)
    }

    fn dmi_read(&mut self, addr: u8) -> Result<u32, DmError> {
        self.access(OP_READ, addr, 0)
    }

    fn dmi_write(&mut self, addr: u8, data: u32) -> Result<(), DmError> {
        self.access(OP_WRITE, addr, data).map(|_| ())
    }
}
