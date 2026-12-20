//! An on-device implementation of [`DebugBackend`] for RISC-V: it drives a hart through the RISC-V
//! Debug Module ([`RiscvTarget`]), so the `lamella-dap` adapter -- and through it VS Code -- can debug
//! code running on a RISC-V chip.
//!
//! A code location is the hart's pc. Breakpoints are the hart's triggers, as [`RiscvTarget`] places
//! them. Registers are numbered as the bridge numbers them: x0 to x31, then the pc, then on a hart
//! with F the floating-point registers. The instruction sets a disassembly reads beyond RV32IMAC are
//! the chip's ([`RiscvBackend::with_extensions`]), F as the hart's `misa` says. A program's source
//! map comes from its ELF, composed by [`lamella_debug_device::program`] as for a Cortex-M target.
//!
//! What a chip needs around a halt comes in through a [`HaltHook`]: an ESP32-C6, for one, keeps its
//! watchdogs counting while its hart is halted, and they reset the chip within a second unless they
//! are stopped.

use core::cell::{Cell, RefCell};

use lamella_debug_backend::{DebugBackend, Disassembled, Frame, Register, Scope, SourceLocation, Stop, Variable};
use lamella_debug_device::LineRow;
use lamella_debug_device::program::DebugProgram;
use lamella_probe_core::TargetAccess;
use lamella_riscv_debug::{DebugTransport, RiscvTarget};

/// The register selector of the pc; x0 to x31 are 0 to 31.
const PC: u8 = 32;
/// The register selector of f0, after the pc; f1 to f31 follow it.
const F0: u8 = 33;
/// `mstatus`.
const MSTATUS: u16 = 0x300;
/// `misa`.
const MISA: u16 = 0x301;
/// `fcsr`.
const FCSR: u16 = 0x003;
/// `misa`'s F bit (the RISC-V Privileged Architecture, section 3.1.1).
const MISA_F: u32 = 1 << 5;
/// `mstatus.FS`, bits 14:13; 0 is Off (section 3.1.6.6).
const MSTATUS_FS: u32 = 3 << 13;
/// The register selector of `sp`, x2.
const SP: u8 = 2;
/// How many single steps one step command may take ([`DebugBackend::step_budget`]).
const STEP_BUDGET: usize = 1_500;
/// How many times a run to an address polls for its stop before it stops the hart where it is.
const RUN_TO_POLLS: u32 = 100_000;
/// How many times a launch from a reset polls for the hart to reach the program's entry before it
/// stops the hart where it is: a few seconds, where a chip's boot code takes a fraction of one.
const BOOT_POLLS: u32 = 10_000;
/// The ABI names of x0 to x31 (the RISC-V calling convention), in register order.
const REGISTER_NAMES: [&str; 32] = [
    "zero", "ra", "sp", "gp", "tp", "t0", "t1", "t2", "s0", "s1", "a0", "a1", "a2", "a3", "a4", "a5", "a6", "a7", "s2",
    "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "t3", "t4", "t5", "t6",
];
/// The ABI names of f0 to f31 (the RISC-V Unprivileged ISA, version 20191213, Table 25.1), in
/// register order.
const FLOAT_REGISTER_NAMES: [&str; 32] = [
    "ft0", "ft1", "ft2", "ft3", "ft4", "ft5", "ft6", "ft7", "fs0", "fs1", "fa0", "fa1", "fa2", "fa3", "fa4", "fa5", "fa6",
    "fa7", "fs2", "fs3", "fs4", "fs5", "fs6", "fs7", "fs8", "fs9", "fs10", "fs11", "ft8", "ft9", "ft10", "ft11",
];

/// What a chip needs done as its hart halts and before it runs again.
///
/// [`HaltHook::halted`] is called on every way into a halt the session makes or finds: a launch or an
/// attach, the reset a launch from a reset makes, a pause, and a poll that finds the hart halted at a
/// breakpoint or an `ebreak`. It is called before anything else is read, because whatever it guards
/// against goes on counting while the hart is halted. [`HaltHook::resuming`] is called before every
/// way out but a single step: a resume, a launch's run through the chip's boot code, and a release.
/// A single step runs one instruction and halts again, so it needs neither.
pub trait HaltHook<T> {
    /// The hart has halted.
    ///
    /// # Errors
    /// Why the chip could not be readied for the halt, in words for the user.
    fn halted(&mut self, target: &mut T) -> Result<(), String>;

    /// The hart is about to run.
    ///
    /// # Errors
    /// Why the chip could not be readied to run, in words for the user.
    fn resuming(&mut self, target: &mut T) -> Result<(), String>;
}

/// The hook of a chip that needs nothing done around a halt.
pub struct NoHook;

impl<T> HaltHook<T> for NoHook {
    fn halted(&mut self, _target: &mut T) -> Result<(), String> {
        Ok(())
    }

    fn resuming(&mut self, _target: &mut T) -> Result<(), String> {
        Ok(())
    }
}

