//! Memory through the Debug Module's system bus access block: physical addresses, no hart involved,
//! so a running hart is not disturbed (RISC-V Debug Specification 1.0, sections 3.10 and 3.14.22 to
//! 3.14.30, and the sequences of B.2.7.1 and B.2.8.1).

use crate::dm::POLL_LIMIT;
use crate::{Dm, DmError, Dmi, DmiOp, reg};

/// How many words of a block read go in one batch, where the link batches: a run that a busy
/// status stops is read again, so a shorter run wastes less.
pub const BATCH_WORDS: usize = 512;

const SBCS_SBBUSYERROR: u32 = 1 << 22;
const SBCS_SBBUSY: u32 = 1 << 21;
const SBCS_SBREADONADDR: u32 = 1 << 20;
const SBCS_SBACCESS_SHIFT: u32 = 17;
const SBCS_SBAUTOINCREMENT: u32 = 1 << 16;
const SBCS_SBREADONDATA: u32 = 1 << 15;
const SBCS_SBERROR_SHIFT: u32 = 12;
const SBCS_SBERROR_MASK: u32 = 0x7 << SBCS_SBERROR_SHIFT;

/// An access size, as `sbaccess` encodes it: the base-2 logarithm of the byte count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessSize {
    /// 8 bits.
    Byte = 0,
    /// 16 bits.
    Halfword = 1,
    /// 32 bits.
    Word = 2,
}

impl AccessSize {
    /// The access's width in bytes.
    pub const fn bytes(self) -> u32 {
        1 << self as u32
    }
}

/// What the system bus access block offers (`sbcs`, section 3.14.22).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemBus {
    /// `sbversion`: 1 for spec 0.13 and 1.0, 0 for drafts before 2018.
    pub version: u8,
    /// `sbasize`: the width of a system bus address in bits.
    pub address_bits: u8,
    /// `sbaccess8`.
    pub access8: bool,
    /// `sbaccess16`.
    pub access16: bool,
    /// `sbaccess32`.
    pub access32: bool,
}

impl SystemBus {
    /// Reads the block's description out of an `sbcs` value, or `None` when `sbasize` is 0: no
    /// system bus access.
    pub const fn from_sbcs(sbcs: u32) -> Option<SystemBus> {
        let address_bits = ((sbcs >> 5) & 0x7f) as u8;
        if address_bits == 0 {
            return None;
        }
        Some(SystemBus {
            version: (sbcs >> 29) as u8,
            address_bits,
            access8: sbcs & 1 != 0,
            access16: sbcs & 2 != 0,
            access32: sbcs & 4 != 0,
        })
    }

    /// Whether the block takes accesses of `size`.
    pub const fn supports(self, size: AccessSize) -> bool {
        match size {
            AccessSize::Byte => self.access8,
            AccessSize::Halfword => self.access16,
            AccessSize::Word => self.access32,
        }
    }
}

impl<T: Dmi> Dm<T> {
    /// Reads `sbcs` and describes the system bus access block, or `None` when there is none.
    pub fn system_bus(&mut self) -> Result<Option<SystemBus>, DmError> {
        let bus = SystemBus::from_sbcs(self.dmi.dmi_read(reg::SBCS)?);
        self.bus = Some(bus);
        Ok(bus)
    }

    /// Reads one value of `size` at `address` over the system bus (B.2.7.1): `sbcs` set to the size
    /// with `sbreadonaddr`, the address written, which starts the read, then `sbdata0` read once the
    /// bus manager is idle.
    pub fn read_bus(&mut self, address: u32, size: AccessSize) -> Result<u32, DmError> {
        self.require(size)?;
        self.dmi.dmi_write(reg::SBCS, sbcs_for(size) | SBCS_SBREADONADDR)?;
        self.dmi.dmi_write(reg::SBADDRESS0, address)?;
        self.wait_bus()?;
        let value = self.dmi.dmi_read(reg::SBDATA0)?;
        self.check_bus()?;
        Ok(value & mask(size))
    }

    /// Writes one value of `size` at `address` over the system bus (B.2.8.1).
    pub fn write_bus(&mut self, address: u32, value: u32, size: AccessSize) -> Result<(), DmError> {
        self.require(size)?;
        self.dmi.dmi_write(reg::SBCS, sbcs_for(size))?;
        self.dmi.dmi_write(reg::SBADDRESS0, address)?;
        self.dmi.dmi_write(reg::SBDATA0, value & mask(size))?;
        self.wait_bus()?;
        self.check_bus()
    }

