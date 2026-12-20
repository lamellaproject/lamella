//! The SPI flash beside an Espressif chip, reached over JTAG without the chip's flash controllers:
//! a routine run from the chip's RAM drives the flash's pins as general-purpose IO and clocks
//! standard SPI flash commands in software.
//!
//! The ESP32-C6 Technical Reference Manual (version 1.2) does not document the controllers that
//! normally talk to the flash, but it documents the IO MUX and the GPIO matrix (chapter 7) and the
//! pins the flash hangs from (Table 7.12-1). A session, [`SpiFlash`]:
//! 1. resets the chip's CPU and halts its hart at the reset vector, before any boot code runs, so
//!    that nothing on the chip is using the flash and no memory protection has been set up;
//! 2. stops the watchdogs the firmware left counting, which that reset does not reset
//!    ([`crate::watchdog`]);
//! 3. saves the flash pins' IO MUX and GPIO registers, and switches the pins to GPIO: chip select,
//!    clock, data in, write protect and hold as outputs, data out as an input;
//! 4. stages [`transfer_routine`] in RAM, and runs one flash command a call through
//!    [`TargetAccess::call_target`];
//! 5. writes every saved register back when it ends ([`SpiFlash::finish`]), the pins and then the
//!    watchdogs, so that the reset which follows boots the chip from its flash as before.
//!
//! On a chip with its flash inside the package, those pins belong to that flash alone: the IO MUX
//! registers of GPIO24 to GPIO30 "are not configurable" (section 7.15.2). A session checks that the
//! IO MUX took the GPIO function on every flash pin before it clocks anything, and refuses the chip
//! otherwise.
//!
//! The routine speaks SPI mode 0, most significant bit first, on one data line each way: the flash
//! takes a bit on each rising clock edge and shifts its next bit out on each falling edge.
//!
//! The flash commands are those of the XM25QH64C, the flash the ESP32-C6-DevKitC-1 carries, from
//! its datasheet (Rev.1.0, section 7.2). An erase or a program is three commands: Write Enable,
//! whose latch the flash must show set; the erase or the program, after which the flash works on
//! its own while its BUSY bit is set and takes no command but a status read (section 7); then
//! status reads until BUSY clears. The flash clears its Write Enable Latch once it has carried an
//! erase or a program out (sections 6.1.2, 7.2.14 and 7.2.17), so a latch still set when BUSY
//! clears means that it did not.
//!
//! [`SpiFlash::program`] runs those three commands for many pages in one call: the host stages a
//! run of page programs in RAM, and [`page_program_routine`] sends each in turn through the
//! transfer routine, polling the flash on the chip itself between them.
//!
//! Where the target reaches memory while its hart runs ([`BackgroundCall`]), the link works while
//! the routines do. A read receives into two halves of its buffer in turn, and the host reads the
//! half one call filled while the next call fills the other. A program stages its runs in two
//! areas in turn, and the host stages the next run while the routine carries out the one before.
//! Elsewhere each step waits for the one before it.

use core::fmt;
use std::time::{Duration, Instant};

use lamella_asm_riscv32::{BranchCond, Encoder, Reg};
use lamella_probe_core::{CallFrame, ProbeError, TargetAccess};
use lamella_riscv_debug::BackgroundCall;

use crate::chip::EspChip;
use crate::watchdog::{self, WatchdogState, Watchdogs};

/// Where a chip's flash hangs from and the RAM its routines run in, and the ESP32-C6's, from the
/// chip table every route reads. A [`PinState`] keeps the pins in [`FlashPins::all`]'s order.
pub use lamella_esp_chip::{ESP32_C6_FLASH_PINS, ESP32_C6_JTAG_FLASH, FlashPins, JtagFlash, PinBit};

/// `IO_MUX_GPIOn_MCU_SEL`, the IO MUX function, in bits 14:12 (the ESP32-C6's Register 7.20; every
/// chip in the table has it there, [`lamella_esp_chip::PinLayout`]).
const MCU_SEL_SHIFT: u32 = 12;
const MCU_SEL_MASK: u32 = 0x7 << MCU_SEL_SHIFT;
/// Function 1 is the GPIO, "for all pins" (the ESP32-C6's section 7.5.2).
const FUNCTION_GPIO: u32 = 1;
/// `IO_MUX_GPIOn_FUN_IE`: the pin's input is enabled (the ESP32-C6's section 7.4.4, simple GPIO
/// input).
const FUN_IE: u32 = 1 << 9;

/// The register selector the RISC-V [`TargetAccess`] bridge gives the pc.
const SELECTOR_PC: u8 = 32;

/// Read Identification: the flash answers with its manufacturer's identification byte and two
/// device identification bytes.
pub const READ_IDENTIFICATION: u8 = 0x9F;
/// Read Data: a three-byte address, most significant byte first, then the flash sends the bytes
/// from that address on for as long as it is clocked.
pub const READ_DATA: u8 = 0x03;
/// Read SFDP: a three-byte address into the flash's Serial Flash Discoverable Parameters, eight
/// dummy clocks, then the parameters from that byte on.
pub const READ_SFDP: u8 = 0x5A;
/// Write Enable: sets the Write Enable Latch, which a page program and an erase need.
pub const WRITE_ENABLE: u8 = 0x06;
/// Read Status Register-1: the flash answers with the register, again for as long as it is
/// clocked, and answers it while it is busy.
pub const READ_STATUS_1: u8 = 0x05;
/// Read Status Register-2.
pub const READ_STATUS_2: u8 = 0x35;
/// Read Status Register-3.
pub const READ_STATUS_3: u8 = 0x15;
/// Page Program: a three-byte address, then from one byte to a page of bytes, programmed from that
/// address into erased flash. Past the end of its page the address wraps to the page's start.
pub const PAGE_PROGRAM: u8 = 0x02;
/// Sector Erase: a three-byte address, and the flash sets every byte of the sector holding it to
/// FFh.
pub const SECTOR_ERASE: u8 = 0x20;
/// 64KB Block Erase: a three-byte address, and the flash sets every byte of the block holding it
/// to FFh.
pub const BLOCK_ERASE: u8 = 0xD8;
/// Status Register-1's BUSY bit: set while the flash programs, erases or writes a status register.
pub const STATUS_BUSY: u8 = 1 << 0;
/// Status Register-1's Write Enable Latch.
pub const STATUS_WEL: u8 = 1 << 1;
/// The bytes of a page: the most one page program reaches.
pub const PAGE_SIZE: u32 = 0x100;
/// The bytes of a sector: what one sector erase sets to FFh.
pub const SECTOR_SIZE: u32 = 0x1000;
/// The bytes of a block: what one block erase sets to FFh.
pub const BLOCK_SIZE: u32 = 0x1_0000;
/// The longest a page program runs once the flash is deselected: the XM25QH64C datasheet's
/// maximum tPP (section 8.6). A session waits by the longer of this and the part's own maximum,
/// where its SFDP gives one ([`Limits`]).
pub const PAGE_PROGRAM_TIME: Duration = Duration::from_millis(3);
/// The longest a sector erase runs once the flash is deselected: the same table's maximum tSE,
/// which a session waits by as it does by [`PAGE_PROGRAM_TIME`].
pub const SECTOR_ERASE_TIME: Duration = Duration::from_millis(400);
/// The longest a block erase runs once the flash is deselected: the same table's maximum tBE2,
/// which a session waits by as it does by [`PAGE_PROGRAM_TIME`].
pub const BLOCK_ERASE_TIME: Duration = Duration::from_millis(1800);

/// How long a session waits for a page program, a sector erase ([`SECTOR_ERASE`]) and a block
/// erase ([`BLOCK_ERASE`]) once the flash is deselected, before it gives the flash up as still
/// busy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// For a page program ([`PAGE_PROGRAM`]).
    pub page_program: Duration,
    /// For a sector erase ([`SECTOR_ERASE`]).
    pub sector_erase: Duration,
    /// For a block erase ([`BLOCK_ERASE`]).
    pub block_erase: Duration,
}