/// Drives a RISC-V hart as a [`DebugBackend`]. The trait's inspection methods take `&self`, so the
/// target sits behind a `RefCell` for the I/O they perform.
///
/// A source-level step is many single steps, each followed by questions about the pc and the stack,
/// and every access to the Debug Module is a round trip on the link. So a run of single steps
/// leaves `dcsr.step` set between them, making each step after the first a resume request and the
/// wait for the halt, and each register is read at most once a halt.
pub struct RiscvBackend<L: DebugTransport, H: HaltHook<RiscvTarget<L>>> {
    target: RefCell<RiscvTarget<L>>,
    /// The registers read since the hart last halted, by selector: x0 to x31, then the pc. Emptied
    /// before anything that may run the hart or change a register: a step, a resume, a release, and
    /// handing the target out.
    registers: [Cell<Option<u32>>; 33],
    hook: H,
    /// Whether [`HaltHook::halted`] has been called for the halt the hart is in, and not yet undone.
    held: bool,
    /// Whether the session has reached the target: until then breakpoints are only kept.
    launched: bool,
    /// Whether the chip reset itself during the session.
    reset_seen: bool,
    /// The user's breakpoints, as last set.
    breakpoints: Vec<u32>,
    /// How many triggers can be breakpoints, counted at launch.
    triggers: Option<usize>,
    /// The source map, ascending by offset from [`Self::base`].
    lines: Vec<LineRow>,
    /// Where the program's image is mapped: a pc less this indexes `lines` and `names`.
    base: u32,
    /// `(offset, end offset, name)` of each function, ascending.
    names: Vec<(u32, u32, String)>,
    /// The files the rows name.
    files: Vec<String>,
    /// The program's `.debug_frame`, which the call stack is unwound through; empty for a program
    /// that has none, and for a session by address.
    frame_section: Vec<u8>,
    /// Whether `frame_section` describes any frame, so that the depth follows calls.
    unwinds: bool,
    /// Lines for the debug console.
    notes: String,
    /// The program's console ring, followed while it runs: what the program prints joins `output`,
    /// and the end the ring reports ends the session. `None` until [`Self::with_console`] is called,
    /// and for a program that keeps no ring.
    console: Option<lamella_probe_console::RingReader>,
    /// What the program printed and the session has not handed on yet.
    output: String,
    /// The start of a character whose last bytes have not arrived yet.
    partial_character: Vec<u8>,
    /// An end the console ring reported between polls, which the next poll reports.
    ended: Option<lamella_probe_console::ProgramEnd>,
    /// The code the program returned, as its console ring reported it; 0 until then.
    exit_code: i32,
    /// The code the board gave for a program it aborted, as its console ring reported it; `None`
    /// until then.
    aborted_code: Option<i32>,
    /// The program's console ring, which a launch from a reset clears before the program runs.
    ring: Option<lamella_debug_device::program::DataObject>,
    /// Where a launch starts the program from a reset; `None` for a launch that halts the program
    /// where it runs.
    start: Option<Start>,
    /// The extensions beyond RV32IMAC the hart has: as [`Self::with_extensions`] gives them, F as
    /// the hart's `misa` says once the session has reached it.
    extensions: Extensions,
}

/// Where a launch from a reset starts the program ([`RiscvBackend::starting_from_reset`]).
#[derive(Clone, Copy, Debug)]
struct Start {
    /// The program's first instruction, where the chip's boot code enters it.
    entry: u32,
    /// Where the launch runs on to from the entry, and stops.
    main: Option<u32>,
}

impl<L: DebugTransport, H: HaltHook<RiscvTarget<L>>> RiscvBackend<L, H> {
    /// Drives `target` with no program: a session by address, with no source.
    pub fn by_address(target: RiscvTarget<L>, hook: H) -> Self {
        Self {
            target: RefCell::new(target),
            registers: core::array::from_fn(|_| Cell::new(None)),
            hook,
            held: false,
            launched: false,
            reset_seen: false,
            breakpoints: Vec::new(),
            triggers: None,
            lines: Vec::new(),
            base: 0,
            names: Vec::new(),
            files: Vec::new(),
            frame_section: Vec::new(),
            unwinds: false,
            notes: String::new(),
            console: None,
            output: String::new(),
            partial_character: Vec::new(),
            ended: None,
            exit_code: 0,
            aborted_code: None,
            ring: None,
            start: None,
            extensions: Extensions::default(),
        }
    }

    /// The extensions beyond RV32IMAC the chip's harts have, as its description gives them: the
    /// disassembly reads their instructions, and a return address after a `cm.jalt` is a call's.
    /// Whether a hart has F is what its `misa` says, read when the session reaches it: a hart may
    /// turn F off, and a `misa` of zero, which says nothing, leaves this description's.
    #[must_use]
    pub fn with_extensions(mut self, extensions: Extensions) -> Self {
        self.extensions = extensions;
        self
    }

    /// Starts the program from a reset when the session launches, as the launch of a program just
    /// written to the chip does. [`DebugBackend::launch`] then resets the chip with its hart halted
    /// at its reset vector, lets the chip's boot code run the hart to `entry`, the program's first
    /// instruction, and holds it there, so the session's breakpoints are armed before any of the
    /// program runs. With `main`, the launch runs on from the entry to it and stops there, as a
    /// launch that stops at the first line of the program's `Main` does; a program that stops
    /// elsewhere first is held there, and the debug console says so.
    ///
    /// The hook is told of each halt and of each run between them, as of any: the boot code runs
    /// with the chip as the hook found it at the reset. The reset is the launch's own and ends no
    /// session; one the chip makes during the boot ends the launch, as does a boot that stops
    /// before the entry or does not reach it in a few seconds, each in words that name the pc.
    #[must_use]
    pub fn starting_from_reset(mut self, entry: u32, main: Option<u32>) -> Self {
        self.start = Some(Start { entry, main });
        self
    }

