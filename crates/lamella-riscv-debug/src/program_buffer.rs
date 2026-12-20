//! The program buffer: small programs a halted hart runs in Debug Mode, and the register moves and
//! memory accesses built from them (RISC-V Debug Specification 1.0, sections 3.7.1.1 and 3.8, and the
//! sequences of B.2.6.2, B.2.7.2 and B.2.8.2).
//!
//! The programs borrow `s0` and `s1`. Each operation saves the ones it uses first and writes them
//! back last, so the hart resumes with the values it halted with; `a0`, which a module may lose to
//! a program that raises an exception, is written back after one that did.

use lamella_asm_riscv32::{AssembleError, Encoder, Reg};

use crate::dm::{
    ABSTRACTCS_BUSY, ABSTRACTCS_CMDERR_MASK, ABSTRACTCS_CMDERR_SHIFT, AbstractCaps, CMD_AARSIZE_32, CMD_ACCESS_REGISTER, CMD_POSTEXEC,
    CMD_TRANSFER, CMD_WRITE, POLL_LIMIT, cmderr,
};
use crate::{AccessSize, Dm, DmError, Dmi, gpr, reg};

/// `s0` (`x8`): the address register of the memory programs, and the register a CSR value moves
/// through.
const S0: Reg = match Reg::new(8) {
    Some(register) => register,
    None => panic!("x8 is an integer register"),
};
/// `s1` (`x9`): the data register of the memory programs.
const S1: Reg = match Reg::new(9) {
    Some(register) => register,
    None => panic!("x9 is an integer register"),
};
/// `a0` (`x10`), which no program here uses, and which a module may lose when one raises an
/// exception.
const A0: Reg = match Reg::new(10) {
    Some(register) => register,
    None => panic!("x10 is an integer register"),
};

/// `abstractauto.autoexecdata[0]`: each access to `data0` runs `command` again (section 3.14.8).
const AUTOEXEC_DATA0: u32 = 1;

impl<T: Dmi> Dm<T> {
    /// How many instructions a program may have: the whole buffer when the module ends it with an
    /// implicit `ebreak`, one word fewer otherwise, for the `ebreak` that must end the program
    /// (section 3.8). 0 when there is no program buffer.
    pub fn program_capacity(&mut self) -> Result<usize, DmError> {
        Ok(capacity(self.abstract_caps()?))
    }

    /// Writes `program` into the program buffer, followed by an `ebreak` unless the program fills
    /// the buffer and the module supplies an implicit one (section 3.8).
    ///
    /// # Errors
    /// [`DmError::ProgramTooLong`] for a program longer than [`Dm::program_capacity`], and the link's
    /// errors.
    pub fn write_program(&mut self, program: &[u32]) -> Result<(), DmError> {
        let caps = self.abstract_caps()?;
        let capacity = capacity(caps);
        if program.len() > capacity {
            return Err(DmError::ProgramTooLong { words: program.len(), capacity });
        }
        for (slot, word) in (reg::PROGBUF0..).zip(program) {
            self.dmi.dmi_write(slot, *word)?;
        }
        if program.len() < usize::from(caps.progbuf_words) {
            let ebreak = assemble(Encoder::ebreak)?;
            self.dmi.dmi_write(reg::PROGBUF0 + program.len() as u8, ebreak[0])?;
        }
        Ok(())
    }

    /// Runs the program buffer once on the selected hart, which must be halted: an Access Register
    /// command with `postexec` and no transfer. An exception ends the program, leaves the hart in
    /// Debug Mode, and fails with `cmderr` 3 (section 3.8); on a module that loses registers to an
    /// exception, `a0` is then lost too ([`Dm::guarded`]), which the caller of this primitive keeps
    /// itself.
    pub fn execute_program(&mut self) -> Result<(), DmError> {
        self.run_abstract(CMD_ACCESS_REGISTER | CMD_POSTEXEC)
    }

