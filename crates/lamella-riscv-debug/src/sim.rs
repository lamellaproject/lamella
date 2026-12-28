//! A model of a Debug Module of spec 0.13 and its one hart, at the register level, for tests that
//! drive [`Dm`](crate::Dm), [`RiscvTarget`](crate::RiscvTarget) or a debugger built on them with no
//! hardware (sections 3.2, 3.5, 3.7, 3.8, 3.14 and chapter 5).
//!
//! The hart runs its program buffer and a few instructions of the debugger's programs. It does not run
//! a program of its own: a resume runs it to the first armed breakpoint when
//! [`Model::runs_to_breakpoints`] is set, into a [`Model::callee`], or along a [`Model::path`] of
//! addresses. A [`Watchdog`] can reset the modelled chip while its hart is held.

use crate::{DCSR, DPC, DebugTransport, DmError, Dmi, cmderr, reg};

/// Where the modelled RAM starts.
pub const RAM_BASE: u32 = 0x4080_0000;
/// How many bytes of RAM the model has unless [`Config::ram_len`] says otherwise.
pub const RAM_LEN: usize = 0x400;
/// Where a reset leaves the hart.
pub const RESET_PC: u32 = 0x4000_0000;
/// `ebreak`.
pub const EBREAK: u32 = 0x0010_0073;
/// `mstatus`.
pub const MSTATUS: u16 = 0x300;
/// `misa`.
pub const MISA: u16 = 0x301;
/// `fflags`.
pub const FFLAGS: u16 = 0x001;
/// `frm`.
pub const FRM: u16 = 0x002;
/// `fcsr`.
pub const FCSR: u16 = 0x003;
/// `misa`'s F bit (the RISC-V Privileged Architecture, section 3.1.1).
pub const MISA_F: u32 = 1 << 5;
/// `mstatus.FS`, bits 14:13 (section 3.1.6.6): 0 is Off.
pub const MSTATUS_FS: u32 = 3 << 13;
/// `tselect`.
pub const TSELECT: u16 = 0x7a0;
/// `tdata1`.
pub const TDATA1: u16 = 0x7a1;
/// `tdata2`.
pub const TDATA2: u16 = 0x7a2;
/// `tinfo`.
pub const TINFO: u16 = 0x7a4;
/// `mcycle`.
pub const MCYCLE: u16 = 0xb00;
/// `mhartid`.
pub const MHARTID: u16 = 0xf14;
/// `dcsr` as a reset leaves it: `xdebugver` 4 and M-mode, every other field 0 (section 4.9.1).
const DCSR_RESET: u32 = (4 << 28) | 3;
/// Where an ESP32-C6's Debug Module maps its own code and data for the hart: what `a0` reads after a
/// command that ended in an exception, on a module that loses it ([`Config::loses_registers_on_exception`]).
pub const MODULE_BASE: u32 = 0x2000_0000;

/// A watchdog the modelled chip keeps counting while its hart is halted, as an ESP32-C6's do: once the
/// hart has been halted for more than `limit` DMI accesses with it running, the chip resets, and the
/// hart comes out running while the module still reports it halted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watchdog {
    /// The word whose bit 0 runs the watchdog: it reads 1 from the start, a write of 0 stops the
    /// watchdog and a write of 1 starts it again, and either write feeds it.
    pub address: u32,
    /// How many DMI accesses the hart may stay halted with the watchdog running.
    pub limit: u32,
}

/// A block of registers whose bus clock one bit of a control word gates, as a chip's clock and reset
/// controller gates a peripheral's: while the bit reads 0, every word of the block reads the last word
/// the block returned while its clock was on ([`ClockGate::reads`] before it has returned one), and a
/// write to it is taken and dropped. The control word and the block are RAM: the block's words hold
/// its registers, which read as they stand while the bit reads 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockGate {
    /// The control word's address.
    pub control: u32,
    /// The bit of the control word that clocks the block.
    pub bit: u32,
    /// The block's first address.
    pub block: u32,
    /// The block's length in bytes.
    pub len: u32,
    /// What a word of the block reads while its clock is off, before the block has returned a word
    /// with its clock on.
    pub reads: u32,
}

/// The triggers the modelled hart has.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Triggers {
    /// None: `tselect` raises an exception.
    Absent,
    /// This many `mcontrol` triggers and no `tinfo`; a `tselect` past the last is clipped to it.
    MatchOnly(u32),
    /// This many triggers taking `mcontrol` and `mcontrol6`, with `tinfo`; `tselect` keeps three
    /// bits, and past the last trigger `tdata1` reads type 0.
    Both(u32),
}