    /// Follows the program's console ring at `ring`, the block of RAM its image names
    /// ([`DebugProgram::console`]), as the Arm backend and `lamella run` follow it: what the program
    /// prints joins the session's output while it runs, read without halting the hart, and the end
    /// the ring reports ends the session, with the program's code.
    ///
    /// A ring not set up yet is no output yet, never an error: a session can hold a program before
    /// its startup sets the ring up for as long as its user likes. A launch from a reset
    /// ([`Self::starting_from_reset`]) clears the ring a run before it left in RAM, at the program's
    /// entry; for any other session that is the writer's to clear
    /// ([`lamella_debug_device::clear_console_ring`]).
    #[must_use]
    pub fn with_console(mut self, ring: lamella_debug_device::program::DataObject) -> Self {
        self.console = Some(lamella_probe_console::RingReader::new(ring, lamella_probe_console::END_MAGICS, u32::MAX));
        self.ring = Some(ring);
        self
    }

    /// Looks at the program's console ring, if it keeps one: what it printed since the last look
    /// joins the session's output, and the end it reports is returned. What the ring lost and a
    /// restart are noted for the debug console; a ring that cannot be read is noted once and then
    /// let go, since every later look would fail the same way.
    fn follow_console(&mut self) -> Option<lamella_probe_console::ProgramEnd> {
        let reader = self.console.as_mut()?;
        let seen = match reader.poll(&mut WordReads(self.target.get_mut())) {
            Ok(seen) => seen,
            Err(why) => {
                if self.target.get_mut().stopped_answering().is_none() {
                    self.notes.push_str(&format!("Lost the program's console: {why}\n"));
                }
                self.console = None;
                return None;
            }
        };
        let mut end = None;
        for one in seen {
            match one {
                lamella_probe_console::Seen::Out(bytes) => self.append_console_bytes(&bytes),
                lamella_probe_console::Seen::Lost(count) => self.notes.push_str(&format!(
                    "{count} bytes of the board's console were overwritten on the board before they could be read.\n"
                )),
                lamella_probe_console::Seen::Restarted => {
                    self.notes.push_str("The board started again; following the program from its new start.\n");
                }
                lamella_probe_console::Seen::Ended(how) => end = Some(how),
            }
        }
        end
    }

    /// The stop a program's end is: `Done` with the code it returned, or, for a program the board
    /// stopped, a fault that names the code and says what it means, from the end-code table.
    fn ended_with(&mut self, end: lamella_probe_console::ProgramEnd) -> Stop {
        match end {
            lamella_probe_console::ProgramEnd::Returned(code) => {
                self.exit_code = code;
                Stop::Done
            }
            lamella_probe_console::ProgramEnd::Aborted(code) => {
                self.aborted_code = Some(code);
                Stop::Fault(match lamella_exit_codes::meaning(code) {
                    Some(meaning) => format!("The program ended with code {code}: {meaning}."),
                    None => format!("The program ended with code {code}."),
                })
            }
        }
    }