impl Limits {
    /// The fixed table: [`PAGE_PROGRAM_TIME`], [`SECTOR_ERASE_TIME`] and [`BLOCK_ERASE_TIME`].
    pub const FIXED: Limits =
        Limits { page_program: PAGE_PROGRAM_TIME, sector_erase: SECTOR_ERASE_TIME, block_erase: BLOCK_ERASE_TIME };

    /// Each limit the longer of the fixed table's and the maximum the part gives in `sfdp`, its
    /// discoverable parameters read from address 0 ([`sfdp_maxima`]); the table's where the part
    /// gives none. A part's maximum can be shorter than a datasheet's figure for the same part, so
    /// the table's figure is never shortened.
    pub fn from_sfdp(sfdp: &[u8]) -> Limits {
        let [page_program, sector_erase, block_erase] = sfdp_maxima(sfdp);
        let longer = |fixed: Duration, part: Option<Duration>| part.map_or(fixed, |part| part.max(fixed));
        Limits {
            page_program: longer(PAGE_PROGRAM_TIME, page_program),
            sector_erase: longer(SECTOR_ERASE_TIME, sector_erase),
            block_erase: longer(BLOCK_ERASE_TIME, block_erase),
        }
    }
}

/// The maximum times a part gives in `sfdp`, its discoverable parameters read from address 0, for
/// a page program, a 4 KiB erase by [`SECTOR_ERASE`] and a 64 KiB erase by [`BLOCK_ERASE`]; `None`
/// for each it does not give.
///
/// The layout is the XM25QH64C datasheet's SFDP table (section 7.2.30): the signature "SFDP" at
/// 00h; the first parameter header at 08h, the basic table's (its ID's low byte 00h), with the
/// table's length in dwords at 0Bh and its address at 0Ch to 0Eh. In the table, dwords 8 and 9
/// name four erase types, each a size, as a power of two, and an instruction; dword 10 gives each
/// type's typical time as a count and a unit (bits 8:4 and 10:9 for the first, each next type seven
/// bits higher; units of 1 ms, 16 ms, 128 ms or 1 s), and the maximum as 2 x (bits 3:0 + 1) times
/// that. Dword 11 gives a page program's typical time in bits 12:8 and a unit in bit 13 (8 us or
/// 64 us), and its maximum by the multiplier in its own bits 3:0.
pub fn sfdp_maxima(sfdp: &[u8]) -> [Option<Duration>; 3] {
    if sfdp.len() < 16 || &sfdp[..4] != b"SFDP" || sfdp[8] != 0x00 {
        return [None; 3];
    }
    let length = usize::from(sfdp[11]);
    let table = usize::from(sfdp[12]) | (usize::from(sfdp[13]) << 8) | (usize::from(sfdp[14]) << 16);
    let dword = |n: usize| -> Option<u32> {
        let at = table + 4 * (n - 1);
        (n <= length).then_some(())?;
        sfdp.get(at..at + 4).map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    let multiplier = |word: u32| 2 * (u64::from(word & 0xF) + 1);
    let erase = |size: u8, instruction: u8| -> Option<Duration> {
        let types = [dword(8)?.to_le_bytes(), dword(9)?.to_le_bytes()].concat();
        let index = types.chunks_exact(2).position(|kind| kind == [size, instruction])?;
        let times = dword(10)?;
        let field = times >> (4 + 7 * index);
        let unit = [1, 16, 128, 1000][(field >> 5 & 0x3) as usize];
        Some(Duration::from_millis(multiplier(times) * (u64::from(field & 0x1F) + 1) * unit))
    };
    let page_program = dword(11).map(|word| {
        let unit = if word & (1 << 13) != 0 { 64 } else { 8 };
        Duration::from_micros(multiplier(word) * (u64::from(word >> 8 & 0x1F) + 1) * unit)
    });
    [page_program, erase(12, SECTOR_ERASE), erase(16, BLOCK_ERASE)]
}

/// Where each part of a session's RAM window goes, in bytes from its base: the transfer routine,
/// the page program routine, the return trap, the bytes to send, the top of a scratch stack, and
/// the bytes received, where the runs of page programs are staged as well.
const ROUTINE: u32 = 0x000;
const PROGRAM_ROUTINE: u32 = 0x100;
const TRAP: u32 = 0x1FC;
const TX: u32 = 0x200;
const STACK_TOP: u32 = 0x500;
const RX: u32 = 0x500;
/// The runs of page programs, from [`RX`]: Write Enable's and Read Status Register-1's command
/// bytes, then the status byte the routine reads into, then two areas of page programs, each its
/// opcode, its address and a whole page.
const RUN_COMMANDS: u32 = 0;
const RUN_STATUS: u32 = 4;
const RUN_PAGES: u32 = 8;
const PAGE_COMMAND: usize = 4 + PAGE_SIZE as usize;
/// The word at [`RUN_COMMANDS`]: Write Enable's command byte, then Read Status Register-1's.
const RUN_COMMAND_BYTES: u32 = u32::from_le_bytes([WRITE_ENABLE, READ_STATUS_1, 0, 0]);
/// How many status reads the page program routine makes for one page before it hands the page
/// to the host, which then waits for it by the clock: far longer than a page program takes.
const PAGE_POLLS: u32 = 4096;
/// How many polls for a run's return the host makes for each page in it, beyond [`CALL_POLLS`].
const PAGE_CALL_POLLS: u32 = 100;
/// How many bytes one command can send: an opcode, an address and a page of data fit.
pub const TX_CAPACITY: usize = (STACK_TOP - 0x100 - TX) as usize;
/// The smallest RAM window a session takes.
pub const MIN_WINDOW: u32 = RX + 0x400;
/// How many times a call polls for the routine's return before giving up, beyond one a byte.
const CALL_POLLS: u32 = 8000;
/// The highest address a three-byte address names, plus one.
const ADDRESS_LIMIT: u64 = 1 << 24;

/// RAM a session may overwrite: where the routine, its buffers and its stack go. Nothing in it is
/// put back, because the reset that ends a session boots the chip afresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RamWindow {
    /// The first byte, word-aligned.
    pub base: u32,
    /// How many bytes, a multiple of four and at least [`MIN_WINDOW`].
    pub len: u32,
}

impl RamWindow {
    fn check(&self) -> Result<(), FlashError> {
        if !self.base.is_multiple_of(4) || !self.len.is_multiple_of(4) {
            return Err(FlashError::RamWindow("the RAM window must be word-aligned"));
        }
        if self.len < MIN_WINDOW {
            return Err(FlashError::RamWindow("the RAM window is too small for the routine and its buffers"));
        }
        if self.base.checked_add(self.len).is_none() {
            return Err(FlashError::RamWindow("the RAM window runs past the end of the address space"));
        }
        Ok(())
    }

    /// How many bytes one command can receive.
    pub fn rx_capacity(&self) -> usize {
        (self.len - RX) as usize
    }
}

/// The flash pins' registers, as a session saved them or as they read now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinState {
    /// Each pin's `IO_MUX_GPIOn_REG`, in the order of [`FlashPins::all`].
    pub io_mux: [u32; 6],
    /// Each pin's `GPIO_FUNCn_OUT_SEL_CFG_REG`, in the same order.
    pub out_sel: [u32; 6],
    /// Each pin's bit of its group's output register, in the same order.
    pub out: [bool; 6],
    /// Each pin's bit of its group's output enable register, in the same order.
    pub enable: [bool; 6],
}

impl PinState {
    /// Reads the flash pins' registers: each pin's IO MUX and output selection registers, then the
    /// output and output enable registers of each group the pins lie in, in the order the pins
    /// reach them.
    ///
    /// # Errors
    /// [`FlashError::PinPastGroups`] for a pin the layout's groups do not reach, before anything is
    /// read; the probe's.
    pub fn read<T: TargetAccess>(target: &mut T, pins: &FlashPins) -> Result<PinState, FlashError> {
        let groups = by_group(pins, &pins.all())?;
        let mut io_mux = [0; 6];
        let mut out_sel = [0; 6];
        for (index, pin) in pins.all().into_iter().enumerate() {
            io_mux[index] = target.read_word(pins.io_mux_register(pin))?;
            out_sel[index] = target.read_word(pins.out_sel_register(pin))?;
        }
        let mut out = [false; 6];
        let mut enable = [false; 6];
        for (group, _) in groups {
            let (out_word, enable_word) = (target.read_word(group.out)?, target.read_word(group.enable)?);
            for (index, pin) in pins.all().into_iter().enumerate() {
                let bit = bit_of(pins, pin)?;
                if bit.out == group.out {
                    out[index] = out_word & bit.mask() != 0;
                    enable[index] = enable_word & bit.mask() != 0;
                }
            }
        }
        Ok(PinState { io_mux, out_sel, out, enable })
    }

