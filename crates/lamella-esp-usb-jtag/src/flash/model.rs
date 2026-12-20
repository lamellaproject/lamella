//! A model of an ESP32-C6 or an ESP32-S31 for the flash routines: a hart that executes the RV32I base
//! set from its RAM, the IO MUX and the GPIO matrix at the register level, the watchdogs, the cache
//! controller's invalidate, and an SPI flash in mode 0 on the pads they drive. The flash session's
//! tests run its routines against it.
//!
//! With the `flash-model` feature, a firmware's own tests run their routines on it too: [`Model`] is
//! a target ([`TargetAccess`]) whose RAM holds what they place there and runs what they call. No
//! build of this crate's flash routes turns the feature on.

#![cfg_attr(not(test), allow(dead_code))]

use super::*;
use lamella_esp_chip::{PinGroup, PinLayout};
use lamella_riscv_debug::BackgroundCall;

/// Where the model ESP32-C6's RAM starts, and how many bytes it holds.
pub const RAM_BASE: u32 = 0x4086_0000;
/// How many bytes the model's RAM holds.
pub const RAM_LEN: u32 = 0x1_0000;
pub(super) const RESET_VECTOR: u32 = 0x4000_0000;
pub(super) const IO_MUX: u32 = 0x6009_0000;
pub(super) const GPIO: u32 = 0x6009_1000;
pub(super) const PINS: u8 = 31;
pub(super) const TIMG: [u32; 2] = [0x6000_8000, 0x6000_9000];
pub(super) const RTC_WDT: u32 = 0x600B_1C00;
pub(super) const KEY: u32 = 0x50D8_3AA1;
/// The cache controller's control register: bit 0 starts an invalidate and reads 1 until it ends, and
/// bit 4 reads 1 once it is done.
pub(super) const SYNC_START: u32 = 1;
pub(super) const SYNC_DONE: u32 = 1 << 4;
/// The most pads a model chip has: two groups of 32.
pub const PADS: usize = 64;

/// How the model wires a chip: where its RAM, IO MUX, GPIO matrix and watchdogs are, how its
/// registers lay out a pad, and which pads its flash hangs from. Each chip's numbers are written
/// here from its own sources, apart from the chip table the session reads, so that the model checks
/// the table rather than repeating it.
pub(super) struct Wiring {
    pub(super) ram_base: u32,
    pub(super) reset_vector: u32,
    /// GPIO0's IO MUX register; each pad's is 4 bytes after the one before.
    pub(super) io_mux_gpio0: u32,
    /// GPIO0's output selection register; likewise.
    pub(super) out_sel_gpio0: u32,
    /// The output selection's field, and its value for the simple GPIO output.
    pub(super) out_sel_field: u32,
    pub(super) simple_output: u32,
    /// The output, output enable and input registers of each group of 32 pads.
    pub(super) groups: &'static [[u32; 3]],
    pub(super) pads: u8,
    /// The flash's pads: chip select, data out, write protect, hold, clock, data in.
    pub(super) flash: [u8; 6],
    /// The pads a chip with its flash inside its package keeps for the flash.
    pub(super) package_pads: (u8, u8),
    /// Each pad's IO MUX register as a reset leaves it.
    pub(super) io_mux_reset: fn(u8) -> u32,
    /// The output selection register as a reset leaves it.
    pub(super) out_sel_reset: u32,
    pub(super) timg: [u32; 2],
    pub(super) rtc_wdt: u32,
    /// The words that hold the timer groups' clock and reset bits, and their values after a reset.
    pub(super) clock_words: &'static [u32],
    pub(super) clock_reset: [u32; 4],
    /// Each timer group's registers' clock, reset and watchdog clock: a word of `clock_words` by its
    /// index, and a bit.
    pub(super) group_bits: [[(usize, u32); 3]; 2],
    /// The cache controller's sync registers, which run an invalidate over a span of the window: the
    /// control register, the caches it acts on, the span's start address and its size. A wiring
    /// without them takes no invalidate.
    pub(super) sync: Option<[u32; 4]>,
}

/// The ESP32-C6, from its manual: the IO MUX's `IO_MUX_GPIOn_REG` at `0x0004 + 4n` (Register
/// 7.20); the GPIO matrix's `GPIO_FUNCn_OUT_SEL_CFG_REG` at `0x0554 + 4n`, its `OUT_SEL` in bits
/// 7:0 with 128 for the simple GPIO output (Register 7.16, section 7.5.3); `GPIO_OUT_REG`,
/// `GPIO_ENABLE_REG` and `GPIO_IN_REG` at `0x0004`, `0x0020` and `0x003C` (Registers 7.1 to 7.8);
/// its pads, GPIO0 to GPIO30; the flash on GPIO24 to GPIO30 but 27 (Table 7.12-1); the timer groups' clock and
/// reset bits in the PCR words (Registers 8.14 to 8.19).
pub(super) const C6_WIRING: Wiring = Wiring {
    ram_base: RAM_BASE,
    reset_vector: RESET_VECTOR,
    io_mux_gpio0: IO_MUX + 0x0004,
    out_sel_gpio0: GPIO + 0x0554,
    out_sel_field: 0xFF,
    simple_output: 0x80,
    groups: &[[GPIO + 0x0004, GPIO + 0x0020, GPIO + 0x003C]],
    pads: PINS,
    flash: [24, 25, 26, 28, 29, 30],
    package_pads: (24, 30),
    io_mux_reset,
    out_sel_reset: 0x80,
    timg: TIMG,
    rtc_wdt: RTC_WDT,
    clock_words: &PCR_WORDS,
    clock_reset: PCR_RESET,
    group_bits: [[(0, 0), (0, 1), (1, 22)], [(2, 0), (2, 1), (3, 22)]],
    sync: Some([0x600C_8098, 0x600C_809C, 0x600C_80A0, 0x600C_80A4]),
};

pub(super) const S31_RAM_BASE: u32 = 0x2F06_0000;
pub(super) const S31_IO_MUX: u32 = 0x2058_2000;
pub(super) const S31_GPIO: u32 = 0x2058_3000;
/// The ESP32-S31's two timer groups' control words, each with the registers' clock in bit 0, the
/// reset in bit 1 and the watchdog's clock in bit 11.
pub(super) const S31_CLOCK_WORDS: [u32; 2] = [0x2058_7114, 0x2058_711C];
/// The pad that powers the S31's flash, between its flash pads: a session never writes it.
pub(super) const S31_VDD_SPI: u8 = 29;

/// The ESP32-S31: its HP SRAM from `0x2F00_0000` and its ROM's first word at `0x2F80_0000` (its
/// manual, Table 5.3-1); its IO MUX at `0x2058_2000`, its GPIO matrix at `0x2058_3000`, its timer
/// groups at `0x2058_0000` and `0x2058_1000` and the RTC watchdog at `0x2080_1000` (Table 5.3-2);
/// the flash on GPIO26 to GPIO32 but 29 (its datasheet, Table 2-3). A pad's IO MUX register is at
/// the base + 4n and its output selection register at `0x0AF4 + 4n`, with `OUT_SEL` in bits 8:0
/// and 256 for the simple GPIO output; the pads come in two groups, whose output, output enable
/// and input registers are at `0x0004`, `0x0034` and `0x0064`, then `0x0010`, `0x0040` and
/// `0x0068`.
pub(super) const S31_WIRING: Wiring = Wiring {
    ram_base: S31_RAM_BASE,
    reset_vector: 0x2F80_0000,
    io_mux_gpio0: S31_IO_MUX,
    out_sel_gpio0: S31_GPIO + 0x0AF4,
    out_sel_field: 0x1FF,
    simple_output: 0x100,
    groups: &[[S31_GPIO + 0x0004, S31_GPIO + 0x0034, S31_GPIO + 0x0064], [S31_GPIO + 0x0010, S31_GPIO + 0x0040, S31_GPIO + 0x0068]],
    pads: 64,
    flash: [26, 27, 28, 30, 31, 32],
    package_pads: (26, 32),
    io_mux_reset: s31_io_mux_reset,
    out_sel_reset: 0x100,
    timg: [0x2058_0000, 0x2058_1000],
    rtc_wdt: 0x2080_1000,
    clock_words: &S31_CLOCK_WORDS,
    clock_reset: [0; 4],
    group_bits: [[(0, 0), (0, 1), (0, 11)], [(1, 0), (1, 1), (1, 11)]],
    sync: None,
};

