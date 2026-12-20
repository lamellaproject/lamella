//! Memory through the Access Memory abstract command: the selected hart's view of memory, accessed
//! by the Debug Module on the hart's behalf (RISC-V Debug Specification 1.0, section 3.7.1.3, and the
//! sequences of B.2.7.3 and B.2.8.3).
//!
//! The command is optional, and a module may support it at some access sizes, with or without
//! `aampostincrement`, or only while the hart is halted. A module that does not take a form answers
//! `cmderr` 2 (not supported), and these methods hand that answer back as
//! [`DmError::AbstractCommand`]; a module with fewer than two data registers cannot take the command
//! at all on a 32-bit hart, and is answered the same way without being asked.

use crate::dm::cmderr;
use crate::system_bus::mask;
use crate::{AccessSize, Dm, DmError, Dmi, reg};

const CMD_ACCESS_MEMORY: u32 = 2 << 24;
const CMD_AAMSIZE_SHIFT: u32 = 20;
const CMD_AAMPOSTINCREMENT: u32 = 1 << 19;
const CMD_AAM_WRITE: u32 = 1 << 16;

impl<T: Dmi> Dm<T> {
    /// Reads one value of `size` at `address` with the Access Memory command: the address in
    /// `data1`, the value back in the low bits of `data0` (B.2.7.3).
    pub fn read_memory_abstract(&mut self, address: u32, size: AccessSize) -> Result<u32, DmError> {
        self.require_data1()?;
        self.dmi.dmi_write(reg::DATA1, address)?;
        self.run_abstract(access_memory(size))?;
        Ok(self.dmi.dmi_read(reg::DATA0)? & mask(size))
    }

    /// Writes one value of `size` at `address` with the Access Memory command (B.2.8.3).
    pub fn write_memory_abstract(&mut self, address: u32, value: u32, size: AccessSize) -> Result<(), DmError> {
        self.require_data1()?;
        self.dmi.dmi_write(reg::DATA1, address)?;
        self.dmi.dmi_write(reg::DATA0, value & mask(size))?;
        self.run_abstract(access_memory(size) | CMD_AAM_WRITE)
    }

    /// Reads `out.len()` consecutive words from `address` with the Access Memory command and
    /// `aampostincrement` (B.2.7.3's block read): the command reads word 0, and with `abstractauto`
    /// each read of `data0` hands over a word and reads the next; without it, each command is
    /// written. Exactly the block's words are read.
    ///
    /// Where the module does not support `aampostincrement`, the words are read one command each.
    /// A read of `data0` that lands while a command is still running is lost and sets `cmderr` to
    /// busy, so the block is checked at its end, and read again one command at a time if it was.
    pub fn read_memory_block_abstract(&mut self, address: u32, out: &mut [u32]) -> Result<(), DmError> {
        self.require_data1()?;
        if out.is_empty() {
            return Ok(());
        }
        match self.stream_abstract_read(address, out) {
            Err(DmError::AbstractCommand(cmderr::NOT_SUPPORTED | cmderr::BUSY)) => {
                for (offset, word) in (0u32..).map(|index| 4 * index).zip(out.iter_mut()) {
                    *word = self.read_memory_abstract(address.wrapping_add(offset), AccessSize::Word)?;
                }
                Ok(())
            }
            other => other,
        }
    }

    /// Writes `words` to consecutive words from `address` with the Access Memory command and
    /// `aampostincrement` (B.2.8.3's block write), each further write of `data0` running the command
    /// again where `abstractauto` is implemented. Without `aampostincrement`, or after a write lost
    /// to a running command, the words are written one command each.
    pub fn write_memory_block_abstract(&mut self, address: u32, words: &[u32]) -> Result<(), DmError> {
        self.require_data1()?;
        if words.is_empty() {
            return Ok(());
        }
        match self.stream_abstract_write(address, words) {
            Err(DmError::AbstractCommand(cmderr::NOT_SUPPORTED | cmderr::BUSY)) => {
                for (offset, word) in (0u32..).map(|index| 4 * index).zip(words) {
                    self.write_memory_abstract(address.wrapping_add(offset), *word, AccessSize::Word)?;
                }
                Ok(())
            }
            other => other,
        }
    }

    /// The block read with `aampostincrement`: after the first command `data0` holds word 0 and
    /// `data1` the next address; each further command, or read of `data0` under `abstractauto`,
    /// hands over one word and reads the next, and the last word is read with neither.
    fn stream_abstract_read(&mut self, address: u32, out: &mut [u32]) -> Result<(), DmError> {
        let command = access_memory(AccessSize::Word) | CMD_AAMPOSTINCREMENT;
        self.dmi.dmi_write(reg::DATA1, address)?;
        self.run_abstract(command)?;
        let Some((last, streamed)) = out.split_last_mut() else { return Ok(()) };
        if !streamed.is_empty() && self.enable_autoexec()? {
            let read = streamed.iter_mut().try_for_each(|word| {
                *word = self.dmi.dmi_read(reg::DATA0)?;
                Ok::<(), DmError>(())
            });
            let ended = self.end_autoexec();
            read?;
            match ended? {
                0 => {}
                code => return Err(DmError::AbstractCommand(code)),
            }
        } else {
            for word in streamed.iter_mut() {
                *word = self.dmi.dmi_read(reg::DATA0)?;
                self.run_abstract(command)?;
            }
        }
        *last = self.dmi.dmi_read(reg::DATA0)?;
        Ok(())
    }

    /// The block write with `aampostincrement`.
    fn stream_abstract_write(&mut self, address: u32, words: &[u32]) -> Result<(), DmError> {
        let command = access_memory(AccessSize::Word) | CMD_AAM_WRITE | CMD_AAMPOSTINCREMENT;
        let Some((first, rest)) = words.split_first() else { return Ok(()) };
        self.dmi.dmi_write(reg::DATA1, address)?;
        self.dmi.dmi_write(reg::DATA0, *first)?;
        self.run_abstract(command)?;
        if !rest.is_empty() && self.enable_autoexec()? {
            let written = rest.iter().try_for_each(|word| self.dmi.dmi_write(reg::DATA0, *word));
            let ended = self.end_autoexec();
            written?;
            match ended? {
                0 => Ok(()),
                code => Err(DmError::AbstractCommand(code)),
            }
        } else {
            for word in rest {
                self.dmi.dmi_write(reg::DATA0, *word)?;
                self.run_abstract(command)?;
            }
            Ok(())
        }
    }

    /// Refuses the command, as the module would, where there is no `data1` to hold its address.
    fn require_data1(&mut self) -> Result<(), DmError> {
        if self.abstract_caps()?.data_count < 2 {
            return Err(DmError::AbstractCommand(cmderr::NOT_SUPPORTED));
        }
        Ok(())
    }
}

/// An Access Memory command of `size`, physical addresses, a read.
const fn access_memory(size: AccessSize) -> u32 {
    CMD_ACCESS_MEMORY | ((size as u32) << CMD_AAMSIZE_SHIFT)
}