/// What the modelled Debug Module and hart offer.
#[derive(Clone)]
pub struct Config {
    /// How many words the program buffer has.
    pub progbuf_words: u8,
    /// Whether the module supplies an implicit `ebreak` after the program buffer.
    pub impebreak: bool,
    /// How many `data` registers the module has.
    pub data_count: u8,
    /// Whether the Access Register command reaches the CSRs.
    pub abstract_csr: bool,
    /// Whether the module has the Access Memory command.
    pub abstract_memory: bool,
    /// Whether the Access Memory command can increment its address.
    pub aam_postincrement: bool,
    /// Whether `abstractauto` can repeat a command.
    pub autoexec: bool,
    /// How many DMI accesses each command keeps the module busy for.
    pub latency: u32,
    /// The system bus, if any: whether it takes bytes; it always takes words.
    pub bus: Option<bool>,
    /// Whether the module implements halt-on-reset.
    pub reset_halt: bool,
    /// Whether the module implements `hartreset`.
    pub hart_reset: bool,
    /// How many `dmstatus` reads the hart stays unavailable for after a reset.
    pub reset_unavailable: u32,
    /// How many `dmstatus` reads after the reset bit clears the reset itself waits.
    pub reset_delay: u32,
    /// Whether a halted hart stays halted across a reset, as spec 0.13 has it.
    pub keep_halt: bool,
    /// Whether a hart halted before a reset with no halt request comes out running while the module
    /// still reports it halted, ignoring resume requests until a halt request brings it back.
    pub stale_halt: bool,
    /// Whether a command that ends in an exception loses registers of the hart's: `a0` then reads
    /// [`MODULE_BASE`], and after a register write that raised it, `s0` reads the value written.
    pub loses_registers_on_exception: bool,
    /// The triggers the hart has.
    pub triggers: Triggers,
    /// The hart's `misa`: an RV32IMAC hart's unless set. With [`MISA_F`] the hart has floating-point
    /// registers and `fcsr`, which a command reaches only while `mstatus.FS` is not Off; without, an
    /// access to one raises an exception.
    pub misa: u32,
    /// How many bytes of RAM the model has from [`RAM_BASE`].
    pub ram_len: usize,
    /// The chip's watchdog, if it has one.
    pub watchdog: Option<Watchdog>,
    /// The blocks whose bus clock a bit of a control word gates.
    pub gates: Vec<ClockGate>,
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

impl Config {
    /// A module with four words of program buffer, two `data` registers and abstract access to the
    /// CSRs, halt-on-reset, no system bus, no triggers, no watchdog and no clock gate.
    pub fn new() -> Self {
        Self {
            progbuf_words: 4,
            impebreak: false,
            data_count: 2,
            abstract_csr: true,
            abstract_memory: false,
            aam_postincrement: true,
            autoexec: true,
            latency: 0,
            bus: None,
            reset_halt: true,
            hart_reset: false,
            reset_unavailable: 0,
            reset_delay: 0,
            keep_halt: false,
            stale_halt: false,
            loses_registers_on_exception: false,
            triggers: Triggers::Absent,
            misa: 0x4090_3105,
            ram_len: RAM_LEN,
            watchdog: None,
            gates: Vec::new(),
        }
    }
}

/// A function the modelled hart can run: its result from the argument registers.
pub type Callee = fn(&[u32]) -> u32;

/// A Debug Module of spec 0.13 and its one hart, modelled at the register level.
pub struct Model {
    /// What the module and hart offer.
    pub config: Config,
    /// `dmcontrol`'s kept bits: `dmactive`, `ndmreset`, `hartsel` and `hartreset`.
    pub dmcontrol: u32,
    /// `abstractcs.cmderr`.
    pub cmderr: u8,
    /// How many more DMI accesses the command running keeps the module busy for.
    pub busy: u32,
    /// The last command written.
    pub command: u32,
    /// `abstractauto`.
    pub abstractauto: u32,
    /// The `data` registers.
    pub data: [u32; 2],
    /// The program buffer.
    pub progbuf: [u32; 16],
    /// Whether the hart is halted.
    pub halted: bool,
    /// The module reports the hart halted while it runs (see `Config::stale_halt`).
    pub stale: bool,
    /// Whether the hart acknowledged the last resume request.
    pub resumeack: bool,
    /// Whether the hart has been reset since its last `ackhavereset`.
    pub havereset: bool,
    /// How many more `dmstatus` reads the hart stays unavailable for.
    pub unavailable: u32,
    /// A reset requested but not yet begun: how many more `dmstatus` reads it waits.
    pub pending_reset: Option<u32>,
    /// Whether `haltreq` is set.
    pub haltreq: bool,
    /// Whether the hart's halt-on-reset request is set.
    pub resethaltreq: bool,
    /// The general registers.
    pub gprs: [u32; 32],
    /// The floating-point registers, on a hart with F.
    pub fprs: [u32; 32],
    /// `fcsr`: the rounding mode in bits 7:5 and the accrued exceptions in bits 4:0.
    pub fcsr: u32,
    /// `dcsr`.
    pub dcsr: u32,
    /// `dpc`.
    pub dpc: u32,
    /// `mstatus`.
    pub mstatus: u32,
    /// `mcycle`.
    pub mcycle: u32,
    /// `tselect`.
    pub tselect: u32,
    /// Each trigger's `tdata1`.
    pub tdata1: Vec<u32>,
    /// Each trigger's `tdata2`.
    pub tdata2: Vec<u32>,
    /// The RAM, from [`RAM_BASE`].
    pub ram: Vec<u8>,
    /// `sbcs`'s settings and errors.
    pub sbcs: u32,
    /// `sbaddress0`.
    pub sbaddress: u32,
    /// `sbdata0`.
    pub sbdata: u32,
    /// Accesses the specification forbids, as they were made.
    pub violations: Vec<String>,
    /// How many times the program buffer ran.
    pub programs: u32,
    /// How many commands ended in an exception.
    pub exceptions: u32,
    /// How many Access Memory commands were issued.
    pub memory_commands: u32,
    /// Every value written to `tdata1`.
    pub tdata1_writes: Vec<u32>,
    /// The address of each breakpoint that halted the hart, in order.
    pub breakpoints: Vec<u32>,
    /// The privilege level a step leaves the hart in, as stepping over `mret` would.
    pub step_prv: Option<u32>,
    /// Whether a resume runs the hart to the first armed breakpoint, wherever it is.
    pub runs_to_breakpoints: bool,
    /// A function the hart can run, at its address: resumed there, the hart sets `a0` to its
    /// result from `a0` to `a7` and returns to `ra`, where an `ebreak` halts it while
    /// `dcsr.ebreakm` is set.
    pub callee: Option<(u32, Callee)>,
    /// What the callee saw: `mstatus`, the privilege level and `sp`.
    pub call_saw: Option<(u32, u32, u32)>,
    /// How many `dmstatus` reads the callee runs for before it returns, the hart running
    /// meanwhile; 0 returns at once.
    pub callee_reads: u32,
    /// The callee while it runs, and how many more `dmstatus` reads it runs for.
    pub running_callee: Option<(Callee, u32)>,
    /// How many system bus accesses were made while the callee ran.
    pub bus_while_running: u32,
    /// The addresses a free run passes, in order, from the hart's first resume: a run halts the hart
    /// at the first of them that has an armed execute breakpoint (cause 2), or that holds an `ebreak`
    /// while `dcsr.ebreakm` is set (cause 1), and passes the others. A run that passes them all goes
    /// on until a halt request.
    pub path: Vec<u32>,
    /// The first address of [`Model::path`] the hart has not passed. The hart passes the one it is
    /// halted at by stepping from it, or when the debugger moves `dpc` away from it.
    pub path_index: usize,
    /// How many `dmstatus` reads a free run takes to reach its stop; 0 reaches it at once.
    pub run_reads: u32,
    /// A free run on its way: how many more `dmstatus` reads it takes.
    pub running_to: Option<u32>,
    /// How many `dmstatus` reads a single step takes to halt the hart again; 0 halts it at once.
    pub step_reads: u32,
    /// A single step on its way: how many more `dmstatus` reads it takes.
    pub stepping_to: Option<u32>,
    /// Whether the [`Config::watchdog`] is running.
    pub watchdog_running: bool,
    /// How many DMI accesses the hart has been halted for with the watchdog running.
    pub halted_unguarded: u32,
    /// The most DMI accesses any halt has gone with the watchdog running.
    pub most_unguarded: u32,
    /// How many times the watchdog reset the chip.
    pub watchdog_resets: u32,
    /// How many DMI accesses the module has taken: what a debugger's work costs on a link where each
    /// access is a round trip.
    pub accesses: u64,
    /// Every write the hart's programs or the system bus make, as (address, value) in order, kept
    /// while this is `Some`: a write a [`ClockGate`] drops is kept too.
    pub stores: Option<Vec<(u32, u32)>>,
    /// For each of [`Config::gates`], the last word its block returned to the hart or the system bus
    /// with its clock on: what a word of the block reads while the clock is off.
    pub held_words: Vec<Option<u32>>,
}

impl Model {
    /// A module and hart as `config` describes them, the module inactive and the hart halted.
    pub fn new(config: Config) -> Self {
        let count = match config.triggers {
            Triggers::Absent => 0,
            Triggers::MatchOnly(count) | Triggers::Both(count) => count as usize,
        };
        let disabled = warl_tdata1(config.triggers, 0);
        let ram_len = config.ram_len;
        let watchdog_running = config.watchdog.is_some();
        Self {
            config,
            dmcontrol: 0,
            cmderr: 0,
            busy: 0,
            command: 0,
            abstractauto: 0,
            data: [0; 2],
            progbuf: [0; 16],
            halted: true,
            stale: false,
            resumeack: false,
            havereset: false,
            unavailable: 0,
            pending_reset: None,
            haltreq: false,
            resethaltreq: false,
            gprs: [0; 32],
            fprs: [0; 32],
            fcsr: 0,
            dcsr: DCSR_RESET,
            dpc: 0x4200_0000,
            mstatus: 0,
            mcycle: 0,
            tselect: 0,
            tdata1: vec![disabled; count],
            tdata2: vec![0; count],
            ram: vec![0; ram_len],
            sbcs: 0,
            sbaddress: 0,
            sbdata: 0,
            violations: Vec::new(),
            programs: 0,
            exceptions: 0,
            memory_commands: 0,
            tdata1_writes: Vec::new(),
            breakpoints: Vec::new(),
            step_prv: None,
            runs_to_breakpoints: false,
            callee: None,
            call_saw: None,
            callee_reads: 0,
            running_callee: None,
            bus_while_running: 0,
            path: Vec::new(),
            path_index: 0,
            run_reads: 0,
            running_to: None,
            step_reads: 0,
            stepping_to: None,
            watchdog_running,
            halted_unguarded: 0,
            most_unguarded: 0,
            watchdog_resets: 0,
            accesses: 0,
            stores: None,
            held_words: Vec::new(),
        }
    }