    /// The bits of the pins in `group`'s registers whose flag in `flags` is set, in [`FlashPins::all`]'s
    /// order.
    fn bits(pins: &FlashPins, group: &PinBit, flags: [bool; 6]) -> Result<u32, FlashError> {
        let mut bits = 0;
        for (pin, flag) in pins.all().into_iter().zip(flags) {
            let bit = bit_of(pins, pin)?;
            if flag && bit.out == group.out {
                bits |= bit.mask();
            }
        }
        Ok(bits)
    }
}

/// `pin`'s bit in its group's registers, or the error that names a pin the layout does not reach.
fn bit_of(pins: &FlashPins, pin: u8) -> Result<PinBit, FlashError> {
    pins.bit(pin).ok_or(FlashError::PinPastGroups(pin))
}

/// The pins of `of` by the group of the GPIO matrix's registers each lies in, the groups in the
/// order `of` first reaches them: each group's registers, as its first pin of `of` gives them, and
/// the bits of its pins of `of`. A set or clear write of a group's bits changes only those pins.
fn by_group(pins: &FlashPins, of: &[u8]) -> Result<Vec<(PinBit, u32)>, FlashError> {
    let mut groups: Vec<(PinBit, u32)> = Vec::new();
    for &pin in of {
        let bit = bit_of(pins, pin)?;
        match groups.iter_mut().find(|(group, _)| group.out == bit.out) {
            Some((_, bits)) => *bits |= bit.mask(),
            None => groups.push((bit, bit.mask())),
        }
    }
    Ok(groups)
}

/// Why a flash session failed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FlashError {
    /// The probe, or the debug link behind it, failed.
    Probe(ProbeError),
    /// The routine could not be encoded.
    Encode(String),
    /// The RAM window cannot hold the session.
    RamWindow(&'static str),
    /// A command asked to send or receive more bytes than its buffer holds.
    TooLong {
        /// How many bytes it asked for.
        asked: usize,
        /// How many the buffer holds.
        capacity: usize,
    },
    /// After the reset, the hart was not halted at the chip's reset vector.
    NotAtResetVector(u32),
    /// A flash pin lies past every group of the GPIO matrix's registers the chip table gives for the
    /// chip: its GPIO number.
    PinPastGroups(u8),
    /// A flash pin's IO MUX register did not take the GPIO function, as on a chip whose flash is
    /// inside its package.
    PinRefused {
        /// The pin's GPIO number.
        pin: u8,
        /// What its IO MUX register read after the write.
        read: u32,
    },
    /// A routine returned what does not account for what it was given: the transfer routine a
    /// count other than the bytes it was to send and receive, or the page program routine more
    /// pages than it was given or a reason it does not give.
    Routine {
        /// What it returned.
        returned: u32,
        /// The bytes or the pages it was given.
        expected: u32,
    },
    /// A register did not read back as saved once the session ended.
    NotRestored {
        /// The register's address.
        address: u32,
        /// What the session saved.
        saved: u32,
        /// What it read after being written back.
        read: u32,
    },
    /// The bytes asked for reach past what a three-byte address names.
    PastAddressRange,
    /// An offset or a length that must fall on a boundary does not.
    Unaligned {
        /// The offset or the length.
        value: u32,
        /// The boundary it must fall on.
        boundary: u32,
    },
    /// A page program was given no bytes, or more than fit between its offset and the end of
    /// that page.
    PageBounds {
        /// Where it starts.
        offset: u32,
        /// How many bytes it was given.
        len: usize,
    },
    /// Write Enable did not leave the Write Enable Latch set with the flash ready.
    WriteNotEnabled {
        /// Status Register-1, read after Write Enable.
        status: u8,
    },
    /// The flash was still busy at a status read begun after `limit` had passed.
    StillBusy {
        /// Status Register-1, as that read found it.
        status: u8,
        /// How long the flash may take.
        limit: Duration,
    },
    /// The flash went ready with its Write Enable Latch still set, which it clears once it has
    /// carried a program or an erase out: it did not carry `command` out. A block protection that
    /// covers the address is one reason.
    Ignored {
        /// The command.
        command: u8,
        /// Status Register-1, once the flash was ready.
        status: u8,
    },
    /// A byte a write programmed did not read back as written: the first such byte.
    ReadBack {
        /// Its offset in the flash.
        offset: u32,
        /// What was written.
        written: u8,
        /// What it read back.
        read: u8,
    },
}

impl From<ProbeError> for FlashError {
    fn from(error: ProbeError) -> Self {
        FlashError::Probe(error)
    }
}

impl fmt::Display for FlashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlashError::Probe(error) => write!(f, "{error}"),
            FlashError::Encode(message) => write!(f, "the flash routine could not be encoded: {message}"),
            FlashError::RamWindow(why) => f.write_str(why),
            FlashError::TooLong { asked, capacity } => {
                write!(f, "a flash command asked for {asked} bytes, and its buffer holds {capacity}")
            }
            FlashError::NotAtResetVector(pc) => {
                write!(f, "after the reset the hart was halted at {pc:#010x}, not at the reset vector")
            }
            FlashError::PinPastGroups(pin) => {
                write!(f, "the chip table gives no GPIO registers for flash pin GPIO{pin}, so the flash cannot be driven through it")
            }
            FlashError::PinRefused { pin, read } => write!(
                f,
                "GPIO{pin}'s IO MUX register read {read:#010x} after the GPIO function was written: this chip keeps its flash pins for a flash inside its package"
            ),
            FlashError::Routine { returned, expected } => {
                write!(f, "the flash routine returned {returned:#x}, which does not account for the {expected} bytes or pages it was given")
            }
            FlashError::NotRestored { address, saved, read } => {
                write!(f, "the register at {address:#010x} reads {read:#010x} after the session, not {saved:#010x} as saved")
            }
            FlashError::PastAddressRange => f.write_str("a three-byte flash address cannot reach that far"),
            FlashError::Unaligned { value, boundary } => {
                write!(f, "{value:#x} is not a multiple of {boundary:#x}, as a flash erase needs")
            }
            FlashError::PageBounds { offset, len } => write!(
                f,
                "a page program of {len} bytes from {offset:#08x}: it needs at least one byte, and must end in the page it starts in"
            ),
            FlashError::WriteNotEnabled { status } => write!(
                f,
                "Write Enable did not leave the flash's Write Enable Latch set with the flash ready: Status Register-1 reads {status:#04x}"
            ),
            FlashError::StillBusy { status, limit } => write!(
                f,
                "the flash was still busy after {} ms, the most it may take: Status Register-1 reads {status:#04x}",
                limit.as_millis()
            ),
            FlashError::Ignored { command, status } => write!(
                f,
                "the flash did not carry out command {command:#04x}: its Write Enable Latch is still set (Status Register-1 {status:#04x}); a block protection may cover the address"
            ),
            FlashError::ReadBack { offset, written, read } => {
                write!(f, "the byte at flash offset {offset:#08x} reads back {read:#04x}, not the {written:#04x} written")
            }
        }
    }
}

impl std::error::Error for FlashError {}

/// A register by its number, for the routine's operands.
const fn x(number: u8) -> Reg {
    match Reg::new(number) {
        Some(reg) => reg,
        None => panic!("there is no such register"),
    }
}