    /// Reads `out.len()` consecutive words from `address` over the system bus (B.2.7.1's block read):
    /// with `sbreadonaddr`, `sbreadondata` and `sbautoincrement` set, writing the address starts the
    /// first read and each read of `sbdata0` returns a word and starts the next; the last word is read
    /// with `sbreadondata` cleared, so no read past the block is made.
    ///
    /// A read of `sbdata0` that lands while the bus manager is still busy sets `sbbusyerror` and is
    /// lost, so the block is checked at its end, and read again a word at a time if it was.
    ///
    /// Where the link sends operations together ([`Dmi::batches`]), each run of up to
    /// [`BATCH_WORDS`] words goes as one batch: the stream is set up, and its reads of `sbdata0` and
    /// the `sbcs` write that ends it are one [`Dmi::dmi_batch`]. A batch the link stops partway is
    /// read again access by access.
    pub fn read_bus_block(&mut self, address: u32, out: &mut [u32]) -> Result<(), DmError> {
        self.require(AccessSize::Word)?;
        if !self.dmi.batches() {
            return self.stream_bus_block(address, out);
        }
        for (index, run) in out.chunks_mut(BATCH_WORDS).enumerate() {
            self.batch_bus_block(address.wrapping_add((4 * BATCH_WORDS * index) as u32), run)?;
        }
        Ok(())
    }

    /// One batch of [`Dm::read_bus_block`].
    fn batch_bus_block(&mut self, address: u32, out: &mut [u32]) -> Result<(), DmError> {
        let Some((_, rest)) = out.split_last() else { return Ok(()) };
        let streaming = sbcs_for(AccessSize::Word) | SBCS_SBREADONADDR | SBCS_SBAUTOINCREMENT;
        self.dmi.dmi_write(reg::SBCS, streaming | if rest.is_empty() { 0 } else { SBCS_SBREADONDATA })?;
        self.dmi.dmi_write(reg::SBADDRESS0, address)?;
        let mut ops = vec![DmiOp::Read(reg::SBDATA0); rest.len()];
        if !rest.is_empty() {
            ops.push(DmiOp::Write(reg::SBCS, streaming));
        }
        ops.push(DmiOp::Read(reg::SBDATA0));
        let Some(values) = self.dmi.dmi_batch(&ops)? else {
            self.dmi.dmi_write(reg::SBCS, SBCS_SBERROR_MASK | SBCS_SBBUSYERROR)?;
            return self.stream_bus_block(address, out);
        };
        if values.len() != out.len() {
            return Err(DmError::Dmi(format!("a batch of {} reads returned {} values", out.len(), values.len())));
        }
        out.copy_from_slice(&values);
        match self.check_bus() {
            // The bus manager may still be busy with the access the batch left in flight: wait for
            // it, or the first read made again is lost as well.
            Err(DmError::SystemBusBusy) => {
                self.wait_bus()?;
                self.read_bus_words(address, out)
            }
            other => other,
        }
    }

    /// [`Dm::read_bus_block`] access by access.
    fn stream_bus_block(&mut self, address: u32, out: &mut [u32]) -> Result<(), DmError> {
        let Some((last, rest)) = out.split_last_mut() else { return Ok(()) };
        let streaming = sbcs_for(AccessSize::Word) | SBCS_SBREADONADDR | SBCS_SBAUTOINCREMENT;
        self.dmi.dmi_write(reg::SBCS, streaming | if rest.is_empty() { 0 } else { SBCS_SBREADONDATA })?;
        self.dmi.dmi_write(reg::SBADDRESS0, address)?;
        for word in rest.iter_mut() {
            *word = self.dmi.dmi_read(reg::SBDATA0)?;
        }
        if !rest.is_empty() {
            self.dmi.dmi_write(reg::SBCS, streaming)?;
        }
        self.wait_bus()?;
        *last = self.dmi.dmi_read(reg::SBDATA0)?;
        match self.check_bus() {
            Err(DmError::SystemBusBusy) => self.read_bus_words(address, out),
            other => other,
        }
    }

    /// Reads `out.len()` words from `address` one access each: what a block read falls back to
    /// when some read of `sbdata0` came too early (`sbbusyerror`).
    fn read_bus_words(&mut self, address: u32, out: &mut [u32]) -> Result<(), DmError> {
        for (index, word) in out.iter_mut().enumerate() {
            *word = self.read_bus(address.wrapping_add(4 * index as u32), AccessSize::Word)?;
        }
        Ok(())
    }

    /// Writes `words` to consecutive words from `address` over the system bus (B.2.8.1's block write):
    /// with `sbautoincrement` set, each write of `sbdata0` writes a word and moves to the next. A
    /// write that lands while the bus manager is busy is lost and sets `sbbusyerror`, so the block is
    /// checked at its end and written again a word at a time if it was.
    ///
    /// Where the link sends operations together ([`Dmi::batches`]), each run of up to
    /// [`BATCH_WORDS`] words goes as one batch: the stream is set up, and its writes of `sbdata0` are
    /// one [`Dmi::dmi_batch`]. A batch the link stops partway is written again access by access.
    pub fn write_bus_block(&mut self, address: u32, words: &[u32]) -> Result<(), DmError> {
        self.require(AccessSize::Word)?;
        if !self.dmi.batches() {
            return self.stream_write_block(address, words);
        }
        for (index, run) in words.chunks(BATCH_WORDS).enumerate() {
            self.batch_write_block(address.wrapping_add((4 * BATCH_WORDS * index) as u32), run)?;
        }
        Ok(())
    }