    /// Reads one value of `size` at `address` by having the halted hart load it, zero-extended
    /// (B.2.7.2). Addresses are the hart's own, physical or virtual as its configuration makes them.
    pub fn read_memory_by_program(&mut self, address: u32, size: AccessSize) -> Result<u32, DmError> {
        let program = assemble(|encoder| match size {
            AccessSize::Byte => encoder.lbu(S0, S0, 0),
            AccessSize::Halfword => encoder.lhu(S0, S0, 0),
            AccessSize::Word => encoder.lw(S0, S0, 0),
        })?;
        self.with_saved(&[S0], |dm| {
            dm.write_program(&program)?;
            dm.write_gpr_and_execute(S0, address)?;
            dm.read_gpr(gpr_number(S0))
        })
    }

    /// Writes one value of `size` at `address` by having the halted hart store it (B.2.8.2).
    pub fn write_memory_by_program(&mut self, address: u32, value: u32, size: AccessSize) -> Result<(), DmError> {
        let program = assemble(|encoder| match size {
            AccessSize::Byte => encoder.sb(S1, S0, 0),
            AccessSize::Halfword => encoder.sh(S1, S0, 0),
            AccessSize::Word => encoder.sw(S1, S0, 0),
        })?;
        self.with_saved(&[S0, S1], |dm| {
            dm.write_program(&program)?;
            dm.write_gpr(gpr_number(S0), address)?;
            dm.write_gpr_and_execute(S1, value)
        })
    }

    /// Reads `out.len()` consecutive words from `address` by having the halted hart load them
    /// (B.2.7.2's block read). The program `lw s1, 0(s0)`, `addi s0, s0, 4` runs after each
    /// transfer of `s1` into `data0`, so each command hands over one word and loads the next.
    ///
    /// With `abstractauto` each read of `data0` runs the command again; without it each command is
    /// written. The last word is moved without running the program again, so nothing past the block
    /// is read. A read of `data0` that lands while a command is still running is lost and sets
    /// `cmderr` to busy, so the block is checked at its end, and read again a command at a time if
    /// it was.
    pub fn read_memory_block_by_program(&mut self, address: u32, out: &mut [u32]) -> Result<(), DmError> {
        if out.len() < 2 || self.program_capacity()? < 2 {
            for (offset, word) in (0u32..).map(|index| 4 * index).zip(out.iter_mut()) {
                *word = self.read_memory_by_program(address.wrapping_add(offset), AccessSize::Word)?;
            }
            return Ok(());
        }
        let program = assemble(|encoder| {
            encoder.lw(S1, S0, 0);
            encoder.addi(S0, S0, 4);
        })?;
        self.with_saved(&[S0, S1], |dm| {
            dm.write_program(&program)?;
            match dm.stream_block_read(address, out, true) {
                Err(DmError::AbstractCommand(cmderr::BUSY)) => dm.stream_block_read(address, out, false),
                other => other,
            }
        })
    }

    /// Writes `words` to consecutive words from `address` by having the halted hart store them
    /// (B.2.8.2's block write): `sw s1, 0(s0)`, `addi s0, s0, 4` runs after each transfer of a word
    /// into `s1`. With `abstractauto` each write of `data0` runs the command again. A write of
    /// `data0` that lands while a command is still running is lost and sets `cmderr` to busy, so the
    /// block is checked at its end, and written again a command at a time if it was.
    pub fn write_memory_block_by_program(&mut self, address: u32, words: &[u32]) -> Result<(), DmError> {
        if words.len() < 2 || self.program_capacity()? < 2 {
            for (offset, word) in (0u32..).map(|index| 4 * index).zip(words) {
                self.write_memory_by_program(address.wrapping_add(offset), *word, AccessSize::Word)?;
            }
            return Ok(());
        }
        let program = assemble(|encoder| {
            encoder.sw(S1, S0, 0);
            encoder.addi(S0, S0, 4);
        })?;
        self.with_saved(&[S0, S1], |dm| {
            dm.write_program(&program)?;
            match dm.stream_block_write(address, words, true) {
                Err(DmError::AbstractCommand(cmderr::BUSY)) => dm.stream_block_write(address, words, false),
                other => other,
            }
        })
    }