/// The routine that runs one flash command: it selects the flash, sends `a1` bytes from `a0`,
/// receives `a3` bytes into `a2`, deselects the flash, and returns the count of bytes sent and
/// received.
///
/// It is a leaf function that touches only the argument and temporary registers, and it stores
/// to the set and clear registers of each pin's group in the GPIO matrix, so that each store
/// changes one pin. The ESP32-C6's CPU performs memory accesses in program order (its manual's
/// section 1.15.1), so each pin changes in the order the routine writes it, and the input is read
/// after the clock has risen.
///
/// # Errors
/// [`FlashError::PinPastGroups`] for a pin the layout's groups do not reach; [`FlashError::Encode`]
/// if the encoder refuses it.
pub fn transfer_routine(pins: &FlashPins) -> Result<Vec<u32>, FlashError> {
    let (clk_pin, d_pin, cs_pin, q_pin) = (bit_of(pins, pins.clk)?, bit_of(pins, pins.d)?, bit_of(pins, pins.cs)?, bit_of(pins, pins.q)?);
    let gpio = Reg::T0;
    let clk = Reg::T1;
    let d = Reg::T2;
    let cs = x(28);
    let (tx, tx_left, rx, rx_left) = (Reg::A0, Reg::A1, x(12), x(13));
    let (byte, bits, bit, total) = (x(14), x(15), x(16), Reg::A7);
    let offset = |register: u32| register.wrapping_sub(pins.gpio) as i32;

    let mut e = Encoder::new();
    let tx_byte = e.new_label();
    let tx_bit = e.new_label();
    let tx_zero = e.new_label();
    let tx_clock = e.new_label();
    let rx_byte = e.new_label();
    let rx_bit = e.new_label();
    let done = e.new_label();

    e.add(total, tx_left, rx_left);
    e.li(gpio, pins.gpio as i32);
    e.li(clk, clk_pin.mask() as i32);
    e.li(d, d_pin.mask() as i32);
    e.li(cs, cs_pin.mask() as i32);
    e.sw(cs, gpio, offset(cs_pin.out_clear()));

    // Send: each bit goes out on data in, and the flash takes it as the clock rises.
    e.bind_label(tx_byte);
    e.branch(BranchCond::Eq, tx_left, Reg::ZERO, rx_byte);
    e.lbu(byte, tx, 0);
    e.addi(tx, tx, 1);
    e.addi(tx_left, tx_left, -1);
    e.li(bits, 8);
    e.bind_label(tx_bit);
    e.andi(bit, byte, 0x80);
    e.branch(BranchCond::Eq, bit, Reg::ZERO, tx_zero);
    e.sw(d, gpio, offset(d_pin.out_set()));
    e.j(tx_clock);
    e.bind_label(tx_zero);
    e.sw(d, gpio, offset(d_pin.out_clear()));
    e.bind_label(tx_clock);
    e.sw(clk, gpio, offset(clk_pin.out_set()));
    e.slli(byte, byte, 1);
    e.addi(bits, bits, -1);
    e.sw(clk, gpio, offset(clk_pin.out_clear()));
    e.branch(BranchCond::Ne, bits, Reg::ZERO, tx_bit);
    e.j(tx_byte);

    // Receive: the flash shifted its next bit out as the clock last fell, so the bit is read once
    // the clock has risen again.
    e.bind_label(rx_byte);
    e.branch(BranchCond::Eq, rx_left, Reg::ZERO, done);
    e.li(byte, 0);
    e.li(bits, 8);
    e.bind_label(rx_bit);
    e.sw(clk, gpio, offset(clk_pin.out_set()));
    e.lw(bit, gpio, offset(q_pin.input));
    e.srli(bit, bit, u32::from(q_pin.bit));
    e.andi(bit, bit, 1);
    e.slli(byte, byte, 1);
    e.or(byte, byte, bit);
    e.sw(clk, gpio, offset(clk_pin.out_clear()));
    e.addi(bits, bits, -1);
    e.branch(BranchCond::Ne, bits, Reg::ZERO, rx_bit);
    e.sb(byte, rx, 0);
    e.addi(rx, rx, 1);
    e.addi(rx_left, rx_left, -1);
    e.j(rx_byte);

    e.bind_label(done);
    e.sw(cs, gpio, offset(cs_pin.out_set()));
    e.mv(Reg::A0, total);
    e.ret();

    words(e)
}

/// Why a run of page programs stopped, in bits 31:24 of what [`page_program_routine`] returns:
/// every page done; Write Enable not taken; a page with BUSY or the latch still set after the
/// status reads it may take, which the host then waits for.
const RUN_DONE: u32 = 0;
const RUN_NOT_ENABLED: u32 = 1;
const RUN_UNFINISHED: u32 = 2;

/// The routine that runs a staged run of page programs. For each page it sends Write Enable, then
/// Read Status Register-1, which must show the latch set and the flash ready, then the page
/// program, then Read Status Register-1 until BUSY and the latch are both clear: the flash shows
/// BUSY clear with the latch set before it starts as well as after a command it ignored, so that
/// is left to the host, as [`SpiFlash::program`] says. Each command goes through the transfer
/// routine at `a4`. It takes the first page program at `a0`,
/// their count in `a1`, the run's scratch at `a2` (Write Enable's command byte, then Read Status
/// Register-1's, and the status byte it reads at `RUN_STATUS`), and the most status reads a page
/// may take in `a3`, at least one.
///
/// It returns the count of pages carried out in bits 15:0, Status Register-1 as it last read it in
/// bits 23:16, and why it stopped in bits 31:24. It keeps its state in the saved registers, which
/// the transfer routine leaves alone, and uses no stack.
///
/// # Errors
/// [`FlashError::Encode`] if the encoder refuses it.
pub fn page_program_routine() -> Result<Vec<u32>, FlashError> {
    /// Calls the transfer routine at `transfer`: it sends `tx_len` bytes from `tx` plus
    /// `tx_offset`, and receives `rx_len` bytes into the run's status byte.
    fn call(e: &mut Encoder, transfer: Reg, scratch: Reg, (tx, tx_offset): (Reg, i32), tx_len: i32, rx_len: i32) {
        e.addi(Reg::A0, tx, tx_offset);
        e.li(Reg::A1, tx_len);
        e.addi(x(12), scratch, RUN_STATUS as i32);
        e.li(x(13), rx_len);
        e.jalr(Reg::RA, transfer, 0);
    }
    let (pages, left, scratch, polls_each, transfer) = (x(8), x(9), x(18), x(19), x(20));
    let (carried, polls, saved_ra, status, reason) = (x(21), x(22), x(23), x(24), x(25));
    let (t0, t1) = (Reg::T0, Reg::T1);
    let write_enable = (scratch, RUN_COMMANDS as i32);
    let read_status = (scratch, RUN_COMMANDS as i32 + 1);

    let mut e = Encoder::new();
    let page = e.new_label();
    let poll = e.new_label();
    let ready = e.new_label();
    let done = e.new_label();

    e.mv(pages, Reg::A0);
    e.mv(left, Reg::A1);
    e.mv(scratch, x(12));
    e.mv(polls_each, x(13));
    e.mv(transfer, x(14));
    e.mv(saved_ra, Reg::RA);
    e.li(carried, 0);
    e.li(status, 0);
    e.li(reason, RUN_DONE as i32);

    e.bind_label(page);
    e.branch(BranchCond::Eq, left, Reg::ZERO, done);
    call(&mut e, transfer, scratch, write_enable, 1, 0);
    call(&mut e, transfer, scratch, read_status, 1, 1);
    e.lbu(status, scratch, RUN_STATUS as i32);
    e.andi(t0, status, i32::from(STATUS_WEL | STATUS_BUSY));
    e.li(t1, i32::from(STATUS_WEL));
    e.li(reason, RUN_NOT_ENABLED as i32);
    e.branch(BranchCond::Ne, t0, t1, done);
    call(&mut e, transfer, scratch, (pages, 0), PAGE_COMMAND as i32, 0);
    e.mv(polls, polls_each);

    e.bind_label(poll);
    call(&mut e, transfer, scratch, read_status, 1, 1);
    e.lbu(status, scratch, RUN_STATUS as i32);
    e.andi(t0, status, i32::from(STATUS_BUSY | STATUS_WEL));
    e.branch(BranchCond::Eq, t0, Reg::ZERO, ready);
    e.addi(polls, polls, -1);
    e.li(reason, RUN_UNFINISHED as i32);
    e.branch(BranchCond::Eq, polls, Reg::ZERO, done);
    e.j(poll);

    e.bind_label(ready);
    e.li(reason, RUN_DONE as i32);
    e.addi(pages, pages, PAGE_COMMAND as i32);
    e.addi(left, left, -1);
    e.addi(carried, carried, 1);
    e.j(page);

    e.bind_label(done);
    e.slli(t0, status, 16);
    e.slli(t1, reason, 24);
    e.or(Reg::A0, carried, t0);
    e.or(Reg::A0, Reg::A0, t1);
    e.mv(Reg::RA, saved_ra);
    e.ret();

    words(e)
}