/// Each of the S31 model's IO MUX registers as a reset leaves it: chip select, data out, the clock
/// and data in in function 0, their flash function, with their inputs and pull-ups on; write
/// protect and hold in the GPIO function with their pull-ups on; the pad that powers the flash in
/// the GPIO function with its input off.
pub(super) fn s31_io_mux_reset(pin: u8) -> u32 {
    match pin {
        26 | 27 | 31 | 32 => 0x0700,
        28 | 30 => 0x1700,
        0..=7 | 29 => 0x1800,
        33 | 34 => 0x1E00,
        _ => 0x1A00,
    }
}

/// The S31's flash pins and the layout of their registers, as the model wires them.
pub(super) const S31_FLASH_PINS: FlashPins = FlashPins {
    io_mux: S31_IO_MUX,
    gpio: S31_GPIO,
    layout: PinLayout {
        io_mux_first: 0,
        out_sel_first: 0x0AF4,
        simple_output: 0x100,
        enable_select: 1 << 10,
        groups: &[
            PinGroup { out: 0x0004, enable: 0x0034, input: 0x0064 },
            PinGroup { out: 0x0010, enable: 0x0040, input: 0x0068 },
        ],
    },
    cs: 26,
    q: 27,
    wp: 28,
    hd: 30,
    clk: 31,
    d: 32,
};
/// How many instructions and probe accesses a running watchdog lets pass before it resets the chip.
pub(super) const WATCHDOG_TICKS: u64 = 100_000;
/// How many instructions a call may run before the model gives up on it.
pub(super) const STEP_LIMIT: u64 = 50_000_000;
pub(super) const ID: [u8; 3] = [0xC8, 0x40, 0x17];
/// How many instructions and probe accesses a sector erase and a page program keep the flash busy.
pub(super) const ERASE_TICKS: u64 = 20_000;
pub(super) const BLOCK_ERASE_TICKS: u64 = 50_000;
pub(super) const PROGRAM_TICKS: u64 = 2_000;
/// How many instructions a call in flight runs for each probe access. With `FAST` the transfer
/// routine moves bytes a little faster than the host does, as on the C6; with `SLOW` the host
/// outruns the routine.
pub(super) const FAST: u32 = 400;
pub(super) const SLOW: u32 = 40;

/// An SPI flash in mode 0 on one data line each way, answering Read Identification, Read Data,
/// Read SFDP and Read Status Register-1 to -3, and carrying out Write Enable, Sector Erase and Page
/// Program, and 64KB Block Erase, as the XM25QH64C datasheet describes them: an erase or a program
/// needs the Write Enable Latch and a whole number of bytes, keeps the flash busy for a while,
/// during which it takes no command but a status read, and clears the latch once done; one that
/// the block protection covers is not carried out, and leaves the latch set.
pub(super) struct Flash {
    pub(super) id: [u8; 3],
    pub(super) memory: Vec<u8>,
    pub(super) sfdp: [u8; 256],
    /// Status Registers 1 to 3 but for BUSY and the Write Enable Latch, which are `busy` and `wel`.
    pub(super) status: [u8; 3],
    pub(super) wel: bool,
    /// Ticks until the erase or program in progress is done, and what it does then.
    pub(super) busy: u64,
    pub(super) pending: Option<Pending>,
    /// The bytes the block protection covers.
    pub(super) protected: Option<core::ops::Range<usize>>,
    /// A page program keeps the flash busy for this many status reads, rather than for
    /// `PROGRAM_TICKS`, or until its maximum time has passed when the host next runs a routine
    /// (`done_by`); and how many the one in progress has left.
    pub(super) program_reads: Option<u32>,
    pub(super) reads_left: Option<u32>,
    /// A flash that does not take Write Enable.
    pub(super) ignores_write_enable: bool,
    /// A byte that holds this value whatever an erase or a program does to it, as a worn cell can.
    pub(super) stuck: Option<(usize, u8)>,
    /// A flash that shows BUSY only from this status read after an erase or a program begins,
    /// with its latch still set before then; and how many such reads the one in progress has left.
    pub(super) busy_shows_after: u32,
    pub(super) hidden_reads: u32,
    /// A host whose thread is away, as a loaded machine's can be: after this many status reads
    /// since an erase or a program began, the read returns only once this much time has passed.
    pub(super) pause_after_read: Option<(u32, Duration)>,
    /// The status reads since the erase or program in progress began.
    pub(super) reads_since_began: u32,
    /// When the erase or program in progress is done at the latest: its start plus the
    /// datasheet's maximum time for it, the time the host waits by. A real flash is done by then
    /// however few status reads it was asked for, so a host away longer finds it done. `None`
    /// while the flash is idle, and on a flash that never finishes.
    pub(super) done_by: Option<Instant>,
    /// Whether the flash finishes an erase or a program within its maximum time. One that does not
    /// stands for a part stuck busy.
    pub(super) finishes: bool,
    /// A part whose erase or program of this opcode lasts this long by the clock, however many
    /// status reads it is asked for: one whose own maximum differs from the fixed table's.
    pub(super) takes: Option<(u8, Duration)>,
    /// The levels it last saw on chip select and clock.
    pub(super) cs: bool,
    pub(super) clk: bool,
    pub(super) shift: u8,
    pub(super) bits: u8,
    /// The bytes received since chip select fell.
    pub(super) received: Vec<u8>,
    /// What it sends next, once the command asks for output.
    pub(super) source: Option<Source>,
    pub(super) out_byte: u8,
    pub(super) out_bits: u8,
    /// What it drives on its data output, if anything.
    pub(super) q: Option<bool>,
    /// The bytes each selection received, in order.
    pub(super) commands: Vec<Vec<u8>>,
}

#[derive(Clone, Copy)]
pub(super) enum Source {
    Id(usize),
    Data(u32),
    Sfdp(u8),
    Status(usize),
}

/// What the flash does once it is no longer busy.
pub(super) enum Pending {
    /// Erases this many bytes from this byte.
    Erase(usize, usize),
    /// Programs the page from this byte with the page buffer.
    Program(usize, Box<[u8; 256]>),
}

impl Flash {
    pub(super) fn new(id: [u8; 3], memory: Vec<u8>) -> Self {
        let mut sfdp = [0xFF; 256];
        for (index, byte) in sfdp.iter_mut().enumerate().take(0x80) {
            *byte = (index as u8).wrapping_mul(37) ^ 0x5A;
        }
        Self {
            id,
            memory,
            sfdp,
            status: [0, 0, 0x60],
            wel: false,
            busy: 0,
            pending: None,
            protected: None,
            program_reads: None,
            reads_left: None,
            ignores_write_enable: false,
            stuck: None,
            busy_shows_after: 0,
            hidden_reads: 0,
            pause_after_read: None,
            reads_since_began: 0,
            done_by: None,
            finishes: true,
            takes: None,
            cs: true,
            clk: false,
            shift: 0,
            bits: 0,
            received: Vec::new(),
            source: None,
            out_byte: 0,
            out_bits: 0,
            q: None,
            commands: Vec::new(),
        }
    }