    fn hartsel(&self) -> u32 {
        ((self.dmcontrol >> 16) & 0x3ff) | (((self.dmcontrol >> 6) & 0x3ff) << 10)
    }

    /// The clock gate whose block holds `address`, with its place in [`Config::gates`], and whether
    /// its clock is on: its control word's bit reads 1.
    fn gate_at(&self, address: u32) -> Option<(usize, &ClockGate, bool)> {
        let (index, gate) = self.config.gates.iter().enumerate().find(|(_, gate)| address.wrapping_sub(gate.block) < gate.len)?;
        Some((index, gate, self.load_ram(gate.control, 4).is_some_and(|control| control & gate.bit != 0)))
    }

    /// The clock gate that shuts `address` off, with the word its block returns meanwhile: the last
    /// one it returned with its clock on, or [`ClockGate::reads`] before it has returned one.
    fn closed_gate(&self, address: u32) -> Option<u32> {
        match self.gate_at(address)? {
            (index, gate, false) => Some(self.held_words.get(index).copied().flatten().unwrap_or(gate.reads)),
            (_, _, true) => None,
        }
    }

    /// A read the hart or the system bus makes: [`Model::load`]; where it lands in a gated block whose
    /// clock is on, the block keeps the word that holds it, which it returns once its clock is off.
    fn read(&mut self, address: u32, size: u32) -> Option<u32> {
        let value = self.load(address, size)?;
        if let Some((index, _, true)) = self.gate_at(address) {
            let word = self.load_ram(address & !3, 4)?;
            if self.held_words.len() <= index {
                self.held_words.resize(index + 1, None);
            }
            self.held_words[index] = Some(word);
        }
        Some(value)
    }