/// An encoded routine as the words RAM holds.
fn words(e: Encoder) -> Result<Vec<u32>, FlashError> {
    let image = e.finish().map_err(|error| FlashError::Encode(format!("{error:?}")))?;
    Ok(image.bytes.chunks_exact(4).map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]])).collect())
}

/// A session with the flash beside a halted chip: from [`SpiFlash::attach`] to
/// [`SpiFlash::finish`]. A session dropped without `finish` still writes the saved registers back,
/// but cannot report whether that worked.
pub struct SpiFlash<'t, T: BackgroundCall> {
    target: &'t mut T,
    pins: FlashPins,
    window: RamWindow,
    saved: PinState,
    watchdogs: Watchdogs,
    watchdogs_saved: WatchdogState,
    /// Whether the host works while a routine runs: the target reaches memory then.
    overlap: bool,
    /// Whether the saved registers are still to be written back.
    open: bool,
    /// The limits the session waits by, once [`SpiFlash::limits`] has read them.
    limits: Option<Limits>,
}

impl<'t, T: BackgroundCall> SpiFlash<'t, T> {
    /// Resets `chip` and halts its hart at the reset vector, stops its watchdogs, saves the
    /// registers of the flash pins `flash` names, switches the pins to GPIO, checks that the IO MUX
    /// took that, and stages the routines in the RAM `flash` names. Whether the host works while a
    /// routine runs is the target's answer to [`BackgroundCall::memory_while_running`].
    ///
    /// The flash is not selected while the pins switch: chip select is set high in the GPIO
    /// matrix before the IO MUX hands the pin to it.
    ///
    /// # Errors
    /// [`FlashError::PinPastGroups`] for a flash pin the layout's groups do not reach, and the RAM
    /// window's problems, both before the reset; [`FlashError::PinRefused`] for a chip whose flash
    /// pins do not switch, after the saved registers are written back;
    /// [`FlashError::NotAtResetVector`] if the reset did not halt the hart where the chip starts;
    /// and the probe's errors.
    pub fn attach(target: &'t mut T, chip: &EspChip, flash: &JtagFlash) -> Result<Self, FlashError> {
        let window = RamWindow { base: flash.routine_ram.base, len: flash.routine_ram.len };
        window.check()?;
        let routine = transfer_routine(&flash.pins)?;
        let program_routine = page_program_routine()?;
        if routine.len() * 4 > (PROGRAM_ROUTINE - ROUTINE) as usize
            || program_routine.len() * 4 > (TRAP - PROGRAM_ROUTINE) as usize
        {
            return Err(FlashError::Encode(String::from("the routines run into each other or into their return trap")));
        }
        let overlap = target.memory_while_running()?;
        target.reset_and_halt()?;
        let pc = target.read_core_reg(SELECTOR_PC)?;
        if pc != chip.reset_vector {
            return Err(FlashError::NotAtResetVector(pc));
        }
        let watchdogs_saved = watchdog::stop(target, &chip.watchdogs)?;
        let pins = flash.pins;
        let saved = match PinState::read(target, &pins) {
            Ok(saved) => saved,
            Err(error) => {
                let _ = watchdog::restore(target, &chip.watchdogs, &watchdogs_saved);
                return Err(error);
            }
        };
        let mut session = SpiFlash {
            target,
            pins,
            window,
            saved,
            watchdogs: chip.watchdogs,
            watchdogs_saved,
            overlap,
            open: true,
            limits: None,
        };
        session.switch_to_gpio()?;
        session.target.write_words(window.base + ROUTINE, &routine)?;
        session.target.write_words(window.base + PROGRAM_ROUTINE, &program_routine)?;
        Ok(session)
    }

    /// The flash pins' registers as the session found them.
    pub fn saved(&self) -> &PinState {
        &self.saved
    }

    /// The watchdog registers as the session found them, before it stopped the watchdogs.
    pub fn watchdogs_saved(&self) -> &WatchdogState {
        &self.watchdogs_saved
    }

    /// The flash pins' registers as they read now.
    ///
    /// # Errors
    /// The probe's.
    pub fn pin_state(&mut self) -> Result<PinState, FlashError> {
        PinState::read(self.target, &self.pins)
    }

    /// How many bytes one command can receive.
    pub fn rx_capacity(&self) -> usize {
        self.window.rx_capacity()
    }

    /// How many bytes one Read Data command of [`SpiFlash::read`] receives: half of
    /// [`SpiFlash::rx_capacity`], so that the routine fills one half while the host reads the
    /// other.
    pub fn read_chunk(&self) -> usize {
        (self.rx_capacity() / 2) & !3
    }

    /// Whether the host works while a routine runs, as the target answered
    /// [`BackgroundCall::memory_while_running`] when the session began.
    pub fn overlapped(&self) -> bool {
        self.overlap
    }

    /// Chip select, write protect and hold set high and the clock and data in set low, each group's
    /// pins in one write; the outputs' selection to the simple GPIO output with its enable from the
    /// enable register, and data out's to the simple GPIO output; data out's enable cleared and the
    /// outputs' enables set; then each pin's IO MUX function, read back.
    fn switch_to_gpio(&mut self) -> Result<(), FlashError> {
        let pins = self.pins;
        let layout = pins.layout;
        for (group, bits) in by_group(&pins, &[pins.cs, pins.wp, pins.hd])? {
            self.target.write_word(group.out_set(), bits)?;
        }
        for (group, bits) in by_group(&pins, &[pins.clk, pins.d])? {
            self.target.write_word(group.out_clear(), bits)?;
        }
        for pin in pins.outputs() {
            self.target.write_word(pins.out_sel_register(pin), layout.simple_output | layout.enable_select)?;
        }
        self.target.write_word(pins.out_sel_register(pins.q), layout.simple_output)?;
        for (group, bits) in by_group(&pins, &[pins.q])? {
            self.target.write_word(group.enable_clear(), bits)?;
        }
        for (group, bits) in by_group(&pins, &pins.outputs())? {
            self.target.write_word(group.enable_set(), bits)?;
        }
        for (index, pin) in pins.all().into_iter().enumerate() {
            let input = if pin == pins.q { FUN_IE } else { 0 };
            let value = (self.saved.io_mux[index] & !MCU_SEL_MASK) | (FUNCTION_GPIO << MCU_SEL_SHIFT) | input;
            self.target.write_word(pins.io_mux_register(pin), value)?;
        }
        for pin in pins.all() {
            let read = self.target.read_word(pins.io_mux_register(pin))?;
            if (read & MCU_SEL_MASK) >> MCU_SEL_SHIFT != FUNCTION_GPIO {
                return Err(FlashError::PinRefused { pin, read });
            }
        }
        Ok(())
    }