    /// The flash sees its pins at these levels.
    pub(super) fn pins(&mut self, cs: bool, clk: bool, d: bool, hold: bool, violations: &mut Vec<String>) {
        if cs != self.cs {
            self.cs = cs;
            if cs {
                let received = std::mem::take(&mut self.received);
                if self.bits == 0 {
                    self.execute(&received, violations);
                }
                self.commands.push(received);
                self.source = None;
                self.q = None;
            } else {
                if clk {
                    violations.push(String::from("chip select fell with the clock high"));
                }
                self.shift = 0;
                self.bits = 0;
                self.out_bits = 0;
            }
        }
        if !self.cs && clk != self.clk {
            if !hold {
                violations.push(String::from("clocked while held"));
            }
            if clk {
                self.shift = (self.shift << 1) | u8::from(d);
                self.bits += 1;
                if self.bits == 8 {
                    self.bits = 0;
                    self.received.push(self.shift);
                    self.decode(violations);
                }
            } else if let Some(source) = self.source {
                if self.out_bits == 0 {
                    let (byte, next) = match source {
                        Source::Id(index) => (self.id[index % 3], Source::Id(index + 1)),
                        Source::Data(address) => {
                            (self.memory[address as usize % self.memory.len()], Source::Data(address + 1))
                        }
                        Source::Sfdp(address) => (self.sfdp[usize::from(address)], Source::Sfdp(address.saturating_add(1))),
                        Source::Status(index) => (self.status_register(index), Source::Status(index)),
                    };
                    self.source = Some(next);
                    self.out_byte = byte;
                    self.out_bits = 8;
                }
                self.q = Some(self.out_byte & 0x80 != 0);
                self.out_byte <<= 1;
                self.out_bits -= 1;
            }
        }
        self.clk = clk;
    }

    pub(super) fn decode(&mut self, violations: &mut Vec<String>) {
        let status_read = matches!(self.received[0], READ_STATUS_1 | READ_STATUS_2 | READ_STATUS_3);
        if self.busy > 0 && !status_read {
            if self.received.len() == 1 {
                violations.push(format!("command {:#04x} sent while the flash is busy", self.received[0]));
            }
            return;
        }
        match self.received.as_slice() {
            [READ_IDENTIFICATION] => self.source = Some(Source::Id(0)),
            [READ_DATA, high, middle, low] => {
                self.source = Some(Source::Data(u32::from_be_bytes([0, *high, *middle, *low])));
            }
            [READ_SFDP, 0, 0, address, _] => self.source = Some(Source::Sfdp(*address)),
            [READ_STATUS_1] => self.source = Some(Source::Status(0)),
            [READ_STATUS_2] => self.source = Some(Source::Status(1)),
            [READ_STATUS_3] => self.source = Some(Source::Status(2)),
            _ => {}
        }
    }

    /// A status register as the flash sends it.
    pub(super) fn status_register(&self, index: usize) -> u8 {
        match index {
            0 => {
                let wel = if self.wel { STATUS_WEL } else { 0 };
                let busy = if self.busy > 0 && self.hidden_reads == 0 { STATUS_BUSY } else { 0 };
                (self.status[0] & !(STATUS_WEL | STATUS_BUSY)) | wel | busy
            }
            _ => self.status[index],
        }
    }

    /// The byte a three-byte address names in the model's memory, which repeats through the
    /// address space.
    pub(super) fn offset(&self, high: u8, middle: u8, low: u8) -> usize {
        u32::from_be_bytes([0, high, middle, low]) as usize % self.memory.len()
    }

    /// Whether the block protection covers any of the `len` bytes from `start`.
    pub(super) fn covers(&self, start: usize, len: usize) -> bool {
        self.protected.as_ref().is_some_and(|range| start < range.end && range.start < start + len)
    }

    /// Chip select rose after `command`, a whole number of bytes.
    pub(super) fn execute(&mut self, command: &[u8], violations: &mut Vec<String>) {
        if let [READ_STATUS_1 | READ_STATUS_2 | READ_STATUS_3, ..] = command {
            if self.busy > 0 {
                self.reads_since_began += 1;
                if let Some((after, away)) = self.pause_after_read
                    && self.reads_since_began == after
                {
                    std::thread::sleep(away);
                }
            }
            self.hidden_reads = self.hidden_reads.saturating_sub(1);
            match self.reads_left {
                Some(left) if left <= 1 => self.complete(),
                Some(left) => self.reads_left = Some(left - 1),
                None => {}
            }
            return;
        }
        if self.busy > 0 {
            return;
        }
        match command {
            [WRITE_ENABLE] => self.wel = !self.ignores_write_enable,
            [SECTOR_ERASE, high, middle, low] if self.wel => {
                let sector = self.offset(*high, *middle, *low) & !(SECTOR_SIZE as usize - 1);
                if !self.covers(sector, SECTOR_SIZE as usize) {
                    self.busy = ERASE_TICKS;
                    self.pending = Some(Pending::Erase(sector, SECTOR_SIZE as usize));
                    self.begins(SECTOR_ERASE_TIME);
                    self.by_clock(SECTOR_ERASE);
                }
            }
            [BLOCK_ERASE, high, middle, low] if self.wel => {
                let block = self.offset(*high, *middle, *low) & !(BLOCK_SIZE as usize - 1);
                if !self.covers(block, BLOCK_SIZE as usize) {
                    self.busy = BLOCK_ERASE_TICKS;
                    self.pending = Some(Pending::Erase(block, BLOCK_SIZE as usize));
                    self.begins(BLOCK_ERASE_TIME);
                    self.by_clock(BLOCK_ERASE);
                }
            }
            [PAGE_PROGRAM, high, middle, low, data @ ..] if self.wel && !data.is_empty() => {
                let address = self.offset(*high, *middle, *low);
                let page = address & !0xFF;
                let mut buffer = [0xFF; 256];
                for (index, byte) in data.iter().enumerate() {
                    buffer[(address + index) & 0xFF] = *byte;
                }
                if !self.covers(page, PAGE_SIZE as usize) {
                    self.pending = Some(Pending::Program(page, Box::new(buffer)));
                    match self.program_reads {
                        Some(reads) => {
                            self.busy = u64::MAX;
                            self.reads_left = Some(reads);
                        }
                        None => self.busy = PROGRAM_TICKS,
                    }
                    self.begins(PAGE_PROGRAM_TIME);
                    self.by_clock(PAGE_PROGRAM);
                }
            }
            [SECTOR_ERASE | BLOCK_ERASE | PAGE_PROGRAM, ..] if self.wel => {
                violations.push(format!("a write command the flash does not take: {command:02x?}"));
            }
            _ => {}
        }
    }

    /// An erase or a program begins, which a real flash finishes within `limit`, its datasheet's
    /// maximum time.
    pub(super) fn begins(&mut self, limit: Duration) {
        self.hidden_reads = self.busy_shows_after;
        self.reads_since_began = 0;
        self.done_by = self.finishes.then(|| Instant::now() + limit);
    }