    fn trigger_count(&self) -> u32 {
        match self.config.triggers {
            Triggers::Absent => 0,
            Triggers::MatchOnly(count) | Triggers::Both(count) => count,
        }
    }

    /// Reads `size` bytes at `address`, as a look from outside the chip that changes nothing: RAM, the
    /// word a gated block whose clock is off returns, or the watchdog's word; `None` for anything
    /// else, or a misaligned address.
    pub fn load(&self, address: u32, size: u32) -> Option<u32> {
        if self.config.watchdog.is_some_and(|watchdog| watchdog.address == address) && size == 4 {
            return Some(u32::from(self.watchdog_running));
        }
        if let Some(word) = self.closed_gate(address) {
            let mask = if size == 4 { u32::MAX } else { (1 << (8 * size)) - 1 };
            return address.is_multiple_of(size).then_some((word >> (8 * (address % 4))) & mask);
        }
        self.load_ram(address, size)
    }

    /// Reads `size` bytes of RAM at `address`, whatever clock gate stands over them; `None` outside the
    /// RAM, or at a misaligned address.
    pub fn load_ram(&self, address: u32, size: u32) -> Option<u32> {
        let offset = address.checked_sub(RAM_BASE)? as usize;
        if !address.is_multiple_of(size) || offset + size as usize > self.ram.len() {
            return None;
        }
        Some((0..size as usize).map(|byte| u32::from(self.ram[offset + byte]) << (8 * byte)).sum())
    }

    /// Writes `size` bytes at `address`: RAM, or the watchdog's word, which a write feeds; a write to a
    /// gated block whose clock is off is taken and dropped. `false` for anything else, or a misaligned
    /// address.
    pub fn store(&mut self, address: u32, value: u32, size: u32) -> bool {
        if let Some(stores) = &mut self.stores {
            stores.push((address, value));
        }
        if self.config.watchdog.is_some_and(|watchdog| watchdog.address == address) && size == 4 {
            self.watchdog_running = value & 1 != 0;
            self.halted_unguarded = 0;
            return true;
        }
        if self.closed_gate(address).is_some() {
            return address.is_multiple_of(size);
        }
        let Some(offset) = address.checked_sub(RAM_BASE).map(|offset| offset as usize) else { return false };
        if !address.is_multiple_of(size) || offset + size as usize > self.ram.len() {
            return false;
        }
        for byte in 0..size as usize {
            self.ram[offset + byte] = (value >> (8 * byte)) as u8;
        }
        true
    }

    fn read_csr(&self, n: u16) -> Option<u32> {
        let triggers = self.trigger_count() > 0;
        let selected = self.tselect as usize;
        match n {
            DCSR => Some(self.dcsr),
            DPC => Some(self.dpc),
            MSTATUS => Some(self.mstatus),
            MISA => Some(self.config.misa),
            FFLAGS if self.floating() => Some(self.fcsr & 0x1F),
            FRM if self.floating() => Some((self.fcsr >> 5) & 7),
            FCSR if self.floating() => Some(self.fcsr & 0xFF),
            MCYCLE => Some(self.mcycle),
            MHARTID => Some(0),
            crate::MVENDORID => Some(0x612),
            crate::MARCHID => Some(0x8000_0002),
            crate::MIMPID => Some(2),
            TSELECT if triggers => Some(self.tselect),
            TDATA1 if triggers => Some(self.tdata1.get(selected).copied().unwrap_or(0)),
            TDATA2 if triggers => Some(self.tdata2.get(selected).copied().unwrap_or(0)),
            TINFO if matches!(self.config.triggers, Triggers::Both(_)) => {
                Some(if self.tselect < self.trigger_count() { (1 << 24) | (1 << 15) | (1 << 6) | (1 << 2) } else { 1 })
            }
            _ => None,
        }
    }

    fn write_csr(&mut self, n: u16, value: u32) -> Option<()> {
        let triggers = self.trigger_count() > 0;
        let selected = self.tselect as usize;
        match n {
            DCSR => {
                let writable = (1 << 15) | (1 << 13) | (1 << 12) | (1 << 2) | 0x3;
                self.dcsr = (self.dcsr & !writable) | (value & writable);
            }
            DPC => {
                if value != self.dpc {
                    self.leave_path_at(self.dpc);
                }
                self.dpc = value;
            }
            MSTATUS => self.mstatus = value,
            FFLAGS if self.floating() => self.fcsr = (self.fcsr & !0x1F) | (value & 0x1F),
            FRM if self.floating() => self.fcsr = (self.fcsr & !0xE0) | ((value & 7) << 5),
            FCSR if self.floating() => self.fcsr = value & 0xFF,
            MCYCLE => self.mcycle = value,
            TSELECT if triggers => {
                self.tselect = match self.config.triggers {
                    Triggers::MatchOnly(count) => value.min(count - 1),
                    _ => value & 0x7,
                }
            }
            TDATA1 if triggers => {
                self.tdata1_writes.push(value);
                let style = self.config.triggers;
                if let Some(slot) = self.tdata1.get_mut(selected) {
                    *slot = warl_tdata1(style, value);
                }
            }
            TDATA2 if triggers => {
                if let Some(slot) = self.tdata2.get_mut(selected) {
                    *slot = value;
                }
            }
            TINFO if matches!(self.config.triggers, Triggers::Both(_)) => {}
            _ => return None,
        }
        Some(())
    }