    /// Runs one flash command: selects the flash, sends `tx`, receives `rx.len()` bytes into `rx`,
    /// and deselects it.
    ///
    /// # Errors
    /// [`FlashError::TooLong`] past [`TX_CAPACITY`] or [`SpiFlash::rx_capacity`];
    /// [`FlashError::Routine`] if the routine's count disagrees; the probe's errors.
    pub fn transfer(&mut self, tx: &[u8], rx: &mut [u8]) -> Result<(), FlashError> {
        if tx.len() > TX_CAPACITY {
            return Err(FlashError::TooLong { asked: tx.len(), capacity: TX_CAPACITY });
        }
        if rx.len() > self.rx_capacity() {
            return Err(FlashError::TooLong { asked: rx.len(), capacity: self.rx_capacity() });
        }
        let base = self.window.base;
        self.stage(tx)?;
        let count = (tx.len() + rx.len()) as u32;
        let frame = CallFrame { poll_tries: CALL_POLLS + count, ..CallFrame::new(base + STACK_TOP, base + TRAP) };
        let arguments = [base + TX, tx.len() as u32, base + RX, rx.len() as u32];
        let returned = self.target.call_target(base + ROUTINE, &arguments, &frame)?;
        if returned != count {
            return Err(FlashError::Routine { returned, expected: count });
        }
        self.fetch(base + RX, rx)
    }

    /// Writes the bytes a command sends where the transfer routine takes them.
    fn stage(&mut self, tx: &[u8]) -> Result<(), FlashError> {
        if tx.is_empty() {
            return Ok(());
        }
        let words: Vec<u32> = tx
            .chunks(4)
            .map(|chunk| {
                let mut word = [0u8; 4];
                word[..chunk.len()].copy_from_slice(chunk);
                u32::from_le_bytes(word)
            })
            .collect();
        Ok(self.target.write_words(self.window.base + TX, &words)?)
    }