    /// On a part that [`Flash::takes`] its own time for `opcode`: busy by the clock alone until that
    /// time has passed, however many status reads it is asked for.
    pub(super) fn by_clock(&mut self, opcode: u8) {
        if let Some((taken, lasts)) = self.takes
            && taken == opcode
        {
            self.busy = u64::MAX;
            self.reads_left = None;
            self.done_by = Some(Instant::now() + lasts);
        }
    }

    /// Time passes outside the routines, as it does while the host's thread is away: an erase or a
    /// program whose maximum time has passed is done, as a real flash's would be. Within a routine
    /// the flash keeps counting status reads and ticks alone, so what a routine sees does not
    /// depend on how fast the model runs.
    pub(super) fn time_passes(&mut self) {
        if self.done_by.is_some_and(|done_by| Instant::now() >= done_by) {
            self.complete();
        }
    }

    /// One instruction or probe access passes: an erase or a program may finish.
    pub(super) fn tick(&mut self) {
        if self.busy == 0 {
            return;
        }
        self.busy -= 1;
        if self.busy == 0 {
            self.complete();
        }
    }

    /// The erase or program in progress is done.
    pub(super) fn complete(&mut self) {
        self.busy = 0;
        self.reads_left = None;
        self.hidden_reads = 0;
        self.done_by = None;
        match self.pending.take() {
            Some(Pending::Erase(start, len)) => self.memory[start..start + len].fill(0xFF),
            Some(Pending::Program(page, buffer)) => {
                for (byte, sent) in self.memory[page..page + 256].iter_mut().zip(buffer.iter()) {
                    *byte &= sent;
                }
            }
            None => {}
        }
        if let Some((at, value)) = self.stuck {
            self.memory[at] = value;
        }
        self.wel = false;
    }
}

/// An ESP32-C6, or an ESP32-S31, as far as the session reaches it, as its wiring places it.
pub struct Model {
    pub(super) wiring: &'static Wiring,
    pub(super) x: [u32; 32],
    pub(super) pc: u32,
    pub(super) halted: bool,
    pub(super) ram: Vec<u8>,
    pub(super) io_mux: [u32; PADS],
    pub(super) out_sel: [u32; PADS],
    pub(super) out: u64,
    pub(super) enable: u64,
    /// While `recording`, every store to an IO MUX or GPIO matrix register, by the probe or by a
    /// routine, as (address, value), in order.
    pub(super) recording: bool,
    pub(super) pin_writes: Vec<(u32, u32)>,
    pub(super) flash: Flash,
    /// A chip with its flash in the package: the IO MUX keeps GPIO24 to GPIO30 as they are.
    pub(super) in_package: bool,
    /// A pin whose IO MUX register keeps the GPIO function once written with it.
    pub(super) io_mux_sticks: Option<u8>,
    /// A pad whose output bit, once set, a clear register does not clear.
    pub(super) out_sticks: Option<u8>,
    /// Whether a reset puts the IO MUX and the GPIO matrix back to their reset values.
    pub(super) reset_clears_pins: bool,
    /// Where a reset with halt leaves the hart.
    pub(super) reset_pc: u32,
    pub(super) resets: u32,
    pub(super) instructions: u64,
    pub(super) violations: Vec<String>,
    /// Each timer group's `TIMG_WDTCONFIG0_REG` as read, the configuration in effect (taken when a
    /// write sets `TIMG_WDT_CONF_UPDATE_EN`), and `TIMG_WDTWPROTECT_REG`.
    pub(super) timg: [(u32, u32, u32); 2],
    /// `RTC_WDT_CONFIG0_REG`, `RTC_WDT_WPROTECT_REG`, `RTC_WDT_SWD_CONFIG_REG` and
    /// `RTC_WDT_SWD_WPROTECT_REG`.
    pub(super) rtc_wdt: [u32; 4],
    /// Ticks since each watchdog was fed: the two main ones, the RTC one, the super one.
    pub(super) wdt_ticks: [u64; 4],
    /// A watchdog ran out while the chip was held.
    pub(super) watchdog_fired: bool,
    /// The address of each function a call ran, in order.
    pub(super) calls: Vec<u32>,
    /// The call in flight from `start_call` to `finish_call`: its trap, and the pc to put back.
    pub(super) in_flight: Option<(u32, u32)>,
    /// How many instructions a call in flight runs for each probe access.
    pub(super) steps_per_access: u32,
    /// Whether the target reaches memory while the hart runs.
    pub(super) memory_while_running: bool,
    /// How many calls were started to run while the host works, and how many probe accesses were
    /// made while one was in flight.
    pub(super) background_calls: u32,
    pub(super) accesses_in_flight: u64,
    /// Whether the next probe read made while a call is in flight fails.
    pub(super) fail_read_in_flight: bool,
    /// The PCR words that hold the timer groups' clock and reset bits, at [`PCR_WORDS`]' addresses.
    pub(super) pcr: [u32; 4],
    /// Every write to a watchdog register or to one of the PCR words, as (address, value), in order.
    pub(super) watchdog_writes: Vec<(u32, u32)>,
    /// The cache controller's sync registers: control, the caches, the span's address and its size.
    pub(super) sync: [u32; 4],
    /// Every invalidate a store to the control register started, as (caches, address, size), in order.
    pub(super) invalidates: Vec<(u32, u32, u32)>,
    /// Whether an invalidate never ends: its start bit stays set and done clear.
    pub(super) invalidate_never_ends: bool,
}

/// The PCR words that hold the timer groups' clock and reset bits (ESP32-C6 TRM, Registers 8.14,
/// 8.16, 8.17 and 8.19): `PCR_TIMERGROUP0_CONF_REG`, `PCR_TIMERGROUP0_WDT_CLK_CONF_REG`,
/// `PCR_TIMERGROUP1_CONF_REG` and `PCR_TIMERGROUP1_WDT_CLK_CONF_REG`.
pub(super) const PCR_WORDS: [u32; 4] = [0x6009_603C, 0x6009_6044, 0x6009_6048, 0x6009_6050];
/// Their reset values: each group's registers clocked and out of reset (bit 0 set, bit 1 clear), and
/// its watchdog clocked from the crystal (bit 22 set, bits 21:20 clear).
pub(super) const PCR_RESET: [u32; 4] = [1, 1 << 22, 1, 1 << 22];
/// What a timer group's register reads in the model while the group's registers are not clocked: a
/// word none of the tests gives a register.
pub(super) const UNCLOCKED_READ: u32 = 0x8400_8000;

/// Each pin's `IO_MUX_GPIOn_REG` after a reset (Register 7.20 and Table 7.12-1): the flash pins
/// with their input enabled and their pull-up on, GPIO27 with its input disabled.
pub(super) fn io_mux_reset(pin: u8) -> u32 {
    match pin {
        27 => 0x0800,
        24..=30 => 0x0B00,
        _ => 0x0A00,
    }
}

/// The model wired as an ESP32-C6, which most tests use.
pub(super) type C6 = Model;

impl Model {
    /// An ESP32-C6.
    pub(super) fn new() -> Self {
        Self::wired(&C6_WIRING)
    }

    /// An ESP32-S31.
    pub(super) fn s31() -> Self {
        Self::wired(&S31_WIRING)
    }