    /// Runs the program buffer from its first word: to an `ebreak`, or off its end where the module
    /// supplies an implicit one. An instruction that faults ends it with `cmderr` 3.
    fn run_program(&mut self) -> Result<(), u8> {
        self.programs += 1;
        for index in 0..usize::from(self.config.progbuf_words) {
            let instruction = self.progbuf[index];
            if instruction == EBREAK {
                return Ok(());
            }
            self.execute(instruction).ok_or(cmderr::EXCEPTION)?;
        }
        assert!(self.config.impebreak, "the program ran off the end of a buffer with no implicit ebreak");
        Ok(())
    }

    /// Executes one instruction of the few the debugger's programs use; `None` is an exception.
    fn execute(&mut self, instruction: u32) -> Option<()> {
        let opcode = instruction & 0x7f;
        let rd = ((instruction >> 7) & 0x1f) as usize;
        let funct3 = (instruction >> 12) & 0x7;
        let rs1_index = (instruction >> 15) & 0x1f;
        let rs1 = self.gprs[rs1_index as usize];
        let rs2 = self.gprs[((instruction >> 20) & 0x1f) as usize];
        let imm_i = ((instruction as i32) >> 20) as u32;
        let imm_s = ((((instruction as i32) >> 25) << 5) as u32) | ((instruction >> 7) & 0x1f);
        let result = match opcode {
            0x03 => {
                let address = rs1.wrapping_add(imm_i);
                Some(match funct3 {
                    0 => self.read(address, 1)? as u8 as i8 as i32 as u32,
                    1 => self.read(address, 2)? as u16 as i16 as i32 as u32,
                    2 => self.read(address, 4)?,
                    4 => self.read(address, 1)?,
                    5 => self.read(address, 2)?,
                    _ => return None,
                })
            }
            0x23 => {
                let size = match funct3 {
                    0 => 1,
                    1 => 2,
                    2 => 4,
                    _ => return None,
                };
                if !self.store(rs1.wrapping_add(imm_s), rs2, size) {
                    return None;
                }
                None
            }
            0x13 if funct3 == 0 => Some(rs1.wrapping_add(imm_i)),
            0x73 => {
                let csr = (instruction >> 20) as u16;
                match funct3 {
                    1 => {
                        let old = if rd != 0 { Some(self.read_csr(csr)?) } else { None };
                        self.write_csr(csr, rs1)?;
                        old
                    }
                    2 => {
                        let old = self.read_csr(csr)?;
                        if rs1_index != 0 {
                            self.write_csr(csr, old | rs1)?;
                        }
                        Some(old)
                    }
                    _ => return None,
                }
            }
            _ => return None,
        };
        if let (Some(value), true) = (result, rd != 0) {
            self.gprs[rd] = value;
        }
        Some(())
    }

    /// Starts an abstract command, unless an earlier one left `cmderr` set.
    fn run_command(&mut self, command: u32) {
        if self.cmderr != 0 {
            return;
        }
        let result = match command >> 24 {
            0 => self.access_register(command),
            2 => self.access_memory(command),
            _ => Err(cmderr::NOT_SUPPORTED),
        };
        if let Err(code) = result {
            self.cmderr = code;
        }
        self.busy = self.config.latency;
    }

    fn access_register(&mut self, command: u32) -> Result<(), u8> {
        let regno = (command & 0xffff) as u16;
        let transfer = command & (1 << 17) != 0;
        let write = command & (1 << 16) != 0;
        let postexec = command & (1 << 18) != 0;
        if (transfer && (command >> 20) & 0x7 != 2) || (postexec && self.config.progbuf_words == 0) {
            return Err(cmderr::NOT_SUPPORTED);
        }
        if !self.halted {
            return Err(cmderr::HALT_RESUME);
        }
        if transfer {
            let moved = match regno {
                0x1000..=0x101f => {
                    let n = usize::from(regno - 0x1000);
                    if !write {
                        self.data[0] = self.gprs[n];
                    } else if n != 0 {
                        self.gprs[n] = self.data[0];
                    }
                    Ok(())
                }
                0..=0x0fff if !self.config.abstract_csr => return Err(cmderr::NOT_SUPPORTED),
                0..=0x0fff if write => self.write_csr(regno, self.data[0]).ok_or(cmderr::EXCEPTION),
                0..=0x0fff => self.read_csr(regno).map(|value| self.data[0] = value).ok_or(cmderr::EXCEPTION),
                0x1020..=0x103f if self.floating() => {
                    let n = usize::from(regno - 0x1020);
                    if write {
                        self.fprs[n] = self.data[0];
                    } else {
                        self.data[0] = self.fprs[n];
                    }
                    Ok(())
                }
                0x1020..=0x103f => Err(cmderr::EXCEPTION),
                _ => return Err(cmderr::NOT_SUPPORTED),
            };
            if moved.is_err() {
                self.raised(write.then_some(self.data[0]));
            }
            moved?;
        }
        if postexec && let Err(code) = self.run_program() {
            self.raised(None);
            return Err(code);
        }
        Ok(())
    }

    /// Counts a command that ended in an exception, and loses what the module loses then: `a0`, and
    /// to `written`, `s0` (see [`Config::loses_registers_on_exception`]).
    /// Whether the hart has F and its floating-point unit is on, `mstatus.FS` not Off: only then can
    /// an instruction, the module's own included, reach its floating-point registers and `fcsr`
    /// (the RISC-V Privileged Architecture, section 3.1.6.6).
    fn floating(&self) -> bool {
        self.config.misa & MISA_F != 0 && self.mstatus & MSTATUS_FS != 0
    }

    fn raised(&mut self, written: Option<u32>) {
        self.exceptions += 1;
        if self.config.loses_registers_on_exception {
            self.gprs[10] = MODULE_BASE;
            if let Some(value) = written {
                self.gprs[8] = value;
            }
        }
    }

