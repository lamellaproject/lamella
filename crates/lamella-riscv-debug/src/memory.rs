//! Memory by whichever way the Debug Module offers it: the system bus, the Access Memory command, or
//! the program buffer, tried in that order (RISC-V Debug Specification 1.0, sections 3.7.1.3, 3.8
//! and 3.10).
//!
//! The system bus needs no hart, so it reaches memory while the hart runs, without disturbing it. The
//! Access Memory command acts as the selected hart and may need it halted; the program buffer always
//! does. A method that fails because the hart is running is passed over for the next; a method the
//! module answers "not supported" is passed over from then on.
//!
//! A byte or halfword where the system bus takes only words is made by the hart where it can be: by
//! the Access Memory command, or by the program buffer while the hart is halted. Otherwise it is
//! read as its word, and written by reading its word, changing the bytes, and writing the word back.
//! That is not one narrow bus cycle, and a write races anything else writing the same word.

use crate::dm::cmderr;
use crate::system_bus::mask;
use crate::{AccessSize, Dm, DmError, Dmi};

impl<T: Dmi> Dm<T> {
    /// Reads the word at `address`.
    pub fn read_word(&mut self, address: u32) -> Result<u32, DmError> {
        self.read_value(address, AccessSize::Word)
    }

    /// Writes the word at `address`.
    pub fn write_word(&mut self, address: u32, value: u32) -> Result<(), DmError> {
        self.write_value(address, value, AccessSize::Word)
    }

    /// Reads the halfword at `address`.
    pub fn read_halfword(&mut self, address: u32) -> Result<u16, DmError> {
        Ok(self.read_value(address, AccessSize::Halfword)? as u16)
    }

    /// Writes the halfword at `address`.
    pub fn write_halfword(&mut self, address: u32, value: u16) -> Result<(), DmError> {
        self.write_value(address, u32::from(value), AccessSize::Halfword)
    }

    /// Reads the byte at `address`.
    pub fn read_byte(&mut self, address: u32) -> Result<u8, DmError> {
        Ok(self.read_value(address, AccessSize::Byte)? as u8)
    }

    /// Writes the byte at `address`.
    pub fn write_byte(&mut self, address: u32, value: u8) -> Result<(), DmError> {
        self.write_value(address, u32::from(value), AccessSize::Byte)
    }

    /// Reads `out.len()` consecutive words from `address`, as a block where the method allows.
    pub fn read_words(&mut self, address: u32, out: &mut [u32]) -> Result<(), DmError> {
        if self.bus_supports(AccessSize::Word)? {
            return self.read_bus_block(address, out);
        }
        if self.may_try_abstract_memory(AccessSize::Word) {
            let attempt = self.read_memory_block_abstract(address, out);
            if let Some(result) = self.settle_abstract_memory(AccessSize::Word, attempt) {
                return result;
            }
        }
        if self.program_capacity()? > 0 {
            return self.read_memory_block_by_program(address, out);
        }
        Err(DmError::NoMemoryAccess)
    }

    /// Writes `words` to consecutive words from `address`, as a block where the method allows.
    pub fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), DmError> {
        if self.bus_supports(AccessSize::Word)? {
            return self.write_bus_block(address, words);
        }
        if self.may_try_abstract_memory(AccessSize::Word) {
            let attempt = self.write_memory_block_abstract(address, words);
            if let Some(result) = self.settle_abstract_memory(AccessSize::Word, attempt) {
                return result;
            }
        }
        if self.program_capacity()? > 0 {
            return self.write_memory_block_by_program(address, words);
        }
        Err(DmError::NoMemoryAccess)
    }

    /// Reads one value of `size`, by the first method that takes it.
    fn read_value(&mut self, address: u32, size: AccessSize) -> Result<u32, DmError> {
        if self.bus_supports(size)? {
            return self.read_bus(address, size);
        }
        if self.may_try_abstract_memory(size) {
            let attempt = self.read_memory_abstract(address, size);
            if let Some(result) = self.settle_abstract_memory(size, attempt) {
                return result;
            }
        }
        let program = self.program_capacity()? > 0;
        if program && self.is_halted()? {
            return self.read_memory_by_program(address, size);
        }
        if size != AccessSize::Word && self.bus_supports(AccessSize::Word)? {
            let shift = 8 * (address & 3);
            return Ok((self.read_bus(address & !3, AccessSize::Word)? >> shift) & mask(size));
        }
        if program {
            return self.read_memory_by_program(address, size);
        }
        Err(DmError::NoMemoryAccess)
    }

    /// Writes one value of `size`, by the first method that takes it.
    fn write_value(&mut self, address: u32, value: u32, size: AccessSize) -> Result<(), DmError> {
        if self.bus_supports(size)? {
            return self.write_bus(address, value, size);
        }
        if self.may_try_abstract_memory(size) {
            let attempt = self.write_memory_abstract(address, value, size);
            if let Some(result) = self.settle_abstract_memory(size, attempt) {
                return result;
            }
        }
        let program = self.program_capacity()? > 0;
        if program && self.is_halted()? {
            return self.write_memory_by_program(address, value, size);
        }
        if size != AccessSize::Word && self.bus_supports(AccessSize::Word)? {
            let word_address = address & !3;
            let shift = 8 * (address & 3);
            let word = self.read_bus(word_address, AccessSize::Word)?;
            let merged = (word & !(mask(size) << shift)) | ((value & mask(size)) << shift);
            return self.write_bus(word_address, merged, AccessSize::Word);
        }
        if program {
            return self.write_memory_by_program(address, value, size);
        }
        Err(DmError::NoMemoryAccess)
    }

    /// Whether the Access Memory command is still worth trying at `size`: not yet answered "not
    /// supported" for the selected hart.
    fn may_try_abstract_memory(&self, size: AccessSize) -> bool {
        self.abstract_memory[size as usize] != Some(false)
    }

    /// Reads an Access Memory attempt: its result when it settled the access, or `None` to go on to
    /// the next method -- when the module does not support the command at `size`, which is
    /// remembered, or the hart is not in the state the command needs.
    fn settle_abstract_memory<R>(&mut self, size: AccessSize, attempt: Result<R, DmError>) -> Option<Result<R, DmError>> {
        match attempt {
            Err(DmError::AbstractCommand(cmderr::NOT_SUPPORTED)) => {
                self.abstract_memory[size as usize] = Some(false);
                None
            }
            Err(DmError::AbstractCommand(cmderr::HALT_RESUME)) => None,
            other => {
                if other.is_ok() {
                    self.abstract_memory[size as usize] = Some(true);
                }
                Some(other)
            }
        }
    }
}