    pub(super) fn wired(wiring: &'static Wiring) -> Self {
        let memory = (0..0x2_0000u32).map(|index| (index.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        let mut chip = Self {
            wiring,
            x: [0; 32],
            pc: 0x4200_0000,
            halted: false,
            ram: vec![0; RAM_LEN as usize],
            io_mux: [0; PADS],
            out_sel: [0; PADS],
            out: 0,
            enable: 0,
            recording: false,
            pin_writes: Vec::new(),
            flash: Flash::new(ID, memory),
            in_package: false,
            io_mux_sticks: None,
            out_sticks: None,
            reset_clears_pins: true,
            reset_pc: wiring.reset_vector,
            resets: 0,
            instructions: 0,
            violations: Vec::new(),
            timg: [(0x001F_8000, 0x001F_8000, KEY); 2],
            rtc_wdt: [0x4007_EA00, 0, 0x12C4_0000, 0],
            wdt_ticks: [0; 4],
            watchdog_fired: false,
            calls: Vec::new(),
            in_flight: None,
            steps_per_access: FAST,
            memory_while_running: true,
            background_calls: 0,
            accesses_in_flight: 0,
            fail_read_in_flight: false,
            pcr: wiring.clock_reset,
            watchdog_writes: Vec::new(),
            sync: [SYNC_DONE, 0x3F, 0, 0],
            invalidates: Vec::new(),
            invalidate_never_ends: false,
        };
        chip.clear_pins();
        chip
    }

    /// The flash's pads: chip select, data out, write protect, hold, clock, data in.
    pub(super) fn pads(&self) -> [u8; 6] {
        self.wiring.flash
    }

    /// The bits of the GPIO matrix's group `index` that are pads of the chip.
    pub(super) fn group_mask(&self, index: usize) -> u64 {
        let pads = u32::from(self.wiring.pads);
        let first = 32 * index as u32;
        let count = pads.saturating_sub(first).min(32);
        ((1u64 << count) - 1) << first
    }

    /// A probe access. A call in flight runs on for `steps_per_access` instructions first, as the
    /// hart runs while the link works; on a target that reaches memory only with the hart halted,
    /// the access is a violation.
    pub(super) fn probe_access(&mut self) -> Result<(), ProbeError> {
        if let Some((trap, _)) = self.in_flight {
            self.accesses_in_flight += 1;
            if !self.memory_while_running {
                self.violations.push(String::from("memory reached while the hart runs, on a target that cannot"));
            }
            for _ in 0..self.steps_per_access {
                if self.pc == trap {
                    break;
                }
                self.step().map_err(|message| {
                    self.violations.push(message);
                    ProbeError::Device("the routine faulted")
                })?;
            }
        }
        self.tick();
        Ok(())
    }

    /// Records a register or run-control access made while a call is in flight.
    pub(super) fn check_idle(&mut self, what: &str) {
        if self.in_flight.is_some() {
            self.violations.push(format!("{what} while a call is in flight"));
        }
    }

    /// Sets the hart up to run the function at `address` until it returns to the frame's trap.
    pub(super) fn begin_call(&mut self, address: u32, args: &[u32], frame: &CallFrame) -> Result<(), ProbeError> {
        if !self.halted || self.in_flight.is_some() {
            return Err(ProbeError::Debugger("a call on a running hart"));
        }
        self.flash.time_passes();
        self.calls.push(address);
        self.in_flight = Some((frame.trap, self.pc));
        self.x = [0; 32];
        for (index, value) in args.iter().enumerate() {
            self.x[10 + index] = *value;
        }
        self.x[1] = frame.trap;
        self.x[2] = frame.sp;
        self.pc = address;
        self.halted = false;
        Ok(())
    }

    /// Runs the call in flight until it returns to its trap, halts the hart there, and gives `a0`.
    pub(super) fn end_call(&mut self) -> Result<u32, ProbeError> {
        let Some((trap, saved_pc)) = self.in_flight.take() else {
            return Err(ProbeError::Debugger("no call is in flight"));
        };
        let mut steps = 0;
        let outcome = loop {
            if self.pc == trap {
                break Ok(self.x[10]);
            }
            if steps == STEP_LIMIT {
                break Err(ProbeError::Timeout("the routine to return"));
            }
            if let Err(message) = self.step() {
                self.violations.push(message);
                break Err(ProbeError::Device("the routine faulted"));
            }
            steps += 1;
        };
        self.pc = saved_pc;
        self.halted = true;
        outcome
    }

    /// The watchdog registers, as the session reads them.
    pub(super) fn watchdog_registers(&self) -> ([(u32, u32); 2], [u32; 4]) {
        (self.timg.map(|(config, _, lock)| (config, lock)), self.rtc_wdt)
    }

    /// Whether bit `which` of timer group `index`'s clock and reset bits is set: 0 its registers'
    /// clock, 1 its reset, 2 its watchdog's clock.
    pub(super) fn group_bit(&self, index: usize, which: usize) -> bool {
        let (word, bit) = self.wiring.group_bits[index][which];
        self.pcr[word] >> bit & 1 != 0
    }

    /// Whether timer group `index`'s registers are clocked: the C6's `PCR_TGn_CLK_EN`.
    pub(super) fn group_clocked(&self, index: usize) -> bool {
        self.group_bit(index, 0)
    }

    /// Which watchdogs count: a main one enabled or protecting the flash boot while its clock is on
    /// and its group out of reset, the RTC one enabled or protecting the flash boot, the super one
    /// unless it is disabled or feeds itself.
    pub(super) fn running(&self) -> [bool; 4] {
        let main = |index: usize| {
            self.timg[index].1 & ((1 << 31) | (1 << 14)) != 0 && self.group_bit(index, 2) && !self.group_bit(index, 1)
        };
        [
            main(0),
            main(1),
            self.rtc_wdt[0] & ((1 << 31) | (1 << 12)) != 0,
            self.rtc_wdt[2] & ((1 << 30) | (1 << 18)) == 0,
        ]
    }

    /// One instruction or probe access passes.
    pub(super) fn tick(&mut self) {
        self.flash.tick();
        for (index, running) in self.running().into_iter().enumerate() {
            if running {
                self.wdt_ticks[index] += 1;
                if self.wdt_ticks[index] > WATCHDOG_TICKS {
                    self.watchdog_fired = true;
                }
            }
        }
    }

    /// A store to a watchdog register or to one of the PCR words, if `address` is one; it is logged in
    /// `watchdog_writes`.
    pub(super) fn watchdog_store(&mut self, address: u32, value: u32) -> bool {
        let taken = self.watchdog_register_store(address, value);
        if taken {
            self.watchdog_writes.push((address, value));
        }
        taken
    }

    pub(super) fn watchdog_register_store(&mut self, address: u32, value: u32) -> bool {
        if let Some(index) = self.wiring.clock_words.iter().position(|word| *word == address) {
            self.pcr[index] = value;
            return true;
        }
        for (index, base) in self.wiring.timg.into_iter().enumerate() {
            let unlocked = self.timg[index].2 == KEY;
            if !self.group_clocked(index) && matches!(address.wrapping_sub(base), 0x48 | 0x60 | 0x64) {
                return true;
            }
            match address.wrapping_sub(base) {
                0x48 => {
                    if unlocked {
                        self.timg[index].0 = value & !(1 << 22);
                        if value & (1 << 22) != 0 {
                            self.timg[index].1 = value & !(1 << 22);
                        }
                    }
                }
                0x60 => {
                    if unlocked {
                        self.wdt_ticks[index] = 0;
                    }
                }
                0x64 => self.timg[index].2 = value,
                _ => continue,
            }
            return true;
        }
        let rtc_unlocked = self.rtc_wdt[1] == KEY;
        let swd_unlocked = self.rtc_wdt[3] == KEY;
        match address.wrapping_sub(self.wiring.rtc_wdt) {
            0x00 if rtc_unlocked => self.rtc_wdt[0] = value,
            0x14 if rtc_unlocked && value & (1 << 31) != 0 => self.wdt_ticks[2] = 0,
            0x18 => self.rtc_wdt[1] = value,
            0x1C if swd_unlocked => self.rtc_wdt[2] = value & !((1 << 31) | (1 << 19) | 1),
            0x20 => self.rtc_wdt[3] = value,
            0x00 | 0x14 | 0x1C => {}
            _ => return false,
        }
        true
    }

    /// A load from a watchdog register or from one of the PCR words, if `address` is one.
    pub(super) fn watchdog_load(&self, address: u32) -> Option<u32> {
        if let Some(index) = self.wiring.clock_words.iter().position(|word| *word == address) {
            return Some(self.pcr[index]);
        }
        for (index, base) in self.wiring.timg.into_iter().enumerate() {
            match address.wrapping_sub(base) {
                0x48 | 0x64 if !self.group_clocked(index) => return Some(UNCLOCKED_READ),
                0x48 => return Some(self.timg[index].0),
                0x64 => return Some(self.timg[index].2),
                _ => {}
            }
        }
        match address.wrapping_sub(self.wiring.rtc_wdt) {
            0x00 => Some(self.rtc_wdt[0]),
            0x18 => Some(self.rtc_wdt[1]),
            0x1C => Some(self.rtc_wdt[2]),
            0x20 => Some(self.rtc_wdt[3]),
            _ => None,
        }
    }

    pub(super) fn clear_pins(&mut self) {
        self.io_mux = [0; PADS];
        for pin in 0..self.wiring.pads {
            self.io_mux[usize::from(pin)] = (self.wiring.io_mux_reset)(pin);
        }
        self.out_sel = [0; PADS];
        for register in &mut self.out_sel[..usize::from(self.wiring.pads)] {
            *register = self.wiring.out_sel_reset;
        }
        self.out = 0;
        self.enable = 0;
    }

    /// Every pad's IO MUX and output selection registers, then the output and output enable bits of
    /// all its pads, one bit a pad.
    pub fn pin_registers(&self) -> ([u32; PADS], [u32; PADS], u64, u64) {
        (self.io_mux, self.out_sel, self.out, self.enable)
    }

    /// What drives a pad, if anything: the GPIO matrix, or, in function 0, the idle flash
    /// controller, which holds chip select, data in, write protect and hold high and the clock low.
    pub(super) fn driven(&self, pin: u8) -> Option<bool> {
        let n = usize::from(pin);
        let [cs, _, wp, hd, clk, d] = self.pads();
        match (self.io_mux[n] >> 12) & 0x7 {
            1 if self.out_sel[n] & self.wiring.out_sel_field == self.wiring.simple_output && self.enable >> pin & 1 == 1 => {
                Some(self.out >> pin & 1 == 1)
            }
            0 if [cs, wp, hd, d].contains(&pin) => Some(true),
            0 if pin == clk => Some(false),
            _ => None,
        }
    }

    /// A pad's level: what drives it, else its pull resistor. A pad nothing drives or pulls reads
    /// high, and is recorded when `used`: the flash takes it as an input, or the chip reads it.
    pub(super) fn level(&mut self, pin: u8, used: bool) -> bool {
        let chip = self.driven(pin);
        let flash = if pin == self.pads()[1] { self.flash.q } else { None };
        if let (Some(_), Some(_)) = (chip, flash) {
            self.violations.push(format!("the chip and the flash both drive GPIO{pin}"));
        }
        if let Some(level) = chip.or(flash) {
            return level;
        }
        let register = self.io_mux[usize::from(pin)];
        if register & (1 << 8) != 0 {
            return true;
        }
        if register & (1 << 7) != 0 {
            return false;
        }
        if used {
            self.violations.push(format!("GPIO{pin} floats"));
        }
        true
    }

    /// The flash sees the pads as they are now.
    pub(super) fn settle(&mut self) {
        let [cs_pad, q_pad, wp_pad, hd_pad, clk_pad, d_pad] = self.pads();
        let cs = self.level(cs_pad, true);
        let clk = self.level(clk_pad, true);
        let d = self.level(d_pad, true);
        let wp = self.level(wp_pad, true);
        let hold = self.level(hd_pad, true);
        if !wp && !cs {
            self.violations.push(String::from("write protect low while selected"));
        }
        let mut violations = Vec::new();
        self.flash.pins(cs, clk, d, hold, &mut violations);
        self.violations.append(&mut violations);
        self.level(q_pad, false);
    }

    /// The input register of group `index`, for the flash pins: the others are not modelled and
    /// read 0.
    pub(super) fn gpio_in(&mut self, index: usize) -> u32 {
        let mut bits = 0;
        for pin in self.pads() {
            if usize::from(pin / 32) == index && self.io_mux[usize::from(pin)] & (1 << 9) != 0 && self.level(pin, true) {
                bits |= 1 << (pin % 32);
            }
        }
        bits
    }

    /// The pad an IO MUX or output selection register at `address` belongs to, if it is one.
    pub(super) fn pad_register(&self, address: u32, first: u32) -> Option<usize> {
        let offset = address.checked_sub(first)?;
        (offset.is_multiple_of(4) && offset / 4 < u32::from(self.wiring.pads)).then_some((offset / 4) as usize)
    }

    /// Which register of which group of the GPIO matrix `address` is: 0 to 2 the output register and
    /// its set and clear registers, 3 to 5 the output enable's, 6 the input register.
    pub(super) fn group_register(&self, address: u32) -> Option<(usize, u32)> {
        self.wiring.groups.iter().enumerate().find_map(|(index, [out, enable, input])| {
            let which = match address {
                a if a == *out => 0,
                a if a == out + 4 => 1,
                a if a == out + 8 => 2,
                a if a == *enable => 3,
                a if a == enable + 4 => 4,
                a if a == enable + 8 => 5,
                a if a == *input => 6,
                _ => return None,
            };
            Some((index, which))
        })
    }

    /// Records a store to a pad's register that a session has no reason to make: to a pad that is
    /// not the flash's, through the IO MUX, the output selection, or a set or clear register; or any
    /// store to a whole output or output enable register, which would rewrite every pad's bit.
    pub(super) fn check_pin_store(&mut self, address: u32, register: &str, pad: Option<usize>, bits: Option<u64>) {
        let flash: u64 = self.pads().iter().fold(0, |mask, pin| mask | (1 << pin));
        if let Some(pad) = pad.filter(|pad| flash >> pad & 1 == 0) {
            self.violations.push(format!("a store to GPIO{pad}'s {register} register at {address:#010x}, a pad that is not the flash's"));
        }
        if let Some(bits) = bits.filter(|bits| bits & !flash != 0) {
            self.violations.push(format!("a store to {address:#010x} that changes pads other than the flash's: {bits:#018x}"));
        }
    }

    pub(super) fn load(&mut self, address: u32, size: u32) -> Result<u32, String> {
        if !address.is_multiple_of(size) {
            return Err(format!("a misaligned load at {address:#010x}"));
        }
        if let Some(offset) = address.checked_sub(self.wiring.ram_base).filter(|offset| offset + size <= RAM_LEN) {
            let offset = offset as usize;
            return Ok((0..size as usize).map(|byte| u32::from(self.ram[offset + byte]) << (8 * byte)).sum());
        }
        if size != 4 {
            return Err(format!("a {size}-byte load from the peripheral at {address:#010x}"));
        }
        if let Some(value) = self.watchdog_load(address) {
            return Ok(value);
        }
        if let Some(index) = self.sync_register(address) {
            return Ok(self.sync[index]);
        }
        if let Some(pad) = self.pad_register(address, self.wiring.io_mux_gpio0) {
            return Ok(self.io_mux[pad]);
        }
        if let Some(pad) = self.pad_register(address, self.wiring.out_sel_gpio0) {
            return Ok(self.out_sel[pad]);
        }
        match self.group_register(address) {
            Some((index, 0)) => Ok((self.out >> (32 * index)) as u32),
            Some((index, 3)) => Ok((self.enable >> (32 * index)) as u32),
            Some((index, 6)) => Ok(self.gpio_in(index)),
            _ => Err(format!("a load from {address:#010x}, which the model does not have")),
        }
    }

    pub(super) fn store(&mut self, address: u32, size: u32, value: u32) -> Result<(), String> {
        if !address.is_multiple_of(size) {
            return Err(format!("a misaligned store at {address:#010x}"));
        }
        if let Some(offset) = address.checked_sub(self.wiring.ram_base).filter(|offset| offset + size <= RAM_LEN) {
            for byte in 0..size as usize {
                self.ram[offset as usize + byte] = (value >> (8 * byte)) as u8;
            }
            return Ok(());
        }
        if size != 4 {
            return Err(format!("a {size}-byte store to the peripheral at {address:#010x}"));
        }
        if self.watchdog_store(address, value) {
            return Ok(());
        }
        if let Some(index) = self.sync_register(address) {
            self.sync_store(index, value);
            return Ok(());
        }
        if let Some(pad) = self.pad_register(address, self.wiring.io_mux_gpio0) {
            self.record(address, value);
            self.check_pin_store(address, "IO MUX", Some(pad), None);
            let pin = pad as u8;
            let stuck = self.io_mux_sticks == Some(pin) && (self.io_mux[pad] >> 12) & 0x7 == 1;
            let (first, last) = self.wiring.package_pads;
            let fixed = self.in_package && (first..=last).contains(&pin);
            if !stuck && !fixed {
                self.io_mux[pad] = value;
            }
        } else if let Some(pad) = self.pad_register(address, self.wiring.out_sel_gpio0) {
            self.record(address, value);
            self.check_pin_store(address, "output selection", Some(pad), None);
            self.out_sel[pad] = value & 0xFFF;
        } else if let Some((index, which)) = self.group_register(address) {
            self.record(address, value);
            let mask = self.group_mask(index);
            let bits = (u64::from(value) << (32 * index)) & mask;
            if which == 0 || which == 3 {
                self.violations.push(format!("a store to the whole register at {address:#010x}, which rewrites every pad's bit"));
            }
            self.check_pin_store(address, "GPIO matrix", None, Some(bits));
            match which {
                0 => self.out = (self.out & !mask) | bits,
                1 => self.out |= bits,
                2 => {
                    let stuck = self.out_sticks.map_or(0, |pad| self.out & (1 << pad));
                    self.out = (self.out & !bits) | stuck;
                }
                3 => self.enable = (self.enable & !mask) | bits,
                4 => self.enable |= bits,
                5 => self.enable &= !bits,
                _ => return Err(format!("a store to the input register at {address:#010x}")),
            }
        } else {
            return Err(format!("a store to {address:#010x}, which the model does not have"));
        }
        self.settle();
        Ok(())
    }

    /// Which of the cache controller's sync registers `address` is, if the wiring has them.
    pub(super) fn sync_register(&self, address: u32) -> Option<usize> {
        self.wiring.sync.and_then(|registers| registers.iter().position(|&register| register == address))
    }

    /// A store to sync register `index`: setting the start bit in the control register starts an
    /// invalidate over the span the other three name, which ends at once unless the model says it
    /// never does.
    pub(super) fn sync_store(&mut self, index: usize, value: u32) {
        if index != 0 {
            self.sync[index] = value;
        } else if value & SYNC_START != 0 {
            self.invalidates.push((self.sync[1], self.sync[2], self.sync[3]));
            self.sync[0] = if self.invalidate_never_ends { SYNC_START } else { SYNC_DONE };
        }
    }

    /// An ESP32-C6 whose flash pins are as a firmware set them, some far from their reset values: no
    /// pull-up on chip select, the data output's input disabled, a peripheral on write protect, and pins
    /// of other use beside them.
    pub fn c6_running_firmware() -> Self {
        let mut chip = Self::new();
        chip.reset_clears_pins = false;
        chip.io_mux[24] = 0x0A00;
        chip.io_mux[25] = 0x0800;
        chip.io_mux[29] = 0x0B00 | (1 << 15);
        chip.out_sel[26] = 0x0045;
        chip.out = (1 << 30) | (1 << 5);
        chip.enable = (1 << 28) | (1 << 5);
        chip
    }

    /// The same chip with its flash in the package: the IO MUX keeps the flash's pads as they are,
    /// so they never take the GPIO function.
    #[must_use]
    pub fn with_flash_in_package(mut self) -> Self {
        self.in_package = true;
        self
    }

    /// The same chip with a flash whose sector erase lasts `lasts` by the clock, however many status
    /// reads it is asked for.
    #[must_use]
    pub fn with_erase_lasting(mut self, lasts: Duration) -> Self {
        self.flash.takes = Some((SECTOR_ERASE, lasts));
        self
    }

    /// The same chip with a cache controller whose invalidate never ends.
    #[must_use]
    pub fn with_invalidate_never_ending(mut self) -> Self {
        self.invalidate_never_ends = true;
        self
    }

    /// The flash's bytes, from offset 0.
    pub fn flash(&self) -> &[u8] {
        &self.flash.memory
    }

    /// Every invalidate the cache controller was asked for, in order: the caches it named, the
    /// span's address and its size.
    pub fn invalidates(&self) -> &[(u32, u32, u32)] {
        &self.invalidates
    }

    /// What the model saw that a real chip would not take: a store to a register it lacks, a pin
    /// driven against the flash, and the like. Empty after a sound run.
    pub fn violations(&self) -> &[String] {
        &self.violations
    }

    /// Keeps a store to a pin register while the model is recording.
    pub(super) fn record(&mut self, address: u32, value: u32) {
        if self.recording {
            self.pin_writes.push((address, value));
        }
    }

    /// Executes one RV32I instruction from RAM.
    pub(super) fn step(&mut self) -> Result<(), String> {
        let pc = self.pc;
        let instruction = self.load(pc, 4)?;
        self.instructions += 1;
        self.tick();
        let opcode = instruction & 0x7f;
        let rd = ((instruction >> 7) & 0x1f) as usize;
        let funct3 = (instruction >> 12) & 0x7;
        let funct7 = instruction >> 25;
        let rs1 = self.x[((instruction >> 15) & 0x1f) as usize];
        let rs2 = self.x[((instruction >> 20) & 0x1f) as usize];
        let signed = instruction as i32;
        let imm_i = (signed >> 20) as u32;
        let imm_s = (((signed >> 25) << 5) as u32) | ((instruction >> 7) & 0x1f);
        let imm_b = (((signed >> 31) as u32) << 12)
            | (((instruction >> 7) & 0x1) << 11)
            | (((instruction >> 25) & 0x3f) << 5)
            | (((instruction >> 8) & 0xf) << 1);
        let imm_j = (((signed >> 31) as u32) << 20)
            | (instruction & 0x000f_f000)
            | (((instruction >> 20) & 0x1) << 11)
            | (((instruction >> 21) & 0x3ff) << 1);
        let illegal = || format!("an instruction the model does not run, {instruction:#010x} at {pc:#010x}");
        let mut next = pc.wrapping_add(4);
        let result = match opcode {
            0x37 => Some(instruction & 0xffff_f000),
            0x17 => Some(pc.wrapping_add(instruction & 0xffff_f000)),
            0x6f => {
                next = pc.wrapping_add(imm_j);
                Some(pc.wrapping_add(4))
            }
            0x67 if funct3 == 0 => {
                next = rs1.wrapping_add(imm_i) & !1;
                Some(pc.wrapping_add(4))
            }
            0x63 => {
                let taken = match funct3 {
                    0 => rs1 == rs2,
                    1 => rs1 != rs2,
                    4 => (rs1 as i32) < (rs2 as i32),
                    5 => (rs1 as i32) >= (rs2 as i32),
                    6 => rs1 < rs2,
                    7 => rs1 >= rs2,
                    _ => return Err(illegal()),
                };
                if taken {
                    next = pc.wrapping_add(imm_b);
                }
                None
            }
            0x03 => {
                let address = rs1.wrapping_add(imm_i);
                Some(match funct3 {
                    0 => self.load(address, 1)? as u8 as i8 as i32 as u32,
                    1 => self.load(address, 2)? as u16 as i16 as i32 as u32,
                    2 => self.load(address, 4)?,
                    4 => self.load(address, 1)?,
                    5 => self.load(address, 2)?,
                    _ => return Err(illegal()),
                })
            }
            0x23 => {
                let size = match funct3 {
                    0 => 1,
                    1 => 2,
                    2 => 4,
                    _ => return Err(illegal()),
                };
                let value = if size == 4 { rs2 } else { rs2 & ((1 << (8 * size)) - 1) };
                self.store(rs1.wrapping_add(imm_s), size, value)?;
                None
            }
            0x13 => {
                let shamt = (instruction >> 20) & 0x1f;
                Some(match (funct3, funct7) {
                    (0, _) => rs1.wrapping_add(imm_i),
                    (2, _) => u32::from((rs1 as i32) < (imm_i as i32)),
                    (3, _) => u32::from(rs1 < imm_i),
                    (4, _) => rs1 ^ imm_i,
                    (6, _) => rs1 | imm_i,
                    (7, _) => rs1 & imm_i,
                    (1, 0) => rs1 << shamt,
                    (5, 0) => rs1 >> shamt,
                    (5, 0x20) => ((rs1 as i32) >> shamt) as u32,
                    _ => return Err(illegal()),
                })
            }
            0x33 => {
                let shamt = rs2 & 0x1f;
                Some(match (funct3, funct7) {
                    (0, 0) => rs1.wrapping_add(rs2),
                    (0, 0x20) => rs1.wrapping_sub(rs2),
                    (1, 0) => rs1 << shamt,
                    (2, 0) => u32::from((rs1 as i32) < (rs2 as i32)),
                    (3, 0) => u32::from(rs1 < rs2),
                    (4, 0) => rs1 ^ rs2,
                    (5, 0) => rs1 >> shamt,
                    (5, 0x20) => ((rs1 as i32) >> shamt) as u32,
                    (6, 0) => rs1 | rs2,
                    (7, 0) => rs1 & rs2,
                    _ => return Err(illegal()),
                })
            }
            0x0f => None,
            _ => return Err(illegal()),
        };
        if let (Some(value), true) = (result, rd != 0) {
            self.x[rd] = value;
        }
        self.pc = next;
        Ok(())
    }
}

impl TargetAccess for C6 {
    fn connect(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_idcode(&mut self) -> Result<u32, ProbeError> {
        Ok(0x0000_DC25)
    }
    fn init_mem(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn read_word(&mut self, address: u32) -> Result<u32, ProbeError> {
        self.probe_access()?;
        if self.in_flight.is_some() && self.fail_read_in_flight {
            self.fail_read_in_flight = false;
            return Err(ProbeError::Transport(String::from("a read made while a call is in flight failed")));
        }
        self.load(address, 4).map_err(|message| {
            self.violations.push(message);
            ProbeError::Device("a read the model does not take")
        })
    }
    fn write_word(&mut self, address: u32, value: u32) -> Result<(), ProbeError> {
        self.probe_access()?;
        self.store(address, 4, value).map_err(|message| {
            self.violations.push(message);
            ProbeError::Device("a write the model does not take")
        })
    }
    fn read_words_into(&mut self, address: u32, out: &mut [u32]) -> Result<(), ProbeError> {
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = self.read_word(address + 4 * index as u32)?;
        }
        Ok(())
    }
    fn write_words(&mut self, address: u32, words: &[u32]) -> Result<(), ProbeError> {
        for (index, word) in words.iter().enumerate() {
            self.write_word(address + 4 * index as u32, *word)?;
        }
        Ok(())
    }
    fn read_byte(&mut self, _: u32) -> Result<u8, ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    fn write_byte(&mut self, _: u32, _: u8) -> Result<(), ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    fn read_halfword(&mut self, _: u32) -> Result<u16, ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    fn write_halfword(&mut self, _: u32, _: u16) -> Result<(), ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    fn halt(&mut self) -> Result<(), ProbeError> {
        self.check_idle("a halt");
        self.halted = true;
        Ok(())
    }
    fn resume(&mut self) -> Result<(), ProbeError> {
        self.check_idle("a resume");
        self.halted = false;
        Ok(())
    }
    fn step(&mut self) -> Result<(), ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    fn is_halted(&mut self) -> Result<bool, ProbeError> {
        Ok(self.halted || self.in_flight.is_some_and(|(trap, _)| self.pc == trap))
    }
    fn wait_halted(&mut self) -> Result<(), ProbeError> {
        Ok(())
    }
    fn reset_and_run(&mut self) -> Result<(), ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    fn reset_and_halt(&mut self) -> Result<(), ProbeError> {
        self.check_idle("a reset");
        self.resets += 1;
        if self.reset_clears_pins {
            self.clear_pins();
            self.settle();
        }
        self.halted = true;
        self.pc = self.reset_pc;
        Ok(())
    }
    fn set_reset(&mut self, _: bool) -> Result<u8, ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    fn read_core_reg(&mut self, selector: u8) -> Result<u32, ProbeError> {
        self.check_idle("a register read");
        match selector {
            0..32 => Ok(self.x[usize::from(selector)]),
            32 => Ok(self.pc),
            _ => Err(ProbeError::Debugger("not modelled")),
        }
    }
    fn write_core_reg(&mut self, _: u8, _: u32) -> Result<(), ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    fn arm_reset_catch(&mut self) -> Result<(), ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    fn disarm_reset_catch(&mut self) -> Result<(), ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    fn set_breakpoint(&mut self, _: u32) -> Result<(), ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    fn clear_breakpoint(&mut self) -> Result<(), ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    fn set_breakpoints(&mut self, _: &[u32]) -> Result<(), ProbeError> {
        Err(ProbeError::Debugger("not modelled"))
    }
    /// Runs the function at `address` until it returns to the frame's trap.
    fn call_target(&mut self, address: u32, args: &[u32], frame: &CallFrame) -> Result<u32, ProbeError> {
        self.begin_call(address, args, frame)?;
        self.end_call()
    }
}

impl BackgroundCall for C6 {
    fn memory_while_running(&mut self) -> Result<bool, ProbeError> {
        Ok(self.memory_while_running)
    }
    fn start_call(&mut self, address: u32, args: &[u32], frame: &CallFrame) -> Result<(), ProbeError> {
        self.begin_call(address, args, frame)?;
        self.background_calls += 1;
        Ok(())
    }
    fn finish_call(&mut self) -> Result<u32, ProbeError> {
        self.end_call()
    }
}