    fn access_memory(&mut self, command: u32) -> Result<(), u8> {
        self.memory_commands += 1;
        let aamsize = (command >> 20) & 0x7;
        let postincrement = command & (1 << 19) != 0;
        if !self.config.abstract_memory || aamsize > 2 || (postincrement && !self.config.aam_postincrement) {
            return Err(cmderr::NOT_SUPPORTED);
        }
        if !self.halted {
            return Err(cmderr::HALT_RESUME);
        }
        let size = 1 << aamsize;
        let address = self.data[1];
        if command & (1 << 16) != 0 {
            if !self.store(address, self.data[0], size) {
                return Err(cmderr::BUS);
            }
        } else {
            self.data[0] = self.read(address, size).ok_or(cmderr::BUS)?;
        }
        if postincrement {
            self.data[1] = address.wrapping_add(size);
        }
        Ok(())
    }

    /// Time passes with every DMI access: whether a command was running when this one landed.
    fn tick(&mut self) -> bool {
        self.accesses += 1;
        let busy = self.busy > 0;
        self.busy = self.busy.saturating_sub(1);
        self.watch();
        busy
    }

    /// The watchdog counts an access the hart spends halted while it runs, and resets the chip past
    /// its limit; a running hart feeds it, as its firmware would.
    fn watch(&mut self) {
        let Some(watchdog) = self.config.watchdog else {
            return;
        };
        if !self.halted {
            self.halted_unguarded = 0;
            return;
        }
        if !self.watchdog_running {
            return;
        }
        self.halted_unguarded += 1;
        self.most_unguarded = self.most_unguarded.max(self.halted_unguarded);
        if self.halted_unguarded > watchdog.limit {
            self.watchdog_resets += 1;
            self.halted_unguarded = 0;
            self.dpc = RESET_PC;
            self.gprs = [0; 32];
            self.dcsr = DCSR_RESET;
            self.havereset = true;
            let disabled = warl_tdata1(self.config.triggers, 0);
            self.tdata1.iter_mut().for_each(|slot| *slot = disabled);
            self.halted = false;
            self.stale = true;
            self.running_to = None;
            self.stepping_to = None;
            self.running_callee = None;
            self.path_index = 0;
        }
    }

    /// An access that lands while a command runs sets `cmderr` to busy, if it is clear, and has no
    /// other effect (sections 3.14.6 to 3.14.8, 3.14.14 and 3.14.15).
    fn collide(&mut self) {
        if self.cmderr == 0 {
            self.cmderr = cmderr::BUSY;
        }
    }

    /// Only `dmcontrol` may be accessed while `ndmreset` is set (section 3.2).
    fn check_reset(&mut self, addr: u8) {
        if self.dmcontrol & 2 != 0 && addr != reg::DMCONTROL {
            self.violations.push(format!("register {addr:#04x} accessed while ndmreset is set"));
        }
    }

    fn dmstatus(&mut self) -> u32 {
        let mut status = 2 | (1 << 7);
        if self.config.reset_halt {
            status |= 1 << 5;
        }
        if self.config.impebreak {
            status |= 1 << 22;
        }
        if self.hartsel() != 0 {
            return status | (1 << 14) | (1 << 15);
        }
        match self.pending_reset {
            Some(0) => {
                self.pending_reset = None;
                self.reset_hart();
            }
            Some(wait) => self.pending_reset = Some(wait - 1),
            None => {}
        }
        if self.unavailable > 0 {
            self.unavailable -= 1;
            return status | (1 << 12) | (1 << 13);
        }
        match self.running_callee {
            Some((function, reads)) if reads <= 1 => {
                self.running_callee = None;
                self.callee_returns(function);
            }
            Some((function, reads)) => self.running_callee = Some((function, reads - 1)),
            None => {}
        }
        match self.running_to {
            Some(reads) if reads <= 1 => {
                self.running_to = None;
                self.arrive();
            }
            Some(reads) => self.running_to = Some(reads - 1),
            None => {}
        }
        match self.stepping_to {
            Some(reads) if reads <= 1 => {
                self.stepping_to = None;
                self.step_one();
            }
            Some(reads) => self.stepping_to = Some(reads - 1),
            None => {}
        }
        status |= if self.halted || self.stale { (1 << 8) | (1 << 9) } else { (1 << 10) | (1 << 11) };
        if self.resumeack {
            status |= (1 << 16) | (1 << 17);
        }
        if self.havereset {
            status |= (1 << 18) | (1 << 19);
        }
        status
    }

    fn write_dmcontrol(&mut self, data: u32) {
        let one_hot = [30, 29, 28, 3, 2].iter().filter(|bit| data & (1 << **bit) != 0).count();
        if one_hot > 1 {
            self.violations.push(format!("dmcontrol {data:#010x} sets more than one of the one-at-a-time bits"));
        }
        let was_ndmreset = self.dmcontrol & 2 != 0;
        let was_hartreset = self.dmcontrol & (1 << 29) != 0;
        let hartreset = self.config.hart_reset && data & (1 << 29) != 0;
        self.dmcontrol = (data & (0x3 | (0x3ff << 16) | (0x3ff << 6))) | if hartreset { 1 << 29 } else { 0 };
        self.haltreq = data & (1 << 31) != 0;
        if self.hartsel() != 0 {
            return;
        }
        if data & (1 << 28) != 0 {
            self.havereset = false;
        }
        if self.config.reset_halt && data & (1 << 3) != 0 {
            self.resethaltreq = true;
        }
        if self.config.reset_halt && data & (1 << 2) != 0 {
            self.resethaltreq = false;
        }
        if (was_ndmreset && data & 2 == 0) || (was_hartreset && !hartreset) {
            if self.config.reset_delay == 0 {
                self.reset_hart();
            } else {
                self.pending_reset = Some(self.config.reset_delay);
            }
        }
        if self.haltreq && !self.halted && self.unavailable == 0 {
            self.halt(3);
        }
        if data & (1 << 30) != 0 && self.halted && !self.haltreq {
            self.resume();
        }
    }