    /// Reads `out.len()` bytes the transfer routine received at `address`.
    fn fetch(&mut self, address: u32, out: &mut [u8]) -> Result<(), FlashError> {
        if out.is_empty() {
            return Ok(());
        }
        let mut words = vec![0u32; out.len().div_ceil(4)];
        self.target.read_words_into(address, &mut words)?;
        for (chunk, word) in out.chunks_mut(4).zip(words) {
            chunk.copy_from_slice(&word.to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }

    /// Calls the routine at `address` as [`TargetAccess::call_target`] does, and does `beside`
    /// while the hart runs it where the session overlaps, or before the call otherwise. The call
    /// is waited for even when `beside` fails, so that the hart is halted again whatever is
    /// reported.
    fn call_beside(
        &mut self,
        address: u32,
        arguments: &[u32],
        frame: &CallFrame,
        beside: impl FnOnce(&mut Self) -> Result<(), FlashError>,
    ) -> Result<u32, FlashError> {
        if !self.overlap {
            beside(self)?;
            return Ok(self.target.call_target(address, arguments, frame)?);
        }
        self.target.start_call(address, arguments, frame)?;
        let besides = beside(self);
        let returned = self.target.finish_call();
        besides?;
        Ok(returned?)
    }

    /// The flash's identification: its manufacturer byte and two device bytes
    /// ([`READ_IDENTIFICATION`]).
    ///
    /// # Errors
    /// As [`SpiFlash::transfer`].
    pub fn read_identification(&mut self) -> Result<[u8; 3], FlashError> {
        let mut id = [0u8; 3];
        self.transfer(&[READ_IDENTIFICATION], &mut id)?;
        Ok(id)
    }

    /// Reads `out.len()` bytes of the flash's Serial Flash Discoverable Parameters from byte
    /// `address` ([`READ_SFDP`]): the tables that describe the flash, which name it more closely
    /// than its identification does.
    ///
    /// # Errors
    /// As [`SpiFlash::transfer`].
    pub fn read_sfdp(&mut self, address: u8, out: &mut [u8]) -> Result<(), FlashError> {
        self.transfer(&[READ_SFDP, 0, 0, address, 0], out)
    }

    /// How long this session waits for each page program, sector erase and block erase: the
    /// longer of the fixed table's limit and the part's own maximum ([`Limits::from_sfdp`]). The
    /// part's discoverable parameters are read once, from address 0, before the session's first
    /// erase or program, once the flash is not busy: a flash still busy with something it began
    /// before the session answers only status reads, and is waited for by [`SECTOR_ERASE_TIME`].
    ///
    /// # Errors
    /// [`FlashError::StillBusy`] for a flash busy past that; as [`SpiFlash::transfer`].
    pub fn limits(&mut self) -> Result<Limits, FlashError> {
        if let Some(limits) = self.limits {
            return Ok(limits);
        }
        self.wait_ready(SECTOR_ERASE_TIME)?;
        let mut sfdp = [0u8; 256];
        self.read_sfdp(0, &mut sfdp)?;
        let limits = Limits::from_sfdp(&sfdp);
        self.limits = Some(limits);
        Ok(limits)
    }

    /// Reads `out.len()` bytes of the flash from `offset` ([`READ_DATA`]), one command per
    /// [`SpiFlash::read_chunk`] bytes, into the two halves of the receive buffer in turn: the
    /// host reads the half one command filled while the next command fills the other.
    ///
    /// # Errors
    /// [`FlashError::PastAddressRange`] past a three-byte address; as [`SpiFlash::transfer`].
    pub fn read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), FlashError> {
        reach(offset, out.len())?;
        let base = self.window.base;
        let chunk = self.read_chunk();
        // The half the last command filled, and where its bytes go.
        let mut filled: Option<(u32, &mut [u8])> = None;
        for (index, part) in out.chunks_mut(chunk).enumerate() {
            let half = base + RX + (index % 2 * chunk) as u32;
            self.stage(&command(READ_DATA, offset + (index * chunk) as u32, &[]))?;
            let count = (4 + part.len()) as u32;
            let frame = CallFrame { poll_tries: CALL_POLLS + count, ..CallFrame::new(base + STACK_TOP, base + TRAP) };
            let arguments = [base + TX, 4, half, part.len() as u32];
            let returned = self.call_beside(base + ROUTINE, &arguments, &frame, |flash| match filled.take() {
                Some((half, part)) => flash.fetch(half, part),
                None => Ok(()),
            })?;
            if returned != count {
                return Err(FlashError::Routine { returned, expected: count });
            }
            filled = Some((half, part));
        }
        match filled {
            Some((half, part)) => self.fetch(half, part),
            None => Ok(()),
        }
    }

    /// Reads Status Registers 1, 2 and 3 ([`READ_STATUS_1`], [`READ_STATUS_2`],
    /// [`READ_STATUS_3`]).
    ///
    /// # Errors
    /// As [`SpiFlash::transfer`].
    pub fn read_status(&mut self) -> Result<[u8; 3], FlashError> {
        let mut status = [0u8; 3];
        for (read, register) in [READ_STATUS_1, READ_STATUS_2, READ_STATUS_3].into_iter().zip(&mut status) {
            *register = self.status_register(read)?;
        }
        Ok(status)
    }

    fn status_register(&mut self, read: u8) -> Result<u8, FlashError> {
        let mut register = [0u8];
        self.transfer(&[read], &mut register)?;
        Ok(register[0])
    }

    /// Reads Status Register-1 until the flash is not busy, and returns what it read last.
    ///
    /// # Errors
    /// [`FlashError::StillBusy`] once a read begun after `limit` finds the flash busy; as
    /// [`SpiFlash::transfer`].
    pub fn wait_ready(&mut self, limit: Duration) -> Result<u8, FlashError> {
        let started = Instant::now();
        loop {
            let begun = started.elapsed();
            let status = self.status_register(READ_STATUS_1)?;
            if status & STATUS_BUSY == 0 {
                return Ok(status);
            }
            if begun > limit {
                return Err(FlashError::StillBusy { status, limit });
            }
        }
    }

    /// Sends Write Enable ([`WRITE_ENABLE`]), then reads Status Register-1, which must show the
    /// Write Enable Latch set and the flash not busy.
    ///
    /// # Errors
    /// [`FlashError::WriteNotEnabled`] otherwise; as [`SpiFlash::transfer`].
    pub fn write_enable(&mut self) -> Result<(), FlashError> {
        self.transfer(&[WRITE_ENABLE], &mut [])?;
        let status = self.status_register(READ_STATUS_1)?;
        if status & (STATUS_WEL | STATUS_BUSY) == STATUS_WEL {
            Ok(())
        } else {
            Err(FlashError::WriteNotEnabled { status })
        }
    }

    /// Erases the sector at `offset`, a multiple of [`SECTOR_SIZE`] ([`SECTOR_ERASE`]): Write
    /// Enable, the erase, then status reads until the flash is done, which it must be within the
    /// session's sector erase limit ([`SpiFlash::limits`]).
    ///
    /// # Errors
    /// [`FlashError::Unaligned`] and [`FlashError::PastAddressRange`] before anything is sent;
    /// [`FlashError::WriteNotEnabled`], [`FlashError::StillBusy`] and [`FlashError::Ignored`];
    /// as [`SpiFlash::transfer`].
    pub fn erase_sector(&mut self, offset: u32) -> Result<(), FlashError> {
        if !offset.is_multiple_of(SECTOR_SIZE) {
            return Err(FlashError::Unaligned { value: offset, boundary: SECTOR_SIZE });
        }
        reach(offset, SECTOR_SIZE as usize)?;
        let limit = self.limits()?.sector_erase;
        self.write_enable()?;
        self.transfer(&command(SECTOR_ERASE, offset, &[]), &mut [])?;
        self.carried_out(SECTOR_ERASE, limit)
    }

    /// Programs `data` into erased flash from `offset`, within one page ([`PAGE_PROGRAM`]): Write
    /// Enable, the program, then status reads until the flash is done, which it must be within the
    /// session's page program limit ([`SpiFlash::limits`]).
    ///
    /// # Errors
    /// [`FlashError::PageBounds`] and [`FlashError::PastAddressRange`] before anything is sent;
    /// [`FlashError::WriteNotEnabled`], [`FlashError::StillBusy`] and [`FlashError::Ignored`];
    /// as [`SpiFlash::transfer`].
    pub fn program_page(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
        let room = (PAGE_SIZE - offset % PAGE_SIZE) as usize;
        if data.is_empty() || data.len() > room {
            return Err(FlashError::PageBounds { offset, len: data.len() });
        }
        reach(offset, data.len())?;
        let limit = self.limits()?.page_program;
        self.write_enable()?;
        self.transfer(&command(PAGE_PROGRAM, offset, data), &mut [])?;
        self.carried_out(PAGE_PROGRAM, limit)
    }

    /// Waits for the flash to carry `command` out, which it must within `limit`.
    ///
    /// Done is BUSY and the latch both clear. BUSY clear with the latch still set is the flash
    /// before it starts, which the datasheet does not time, as well as a command it ignored, so
    /// that is told only by a status read begun after `limit`: [`FlashError::StillBusy`] with BUSY
    /// still set, [`FlashError::Ignored`] with the latch alone.
    fn carried_out(&mut self, command: u8, limit: Duration) -> Result<(), FlashError> {
        let started = Instant::now();
        loop {
            let begun = started.elapsed();
            let status = self.status_register(READ_STATUS_1)?;
            if status & (STATUS_BUSY | STATUS_WEL) == 0 {
                return Ok(());
            }
            if begun > limit {
                return Err(if status & STATUS_BUSY != 0 {
                    FlashError::StillBusy { status, limit }
                } else {
                    FlashError::Ignored { command, status }
                });
            }
        }
    }

    /// Erases the block at `offset`, a multiple of [`BLOCK_SIZE`] ([`BLOCK_ERASE`]): Write Enable,
    /// the erase, then status reads until the flash is done, which it must be within the session's
    /// block erase limit ([`SpiFlash::limits`]).
    ///
    /// # Errors
    /// [`FlashError::Unaligned`] and [`FlashError::PastAddressRange`] before anything is sent;
    /// [`FlashError::WriteNotEnabled`], [`FlashError::StillBusy`] and [`FlashError::Ignored`];
    /// as [`SpiFlash::transfer`].
    pub fn erase_block(&mut self, offset: u32) -> Result<(), FlashError> {
        if !offset.is_multiple_of(BLOCK_SIZE) {
            return Err(FlashError::Unaligned { value: offset, boundary: BLOCK_SIZE });
        }
        reach(offset, BLOCK_SIZE as usize)?;
        let limit = self.limits()?.block_erase;
        self.write_enable()?;
        self.transfer(&command(BLOCK_ERASE, offset, &[]), &mut [])?;
        self.carried_out(BLOCK_ERASE, limit)
    }

    /// Erases the `len` bytes from `offset`, both multiples of [`SECTOR_SIZE`], once the flash has
    /// finished anything it was doing when the session began: one block erase for each whole
    /// block among them, one sector erase for each sector outside those.
    ///
    /// # Errors
    /// [`FlashError::Unaligned`] and [`FlashError::PastAddressRange`] before anything is sent;
    /// as [`SpiFlash::erase_block`] and [`SpiFlash::erase_sector`].
    pub fn erase(&mut self, offset: u32, len: u32) -> Result<(), FlashError> {
        for value in [offset, len] {
            if !value.is_multiple_of(SECTOR_SIZE) {
                return Err(FlashError::Unaligned { value, boundary: SECTOR_SIZE });
            }
        }
        reach(offset, len as usize)?;
        if len == 0 {
            return Ok(());
        }
        let limit = self.limits()?.sector_erase;
        self.wait_ready(limit)?;
        let end = offset + len;
        let mut at = offset;
        while at < end {
            if at.is_multiple_of(BLOCK_SIZE) && end - at >= BLOCK_SIZE {
                self.erase_block(at)?;
                at += BLOCK_SIZE;
            } else {
                self.erase_sector(at)?;
                at += SECTOR_SIZE;
            }
        }
        Ok(())
    }

    /// Programs `data` into erased flash from `offset`, once the flash has finished anything it
    /// was doing when the session began.
    ///
    /// Each page it reaches is programmed whole, from the page's first byte, with FFh where `data`
    /// does not reach, which leaves those bytes as they are; a page that would be all FFh is left
    /// out. The page programs go in runs of up to [`SpiFlash::pages_per_run`], staged in RAM with
    /// one block write each, in two areas in turn: the host stages the next run while
    /// [`page_program_routine`] carries out the one before it in one call. A page still unfinished
    /// after the routine's status reads is then waited for by the host as an erase is, by the
    /// session's page program limit ([`SpiFlash::limits`]), and the run goes on from the page after
    /// it.
    ///
    /// # Errors
    /// [`FlashError::PastAddressRange`] before anything is sent; [`FlashError::WriteNotEnabled`],
    /// [`FlashError::StillBusy`] and [`FlashError::Ignored`] for the page a run stopped at;
    /// [`FlashError::Routine`] for a return the routine does not give; the probe's errors.
    pub fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
        reach(offset, data.len())?;
        let commands = page_commands(offset, data);
        if commands.is_empty() {
            return Ok(());
        }
        let limit = self.limits()?.sector_erase;
        self.wait_ready(limit)?;
        let runs: Vec<&[[u8; PAGE_COMMAND]]> = commands.chunks(self.pages_per_run()).collect();
        self.target.write_words(self.window.base + RX + RUN_COMMANDS, &[RUN_COMMAND_BYTES, 0])?;
        self.stage_run(runs[0], 0)?;
        for (index, run) in runs.iter().enumerate() {
            let next = runs.get(index + 1).map(|next| (*next, (index + 1) % 2));
            self.program_run(run, index % 2, next)?;
        }
        Ok(())
    }