    /// Reads CSR `n` by moving it into `s0` with `csrr` in the program buffer (B.2.6.2).
    pub(crate) fn read_csr_by_program(&mut self, n: u16) -> Result<u32, DmError> {
        let program = assemble(|encoder| encoder.csrr(S0, n))?;
        self.with_saved(&[S0], |dm| {
            dm.write_program(&program)?;
            dm.execute_program()?;
            dm.read_gpr(gpr_number(S0))
        })
    }

    /// Writes CSR `n` by moving `value` out of `s0` with `csrw` in the program buffer (B.2.6.2).
    pub(crate) fn write_csr_by_program(&mut self, n: u16, value: u32) -> Result<(), DmError> {
        let program = assemble(|encoder| encoder.csrw(n, S0))?;
        self.with_saved(&[S0], |dm| {
            dm.write_program(&program)?;
            dm.write_gpr_and_execute(S0, value)
        })
    }

    /// The block read's command sequence, the program already in the buffer. After the first two
    /// commands `data0` holds word 0 and `s1` word 1; each further command (or, with `autoexec`, each
    /// read of `data0`) hands over the next word and loads the one after; the last word moves from
    /// `s1` with no program run.
    fn stream_block_read(&mut self, address: u32, out: &mut [u32], autoexec: bool) -> Result<(), DmError> {
        let read_s1_and_execute = CMD_ACCESS_REGISTER | CMD_AARSIZE_32 | CMD_TRANSFER | CMD_POSTEXEC | u32::from(gpr(gpr_number(S1)));
        self.write_gpr_and_execute(S0, address)?;
        self.run_abstract(read_s1_and_execute)?;
        let count = out.len();
        let (streamed, last_two) = out.split_at_mut(count - 2);
        if !streamed.is_empty() && autoexec && self.enable_autoexec()? {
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
                self.run_abstract(read_s1_and_execute)?;
            }
        }
        last_two[0] = self.dmi.dmi_read(reg::DATA0)?;
        last_two[1] = self.read_gpr(gpr_number(S1))?;
        Ok(())
    }

    /// The block write's command sequence, the program already in the buffer.
    fn stream_block_write(&mut self, address: u32, words: &[u32], autoexec: bool) -> Result<(), DmError> {
        let write_s1_and_execute =
            CMD_ACCESS_REGISTER | CMD_AARSIZE_32 | CMD_TRANSFER | CMD_WRITE | CMD_POSTEXEC | u32::from(gpr(gpr_number(S1)));
        self.write_gpr(gpr_number(S0), address)?;
        let Some((first, rest)) = words.split_first() else { return Ok(()) };
        self.dmi.dmi_write(reg::DATA0, *first)?;
        self.run_abstract(write_s1_and_execute)?;
        if !rest.is_empty() && autoexec && self.enable_autoexec()? {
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
                self.run_abstract(write_s1_and_execute)?;
            }
            Ok(())
        }
    }

    /// Writes `value` into GPR `register` and runs the program buffer after, in one Access Register
    /// command.
    fn write_gpr_and_execute(&mut self, register: Reg, value: u32) -> Result<(), DmError> {
        self.dmi.dmi_write(reg::DATA0, value)?;
        let command = CMD_ACCESS_REGISTER
            | CMD_AARSIZE_32
            | CMD_TRANSFER
            | CMD_WRITE
            | CMD_POSTEXEC
            | u32::from(gpr(gpr_number(register)));
        self.run_abstract(command)
    }

    /// Runs `body` with the GPRs in `registers` saved before and written back after, even when
    /// `body` fails; then the body's error is the one returned. `a0` is saved too, and written back
    /// where the body ended in an exception, which a module may lose it to ([`Dm::guarded`]).
    pub(crate) fn with_saved<R>(
        &mut self,
        registers: &[Reg],
        body: impl FnOnce(&mut Self) -> Result<R, DmError>,
    ) -> Result<R, DmError> {
        let mut saved = Vec::with_capacity(registers.len() + 1);
        for register in registers {
            saved.push((*register, self.read_gpr(gpr_number(*register))?));
        }
        let a0 = (A0, self.read_gpr(gpr_number(A0))?);
        let result = body(self);
        if matches!(result, Err(DmError::AbstractCommand(cmderr::EXCEPTION))) {
            saved.push(a0);
        }
        let mut restored = Ok(());
        for (register, value) in saved {
            let written = self.write_gpr(gpr_number(register), value);
            if restored.is_ok() {
                restored = written;
            }
        }
        let value = result?;
        restored.map(|()| value)
    }

    /// Turns on `abstractauto.autoexecdata[0]`, and says whether the module has it: the bit reads
    /// back as written only where it is implemented (section 3.14.8). Asked once; afterwards the
    /// answer is remembered.
    pub(crate) fn enable_autoexec(&mut self) -> Result<bool, DmError> {
        if self.autoexec == Some(false) {
            return Ok(false);
        }
        self.dmi.dmi_write(reg::ABSTRACTAUTO, AUTOEXEC_DATA0)?;
        if self.autoexec.is_none() {
            let implemented = self.dmi.dmi_read(reg::ABSTRACTAUTO)? & AUTOEXEC_DATA0 != 0;
            self.autoexec = Some(implemented);
        }
        Ok(self.autoexec == Some(true))
    }

    /// Waits for the command running to finish, turns `abstractauto` off (a write while a command is
    /// running would be ignored), and returns the `cmderr` the sequence left, cleared.
    pub(crate) fn end_autoexec(&mut self) -> Result<u8, DmError> {
        let error = self.wait_abstract()?;
        self.dmi.dmi_write(reg::ABSTRACTAUTO, 0)?;
        if error != 0 {
            self.dmi.dmi_write(reg::ABSTRACTCS, ABSTRACTCS_CMDERR_MASK)?;
        }
        Ok(error)
    }

    /// Polls `abstractcs` until no command is running and returns its `cmderr`, not cleared.
    pub(crate) fn wait_abstract(&mut self) -> Result<u8, DmError> {
        for _ in 0..POLL_LIMIT {
            let status = self.dmi.dmi_read(reg::ABSTRACTCS)?;
            if status & ABSTRACTCS_BUSY == 0 {
                return Ok(((status & ABSTRACTCS_CMDERR_MASK) >> ABSTRACTCS_CMDERR_SHIFT) as u8);
            }
        }
        Err(DmError::AbstractTimeout)
    }
}

/// How many instructions of a program fit the buffer `caps` describes.
fn capacity(caps: AbstractCaps) -> usize {
    if caps.implicit_ebreak {
        usize::from(caps.progbuf_words)
    } else {
        usize::from(caps.progbuf_words).saturating_sub(1)
    }
}

/// The abstract register number's GPR index of `register`.
fn gpr_number(register: Reg) -> u16 {
    u16::from(register.number())
}

/// Encodes a program into its 32-bit instruction words.
pub(crate) fn assemble(build: impl FnOnce(&mut Encoder)) -> Result<Vec<u32>, DmError> {
    let mut encoder = Encoder::new();
    build(&mut encoder);
    let image = encoder.finish().map_err(|error| DmError::Unencodable(describe(error)))?;
    Ok(image.bytes.chunks_exact(4).map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]])).collect())
}

/// What the encoder refused, in words.
fn describe(error: AssembleError) -> String {
    match error {
        AssembleError::ImmediateOutOfRange { imm, .. } => format!("the immediate {imm} does not fit its field"),
        AssembleError::BranchOutOfRange { offset, .. } => format!("a branch of {offset} bytes is out of reach"),
        AssembleError::UnboundLabel(_) => String::from("a label was never bound"),
    }
}