    /// One batch of [`Dm::write_bus_block`].
    fn batch_write_block(&mut self, address: u32, words: &[u32]) -> Result<(), DmError> {
        self.dmi.dmi_write(reg::SBCS, sbcs_for(AccessSize::Word) | SBCS_SBAUTOINCREMENT)?;
        self.dmi.dmi_write(reg::SBADDRESS0, address)?;
        let ops: Vec<DmiOp> = words.iter().map(|word| DmiOp::Write(reg::SBDATA0, *word)).collect();
        if self.dmi.dmi_batch(&ops)?.is_none() {
            self.dmi.dmi_write(reg::SBCS, SBCS_SBERROR_MASK | SBCS_SBBUSYERROR)?;
            return self.stream_write_block(address, words);
        }
        self.finish_write_block(address, words)
    }

    /// [`Dm::write_bus_block`] access by access.
    fn stream_write_block(&mut self, address: u32, words: &[u32]) -> Result<(), DmError> {
        self.dmi.dmi_write(reg::SBCS, sbcs_for(AccessSize::Word) | SBCS_SBAUTOINCREMENT)?;
        self.dmi.dmi_write(reg::SBADDRESS0, address)?;
        for word in words {
            self.dmi.dmi_write(reg::SBDATA0, *word)?;
        }
        self.finish_write_block(address, words)
    }

    /// Waits for a block's last write and checks the block, and writes it again a word at a time
    /// if some write landed while the bus manager was busy.
    fn finish_write_block(&mut self, address: u32, words: &[u32]) -> Result<(), DmError> {
        self.wait_bus()?;
        match self.check_bus() {
            Err(DmError::SystemBusBusy) => {
                for (index, word) in words.iter().enumerate() {
                    self.write_bus(address.wrapping_add(4 * index as u32), *word, AccessSize::Word)?;
                }
                Ok(())
            }
            other => other,
        }
    }

    /// Refuses an access the block does not take, reading `sbcs` the first time only.
    fn require(&mut self, size: AccessSize) -> Result<(), DmError> {
        if self.bus_supports(size)? { Ok(()) } else { Err(DmError::NoSystemBus) }
    }

    /// Whether there is a system bus access block that takes accesses of `size`, reading `sbcs`
    /// the first time only.
    pub(crate) fn bus_supports(&mut self, size: AccessSize) -> Result<bool, DmError> {
        let bus = match self.bus {
            Some(bus) => bus,
            None => self.system_bus()?,
        };
        Ok(bus.is_some_and(|bus| bus.supports(size)))
    }

    /// Polls `sbcs` until the bus manager is idle.
    fn wait_bus(&mut self) -> Result<(), DmError> {
        for _ in 0..POLL_LIMIT {
            if self.dmi.dmi_read(reg::SBCS)? & SBCS_SBBUSY == 0 {
                return Ok(());
            }
        }
        Err(DmError::SystemBusTimeout)
    }

    /// Reads `sbcs` for an error left by the accesses before, and clears it: [`DmError::SystemBus`]
    /// for `sberror`, [`DmError::SystemBusBusy`] for `sbbusyerror` (an access made while the bus
    /// manager was busy, and lost). Both fields are write-1-to-clear.
    fn check_bus(&mut self) -> Result<(), DmError> {
        let sbcs = self.dmi.dmi_read(reg::SBCS)?;
        let error = ((sbcs & SBCS_SBERROR_MASK) >> SBCS_SBERROR_SHIFT) as u8;
        let busy_error = sbcs & SBCS_SBBUSYERROR != 0;
        if error != 0 || busy_error {
            self.dmi.dmi_write(reg::SBCS, SBCS_SBERROR_MASK | SBCS_SBBUSYERROR)?;
        }
        if error != 0 {
            return Err(DmError::SystemBus(error));
        }
        if busy_error {
            return Err(DmError::SystemBusBusy);
        }
        Ok(())
    }
}

/// `sbcs` with `sbaccess` set to `size` and nothing else.
const fn sbcs_for(size: AccessSize) -> u32 {
    (size as u32) << SBCS_SBACCESS_SHIFT
}

/// The low bits a value of `size` occupies in `sbdata0` (section 3.10, Table 5), and in `data0` for
/// the Access Memory command.
pub(crate) const fn mask(size: AccessSize) -> u32 {
    match size {
        AccessSize::Byte => 0xff,
        AccessSize::Halfword => 0xffff,
        AccessSize::Word => u32::MAX,
    }
}