    fn reset_hart(&mut self) {
        let was_halted = self.halted;
        self.dpc = RESET_PC;
        self.gprs = [0; 32];
        self.dcsr = DCSR_RESET;
        self.havereset = true;
        self.unavailable = self.config.reset_unavailable;
        let disabled = warl_tdata1(self.config.triggers, 0);
        self.tdata1.iter_mut().for_each(|slot| *slot = disabled);
        self.halted = false;
        self.running_to = None;
        self.stepping_to = None;
        self.path_index = 0;
        if self.resethaltreq {
            self.halt(5);
        } else if self.haltreq || (was_halted && self.config.keep_halt) {
            self.halt(3);
        } else if was_halted && self.config.stale_halt {
            self.stale = true;
        }
    }

    fn halt(&mut self, cause: u32) {
        self.halted = true;
        self.stale = false;
        self.running_callee = None;
        self.running_to = None;
        self.stepping_to = None;
        self.dcsr = (self.dcsr & !(0x7 << 6)) | (cause << 6);
    }

    /// The callee returns: `a0` takes its result, and the hart goes to `ra`, where an `ebreak`
    /// halts it while `dcsr.ebreakm` is set.
    fn callee_returns(&mut self, function: Callee) {
        self.gprs[10] = function(&self.gprs[10..18]);
        self.dpc = self.gprs[1];
        if self.load(self.dpc, 4) == Some(EBREAK) && self.dcsr & (1 << 15) != 0 {
            self.halt(1);
        }
    }

    /// Resumes the hart. A step executes one instruction ([`Model::step_one`]), after
    /// [`Model::step_reads`] `dmstatus` reads, unless a breakpoint at it fires first; a run goes
    /// until it reaches its stop ([`Model::arrive`]).
    fn resume(&mut self) {
        if self.stale {
            self.resumeack = false;
            return;
        }
        self.resumeack = true;
        self.halted = false;
        if self.dcsr & (1 << 2) != 0 {
            match self.breakpoint(Some(self.dpc)) {
                Some(index) => self.fire(index),
                None if self.step_reads > 0 => self.stepping_to = Some(self.step_reads),
                None => self.step_one(),
            }
        } else if let Some((_, function)) = self.callee.filter(|(entry, _)| *entry == self.dpc) {
            self.call_saw = Some((self.mstatus, self.dcsr & 0x3, self.gprs[2]));
            if self.callee_reads > 0 {
                self.running_callee = Some((function, self.callee_reads));
            } else {
                self.callee_returns(function);
            }
        } else if self.runs_to_breakpoints || !self.path.is_empty() {
            if self.run_reads == 0 {
                self.arrive();
            } else {
                self.running_to = Some(self.run_reads);
            }
        }
    }

    /// The hart executes the instruction at `dpc`, two bytes long where the RAM holds a compressed
    /// one, and halts after it with cause 4.
    fn step_one(&mut self) {
        let from = self.dpc;
        let length = if self.load(from, 2).is_some_and(|half| half & 0x3 != 0x3) { 2 } else { 4 };
        self.dpc = from.wrapping_add(length);
        self.leave_path_at(from);
        if let Some(prv) = self.step_prv {
            self.dcsr = (self.dcsr & !0x3) | prv;
        }
        self.halt(4);
    }

    /// A free run reaches its stop: along [`Model::path`] where there is one, and otherwise at the first
    /// armed breakpoint anywhere when [`Model::runs_to_breakpoints`] is set. With neither, the hart runs
    /// on until a halt request.
    fn arrive(&mut self) {
        if self.path.is_empty() {
            if let Some(index) = self.breakpoint(None).filter(|_| self.runs_to_breakpoints) {
                self.dpc = self.tdata2[index];
                self.fire(index);
            }
            return;
        }
        while let Some(&at) = self.path.get(self.path_index) {
            if let Some(index) = self.breakpoint(Some(at)) {
                self.dpc = at;
                self.fire(index);
                return;
            }
            if self.load(at, 4) == Some(EBREAK) && self.dcsr & (1 << 15) != 0 {
                self.dpc = at;
                self.halt(1);
                return;
            }
            self.path_index += 1;
        }
    }

    /// The hart leaves `from`: the address of [`Model::path`] it was halted at, if it was, is passed.
    fn leave_path_at(&mut self, from: u32) {
        if self.path.get(self.path_index) == Some(&from) {
            self.path_index += 1;
        }
    }

    /// The first armed execute trigger that halts the hart, at `pc` or anywhere.
    fn breakpoint(&self, pc: Option<u32>) -> Option<usize> {
        (0..self.tdata1.len()).find(|&index| {
            let tdata1 = self.tdata1[index];
            let kind = tdata1 >> 28;
            (kind == 2 || kind == 6)
                && tdata1 & (1 << 27) != 0
                && (tdata1 >> 12) & 0xf == 1
                && tdata1 & 0x4 != 0
                && pc.is_none_or(|pc| self.tdata2[index] == pc)
        })
    }

    fn fire(&mut self, index: usize) {
        self.tdata1[index] |= if self.tdata1[index] >> 28 == 6 { 1 << 22 } else { 1 << 20 };
        self.breakpoints.push(self.tdata2[index]);
        self.halt(2);
    }

    fn sbcs_value(&self) -> u32 {
        match self.config.bus {
            None => 0,
            Some(access8) => (1 << 29) | (32 << 5) | 0b100 | u32::from(access8) | self.sbcs,
        }
    }