    /// Writes `data` from `offset`, a multiple of [`SECTOR_SIZE`], and reads every byte back: the
    /// sectors the bytes reach are erased, so the rest of the last one reads FFh after, then the
    /// bytes are programmed ([`SpiFlash::program`]) and read back ([`SpiFlash::read`]).
    ///
    /// # Errors
    /// [`FlashError::Unaligned`] for an `offset` inside a sector, before anything is sent, as
    /// [`SpiFlash::erase`] refuses it; [`FlashError::ReadBack`] for the first byte that does not
    /// read back as written; as [`SpiFlash::erase`], [`SpiFlash::program`] and [`SpiFlash::read`].
    pub fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
        reach(offset, data.len())?;
        let span = (data.len() as u32).next_multiple_of(SECTOR_SIZE);
        self.erase(offset, span)?;
        self.program(offset, data)?;
        let mut back = vec![0u8; data.len()];
        self.read(offset, &mut back)?;
        match back.iter().zip(data).position(|(read, written)| read != written) {
            Some(at) => Err(FlashError::ReadBack { offset: offset + at as u32, written: data[at], read: back[at] }),
            None => Ok(()),
        }
    }

    /// How many page programs one run takes: as many as half the RAM window holds past the
    /// routines, the buffers and the runs' scratch, so that the next run is staged in the other
    /// half while one is carried out.
    pub fn pages_per_run(&self) -> usize {
        (self.window.len - RX - RUN_PAGES) as usize / (2 * PAGE_COMMAND)
    }

    /// The first byte of run area `area`, 0 or 1.
    fn run_area(&self, area: usize) -> u32 {
        self.window.base + RX + RUN_PAGES + (area * self.pages_per_run() * PAGE_COMMAND) as u32
    }

    /// Writes a run of page programs to run area `area`.
    fn stage_run(&mut self, run: &[[u8; PAGE_COMMAND]], area: usize) -> Result<(), FlashError> {
        let words: Vec<u32> = run
            .iter()
            .flat_map(|command| command.chunks_exact(4).map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])))
            .collect();
        Ok(self.target.write_words(self.run_area(area), &words)?)
    }

    /// Carries out the run staged in run area `area`, and stages `next` in its area beside the
    /// first call.
    fn program_run(
        &mut self,
        run: &[[u8; PAGE_COMMAND]],
        area: usize,
        mut next: Option<(&[[u8; PAGE_COMMAND]], usize)>,
    ) -> Result<(), FlashError> {
        let base = self.window.base;
        let scratch = base + RX;
        let mut done = 0;
        while done < run.len() {
            let left = (run.len() - done) as u32;
            let frame =
                CallFrame { poll_tries: CALL_POLLS + PAGE_CALL_POLLS * left, ..CallFrame::new(base + STACK_TOP, base + TRAP) };
            let first = self.run_area(area) + (done * PAGE_COMMAND) as u32;
            let arguments = [first, left, scratch, PAGE_POLLS, base + ROUTINE];
            let returned = self.call_beside(base + PROGRAM_ROUTINE, &arguments, &frame, |flash| match next.take() {
                Some((run, area)) => flash.stage_run(run, area),
                None => Ok(()),
            })?;
            let carried = returned & 0xFFFF;
            let status = (returned >> 16) as u8;
            if carried > left {
                return Err(FlashError::Routine { returned, expected: left });
            }
            done += carried as usize;
            match returned >> 24 {
                RUN_DONE if carried == left => {}
                RUN_NOT_ENABLED => return Err(FlashError::WriteNotEnabled { status }),
                RUN_UNFINISHED => {
                    let limit = self.limits()?.page_program;
                    self.carried_out(PAGE_PROGRAM, limit)?;
                    done += 1;
                    // The host's own status reads receive into the runs' scratch.
                    self.target.write_word(scratch + RUN_COMMANDS, RUN_COMMAND_BYTES)?;
                }
                _ => return Err(FlashError::Routine { returned, expected: left }),
            }
        }
        Ok(())
    }

    /// Writes the saved registers back and checks that each reads back as saved: the pins first,
    /// the IO MUX before the GPIO matrix so that the pins leave the matrix before it changes, and
    /// then the watchdogs. The hart stays halted. The watchdogs the firmware had running count
    /// again from here, so the caller resets the chip right after, to boot it.
    ///
    /// # Errors
    /// [`FlashError::NotRestored`] for a register that reads otherwise, and the probe's errors.
    pub fn finish(mut self) -> Result<(), FlashError> {
        self.open = false;
        self.restore()
    }

    fn restore(&mut self) -> Result<(), FlashError> {
        let pins = self.restore_pins();
        let watchdogs = watchdog::restore(self.target, &self.watchdogs, &self.watchdogs_saved);
        pins?;
        match watchdogs? {
            Some((address, saved, read)) => Err(FlashError::NotRestored { address, saved, read }),
            None => Ok(()),
        }
    }

    /// Each pin's IO MUX and output selection registers written back, then, group by group, the
    /// output enables the pins had set and the others cleared, then their outputs likewise; every
    /// register read back.
    fn restore_pins(&mut self) -> Result<(), FlashError> {
        let pins = self.pins;
        let saved = self.saved;
        let groups = by_group(&pins, &pins.all())?;
        for (index, pin) in pins.all().into_iter().enumerate() {
            self.target.write_word(pins.io_mux_register(pin), saved.io_mux[index])?;
        }
        for (index, pin) in pins.all().into_iter().enumerate() {
            self.target.write_word(pins.out_sel_register(pin), saved.out_sel[index])?;
        }
        for (group, _) in &groups {
            self.target.write_word(group.enable_set(), PinState::bits(&pins, group, saved.enable)?)?;
        }
        for (group, ours) in &groups {
            self.target.write_word(group.enable_clear(), !PinState::bits(&pins, group, saved.enable)? & ours)?;
        }
        for (group, _) in &groups {
            self.target.write_word(group.out_set(), PinState::bits(&pins, group, saved.out)?)?;
        }
        for (group, ours) in &groups {
            self.target.write_word(group.out_clear(), !PinState::bits(&pins, group, saved.out)? & ours)?;
        }
        let now = PinState::read(self.target, &pins)?;
        let mut checks = Vec::new();
        for (index, pin) in pins.all().into_iter().enumerate() {
            checks.push((pins.io_mux_register(pin), saved.io_mux[index], now.io_mux[index]));
            checks.push((pins.out_sel_register(pin), saved.out_sel[index], now.out_sel[index]));
        }
        for (group, _) in &groups {
            checks.push((group.out, PinState::bits(&pins, group, saved.out)?, PinState::bits(&pins, group, now.out)?));
        }
        for (group, _) in &groups {
            checks.push((group.enable, PinState::bits(&pins, group, saved.enable)?, PinState::bits(&pins, group, now.enable)?));
        }
        match checks.into_iter().find(|(_, saved, read)| saved != read) {
            Some((address, saved, read)) => Err(FlashError::NotRestored { address, saved, read }),
            None => Ok(()),
        }
    }
}

impl<T: BackgroundCall> Drop for SpiFlash<'_, T> {
    fn drop(&mut self) {
        if self.open {
            self.open = false;
            let _ = self.restore();
        }
    }
}

/// Whether `len` bytes from `offset` lie within what a three-byte address names.
fn reach(offset: u32, len: usize) -> Result<(), FlashError> {
    if u64::from(offset) + len as u64 > ADDRESS_LIMIT {
        return Err(FlashError::PastAddressRange);
    }
    Ok(())
}

/// The page programs that write `data` from `offset`: one for each page it reaches, the page whole
/// from its first byte with FFh where `data` does not reach; a page that would be all FFh is left
/// out.
fn page_commands(offset: u32, data: &[u8]) -> Vec<[u8; PAGE_COMMAND]> {
    let start = offset as usize;
    let first = start & !(PAGE_SIZE as usize - 1);
    (first..start + data.len())
        .step_by(PAGE_SIZE as usize)
        .filter_map(|page| {
            let mut command = [0xFF; PAGE_COMMAND];
            command[..4].copy_from_slice(&[PAGE_PROGRAM, (page >> 16) as u8, (page >> 8) as u8, page as u8]);
            for (index, byte) in command[4..].iter_mut().enumerate() {
                if let Some(value) = (page + index).checked_sub(start).and_then(|at| data.get(at)) {
                    *byte = *value;
                }
            }
            command[4..].iter().any(|byte| *byte != 0xFF).then_some(command)
        })
        .collect()
}

/// A command with a three-byte address, most significant byte first, and the bytes after it.
fn command(opcode: u8, address: u32, data: &[u8]) -> Vec<u8> {
    let [_, high, middle, low] = address.to_be_bytes();
    let mut bytes = Vec::with_capacity(4 + data.len());
    bytes.extend_from_slice(&[opcode, high, middle, low]);
    bytes.extend_from_slice(data);
    bytes
}

#[cfg(any(test, feature = "flash-model"))]
pub mod model;

#[cfg(test)]
mod tests;