    /// Adds bytes the program printed to the session's output, holding back the start of a character
    /// that has not finished arriving; a byte that can begin no character is shown as the
    /// replacement character.
    fn append_console_bytes(&mut self, bytes: &[u8]) {
        self.partial_character.extend_from_slice(bytes);
        let pending = core::mem::take(&mut self.partial_character);
        let mut rest: &[u8] = &pending;
        loop {
            match core::str::from_utf8(rest) {
                Ok(text) => {
                    self.output.push_str(text);
                    return;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    self.output.push_str(core::str::from_utf8(valid).unwrap_or_default());
                    match error.error_len() {
                        Some(bad) => {
                            self.output.push(char::REPLACEMENT_CHARACTER);
                            rest = &after[bad..];
                        }
                        None => {
                            self.partial_character = after.to_vec();
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Drives `target` with `program`'s source map, names and frame descriptions.
    pub fn new(target: RiscvTarget<L>, hook: H, program: DebugProgram) -> Self {
        Self {
            lines: program.lines,
            base: program.image_base,
            names: program.names,
            files: program.files,
            unwinds: unwind::describes_frames(&program.frames),
            frame_section: program.frames,
            ..Self::by_address(target, hook)
        }
    }

    /// The target, for what the trait does not reach. The registers the session has read are
    /// read afresh after it.
    pub fn target(&mut self) -> &mut RiscvTarget<L> {
        self.forget_registers();
        self.target.get_mut()
    }

    /// The hook.
    pub fn hook(&mut self) -> &mut H {
        &mut self.hook
    }

    /// Tells the hook the hart has halted, once for each halt.
    fn hold(&mut self) -> Result<(), String> {
        if !self.held {
            self.hook.halted(self.target.get_mut())?;
            self.held = true;
        }
        Ok(())
    }

    /// Tells the hook the hart is about to run, when it was told of the halt.
    fn let_go(&mut self) -> Result<(), String> {
        if self.held {
            self.hook.resuming(self.target.get_mut())?;
            self.held = false;
        }
        Ok(())
    }

    /// The stop that ends the session where the debugger could not do `what`, in the probe's own words
    /// where it gave up on its link.
    fn fault(&mut self, what: &str) -> Stop {
        Stop::Fault(self.target.get_mut().stopped_answering().unwrap_or_else(|| {
            format!("The debugger could not {what}, so the session ends here. Start it again.")
        }))
    }

    /// The stop for a chip that reset itself.
    fn reset_itself(&mut self) -> Stop {
        self.reset_seen = true;
        self.held = false;
        Stop::Fault(String::from(
            "The board reset itself, so the session ends here: its program has started again from the beginning, \
             and the breakpoints are gone. Start the session again.",
        ))
    }

    /// The stop that ends the session when the chip has reset itself since the session last looked,
    /// or since a reset of its own: a hart held at a stop is next touched by a resume or a step, and
    /// after such a reset it may run while the module reports it halted.
    fn unless_reset(&mut self) -> Option<Stop> {
        if self.reset_seen {
            return Some(self.reset_itself());
        }
        match self.target.get_mut().dm().status() {
            Ok(status) if status.any_have_reset() => Some(self.reset_itself()),
            Ok(_) => None,
            Err(_) => Some(self.fault("tell whether the board had reset")),
        }
    }

    /// The image offset of `address`, or `u32::MAX` for one below the image, which no row or function
    /// holds.
    fn image_offset(&self, address: u32) -> u32 {
        address.checked_sub(self.base).unwrap_or(u32::MAX)
    }

    /// The function whose code holds `offset`: the last such entry among those starting nearest below.
    fn function_at(&self, offset: u32) -> Option<&(u32, u32, String)> {
        self.names.iter().rev().find(|&&(start, end, _)| start <= offset && offset < end)
    }

    /// The row whose code holds `offset`, only where a function does, or anywhere when no function
    /// table was composed.
    fn row_at(&self, offset: u32) -> Option<LineRow> {
        if !self.names.is_empty() && self.function_at(offset).is_none() {
            return None;
        }
        self.lines.iter().rev().find(|row| row.offset <= offset).copied()
    }

    /// Register `selector` (x0 to x31, then the pc), read at most once a halt; `None` where it
    /// cannot be read.
    fn register(&self, selector: u8) -> Option<u32> {
        let slot = &self.registers[usize::from(selector)];
        if let Some(value) = slot.get() {
            return Some(value);
        }
        let value = self.target.borrow_mut().read_core_reg(selector).ok()?;
        slot.set(Some(value));
        Some(value)
    }

    /// f0 to f31 and `fcsr` of a hart with F, where its floating-point unit is on: with `mstatus.FS`
    /// Off, an access to any of them raises an illegal-instruction exception (the privileged
    /// architecture, section 3.1.6.6), so none is read and the view shows none. A register that
    /// cannot be read is left out.
    fn float_registers(&self) -> Vec<Register> {
        let mut target = self.target.borrow_mut();
        let on = target.dm().read_csr(MSTATUS).is_ok_and(|mstatus| mstatus & MSTATUS_FS != 0);
        if !on {
            return Vec::new();
        }
        let mut registers: Vec<Register> = (F0..)
            .zip(FLOAT_REGISTER_NAMES)
            .filter_map(|(selector, name)| {
                target.read_core_reg(selector).ok().map(|value| Register { name: name.into(), value: u64::from(value) })
            })
            .collect();
        if let Ok(fcsr) = target.dm().read_csr(FCSR) {
            registers.push(Register { name: "fcsr".into(), value: u64::from(fcsr) });
        }
        registers
    }

    /// Forgets the registers read, before anything that may run the hart or change a register.
    fn forget_registers(&self) {
        self.registers.iter().for_each(|slot| slot.set(None));
    }

    /// The pc, or `None` where it cannot be read.
    fn pc(&self) -> Option<u32> {
        self.register(PC)
    }

    /// Lets the hart run with `armed` as its breakpoints.
    fn run_with(&mut self, armed: &[u32]) -> Stop {
        if let Some(stop) = self.unless_reset() {
            return stop;
        }
        let at_breakpoint = self.pc().is_some_and(|pc| armed.contains(&pc));
        self.forget_registers();
        let target = self.target.get_mut();
        // Both the step off a breakpoint and the resume clear the `dcsr.step` that single steps
        // left set, so the program runs on.
        if at_breakpoint && (target.set_breakpoints(&[]).is_err() || target.step().is_err()) {
            return self.fault("step off the breakpoint");
        }
        if target.set_breakpoints(armed).is_err() {
            return self.fault("arm the breakpoints");
        }
        if let Err(why) = self.let_go() {
            return Stop::Fault(format!("{why}, so the session ends here. Start it again."));
        }
        match self.target.get_mut().resume() {
            Ok(()) => Stop::Running,
            Err(_) => self.fault("let the program run"),
        }
    }

    /// Whether the hart runs, or has stopped and been readied for the halt: a running hart, a stop,
    /// or the stop that ends the session where the chip reset itself or the link failed.
    fn poll_status(&mut self) -> Stop {
        let status = match self.target.get_mut().dm().status() {
            Ok(status) => status,
            Err(_) => return self.fault("tell whether the program had stopped"),
        };
        if status.any_have_reset() {
            return self.reset_itself();
        }
        if !status.all_halted() {
            return Stop::Running;
        }
        match self.hold() {
            Ok(()) => Stop::Breakpoint,
            Err(why) => Stop::Fault(format!("{why}, so the session ends here. Start it again.")),
        }
    }

    /// Runs the hart to `address` at full speed, stopped there by a trigger beside the user's
    /// breakpoints, and waits for the stop: a step where it got there, and a breakpoint where one
    /// of the user's, or anything else that halts the hart, came first. `None` where no trigger is
    /// free, and the hart has not run.
    ///
    /// A call that never returns is not waited on for good: after a bounded wait the hart is
    /// stopped inside it, and the debug console says so.
    fn run_to(&mut self, address: u32) -> Option<Stop> {
        let mut armed = self.breakpoints.clone();
        if !armed.contains(&address) {
            if armed.len() >= self.triggers? {
                return None;
            }
            armed.push(address);
        }
        // The wait polls the run state alone: the program's console is looked at when the step ends.
        let stop = match self.run_with(&armed) {
            Stop::Running => (0..RUN_TO_POLLS).map(|_| self.poll_status()).find(|stop| !matches!(stop, Stop::Running)),
            other => Some(other),
        };
        let stop = match stop {
            Some(Stop::Breakpoint) => match self.pc() {
                Some(pc) if pc == address && !self.breakpoints.contains(&pc) => Stop::Step,
                _ => Stop::Breakpoint,
            },
            Some(other) => other,
            None if self.pause() => {
                self.notes.push_str("The call being run to its return had not returned after a long wait, so the program was stopped inside it.\n");
                Stop::Breakpoint
            }
            None => return Some(self.fault("stop the program inside the call it was running")),
        };
        // The trigger at `address` goes; the user's breakpoints stay.
        let breakpoints = self.breakpoints.clone();
        if !self.reset_seen && self.target.get_mut().set_breakpoints(&breakpoints).is_err() {
            return Some(self.fault("arm the breakpoints again"));
        }
        Some(stop)
    }

    /// Starts the session: the chip reached, the hart halted and held, `ebreak` set to halt it, the
    /// triggers counted and the session's breakpoints armed. With `start`, the chip is reset first and
    /// the hart run through its boot code to the program's entry ([`Self::run_from_reset`]); without,
    /// the hart is halted where it runs.
    fn begin(&mut self, start: Option<Start>) -> Result<(), String> {
        let target = self.target.get_mut();
        target.connect().map_err(|error| format!("could not connect to the target: {error}"))?;
        target.read_idcode().map_err(|error| format!("could not reach the chip's debug port: {error}"))?;
        target.init_mem().map_err(|error| format!("could not reach the target's memory: {error}"))?;
        if start.is_some() {
            target
                .reset_and_halt()
                .map_err(|error| format!("could not reset the chip with its hart halted: {error}"))?;
        } else {
            target.dm().acknowledge_reset().map_err(|error| format!("could not reach the Debug Module: {error}"))?;
            target.halt().map_err(|error| format!("could not halt the hart: {error}"))?;
        }
        self.hold()?;
        let target = self.target.get_mut();
        // Whether the hart has F is what its `misa` says, a `misa` of zero saying nothing (the
        // privileged architecture, section 3.1.1).
        if let Ok(misa) = target.dm().read_csr(MISA)
            && misa != 0
        {
            self.extensions.f = misa & MISA_F != 0;
        }
        // A debugger that went away in the middle of a run of single steps leaves `dcsr.step` set,
        // and the session's first continue would then run one instruction.
        target
            .dm()
            .stop_stepping()
            .map_err(|error| format!("could not clear a single step left set on the hart: {error}"))?;
        target
            .dm()
            .set_ebreak_entry(true, false, false)
            .map_err(|error| format!("could not have an ebreak halt the hart: {error}"))?;
        let mut usable = 0;
        let found = target.dm().triggers().map_err(|error| format!("could not list the hart's triggers: {error}"))?;
        for trigger in found.iter().filter(|trigger| trigger.supports(2) || trigger.supports(6)) {
            if !target.dm().trigger_in_use(trigger.index).map_err(|error| format!("could not read a trigger: {error}"))? {
                usable += 1;
            }
        }
        self.triggers = Some(usable);
        self.breakpoints.truncate(usable);
        self.launched = true;
        if let Some(start) = start {
            self.run_from_reset(start)?;
        }
        let breakpoints = self.breakpoints.clone();
        self.target
            .get_mut()
            .set_breakpoints(&breakpoints)
            .map_err(|error| format!("could not arm the breakpoints: {error}"))
    }

    /// Runs the hart, halted at its reset vector, through the chip's boot code to the program's entry
    /// and holds it there; clears the program's console ring; and runs on to `main` where the launch
    /// asks for that.
    fn run_from_reset(&mut self, start: Start) -> Result<(), String> {
        let entry = start.entry;
        match self.run_alone_to(entry, BOOT_POLLS)? {
            Reached::Arrived => {}
            Reached::StoppedAt(pc) => {
                return Err(format!(
                    "the chip's boot code stopped at {pc:#010x} before it reached the program's entry at {entry:#010x}"
                ));
            }
            Reached::HaltedAt(pc) => {
                return Err(format!(
                    "the chip's boot code had not reached the program's entry at {entry:#010x} after a few seconds, \
                     so the hart was stopped where it was, at {pc:#010x}"
                ));
            }
        }
        if let Some(ring) = self.ring {
            lamella_debug_device::clear_console_ring(self.target.get_mut(), ring).map_err(|error| {
                format!("could not clear the program output the last run left in the chip's memory: {error}")
            })?;
        }
        let Some(main) = start.main else {
            return Ok(());
        };
        match self.run_alone_to(main, RUN_TO_POLLS)? {
            Reached::Arrived => {}
            Reached::StoppedAt(pc) => self.notes.push_str(&format!(
                "stopAtEntry: the program stopped at {pc:#010x} before it reached Main, and the session stops there.\n"
            )),
            Reached::HaltedAt(pc) => self.notes.push_str(&format!(
                "stopAtEntry: the program had not reached Main after a long wait, so the session stops where it was, \
                 at {pc:#010x}.\n"
            )),
        }
        Ok(())
    }

    /// Runs the hart at full speed to `address`, with one trigger there and none of the session's
    /// breakpoints armed, polling at most `polls` times for its stop, and leaves it halted where it
    /// stopped, the trigger taken away.
    ///
    /// # Errors
    /// The words of the stop that ends the session: the chip reset itself, or the link failed.
    fn run_alone_to(&mut self, address: u32, polls: u32) -> Result<Reached, String> {
        let stop = match self.run_with(&[address]) {
            Stop::Running => (0..polls).map(|_| self.poll_status()).find(|stop| !matches!(stop, Stop::Running)),
            other => Some(other),
        };
        let reached = match stop {
            Some(Stop::Breakpoint) => {
                self.pc().map(|pc| if pc == address { Reached::Arrived } else { Reached::StoppedAt(pc) })
            }
            Some(stop) => return Err(ended(stop)),
            None if self.pause() => self.pc().map(Reached::HaltedAt),
            None => return Err(ended(self.fault("stop the program where it was"))),
        };
        let Some(reached) = reached else {
            return Err(ended(self.fault("read where the program stopped")));
        };
        if self.target.get_mut().set_breakpoints(&[]).is_err() {
            return Err(ended(self.fault("take away the trigger it ran to")));
        }
        Ok(reached)
    }
}

/// Where a run of the hart alone to an address stopped ([`RiscvBackend::run_alone_to`]).
#[derive(Clone, Copy, Debug)]
enum Reached {
    /// At the address.
    Arrived,
    /// At this address first: something of the program's own halted the hart there.
    StoppedAt(u32),
    /// Nowhere, in the polls given: the hart was halted where it was, at this address.
    HaltedAt(u32),
}

/// The words of the stop that ends a session where a run could not finish: a fault's own, and for a
/// stop of any other kind, which a run that polls the run state alone does not give, what it means.
fn ended(stop: Stop) -> String {
    match stop {
        Stop::Fault(words) => words,
        _ => String::from("The program stopped in a way the debugger did not expect, so the session ends here. Start it again."),
    }
}

/// Whether a client's document names the file a row recorded: the same name, and one path a suffix of
/// the other, whatever the separators and case.
fn paths_match(recorded: &str, document: &str) -> bool {
    let normalize = |path: &str| path.replace('\\', "/").to_ascii_lowercase();
    let (recorded, document) = (normalize(recorded), normalize(document));
    recorded == document || document.ends_with(&format!("/{recorded}")) || recorded.ends_with(&format!("/{document}"))
}

impl<L: DebugTransport, H: HaltHook<RiscvTarget<L>>> DebugBackend for RiscvBackend<L, H> {
    /// Halts the program where it runs, or, for a session that starts it from a reset
    /// ([`RiscvBackend::starting_from_reset`]), resets the chip and holds the program at its entry.
    fn launch(&mut self) -> Result<(), String> {
        self.begin(self.start)
    }

    fn attach(&mut self) -> Result<(), String> {
        self.begin(None)
    }

    fn resume(&mut self) -> Stop {
        let breakpoints = self.breakpoints.clone();
        self.run_with(&breakpoints)
    }

    fn run_to_return(&mut self) -> Stop {
        // The frame a step has just entered returns where the walk finds its caller.
        match self.walk(2).get(1) {
            Some(caller) => {
                let address = caller.pc;
                self.run_to(address).unwrap_or(Stop::Step)
            }
            None => Stop::Step,
        }
    }

    /// The frame runs to its return in one go where the walk finds its caller and a trigger is free
    /// to stop it there; otherwise the adapter steps out one instruction at a time.
    fn step_out(&mut self) -> Option<Stop> {
        let address = self.walk(2).get(1)?.pc;
        self.run_to(address)
    }

    fn pause(&mut self) -> bool {
        self.target.get_mut().halt().is_ok() && self.hold().is_ok()
    }

    /// Removes the breakpoints and the session's `ebreak` handling, lets the hart run as the hook
    /// leaves it, and turns the Debug Module off, so the chip runs as it would with no debugger
    /// attached. A chip that reset itself during the session is reset to run.
    fn release(&mut self) -> Result<(), String> {
        self.breakpoints.clear();
        self.forget_registers();
        if self.reset_seen {
            self.target
                .get_mut()
                .reset_and_run()
                .map_err(|error| format!("could not reset the board to run: {error}"))?;
        } else {
            let target = self.target.get_mut();
            let halted = target.is_halted().map_err(|error| format!("could not read whether the hart is halted: {error}"))?;
            if !halted {
                target.halt().map_err(|error| format!("could not halt the hart to let it go: {error}"))?;
            }
            target.set_breakpoints(&[]).map_err(|error| format!("could not remove the breakpoints: {error}"))?;
            target
                .dm()
                .set_ebreak_entry(false, false, false)
                .map_err(|error| format!("could not hand ebreak back to the program: {error}"))?;
            self.let_go()?;
            // The resume clears the `dcsr.step` that single steps left set.
            self.target.get_mut().resume().map_err(|error| format!("could not let the hart run: {error}"))?;
        }
        self.held = false;
        let target = self.target.get_mut();
        target
            .dm()
            .dmi_mut()
            .dmi_write(lamella_riscv_debug::reg::DMCONTROL, 0)
            .map_err(|error| format!("could not turn the Debug Module off: {error}"))?;
        Ok(())
    }

    fn poll(&mut self) -> Stop {
        // A program's end is the one its console ring reports: a program that returns need not halt
        // the hart, so the run state alone never says it ended.
        if let Some(end) = self.ended.take() {
            return self.ended_with(end);
        }
        let stop = self.poll_status();
        if !matches!(stop, Stop::Running | Stop::Breakpoint) {
            return stop;
        }
        // The ring is looked at before a stop is reported, so a program that ended and then halted
        // is not taken for one stopped at a breakpoint.
        match self.follow_console() {
            Some(end) => self.ended_with(end),
            None => stop,
        }
    }

    fn step(&mut self) -> Stop {
        if let Some(stop) = self.unless_reset() {
            return stop;
        }
        let breakpoints = self.breakpoints.clone();
        let at_breakpoint = self.pc().is_some_and(|pc| breakpoints.contains(&pc));
        self.forget_registers();
        let target = self.target.get_mut();
        if at_breakpoint && target.set_breakpoints(&[]).is_err() {
            return self.fault("step off the breakpoint");
        }
        // One of a run of single steps: `dcsr.step` stays set for the next, until a resume or a
        // release clears it.
        let stepped = target.dm().step_on();
        if at_breakpoint && target.set_breakpoints(&breakpoints).is_err() {
            return self.fault("arm the breakpoints again after the step");
        }
        match stepped {
            Ok(()) => Stop::Step,
            Err(_) => self.fault("step the program"),
        }
    }

    fn depth(&self) -> usize {
        // The stack grows down, so a deeper frame has a lower frame address. The innermost frame's
        // canonical frame address holds through its prologue and epilogue, and only a call lowers
        // it; where no frame description covers the pc, the stack pointer stands in.
        self.frame_base().map_or(0, |base| base.wrapping_neg() as usize)
    }

    /// Whether the program has frame descriptions: without them the depth is the stack pointer,
    /// which every push moves as well as every call, and the adapter then steps `next` and `stepOut`
    /// one instruction at a time rather than trusting it.
    fn tracks_depth(&self) -> bool {
        self.unwinds
    }

    fn set_breakpoints(&mut self, addresses: &[u64]) -> Result<(), String> {
        let fitting: Vec<u32> = addresses.iter().filter_map(|&address| u32::try_from(address).ok()).collect();
        let dropped = addresses.len() - fitting.len();
        self.breakpoints = fitting.into_iter().take(self.triggers.unwrap_or(usize::MAX)).collect();
        if self.launched {
            let breakpoints = self.breakpoints.clone();
            self.target
                .get_mut()
                .set_breakpoints(&breakpoints)
                .map_err(|error| format!("could not arm breakpoints on the target: {error}"))?;
        }
        if dropped > 0 {
            return Err(format!(
                "{dropped} of {} breakpoints are outside this target's 32-bit address space and were not armed",
                addresses.len()
            ));
        }
        Ok(())
    }

    fn max_breakpoints(&self) -> Option<usize> {
        self.triggers
    }

    fn stack(&self) -> Vec<Frame> {
        self.frames()
    }

    /// A frame above the innermost stands at its call, so it is located a byte before its return
    /// address, inside the call: the return address is the instruction after it, which for a call
    /// that ends a statement belongs to the next one.
    fn frame_source_location(&self, index: usize, address: u64) -> Option<SourceLocation> {
        self.source_location(if index > 0 { address.saturating_sub(1) } else { address })
    }

    fn resolve_source_breakpoint(&self, document: &str, line: u32) -> Option<u64> {
        let wanted = self.files.iter().position(|file| paths_match(file, document));
        self.lines
            .iter()
            .find(|row| row.line == line && wanted.is_none_or(|index| row.file as usize == index))
            .map(|row| u64::from(self.base.wrapping_add(row.offset)))
    }

    fn source_location(&self, address: u64) -> Option<SourceLocation> {
        let row = self.row_at(self.image_offset(u32::try_from(address).ok()?))?;
        let file = self.files.get(row.file as usize).filter(|file| !file.is_empty() && row.line != 0)?;
        Some(SourceLocation { file: file.clone(), line: row.line, column: 1, end_line: row.line, end_column: 1 })
    }

    fn has_source(&self) -> bool {
        !self.lines.is_empty()
    }

    /// A lower ceiling than the trait's default. [`DebugBackend::step_budget`] is a ceiling on an
    /// unproductive wait, such as a source step from code no line row covers, and each single step
    /// here is several round trips on the link, so a budget of the default's size would keep the user
    /// waiting several times as long as where accesses are quicker. This one keeps the whole budget
    /// to a few seconds.
    fn step_budget(&self) -> usize {
        STEP_BUDGET
    }

    fn at_source_boundary(&self) -> bool {
        let Some(pc) = self.pc() else {
            return false;
        };
        let offset = self.image_offset(pc);
        match self.lines.iter().position(|row| row.offset == offset) {
            Some(0) => true,
            Some(index) => {
                self.lines[index].line != self.lines[index - 1].line || self.lines[index].file != self.lines[index - 1].file
            }
            None => false,
        }
    }

    fn variables(&self, _frame: usize, _scope: Scope) -> Vec<Variable> {
        Vec::new()
    }

    fn read_memory(&self, address: u64, len: usize) -> Vec<u8> {
        let mut target = self.target.borrow_mut();
        let skip = (address & 3) as usize;
        let Ok(mut word_address) = u32::try_from(address & !3) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(len + skip);
        while out.len() < len + skip {
            match target.read_word(word_address) {
                Ok(word) => out.extend_from_slice(&word.to_le_bytes()),
                Err(_) => break,
            }
            word_address = word_address.wrapping_add(4);
        }
        let mut out = out.split_off(skip.min(out.len()));
        out.truncate(len);
        out
    }

    /// x0 to x31 and the pc, then, on a hart with F, f0 to f31 by their ABI names and `fcsr`.
    fn read_registers(&self) -> Vec<Register> {
        let mut registers: Vec<Register> = (0u8..)
            .zip(REGISTER_NAMES)
            .filter_map(|(selector, name)| {
                self.register(selector).map(|value| Register { name: name.into(), value: u64::from(value) })
            })
            .collect();
        if let Some(pc) = self.pc() {
            registers.push(Register { name: "pc".into(), value: u64::from(pc) });
        }
        if self.extensions.f {
            registers.extend(self.float_registers());
        }
        registers
    }

    /// Each instruction at its address, as an assembler listing reads it ([`disasm`]), stepping two
    /// or four bytes by its length bits (the RISC-V Unprivileged ISA, section 1.5), so a client can
    /// place instruction breakpoints. A branch or jump names the function it goes to, where the
    /// program's names place it.
    fn disassemble(&self, address: u64, offset: i64, count: usize) -> Vec<Disassembled> {
        let Ok(start) = u32::try_from((address as i64).wrapping_add(offset.wrapping_mul(4)) & 0xFFFF_FFFF) else {
            return Vec::new();
        };
        let start = start & !1;
        // The whole span in one block read, as most memory is read: each access is a round trip on
        // the link. Where the block cannot be read, each halfword is read alone, so the rest of the
        // listing still shows where only part of the span is readable.
        let first = start & !3;
        let words = (count * 4 + 6) / 4 + 1;
        let mut block = vec![0u32; words];
        let mut target = self.target.borrow_mut();
        let read = target.read_words_into(first, &mut block).is_ok();
        let mut halfword = |at: u32| -> Option<u16> {
            let index = at.wrapping_sub(first) as usize / 2;
            if read && index / 2 < block.len() && at >= first {
                let word = block[index / 2];
                return Some(if index.is_multiple_of(2) { word as u16 } else { (word >> 16) as u16 });
            }
            target.read_halfword(at).ok()
        };
        let name_at = |at: u32| -> Option<(String, u32)> {
            let offset = self.image_offset(at);
            self.function_at(offset).map(|(start, _, name)| (name.clone(), offset - start))
        };
        let mut at = start;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let (text, length) = match halfword(at) {
                Some(low) if low & 0b11 == 0b11 => match halfword(at.wrapping_add(2)) {
                    Some(high) => {
                        let decoded = disasm::decode(at, low, high, self.extensions, &name_at);
                        (decoded.text, decoded.length)
                    }
                    None => (String::from("????????"), 4),
                },
                Some(low) => {
                    let decoded = disasm::decode(at, low, 0, self.extensions, &name_at);
                    (decoded.text, decoded.length)
                }
                None => (String::from("????"), 2),
            };
            out.push(Disassembled { address: u64::from(at), text });
            at = at.wrapping_add(length);
        }
        out
    }

    fn take_output(&mut self) -> Option<String> {
        // Looked at here as well as in `poll`, so a step over a call that prints shows what it printed
        // when the step ends rather than at the next continue. An end seen here waits for that poll.
        if let Some(end) = self.follow_console() {
            self.ended = Some(end);
        }
        if self.output.is_empty() { None } else { Some(core::mem::take(&mut self.output)) }
    }

    fn exit_code(&self) -> i32 {
        self.exit_code
    }

    fn fault_exit_code(&self) -> Option<i32> {
        self.aborted_code
    }

    fn take_debug_output(&mut self) -> Option<String> {
        if self.notes.is_empty() { None } else { Some(core::mem::take(&mut self.notes)) }
    }
}

/// A hart's memory read through the Debug Module without halting it, in whole words, for the console
/// ring's reader: the system bus serves a read while the hart runs, on a chip that has one.
struct WordReads<'t, L: DebugTransport>(&'t mut RiscvTarget<L>);

impl<L: DebugTransport> lamella_probe_console::TargetMemory for WordReads<'_, L> {
    fn read(&mut self, address: u32, into: &mut [u8]) -> Result<(), String> {
        if into.is_empty() {
            return Ok(());
        }
        let past_the_end = || format!("{} bytes from {address:#010x} run past the end of memory", into.len());
        let first = address & !3;
        let skip = (address - first) as usize;
        let end = u64::try_from(into.len())
            .ok()
            .and_then(|length| u64::from(address).checked_add(length))
            .filter(|&end| end <= 1 << 32)
            .ok_or_else(past_the_end)?;
        let words = usize::try_from((end - u64::from(first)).div_ceil(4)).map_err(|_| past_the_end())?;
        let mut read = vec![0u32; words];
        self.0
            .read_words_into(first, &mut read)
            .map_err(|error| format!("reading the board's memory at {first:#010x}: {error}"))?;
        let bytes: Vec<u8> = read.iter().flat_map(|word| word.to_le_bytes()).collect();
        into.copy_from_slice(&bytes[skip..skip + into.len()]);
        Ok(())
    }
}

mod disasm;

pub use disasm::Extensions;
mod unwind;

#[cfg(test)]
mod tests;