    fn bus_access(&mut self, write: bool) {
        if self.running_callee.is_some() {
            self.bus_while_running += 1;
        }
        if self.sbcs & (0x7 << 12) != 0 {
            return;
        }
        let size = 1 << ((self.sbcs >> 17) & 0x7);
        if size == 2 || (size == 1 && self.config.bus != Some(true)) {
            self.sbcs |= 4 << 12;
            return;
        }
        let done = if write {
            self.store(self.sbaddress, self.sbdata, size)
        } else {
            self.read(self.sbaddress, size).map(|value| self.sbdata = value).is_some()
        };
        if !done {
            self.sbcs |= 2 << 12;
        } else if self.sbcs & (1 << 16) != 0 {
            self.sbaddress = self.sbaddress.wrapping_add(size);
        }
    }
}

impl Dmi for Model {
    fn dmi_read(&mut self, addr: u8) -> Result<u32, DmError> {
        self.check_reset(addr);
        let busy = self.tick();
        Ok(match addr {
            reg::DMCONTROL => self.dmcontrol,
            reg::DMSTATUS => self.dmstatus(),
            reg::ABSTRACTCS => {
                (u32::from(self.config.progbuf_words) << 24)
                    | (u32::from(busy) << 12)
                    | (u32::from(self.cmderr) << 8)
                    | u32::from(self.config.data_count)
            }
            reg::ABSTRACTAUTO => self.abstractauto,
            reg::DATA0 | reg::DATA1 => {
                let index = usize::from(addr - reg::DATA0);
                if index >= usize::from(self.config.data_count) {
                    return Ok(0);
                }
                let value = self.data[index];
                if busy {
                    self.collide();
                } else if index == 0 && self.abstractauto & 1 != 0 {
                    self.run_command(self.command);
                }
                value
            }
            0x20..=0x2f => self.progbuf[usize::from(addr - 0x20)],
            reg::SBCS => self.sbcs_value(),
            reg::SBADDRESS0 => self.sbaddress,
            reg::SBDATA0 => {
                let value = self.sbdata;
                if self.sbcs & (1 << 15) != 0 {
                    self.bus_access(false);
                }
                value
            }
            _ => 0,
        })
    }

    fn dmi_write(&mut self, addr: u8, data: u32) -> Result<(), DmError> {
        self.check_reset(addr);
        let busy = self.tick();
        match addr {
            reg::DMCONTROL => self.write_dmcontrol(data),
            reg::ABSTRACTCS if busy => self.collide(),
            reg::ABSTRACTCS => self.cmderr &= !(((data >> 8) & 0x7) as u8),
            reg::COMMAND if busy => self.collide(),
            reg::COMMAND => {
                if self.cmderr == 0 {
                    self.command = data;
                    self.run_command(data);
                }
            }
            reg::ABSTRACTAUTO if busy => self.collide(),
            reg::ABSTRACTAUTO => {
                if self.config.autoexec {
                    self.abstractauto = data & 1;
                }
            }
            reg::DATA0 | reg::DATA1 => {
                let index = usize::from(addr - reg::DATA0);
                if index < usize::from(self.config.data_count) {
                    if busy {
                        self.collide();
                    } else {
                        self.data[index] = data;
                        if index == 0 && self.abstractauto & 1 != 0 {
                            self.run_command(self.command);
                        }
                    }
                }
            }
            0x20..=0x2f => {
                let index = usize::from(addr - 0x20);
                if busy {
                    self.collide();
                } else if index < usize::from(self.config.progbuf_words) {
                    self.progbuf[index] = data;
                }
            }
            reg::SBCS => {
                let errors = (0x7 << 12) | (1 << 22);
                let settings = (0x7 << 17) | (1 << 20) | (1 << 16) | (1 << 15);
                self.sbcs = (self.sbcs & errors & !(data & errors)) | (data & settings);
            }
            reg::SBADDRESS0 => {
                self.sbaddress = data;
                if self.sbcs & (1 << 20) != 0 {
                    self.bus_access(false);
                }
            }
            reg::SBDATA0 => {
                self.sbdata = data;
                self.bus_access(true);
            }
            _ => {}
        }
        Ok(())
    }
}

/// What a trigger keeps of a `tdata1` write: `mcontrol` only, as the matching-only style has it, or
/// `mcontrol` and `mcontrol6`, anything else disabling it as type 15 (section 5.7.2). Neither has
/// S-mode in the matching-only style, nor VS and VU in the other, so those bits read back 0.
fn warl_tdata1(style: Triggers, value: u32) -> u32 {
    let dmode = value & (1 << 27);
    let action = if (value >> 12) & 0xf == 1 && dmode != 0 { 1 << 12 } else { 0 };
    let matching = ((value >> 7) & 0xf).min(1) << 7;
    let modes_and_accesses = value & ((1 << 6) | (1 << 4) | (1 << 3) | 0x7);
    match style {
        Triggers::Absent => 0,
        Triggers::MatchOnly(_) => {
            (2 << 28) | dmode | (0x1f << 21) | (value & (1 << 20)) | action | matching | (modes_and_accesses & !(1 << 4))
        }
        Triggers::Both(_) => match value >> 28 {
            2 => (2 << 28) | dmode | (0x1f << 21) | (value & (1 << 20)) | action | (value & (1 << 11)) | matching | modes_and_accesses,
            6 => (6 << 28) | dmode | (value & ((1 << 25) | (1 << 22))) | action | (value & (1 << 11)) | matching | modes_and_accesses,
            _ => (15 << 28) | dmode,
        },
    }
}

impl DebugTransport for Model {
    fn connect(&mut self) -> Result<(), DmError> {
        Ok(())
    }

    fn idcode(&mut self) -> Result<u32, DmError> {
        Ok(0x0000_DC25)
    }
}
